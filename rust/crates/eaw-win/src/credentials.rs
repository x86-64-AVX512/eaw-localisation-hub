use std::char::decode_utf16;
use std::io;
use std::ptr::NonNull;

use sha2::{Digest, Sha256};
use url::Url;
use windows::Win32::Foundation::{E_INVALIDARG, E_POINTER, ERROR_NOT_FOUND};
use windows::Win32::Security::Credentials::{
    CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW,
    CredDeleteW, CredFree, CredReadW, CredWriteW,
};
use windows::core::{Error, HRESULT, HSTRING, PCWSTR, PWSTR, Result};
use zeroize::{Zeroize, Zeroizing};

pub const AGENT_TOKEN_KIND: &str = "AgentToken";

pub struct Credential {
    pub user_name: String,
    pub secret: Zeroizing<String>,
}

/// Same target namespace and server-origin digest as scripts/credential-store.ps1.
pub fn target(server: &str, kind: &str) -> io::Result<String> {
    let invalid = |message| io::Error::new(io::ErrorKind::InvalidInput, message);
    if kind.len() > 64
        || !kind.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        || !kind
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
    {
        return Err(invalid("Invalid credential kind"));
    }
    let uri = Url::parse(server.trim()).map_err(|_| invalid("Invalid server URL"))?;
    let (scheme, default_port) = match uri.scheme() {
        "ws" | "http" => ("ws", 80),
        "wss" | "https" => ("wss", 443),
        _ => return Err(invalid("Expected a WebSocket or HTTP server URL")),
    };
    if !uri.username().is_empty() || uri.password().is_some() {
        return Err(invalid("Server URL must not contain credentials"));
    }
    let host = uri
        .host_str()
        .ok_or_else(|| invalid("Server URL has no host"))?;
    let port = uri.port().filter(|port| *port > 0).unwrap_or(default_port);
    let digest = hex::encode(Sha256::digest(format!("{scheme}://{host}:{port}")));
    Ok(format!("EaWLocalisationHub.{kind}.{digest}"))
}

fn wide_field(value: &str) -> Result<HSTRING> {
    if value.contains('\0') || value.is_empty() {
        return Err(Error::from_hresult(E_INVALIDARG));
    }
    Ok(HSTRING::from(value))
}

fn encode_secret(secret: &str) -> Result<Zeroizing<Vec<u8>>> {
    let bytes = secret.encode_utf16().count() * 2;
    if bytes > CRED_MAX_CREDENTIAL_BLOB_SIZE as usize {
        return Err(Error::from_hresult(E_INVALIDARG));
    }
    let mut blob = Zeroizing::new(Vec::with_capacity(bytes));
    for unit in secret.encode_utf16() {
        blob.extend_from_slice(&unit.to_le_bytes());
    }
    Ok(blob)
}

fn decode_secret(blob: &[u8]) -> Result<Zeroizing<String>> {
    let (units, remainder) = blob.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(Error::from_hresult(E_INVALIDARG));
    }
    let mut secret = Zeroizing::new(String::with_capacity(units.len() * 3));
    for character in decode_utf16(units.iter().copied().map(u16::from_le_bytes)) {
        secret.push(character.map_err(|_| Error::from_hresult(E_INVALIDARG))?);
    }
    Ok(secret)
}

pub fn write(target: &str, user_name: &str, secret: &str) -> Result<()> {
    let target = wide_field(target)?;
    let user_name = wide_field(user_name)?;
    let mut blob = encode_secret(secret)?;
    let credential = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(target.as_ptr().cast_mut()),
        UserName: PWSTR(user_name.as_ptr().cast_mut()),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        CredentialBlob: blob.as_mut_ptr(),
        CredentialBlobSize: blob.len() as u32,
        ..Default::default()
    };
    // SAFETY: CredWriteW reads the structure and its buffers synchronously; all remain live for
    // the call. The secret vector is zeroed on every return path.
    unsafe { CredWriteW(&credential, 0) }
}

struct ReadCredential(NonNull<CREDENTIALW>);

impl Drop for ReadCredential {
    fn drop(&mut self) {
        // SAFETY: This guard uniquely owns the returned CredReadW allocation. Its blob is writable
        // for the reported length. No references remain when the blob is wiped and freed.
        unsafe {
            let credential = self.0.as_ref();
            if !credential.CredentialBlob.is_null() && credential.CredentialBlobSize != 0 {
                std::slice::from_raw_parts_mut(
                    credential.CredentialBlob,
                    credential.CredentialBlobSize as usize,
                )
                .zeroize();
            }
            CredFree(self.0.as_ptr().cast());
        }
    }
}

fn not_found(error: &Error) -> bool {
    error.code() == HRESULT::from_win32(ERROR_NOT_FOUND.0)
}

pub fn read(target: &str) -> Result<Option<Credential>> {
    let target = wide_field(target)?;
    let mut pointer = std::ptr::null_mut();
    // SAFETY: The target is NUL-terminated and the output points to a writable pointer slot.
    match unsafe {
        CredReadW(
            PCWSTR(target.as_ptr()),
            CRED_TYPE_GENERIC,
            None,
            &mut pointer,
        )
    } {
        Err(error) if not_found(&error) => return Ok(None),
        result => result?,
    }
    let native =
        ReadCredential(NonNull::new(pointer).ok_or_else(|| Error::from_hresult(E_POINTER))?);
    // SAFETY: CredReadW returned an owned CREDENTIALW and associated buffers. These borrows last
    // only until they have been copied into Rust-owned values, before the guard wipes the blob.
    let (user_name, blob) = unsafe {
        let credential = native.0.as_ref();
        let user_name = if credential.UserName.is_null() {
            String::new()
        } else {
            String::from_utf16_lossy(credential.UserName.as_wide())
        };
        let blob = if credential.CredentialBlobSize == 0 {
            &[]
        } else if credential.CredentialBlob.is_null() {
            return Err(Error::from_hresult(E_POINTER));
        } else {
            std::slice::from_raw_parts(
                credential.CredentialBlob,
                credential.CredentialBlobSize as usize,
            )
        };
        (user_name, blob)
    };
    Ok(Some(Credential {
        user_name,
        secret: decode_secret(blob)?,
    }))
}

pub fn remove(target: &str) -> Result<()> {
    let target = wide_field(target)?;
    // SAFETY: The NUL-terminated target lives across this synchronous call.
    match unsafe { CredDeleteW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, None) } {
        Err(error) if not_found(&error) => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_matches_powershell_origin_rules() {
        let cases = [
            (
                " https://ПРИМЕР.РФ:443/ignored?a=1 ",
                "31f3580dc6ad2ba317ec4203e62a39811f34c22501b303c749492ce386ba5172",
            ),
            (
                "ws://[::1]:90/",
                "f0926f59ecd639caa944ee48962df98cecd19f0749b772d61585fd0b8acabc92",
            ),
            (
                "http://EXAMPLE.INVALID:0",
                "261588f738337f965aa4978d0d19c4b31fce539e6de0fa8edffc78c551c890bc",
            ),
        ];
        for (server, digest) in cases {
            assert_eq!(
                target(server, AGENT_TOKEN_KIND).unwrap(),
                format!("EaWLocalisationHub.AgentToken.{digest}")
            );
        }
        assert!(target("ws://user@example.invalid", AGENT_TOKEN_KIND).is_err());
        assert!(target("file:///somewhere", AGENT_TOKEN_KIND).is_err());
        assert!(target("wss://example.invalid", "Agent/Token").is_err());
    }

    #[test]
    fn secret_is_utf16le_without_a_terminator() {
        let blob = encode_secret("Я😀").unwrap();
        assert_eq!(blob.as_slice(), [0x2f, 0x04, 0x3d, 0xd8, 0x00, 0xde]);
        assert_eq!(decode_secret(&blob).unwrap().as_str(), "Я😀");
        assert!(decode_secret(&[1]).is_err());
        assert!(decode_secret(&[0x3d, 0xd8]).is_err());
        assert!(
            encode_secret(&"a".repeat(CRED_MAX_CREDENTIAL_BLOB_SIZE as usize / 2 + 1)).is_err()
        );
    }

    #[test]
    #[ignore = "requires an interactive Windows logon with access to Credential Manager"]
    fn exchanges_a_temporary_credential_with_powershell() {
        use std::path::Path;
        use std::process::Command;
        use std::time::{SystemTime, UNIX_EPOCH};

        struct Cleanup(String);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = remove(&self.0);
            }
        }

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let target_name = Cleanup(format!(
            "EaWLocalisationHub.Stage1BTest.{}.{}",
            std::process::id(),
            stamp
        ));
        assert!(read(&target_name.0).unwrap().is_none());
        write(&target_name.0, "Проверка", "Из Rust 😀").unwrap();
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../scripts/credential-store.ps1");
        let server = "https://Пример.РФ:443/ignored";
        let output = Command::new("powershell.exe")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", r#"
                $ErrorActionPreference = 'Stop'
                . $env:EAW_TEST_CREDENTIAL_SCRIPT
                if ((Get-EawHubCredentialTarget -Server $env:EAW_TEST_SERVER) -cne $env:EAW_TEST_EXPECTED_TARGET) {
                    throw 'Credential target differs from Rust'
                }
                $saved = Get-EawHubCredential -Target $env:EAW_TEST_TARGET
                if ($saved.UserName -cne $env:EAW_TEST_USER -or $saved.Secret -cne $env:EAW_TEST_RUST_SECRET) {
                    throw 'PowerShell could not read the Rust credential'
                }
                Set-EawHubCredential -Target $env:EAW_TEST_TARGET -UserName $env:EAW_TEST_USER -Secret $env:EAW_TEST_PS_SECRET
            "#])
            .env("EAW_TEST_CREDENTIAL_SCRIPT", script)
            .env("EAW_TEST_TARGET", &target_name.0)
            .env("EAW_TEST_SERVER", server)
            .env("EAW_TEST_EXPECTED_TARGET", target(server, AGENT_TOKEN_KIND).unwrap())
            .env("EAW_TEST_USER", "Проверка")
            .env("EAW_TEST_RUST_SECRET", "Из Rust 😀")
            .env("EAW_TEST_PS_SECRET", "Из PowerShell 🚀")
            .output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let credential = read(&target_name.0).unwrap().unwrap();
        assert_eq!(credential.user_name, "Проверка");
        assert_eq!(credential.secret.as_str(), "Из PowerShell 🚀");
        remove(&target_name.0).unwrap();
        assert!(read(&target_name.0).unwrap().is_none());
    }
}
