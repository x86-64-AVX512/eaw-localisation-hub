//! Agent Hub HTTP/WS session helpers, Credential Manager token reader, and UI language store
//! (`agent-session.mjs`, `agent-http.mjs`, `server-http-url.mts`, `ui-language.mjs`).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use eaw_core::ui_language::{UiLanguage, UiLanguagePreference, resolve_ui_language};
use futures_util::{SinkExt, StreamExt};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{self, Message};
use url::Url;
use uuid::Uuid;
use zeroize::Zeroizing;

pub const REVIEW_SESSION_CLOSED: u16 = 4003;
pub const REVIEW_LOGIN_REQUIRED: &str =
    "Сессия Hub недействительна. Войдите заново в настройках Desktop Agent.";
pub const SLOW_SERVER_OPERATION_MS: u64 = 120_000;
pub const DEFAULT_HTTP_IDLE_TIMEOUT_MS: u64 = 8_000;
pub const MAX_AGENT_HTTP_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct AgentHttpError {
    pub message: String,
    pub status: Option<u16>,
    pub code: Option<String>,
}

impl std::fmt::Display for AgentHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AgentHttpError {}

/// Matches exact Hub WebSocket close codes/reasons that invalidate the session token.
pub fn is_session_rejected(code: u16, reason: &str) -> bool {
    if code != 1008 {
        return false;
    }
    matches!(
        reason,
        "Session is invalid or revoked"
            | "Session has expired"
            | "Session revoked"
            | "Session logged out"
            | "Authentication token is required"
            | "Authentication failed"
            | "Account is disabled"
            | "Account disabled"
            | "Account deleted"
            | "Password changed"
            | "Password recovered"
            | "Temporary password issued"
            | "A permanent password must be set before collaboration"
    )
}

/// Converts a `ws://`/`wss://` Hub server URL + absolute-path route into an `http://`/`https://` URL
/// without allowing origin changes or URL fragments (`server-http-url.mts`).
pub fn server_http_url(server: &str, route: &str) -> Result<Url, String> {
    let mut endpoint = Url::parse(server).map_err(|_| "Invalid server URL".to_owned())?;
    let http_scheme = match endpoint.scheme() {
        "ws" => "http",
        "wss" => "https",
        _ => return Err("Agent server URL must use ws:// or wss://".into()),
    };
    if !route.starts_with('/') || route.starts_with("//") {
        return Err("Agent server route must be an absolute-path reference".into());
    }
    let sentinel = Url::parse("http://eaw-hub.invalid").expect("static sentinel URL");
    let target = sentinel
        .join(route)
        .map_err(|_| "Agent server route is invalid".to_owned())?;
    if target.host_str() != Some("eaw-hub.invalid")
        || target.scheme() != "http"
        || target.port().is_some()
        || target.fragment().is_some()
    {
        return Err("Agent server route must not change origin or contain a fragment".into());
    }
    endpoint
        .set_scheme(http_scheme)
        .map_err(|_| "Failed to switch server URL scheme".to_owned())?;
    endpoint.set_path(target.path());
    endpoint.set_query(target.query());
    endpoint.set_fragment(None);
    Ok(endpoint)
}

/// Reads the stored Agent token directly from Windows Credential Manager (`eaw-win`),
/// without spawning PowerShell.
#[cfg(windows)]
pub fn read_windows_agent_token(server: &str) -> std::io::Result<Zeroizing<String>> {
    let target = eaw_win::credentials::target(server, eaw_win::credentials::AGENT_TOKEN_KIND)?;
    match eaw_win::credentials::read(&target) {
        Ok(Some(cred)) => Ok(Zeroizing::new(cred.secret.trim().to_owned())),
        Ok(None) => Ok(Zeroizing::new(String::new())),
        Err(err) => Err(std::io::Error::other(err.to_string())),
    }
}

#[derive(Debug, Clone)]
pub struct AgentHttpRequest {
    pub method: Method,
    pub body: Option<String>,
    pub timeout_ms: Option<u64>,
    pub idle_timeout_ms: u64,
}

impl Default for AgentHttpRequest {
    fn default() -> Self {
        Self {
            method: Method::GET,
            body: None,
            timeout_ms: None,
            idle_timeout_ms: DEFAULT_HTTP_IDLE_TIMEOUT_MS,
        }
    }
}

/// Sends an authenticated JSON request to the Hub server with header deadline +
/// per-chunk idle timeout, bounded response size, and no automatic redirects.
pub async fn request_agent_json(
    client: &reqwest::Client,
    server: &str,
    token: &str,
    route: &str,
    req: AgentHttpRequest,
) -> Result<Value, AgentHttpError> {
    let url = server_http_url(server, route).map_err(|message| AgentHttpError {
        message,
        status: None,
        code: None,
    })?;
    let header_timeout = Duration::from_millis(req.timeout_ms.unwrap_or(req.idle_timeout_ms));
    let idle_timeout = Duration::from_millis(req.idle_timeout_ms);

    let mut builder = client
        .request(req.method, url)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .header(reqwest::header::CONTENT_TYPE, "application/json");
    if let Some(body) = req.body {
        builder = builder.body(body);
    }

    let mut response = tokio::time::timeout(header_timeout, builder.send())
        .await
        .map_err(|_| AgentHttpError {
            message:
                "Не удалось получить ответ сервера вовремя. Результат операции не подтверждён."
                    .into(),
            status: None,
            code: None,
        })?
        .map_err(|e| AgentHttpError {
            message: e.to_string(),
            status: None,
            code: None,
        })?;

    let status = response.status();
    let mut bytes = Vec::new();
    loop {
        let next_chunk = tokio::time::timeout(idle_timeout, response.chunk())
            .await
            .map_err(|_| AgentHttpError {
                message:
                    "Не удалось получить ответ сервера вовремя. Результат операции не подтверждён."
                        .into(),
                status: None,
                code: None,
            })?
            .map_err(|e| AgentHttpError {
                message: e.to_string(),
                status: None,
                code: None,
            })?;
        let Some(chunk) = next_chunk else {
            break;
        };
        if bytes.len().saturating_add(chunk.len()) > MAX_AGENT_HTTP_RESPONSE_BYTES {
            return Err(AgentHttpError {
                message: "Ответ сервера превышает допустимый размер.".into(),
                status: Some(status.as_u16()),
                code: None,
            });
        }
        bytes.extend_from_slice(&chunk);
    }

    let payload: Value =
        serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::Object(Default::default()));
    if !payload.is_object() {
        return Err(AgentHttpError {
            message: "Authentication API returned a non-object response".into(),
            status: Some(status.as_u16()),
            code: None,
        });
    }
    if !status.is_success() {
        let message = payload
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Authentication API failed with HTTP {}", status.as_u16()));
        let code = payload
            .get("code")
            .and_then(Value::as_str)
            .map(str::to_owned);
        return Err(AgentHttpError {
            message,
            status: Some(status.as_u16()),
            code,
        });
    }
    Ok(payload)
}

/// Builds a shared HTTP client for Agent ↔ Hub requests (no redirects, no proxy on loopback).
pub fn build_agent_http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionWatchEvent {
    Rejected { token: String, reason: String },
    Unsupported,
    Disconnected,
}

async fn wait_shutdown_true(shutdown: &mut watch::Receiver<bool>) {
    loop {
        if *shutdown.borrow() {
            return;
        }
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

/// Opens a lightweight `watchSession=1` WebSocket to the Hub with 15s ping/pong heartbeat.
/// Resolves when the session is rejected, unsupported, disconnected, or `shutdown` triggers.
pub async fn watch_agent_session_once(
    server: &str,
    token: &str,
    shutdown: watch::Receiver<bool>,
) -> SessionWatchEvent {
    watch_agent_session_once_observed(server, token, shutdown, None).await
}

pub(crate) async fn watch_agent_session_once_observed(
    server: &str,
    token: &str,
    mut shutdown: watch::Receiver<bool>,
    connected: Option<&std::sync::atomic::AtomicBool>,
) -> SessionWatchEvent {
    use std::sync::atomic::{AtomicBool, Ordering};
    struct ConnectionStatus<'a>(Option<&'a AtomicBool>);
    impl Drop for ConnectionStatus<'_> {
        fn drop(&mut self) {
            if let Some(connected) = self.0 {
                connected.store(false, Ordering::Release);
            }
        }
    }
    if *shutdown.borrow() {
        return SessionWatchEvent::Disconnected;
    }
    let Ok(mut url) = Url::parse(server) else {
        return SessionWatchEvent::Disconnected;
    };
    url.query_pairs_mut().append_pair("watchSession", "1");
    let Ok(mut req) = url.as_str().into_client_request() else {
        return SessionWatchEvent::Disconnected;
    };
    let Ok(auth) = format!("Bearer {token}").parse() else {
        return SessionWatchEvent::Disconnected;
    };
    req.headers_mut().insert(
        tokio_tungstenite::tungstenite::http::header::AUTHORIZATION,
        auth,
    );

    let mut ws_config = WebSocketConfig::default();
    ws_config.max_message_size = Some(1024);
    ws_config.max_frame_size = Some(1024);

    let connect = tokio_tungstenite::connect_async_with_config(req, Some(ws_config), false);
    let mut ws = tokio::select! {
        biased;
        _ = wait_shutdown_true(&mut shutdown) => {
            return SessionWatchEvent::Disconnected;
        }
        conn = tokio::time::timeout(Duration::from_secs(8), connect) => {
            match conn {
                Ok(Ok((ws, _))) => ws,
                _ => return SessionWatchEvent::Disconnected,
            }
        }
    };
    if let Some(connected) = connected {
        connected.store(true, Ordering::Release);
    }
    let _status = ConnectionStatus(connected);

    let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
    heartbeat.tick().await; // consume initial immediate tick
    let mut waiting_for_pong = false;

    loop {
        tokio::select! {
            biased;
            _ = wait_shutdown_true(&mut shutdown) => {
                let _ = tokio::time::timeout(Duration::from_secs(2), ws.close(None)).await;
                return SessionWatchEvent::Disconnected;
            }
            _ = heartbeat.tick() => {
                if waiting_for_pong {
                    let _ = tokio::time::timeout(Duration::from_secs(2), ws.close(None)).await;
                    return SessionWatchEvent::Disconnected;
                }
                waiting_for_pong = true;
                let sent = tokio::time::timeout(
                    Duration::from_secs(5),
                    ws.send(Message::Ping(Vec::new().into())),
                )
                .await;
                if !matches!(sent, Ok(Ok(()))) {
                    return SessionWatchEvent::Disconnected;
                }
            }
            msg = ws.next() => {
                match msg {
                    Some(Ok(Message::Pong(_))) => {
                        waiting_for_pong = false;
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        let _ = tokio::time::timeout(
                            Duration::from_secs(5),
                            ws.send(Message::Pong(payload)),
                        )
                        .await;
                    }
                    Some(Ok(Message::Close(frame))) => {
                        let (code, reason) = frame
                            .map(|f| (u16::from(f.code), f.reason.to_string()))
                            .unwrap_or((1000, String::new()));
                        if is_session_rejected(code, &reason) {
                            return SessionWatchEvent::Rejected {
                                token: token.to_owned(),
                                reason,
                            };
                        }
                        if code == 1008 && reason == "Missing or invalid document id" {
                            return SessionWatchEvent::Unsupported;
                        }
                        return SessionWatchEvent::Disconnected;
                    }
                    Some(Ok(_)) => {}
                    Some(Err(tungstenite::Error::Protocol(_))) | Some(Err(_)) | None => {
                        return SessionWatchEvent::Disconnected;
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiLanguagePayload {
    pub preference: String,
    pub windows_ui_culture: String,
    pub language: String,
}

fn current_windows_ui_culture() -> String {
    #[cfg(windows)]
    {
        match eaw_win::UiLanguage::load(None) {
            eaw_win::UiLanguage::Russian => "ru-RU".into(),
            eaw_win::UiLanguage::English => "en-US".into(),
        }
    }
    #[cfg(not(windows))]
    {
        String::new()
    }
}

pub fn read_ui_language(state_dir: &Path, culture_override: Option<&str>) -> UiLanguagePayload {
    let saved_pref = fs::read_to_string(state_dir.join("ui-language.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(raw.trim_start_matches('\u{FEFF}')).ok())
        .and_then(|v| {
            v.get("preference")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    let (preference, pref_enum) = match saved_pref.as_deref() {
        Some("ru") => ("ru".to_owned(), UiLanguagePreference::Ru),
        Some("en") => ("en".to_owned(), UiLanguagePreference::En),
        _ => ("auto".to_owned(), UiLanguagePreference::Auto),
    };
    let culture = culture_override
        .map(str::to_owned)
        .unwrap_or_else(current_windows_ui_culture);
    let language = match resolve_ui_language(pref_enum, &culture) {
        UiLanguage::Ru => "ru".to_owned(),
        UiLanguage::En => "en".to_owned(),
    };
    UiLanguagePayload {
        preference,
        windows_ui_culture: culture,
        language,
    }
}

pub fn save_ui_language(
    state_dir: &Path,
    preference: &str,
    culture_override: Option<&str>,
) -> Result<UiLanguagePayload, String> {
    if !matches!(preference, "auto" | "ru" | "en") {
        return Err("Invalid UI language preference".into());
    }
    fs::create_dir_all(state_dir).map_err(|e| e.to_string())?;
    let target = state_dir.join("ui-language.json");
    let temp = state_dir.join(format!("ui-language.json.{}.tmp", Uuid::new_v4()));
    let culture = culture_override
        .map(str::to_owned)
        .unwrap_or_else(current_windows_ui_culture);
    let payload = format!(
        "{}\n",
        serde_json::json!({
            "preference": preference,
            "windowsUiCulture": culture,
        })
    );
    struct TempGuard(Option<PathBuf>);
    impl Drop for TempGuard {
        fn drop(&mut self) {
            if let Some(p) = &self.0 {
                let _ = fs::remove_file(p);
            }
        }
    }
    let mut guard = TempGuard(Some(temp.clone()));
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| e.to_string())?;
        f.write_all(payload.as_bytes()).map_err(|e| e.to_string())?;
    }
    fs::rename(&temp, &target).map_err(|e| e.to_string())?;
    guard.0 = None;
    Ok(read_ui_language(state_dir, Some(&culture)))
}
