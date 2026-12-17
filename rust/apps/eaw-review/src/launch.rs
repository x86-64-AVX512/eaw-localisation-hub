use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use hmac::{Hmac, Mac};
use sha2::Sha256;
use zeroize::Zeroizing;

const LOOPBACK: &str = "http://127.0.0.1";
pub(crate) const MAX_COPYDATA_BYTES: usize = 131_072;

#[derive(Clone, Copy, Eq, PartialEq)]
struct Origin(u16);

impl Origin {
    fn split(url: &str) -> Option<(Self, &str)> {
        // Inspect the authority literally so URL normalization cannot turn an unexpected host
        // or spelling of the loopback address into an allowed origin.
        let (prefix, rest) = url.split_at_checked(LOOPBACK.len())?;
        if !prefix.eq_ignore_ascii_case(LOOPBACK) {
            return None;
        }
        let (authority, tail) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
        let port = if authority.is_empty() {
            80
        } else {
            decimal::<u16>(authority.strip_prefix(':')?)?
        };
        (port != 0).then_some((Self(port), tail))
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 == 80 {
            out.write_str(LOOPBACK)
        } else {
            write!(out, "{LOOPBACK}:{}", self.0)
        }
    }
}

fn decimal<T: std::str::FromStr>(input: &str) -> Option<T> {
    if input.is_empty() || !input.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    input.parse().ok()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WindowKind {
    Review,
    EnglishOriginal,
    ControlPanel,
    Deployer,
}

pub(crate) struct Launch {
    origin: Origin,
    token: Zeroizing<String>,
    fragment: String,
}

impl Launch {
    pub(crate) fn parse(url: &str) -> Option<Self> {
        let (origin, tail) = Origin::split(url)?;
        let (token, fragment) = tail.strip_prefix("/#token=")?.split_once('&')?;
        if token.len() != 43
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || !valid_fragment(fragment)
        {
            return None;
        }
        Some(Self {
            origin,
            token: Zeroizing::new(token.into()),
            fragment: fragment.into(),
        })
    }

    pub(crate) fn origin(&self) -> String {
        self.origin.to_string()
    }

    pub(crate) fn is_agent_source(&self, source: &str) -> bool {
        !source
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control() || b == b'\\')
            && Origin::split(source).is_some_and(|(origin, _)| origin == self.origin)
    }

    pub(crate) fn english(&self) -> bool {
        parameter(&self.fragment, "panel").is_none() && english(&self.fragment)
    }

    pub(crate) fn kind(&self) -> WindowKind {
        match parameter(&self.fragment, "panel") {
            Some("control") => WindowKind::ControlPanel,
            Some("deployer") => WindowKind::Deployer,
            _ if self.english() => WindowKind::EnglishOriginal,
            _ => WindowKind::Review,
        }
    }

    pub(crate) fn url(&self, navigation: Option<(u64, &str)>) -> Zeroizing<String> {
        Zeroizing::new(match navigation {
            Some((sequence, fragment)) => format!(
                "{}/?open={sequence}#token={}&{fragment}",
                self.origin,
                self.token.as_str()
            ),
            None => format!(
                "{}/#token={}&{}",
                self.origin,
                self.token.as_str(),
                self.fragment
            ),
        })
    }

    pub(crate) fn listener_verified(&self, directory: &Path) -> bool {
        let port = self.origin.0;
        let mut record = String::new();
        let loaded = File::open(directory.join(format!("{port}.session")))
            .and_then(|file| file.take(80).read_to_string(&mut record));
        if !loaded.is_ok_and(|length| length < 80) {
            return false;
        }
        self.endpoint_pid(&record)
            .is_some_and(|pid| eaw_win::owns_loopback_listener(port, pid))
    }

    fn endpoint_pid(&self, record: &str) -> Option<u32> {
        let (pid, proof) = record.strip_suffix('\n')?.split_once(' ')?;
        if pid.len() > 10 || !self.verify(proof, "endpoint", "") {
            return None;
        }
        let pid = decimal::<u32>(pid)?;
        (pid != 0).then_some(pid)
    }

    fn hmac(&self, purpose: &str, fragment: &str) -> Hmac<Sha256> {
        let mut key = Zeroizing::new(Vec::with_capacity(self.token.len() * 2));
        key.extend(self.token.encode_utf16().flat_map(u16::to_le_bytes));
        let mut mac = Hmac::<Sha256>::new_from_slice(&key).expect("HMAC accepts any key length");
        let message = format!("{purpose}\n{}\n{fragment}", self.origin);
        // All messages use the wide little-endian wire format expected by Node and the legacy host.
        let bytes: Vec<_> = message.encode_utf16().flat_map(u16::to_le_bytes).collect();
        mac.update(&bytes);
        mac
    }

    fn verify(&self, proof: &str, purpose: &str, fragment: &str) -> bool {
        let mut signature = [0; 32];
        proof
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && hex::decode_to_slice(proof, &mut signature).is_ok()
            && self
                .hmac(purpose, fragment)
                .verify_slice(&signature)
                .is_ok()
    }

    pub(crate) fn window_key(&self) -> String {
        hex::encode(self.hmac("window", "").finalize().into_bytes())
    }

    pub(crate) fn navigation_payload(&self) -> Option<Vec<u16>> {
        // Every allowed fragment byte is one UTF-16 code unit. Bound the allocation before encoding.
        if (64 + 1 + self.fragment.len() + 1) * 2 > MAX_COPYDATA_BYTES {
            return None;
        }
        let proof = hex::encode(
            self.hmac("navigate", &self.fragment)
                .finalize()
                .into_bytes(),
        );
        Some(
            format!("{proof}:{}", self.fragment)
                .encode_utf16()
                .chain([0])
                .collect(),
        )
    }

    pub(crate) fn navigation_fragment<'a>(&self, payload: &'a str) -> Option<&'a str> {
        let (proof, fragment) = payload.split_once(':')?;
        if !self.english()
            || !valid_fragment(fragment)
            || !english(fragment)
            || !self.verify(proof, "navigate", fragment)
        {
            return None;
        }
        Some(fragment)
    }
}

fn parameter<'a>(fragment: &'a str, name: &str) -> Option<&'a str> {
    fragment
        .split('&')
        .filter_map(|item| item.split_once('='))
        .find_map(|(key, value)| (key == name).then_some(value))
}

fn valid_fragment(fragment: &str) -> bool {
    fragment
        .bytes()
        .all(|b| (b'!'..=b'~').contains(&b) && b != b'#')
        && (parameter(fragment, "path").is_some_and(|path| !path.is_empty())
            || matches!(parameter(fragment, "panel"), Some("control" | "deployer")))
}

fn english(fragment: &str) -> bool {
    parameter(fragment, "readOnly") == Some("english")
        || parameter(fragment, "readonly") == Some("english")
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATH: &str = "path=C%3A%5C%D0%A2.yml";

    fn input(origin: &str, fragment: &str) -> String {
        format!("{origin}/#token={}&{fragment}", "a".repeat(43))
    }

    #[test]
    fn validates_launch_url_and_normalizes_the_port() {
        let launch = Launch::parse(&input("HTTP://127.0.0.1:00080", PATH)).unwrap();
        assert_eq!(launch.origin(), LOOPBACK);
        assert!(launch.url(None).starts_with("http://127.0.0.1/#token="));
        let userinfo = format!("{LOOPBACK}:3210@evil.invalid");
        for origin in [
            "https://127.0.0.1:3210",
            "http://localhost:3210",
            "http://127.1:3210",
            "http://127.0.0.1:0",
            "http://127.0.0.1:65536",
            &userinfo,
            "http://127.0.0.1:3210\\evil",
            "http://[::1]:3210",
        ] {
            assert!(Launch::parse(&input(origin, PATH)).is_none(), "{origin}");
        }
        for fragment in [
            "path=",
            "ticket=123",
            "panel=unknown",
            "path=bad path",
            "path=bad#path",
            "path=текст",
        ] {
            assert!(
                Launch::parse(&input(LOOPBACK, fragment)).is_none(),
                "{fragment}"
            );
        }
        let control_english =
            Launch::parse(&input(LOOPBACK, "panel=control&readOnly=english")).unwrap();
        assert_eq!(control_english.kind(), WindowKind::ControlPanel);
        assert!(!control_english.english());
        assert_eq!(
            Launch::parse(&input(LOOPBACK, "panel=deployer"))
                .unwrap()
                .kind(),
            WindowKind::Deployer
        );
        assert!(Launch::parse(&input(LOOPBACK, PATH).replacen("token=a", "token=+", 1)).is_none());
        assert!(
            Launch::parse(&input(LOOPBACK, PATH).replacen("/#token=", "/?q=1#token=", 1)).is_none()
        );
    }

    #[test]
    fn accepts_only_the_exact_agent_origin_for_webview_sources() {
        let launch = Launch::parse(&input("http://127.0.0.1:3210", PATH)).unwrap();
        assert!(launch.is_agent_source("http://127.0.0.1:3210/api/preview?name=%20"));
        let userinfo = format!("{LOOPBACK}:3210@evil.invalid");
        for source in [
            "http://127.0.0.1:3211",
            "https://127.0.0.1:3210",
            "about:blank",
            "http://127.0.0.1:3210.evil.invalid",
            &userinfo,
            "http://127.0.0.1:3210/\n",
        ] {
            assert!(!launch.is_agent_source(source), "{source}");
        }
    }

    #[test]
    fn proof_matches_node_utf16le_hmac_and_rejects_bad_records() {
        const PROOF: &str = "98aecba3d0503a0ffe8fea7ddb5a902d4bad019d2f1e4ebd287f5a5898f24825";
        let launch = Launch::parse(&input("http://127.0.0.1:3210", PATH)).unwrap();
        assert_eq!(launch.endpoint_pid(&format!("123 {PROOF}\n")), Some(123));
        for pid in ["0", "+123", "4294967296", "12345678901"] {
            assert_eq!(launch.endpoint_pid(&format!("{pid} {PROOF}\n")), None);
        }
        assert_eq!(launch.endpoint_pid(&format!("123 {PROOF}\r\n")), None);
        assert_eq!(launch.endpoint_pid(&format!("123 {PROOF}")), None);
        assert_eq!(
            launch.endpoint_pid(&format!("123 {}\n", PROOF.to_uppercase())),
            None
        );
        assert_eq!(
            launch.endpoint_pid(&format!("123 0{}\n", &PROOF[1..])),
            None
        );
    }

    #[test]
    fn english_delegation_authenticates_the_complete_fragment() {
        let fragment = format!("{PATH}&readOnly=english");
        let launch = Launch::parse(&input("http://127.0.0.1:3210", &fragment)).unwrap();
        let payload = launch.navigation_payload().unwrap();
        let text = String::from_utf16(payload.strip_suffix(&[0]).unwrap()).unwrap();
        assert_eq!(
            text,
            format!("4c74a751beba8c5df87953c0d93a4e6ccb75e70625069761382d0835ccd09341:{fragment}")
        );
        assert_eq!(launch.navigation_fragment(&text), Some(fragment.as_str()));
        assert_eq!(launch.navigation_fragment(&format!("{text}&extra=1")), None);
        assert!(
            Launch::parse(&input(LOOPBACK, &format!("{PATH}&readonly=english")))
                .unwrap()
                .english()
        );
        let too_large = format!(
            "path={}&readonly=english",
            "a".repeat(MAX_COPYDATA_BYTES / 2)
        );
        assert!(
            Launch::parse(&input(LOOPBACK, &too_large))
                .unwrap()
                .navigation_payload()
                .is_none()
        );
    }
}
