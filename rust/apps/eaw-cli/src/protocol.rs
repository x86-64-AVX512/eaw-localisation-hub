use std::time::Duration;

use hmac::{Hmac, Mac};
use reqwest::{Client, Response, StatusCode};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Builder;

use crate::CliError;

const CLI_ROUTE: &str = "/api/cli/v1/";
const OWNER_TIMEOUT: Duration = Duration::from_secs(3);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(40);
const MAX_RESPONSE_BYTES: usize = 12 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Grant<'a> {
    port: u16,
    id: &'a str,
    secret: &'a str,
}

impl<'a> Grant<'a> {
    pub(crate) fn parse(token: &'a str) -> Option<Self> {
        let mut parts = token.split('.');
        let (version, port, id, secret) =
            (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some()
            || version != "eaw1"
            || port.is_empty()
            || port.len() > 5
            || port.starts_with('0')
            || !port.bytes().all(|byte| byte.is_ascii_digit())
            || !is_uuid(id)
            || secret.len() != 43
            || !secret
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return None;
        }
        Some(Self {
            port: port.parse().ok()?,
            id,
            secret,
        })
    }
}

fn is_lower_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

pub(crate) fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                is_lower_hex(byte)
            }
        })
}

fn random_bytes() -> Result<[u8; 16], CliError> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| CliError::failed())?;
    Ok(bytes)
}

pub(crate) fn new_request_id() -> Result<String, CliError> {
    Ok(Builder::from_random_bytes(random_bytes()?)
        .into_uuid()
        .to_string())
}

fn valid_proof(proof: &[u8], grant: &Grant<'_>, nonce: &str) -> bool {
    let mut received = [0; 32];
    if !proof.iter().copied().all(is_lower_hex)
        || hex::decode_to_slice(proof, &mut received).is_err()
    {
        return false;
    }
    let digest = Sha256::digest(grant.secret.as_bytes());
    let mut mac = Hmac::<Sha256>::new_from_slice(&digest).expect("SHA-256 key has a fixed length");
    mac.update(format!("eaw-cli-v1:{}:{nonce}", grant.id).as_bytes());
    mac.verify_slice(&received).is_ok()
}

// Fetch's redirect: 'error' rejects exactly these statuses, even without Location.
fn is_redirect(status: StatusCode) -> bool {
    matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308)
}

fn unavailable() -> CliError {
    CliError::new("AGENT_UNAVAILABLE", "Desktop Agent is unavailable.")
}

fn incomplete(input: &Value) -> CliError {
    let request_id = input["requestId"]
        .as_str()
        .or_else(|| input["plan"].as_str());
    if let Some(id) = request_id.filter(|id| !id.is_empty()) {
        CliError {
            request_id: Some(id.into()),
            ..CliError::new(
                "OUTCOME_UNKNOWN",
                "Write not confirmed. Retry the same command with the same ID.",
            )
        }
    } else {
        CliError::new(
            "AGENT_UNAVAILABLE",
            "Desktop Agent did not complete the request.",
        )
    }
}

fn accept_owner(response: &Response, grant: &Grant<'_>, nonce: &str) -> Result<(), CliError> {
    let status = response.status();
    if is_redirect(status) {
        return Err(unavailable());
    }
    if status == StatusCode::FORBIDDEN {
        return Err(CliError::new(
            "CLI_DISABLED",
            "Enable CLI access in Desktop Agent.",
        ));
    }
    let proofs = response.headers().get_all("X-EaW-CLI-Owner");
    let mut proofs = proofs.iter();
    if status != StatusCode::NO_CONTENT
        || !proofs
            .next()
            .is_some_and(|proof| valid_proof(proof.as_bytes(), grant, nonce))
        || proofs.next().is_some()
    {
        return Err(CliError::new(
            "GRANT_REQUIRED",
            "The CLI grant is expired, revoked or belongs to another Agent.",
        ));
    }
    Ok(())
}

pub(crate) async fn execute(
    grant: Grant<'_>,
    token: &str,
    input: &Value,
) -> Result<Value, CliError> {
    let base = format!("http://127.0.0.1:{}{CLI_ROUTE}", grant.port);
    let nonce = hex::encode(random_bytes()?);
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(|_| unavailable())?;
    let owner = client
        .head(format!("{base}owner?id={}&nonce={nonce}", grant.id))
        .timeout(OWNER_TIMEOUT)
        .send()
        .await
        .map_err(|_| unavailable())?;
    accept_owner(&owner, &grant, &nonce)?;

    let mut response = client
        .post(format!("{base}command"))
        .timeout(COMMAND_TIMEOUT)
        .bearer_auth(token)
        .json(input)
        .send()
        .await
        .map_err(|_| incomplete(input))?;
    if is_redirect(response.status()) {
        return Err(incomplete(input));
    }
    // Bound response buffering so an oversized local reply cannot exhaust CLI memory.
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| incomplete(input))? {
        if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(incomplete(input));
        }
        bytes.extend_from_slice(&chunk);
    }
    // Fetch's JSON decoder strips a BOM and replaces malformed UTF-8 before parsing.
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    serde_json::from_str(&String::from_utf8_lossy(bytes)).map_err(|_| incomplete(input))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "00112233-4455-6677-8899-aabbccddeeff";
    const SECRET: &str = "Aa_-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[test]
    fn parses_only_canonical_cli_tokens() {
        for port in [1, 65535] {
            let token = format!("eaw1.{port}.{ID}.{SECRET}");
            assert_eq!(
                Grant::parse(&token),
                Some(Grant {
                    port,
                    id: ID,
                    secret: SECRET
                })
            );
        }
        for port in ["0", "0001", "65536", "+1", "-1", "1\n", "１"] {
            assert!(Grant::parse(&format!("eaw1.{port}.{ID}.{SECRET}")).is_none());
        }
        for token in [
            format!("eaw2.12.{ID}.{SECRET}"),
            format!("eaw1.12.{}.{SECRET}", ID.to_uppercase()),
            format!("eaw1.12.{ID}.{SECRET}."),
            format!("eaw1.12.{ID}.{}=", &SECRET[1..]),
            format!("eaw1.12.{ID}.{}", &SECRET[1..]),
        ] {
            assert!(Grant::parse(&token).is_none());
        }
    }

    #[test]
    fn owner_proof_matches_node_crypto() {
        let grant = Grant {
            port: 12,
            id: ID,
            secret: SECRET,
        };
        let nonce = "0123456789abcdef0123456789abcdef";
        // Generated with cliProof(cliDigest(SECRET), ID, nonce) from cli-protocol.mjs.
        let proof = "44790387f4685a2b2b8e7473356e6037b9d8d5fbdec50af3ac99c3bb31547478";
        assert!(valid_proof(proof.as_bytes(), &grant, nonce));
        assert!(!valid_proof(proof.as_bytes(), &grant, &nonce[1..]));
        assert!(!valid_proof(proof.to_uppercase().as_bytes(), &grant, nonce));
        assert!(!valid_proof(&proof.as_bytes()[1..], &grant, nonce));
        let mut tampered = proof.as_bytes().to_vec();
        tampered[0] = b'0';
        assert!(!valid_proof(&tampered, &grant, nonce));
    }
}
