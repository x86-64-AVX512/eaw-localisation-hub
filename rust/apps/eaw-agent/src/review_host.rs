//! Persistent loopback Review endpoint management and native `EaWReview.exe` launcher
//! (`review-endpoint.mts`, `review-host-launch.mjs`).

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

pub const OWNER_PROBE_PATH: &str = "/api/review-endpoint-owner";
const MAX_PENDING_LAUNCHES: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewEndpoint {
    pub schema: u32,
    pub port: u16,
    pub token: String,
}

#[derive(Debug, Clone)]
pub struct StoredReviewEndpoint {
    pub endpoint: ReviewEndpoint,
    pub endpoint_path: PathBuf,
}

pub fn random_base64url_token() -> std::io::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

pub fn random_hex_nonce_32() -> std::io::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(hex::encode(bytes))
}

pub fn is_valid_endpoint(ep: &ReviewEndpoint) -> bool {
    ep.schema == 1
        && ep.port > 0
        && ep.token.len() == 43
        && ep
            .token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub fn load_review_endpoint(state_dir: &Path) -> std::io::Result<StoredReviewEndpoint> {
    let endpoint_path = state_dir.join("review-endpoint.json");
    match fs::read_to_string(&endpoint_path) {
        Ok(raw) => {
            if let Ok(parsed) = serde_json::from_str::<ReviewEndpoint>(&raw)
                && is_valid_endpoint(&parsed)
            {
                return Ok(StoredReviewEndpoint {
                    endpoint: parsed,
                    endpoint_path,
                });
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    Ok(StoredReviewEndpoint {
        endpoint: ReviewEndpoint {
            schema: 1,
            port: 0,
            token: random_base64url_token()?,
        },
        endpoint_path,
    })
}

pub fn save_review_endpoint(stored: &StoredReviewEndpoint) -> std::io::Result<()> {
    if let Some(parent) = stored.endpoint_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = stored.endpoint_path.with_file_name(format!(
        "{}.{}.tmp",
        stored.endpoint_path.file_name().unwrap().to_string_lossy(),
        Uuid::new_v4()
    ));
    struct TmpCleanup(Option<PathBuf>);
    impl Drop for TmpCleanup {
        fn drop(&mut self) {
            if let Some(p) = &self.0 {
                let _ = fs::remove_file(p);
            }
        }
    }
    let mut cleanup = TmpCleanup(Some(temp.clone()));
    let mut payload = serde_json::to_string(&stored.endpoint)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    payload.push('\n');
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        f.write_all(payload.as_bytes())?;
    }
    fs::rename(&temp, &stored.endpoint_path)?;
    cleanup.0 = None;
    Ok(())
}

/// Computes `HMAC-SHA256(token, "eaw-review-owner:<nonce>")` in lowercase hex.
pub fn review_owner_proof(token: &str, nonce: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(token.as_bytes()).expect("HMAC accepts any key size");
    mac.update(format!("eaw-review-owner:{nonce}").as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

pub fn is_valid_hex_nonce_32(nonce: &str) -> bool {
    nonce.len() == 32
        && nonce
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) async fn running_review_owns_port(endpoint: &ReviewEndpoint) -> bool {
    let Ok(nonce) = random_hex_nonce_32() else {
        return false;
    };
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(750))
        .build()
    else {
        return false;
    };
    let url = format!(
        "http://127.0.0.1:{}{OWNER_PROBE_PATH}?nonce={nonce}",
        endpoint.port
    );
    let Ok(resp) = client.head(&url).send().await else {
        return false;
    };
    if resp.status() != reqwest::StatusCode::NO_CONTENT {
        return false;
    }
    let expected = review_owner_proof(&endpoint.token, &nonce);
    resp.headers()
        .get("X-EaW-Review-Owner")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|actual| {
            use subtle::ConstantTimeEq;
            actual.len() == expected.len()
                && bool::from(actual.as_bytes().ct_eq(expected.as_bytes()))
        })
}

/// Binds a loopback `TcpListener` on `127.0.0.1`, preferring the persisted port.
///
/// If the persisted port is held by another live Agent owning the same endpoint
/// token, returns an error rather than stealing or rotating the endpoint.
/// Otherwise rotates the token, binds an ephemeral port, and persists it.
pub async fn bind_review_listener(
    stored: &mut StoredReviewEndpoint,
) -> std::io::Result<TcpListener> {
    let previous_port = stored.endpoint.port;
    if previous_port > 0 {
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, previous_port));
        match TcpListener::bind(addr).await {
            Ok(listener) => return Ok(listener),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                if err.kind() == std::io::ErrorKind::AddrInUse
                    && running_review_owns_port(&stored.endpoint).await
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AddrInUse,
                        "Desktop Agent is already running for this Review state directory",
                    ));
                }
                stored.endpoint.token = random_base64url_token()?;
            }
            Err(err) => return Err(err),
        }
    }

    let listener =
        TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))).await?;
    stored.endpoint.port = listener.local_addr()?.port();
    save_review_endpoint(stored)?;
    Ok(listener)
}

/// Computes the exact UTF-16LE HMAC-SHA256 endpoint proof verified by `EaWReview.exe`.
pub fn review_host_session_proof(token: &str, origin: &str) -> String {
    let key_utf16: Vec<u8> = token.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let msg_utf16: Vec<u8> = format!("endpoint\n{origin}\n")
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let mut mac = HmacSha256::new_from_slice(&key_utf16).expect("HMAC accepts any key size");
    mac.update(&msg_utf16);
    hex::encode(mac.finalize().into_bytes())
}

/// RAII guard that removes `<review_host_dir>/<port>.session` on drop.
#[derive(Debug)]
pub struct PublishedReviewHostEndpoint {
    pub path: PathBuf,
}

impl Drop for PublishedReviewHostEndpoint {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Atomically publishes `<port>.session` containing `<pid> <utf16le-hmac>\n` for `EaWReview.exe`.
pub fn publish_review_host_endpoint(
    directory: &Path,
    endpoint: &ReviewEndpoint,
) -> std::io::Result<PublishedReviewHostEndpoint> {
    fs::create_dir_all(directory)?;
    let destination = directory.join(format!("{}.session", endpoint.port));
    let temp = directory.join(format!("{}.session.{}.tmp", endpoint.port, Uuid::new_v4()));
    let origin = format!("http://127.0.0.1:{}", endpoint.port);
    let proof = review_host_session_proof(&endpoint.token, &origin);
    let content = format!("{} {proof}\n", std::process::id());

    struct TmpCleanup(Option<PathBuf>);
    impl Drop for TmpCleanup {
        fn drop(&mut self) {
            if let Some(p) = &self.0 {
                let _ = fs::remove_file(p);
            }
        }
    }
    let mut cleanup = TmpCleanup(Some(temp.clone()));
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        f.write_all(content.as_bytes())?;
    }
    fs::rename(&temp, &destination)?;
    cleanup.0 = None;
    Ok(PublishedReviewHostEndpoint { path: destination })
}

type PendingLaunches = Arc<Mutex<HashMap<String, oneshot::Sender<Result<(), String>>>>>;

pub(crate) fn host_command(executable: &Path, url_arg: &str) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(executable);
    cmd.arg(url_arg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (key, _) in std::env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("WEBVIEW2_")
        {
            cmd.env_remove(&key);
        }
    }
    cmd
}

/// Tracks pending `EaWReview.exe` launch handshakes (`POST /api/review-open-result`).
#[derive(Clone)]
pub struct ReviewHostLauncher {
    pending: PendingLaunches,
    timeout: Duration,
}

impl Default for ReviewHostLauncher {
    fn default() -> Self {
        Self::new(Duration::from_secs(25))
    }
}

impl ReviewHostLauncher {
    pub fn new(timeout: Duration) -> Self {
        Self {
            pending: Arc::new(Mutex::new(HashMap::new())),
            timeout,
        }
    }

    pub fn report(&self, launch_id: &str, opened: bool) -> bool {
        let tx = self
            .pending
            .lock()
            .ok()
            .and_then(|mut map| map.remove(launch_id));
        let Some(tx) = tx else {
            return false;
        };
        let outcome = if opened {
            Ok(())
        } else {
            Err("Английский файл не загрузился в Review.".into())
        };
        let _ = tx.send(outcome);
        true
    }

    pub fn close(&self) {
        if let Ok(mut map) = self.pending.lock() {
            for (_, tx) in map.drain() {
                let _ = tx.send(Err("Desktop Agent остановлен.".into()));
            }
        }
    }

    /// Registers a launch ID and returns `(launch_id, receiver)` for awaiting confirmation.
    pub fn register_launch(
        &self,
    ) -> Result<(String, oneshot::Receiver<Result<(), String>>), String> {
        let mut map = self
            .pending
            .lock()
            .map_err(|_| "Review launcher state poisoned".to_owned())?;
        if map.len() >= MAX_PENDING_LAUNCHES {
            return Err("Дождитесь открытия окна английского оригинала.".into());
        }
        let id = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        map.insert(id.clone(), tx);
        Ok((id, rx))
    }

    fn clear_launch(&self, id: &str) {
        if let Ok(mut map) = self.pending.lock() {
            map.remove(id);
        }
    }

    /// Spawns `EaWReview.exe` with all `WEBVIEW2_*` env overrides stripped and waits
    /// for `/api/review-open-result` under a single combined deadline and RAII cleanup guard.
    pub async fn open(
        &self,
        executable: &Path,
        origin: &str,
        fragment_params: &[(String, String)],
    ) -> Result<(), String> {
        let (id, mut rx) = self.register_launch()?;
        struct LaunchGuard<'a> {
            launcher: &'a ReviewHostLauncher,
            id: String,
        }
        impl Drop for LaunchGuard<'_> {
            fn drop(&mut self) {
                self.launcher.clear_launch(&self.id);
            }
        }
        let _guard = LaunchGuard {
            launcher: self,
            id: id.clone(),
        };

        let url_arg = {
            let mut serializer = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in fragment_params {
                serializer.append_pair(k, v);
            }
            serializer.append_pair("launch", &id);
            format!("{origin}/#{}", serializer.finish())
        };

        let mut cmd = host_command(executable, &url_arg);

        let mut child = cmd
            .spawn()
            .map_err(|_| "Не удалось запустить окно английского оригинала.".to_owned())?;

        let deadline = tokio::time::Instant::now() + self.timeout;
        tokio::select! {
            res = &mut rx => {
                match res {
                    Ok(inner) => inner,
                    Err(_) => Err("Desktop Agent остановлен.".into()),
                }
            }
            exit = child.wait() => {
                match exit {
                    Ok(status) if status.success() => {
                        // A delegating secondary EaWReview.exe exits with 0 before the existing window loads.
                        tokio::time::timeout_at(deadline, rx)
                            .await
                            .map_err(|_| "Review не подтвердил открытие английского файла.".to_owned())?
                            .map_err(|_| "Desktop Agent остановлен.".to_owned())?
                    }
                    _ => Err("Не удалось запустить окно английского оригинала.".into()),
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                Err("Review не подтвердил открытие английского файла.".into())
            }
        }
    }
}
