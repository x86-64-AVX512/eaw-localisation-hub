//! Native WebView2 Control Panel loopback server (`eaw-agent panel`).
//!
//! Stage 3C-1: replaces WinForms Agent Settings, Account/Auth, Git Sync,
//! CLI Access, and Client Update dialogs without adding a new executable.
//! All credentials remain in Rust + Windows Credential Manager and are never
//! exposed to the WebView2 JavaScript context.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, head, post};
use axum::{Json, Router};
use eaw_core::constants::{DISPLAY_VERSION, PROTOCOL_VERSION};
use eaw_win::credentials;
use eaw_win::desktop::{self, MutexGuard, Process};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::backup_client::normalize_backup_http_base;
use crate::codex::executable::codex_executable;
use crate::desktop_commands::{self, CREATE_NO_WINDOW, RegisteredAgent, Result};
use crate::panel_admin::{self, AdminSession};
use crate::repo_sync::{RepositorySyncSettings, repository_sync_directory};
use crate::review_host::{
    OWNER_PROBE_PATH, host_command, random_base64url_token, review_host_session_proof,
    review_owner_proof,
};
use crate::review_launcher::live_session;

const PANEL_HTML: &str = include_str!("panel_assets/index.html");
const PANEL_CSS: &str = include_str!("panel_assets/panel.css");
const PANEL_JS: &str = include_str!("panel_assets/panel.js");
const PANEL_ADMIN_JS: &str = include_str!("panel_assets/panel_admin.js");

const PANEL_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'";
const MAX_PANEL_BODY_BYTES: usize = 256 * 1024;
const MAX_REMOTE_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_LOG_READ_BYTES: u64 = 64 * 1024;

pub(crate) struct PanelState {
    pub(crate) exe: PathBuf,
    root: PathBuf,
    state_dir: PathBuf,
    token: Arc<Zeroizing<String>>,
    port: u16,
    after_update: bool,
    native_tray: bool,
    initial_tab: Option<String>,
    pub(crate) credential_lock: tokio::sync::Mutex<()>,
    pub(crate) backup_token_lock: tokio::sync::Mutex<()>,
    pub(crate) auth_epoch: AtomicU64,
    pub(crate) admin_session: tokio::sync::Mutex<Option<AdminSession>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
struct AgentUiConfig {
    #[serde(default)]
    server: String,
    #[serde(default)]
    repo: String,
    #[serde(default)]
    user: String,
    #[serde(default)]
    color: String,
    #[serde(default)]
    keep_in_tray: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PanelWindowRecord {
    schema: u32,
    pid: u32,
    webview_pid: u32,
}

struct FileCleanupGuard(PathBuf);
impl Drop for FileCleanupGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(crate) fn verify_request_auth(
    state: &PanelState,
    headers: &HeaderMap,
) -> std::result::Result<(), Response> {
    let expected_origin = format!("http://127.0.0.1:{}", state.port);
    if let Some(origin) = headers.get(header::ORIGIN) {
        let Ok(origin_str) = origin.to_str() else {
            return Err(err_json(StatusCode::FORBIDDEN, "Invalid request origin"));
        };
        if !origin_str.eq_ignore_ascii_case(&expected_origin) {
            return Err(err_json(StatusCode::FORBIDDEN, "Invalid request origin"));
        }
    }
    if let Some(site) = headers.get("sec-fetch-site") {
        let Ok(site_str) = site.to_str() else {
            return Err(err_json(StatusCode::FORBIDDEN, "Invalid Sec-Fetch-Site"));
        };
        if !matches!(site_str, "same-origin" | "none") {
            return Err(err_json(
                StatusCode::FORBIDDEN,
                "Cross-site request blocked",
            ));
        }
    }
    let Some(provided) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        return Err(err_json(
            StatusCode::UNAUTHORIZED,
            "Control Panel authorization required",
        ));
    };
    let a = provided.as_bytes();
    let b = state.token.as_bytes();
    if a.len() != b.len() || !bool::from(a.ct_eq(b)) {
        return Err(err_json(
            StatusCode::UNAUTHORIZED,
            "Control Panel authorization required",
        ));
    }
    Ok(())
}

pub(crate) fn with_security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(PANEL_CSP),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

pub(crate) fn err_json(status: StatusCode, message: impl Into<String>) -> Response {
    with_security_headers((status, Json(json!({ "error": message.into() }))).into_response())
}

pub(crate) fn ok_json(value: Value) -> Response {
    with_security_headers((StatusCode::OK, Json(value)).into_response())
}

fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_file_name(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("panel"),
        Uuid::new_v4().simple()
    ));
    if let Err(err) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    // Never delete the live target before renaming; std::fs::rename uses MOVEFILE_REPLACE_EXISTING
    // on Windows and a brief retry handles transient antivirus/indexer read locks safely.
    let mut last_err = None;
    for attempt in 0..4 {
        match fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied && attempt < 3 => {
                last_err = Some(err);
                std::thread::sleep(Duration::from_millis(25 * (attempt + 1)));
            }
            Err(err) => {
                last_err = Some(err);
                break;
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(last_err.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

fn read_json_bom<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let raw = fs::read(path).ok()?;
    serde_json::from_slice(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw)).ok()
}

fn load_config(state_dir: &Path) -> AgentUiConfig {
    let mut cfg: AgentUiConfig =
        read_json_bom(&state_dir.join("agent-config.json")).unwrap_or_default();
    if cfg.server.trim().is_empty() {
        cfg.server = "wss://eawhub.mooo.com:10443".into();
    }
    if cfg.color.trim().is_empty() {
        cfg.color = "#6aa9ff".into();
    }
    cfg
}

fn read_language_preference(state_dir: &Path) -> String {
    let val: Option<Value> = read_json_bom(&state_dir.join("ui-language.json"));
    match val
        .as_ref()
        .and_then(|v| v.get("preference"))
        .and_then(Value::as_str)
    {
        Some("ru") => "ru".into(),
        Some("en") => "en".into(),
        _ => "auto".into(),
    }
}

fn read_tail(path: &Path, max_lines: usize) -> String {
    let Ok(mut file) = fs::File::open(path) else {
        return String::new();
    };
    let Ok(meta) = file.metadata() else {
        return String::new();
    };
    let len = meta.len();
    if len > MAX_LOG_READ_BYTES {
        use std::io::Seek;
        let _ = file.seek(std::io::SeekFrom::Start(len - MAX_LOG_READ_BYTES));
    }
    let mut buf = Vec::new();
    if file.take(MAX_LOG_READ_BYTES).read_to_end(&mut buf).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

fn build_http_client(loopback: bool) -> std::result::Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(20));
    if loopback {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|err| format!("Could not initialize HTTP client: {err}"))
}

async fn read_bounded_json(
    mut response: reqwest::Response,
) -> std::result::Result<(StatusCode, Value), String> {
    let status = response.status();
    if let Some(len) = response.content_length()
        && len as usize > MAX_REMOTE_JSON_BYTES
    {
        return Err("Server response is too large".into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| format!("Failed to read response: {err}"))?
    {
        if bytes.len().saturating_add(chunk.len()) > MAX_REMOTE_JSON_BYTES {
            return Err("Server response is too large".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    let value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
        let text = String::from_utf8_lossy(&bytes).trim().to_owned();
        json!({ "error": if text.is_empty() { status.to_string() } else { text } })
    });
    Ok((status, value))
}

pub(crate) async fn call_hub_api(
    server: &str,
    method: Method,
    route: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> std::result::Result<(StatusCode, Value), String> {
    let (base, loopback) = normalize_backup_http_base(server.trim())?;
    let client = build_http_client(loopback)?;
    let url = format!("{base}{route}");
    let mut req = client.request(method, &url);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    if let Some(b) = body {
        req = req.json(b);
    }
    let resp = req
        .send()
        .await
        .map_err(|err| format!("Server request failed: {err}"))?;
    read_bounded_json(resp).await
}

async fn notify_running_agent_credential_changed(
    state_dir: &Path,
    expect_allowed: bool,
) -> Option<String> {
    let session = match crate::review_launcher::inspect_live_session(state_dir).await {
        crate::review_launcher::LiveSessionLookup::Live(session) => session,
        crate::review_launcher::LiveSessionLookup::NotRunning => return None,
        crate::review_launcher::LiveSessionLookup::Unverified(reason) => {
            return Some(format!(
                "{reason} Перезапустите Agent, чтобы применить смену аккаунта."
            ));
        }
    };
    let Ok(client) = build_http_client(true) else {
        return Some("Не удалось уведомить запущенный Desktop Agent о смене аккаунта.".into());
    };
    match client
        .post(format!("{}/api/review-access", session.origin))
        .bearer_auth(&session.token)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            let Ok((_, payload)) = read_bounded_json(resp).await else {
                return Some(
                    "Запущенный Desktop Agent вернул некорректный ответ при обновлении сессии; при необходимости перезапустите Agent."
                        .into(),
                );
            };
            if payload["credentialError"] == true {
                let detail = payload["error"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("ошибка чтения Windows Credential Manager");
                return Some(format!(
                    "Запущенный Desktop Agent не смог перечитать токен ({detail}); перезапустите Agent."
                ));
            }
            let allowed = payload["allowed"] == true;
            if expect_allowed && !allowed {
                let detail = payload["error"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("новая сессия не подтверждена");
                return Some(format!(
                    "Запущенный Desktop Agent не подтвердил новый аккаунт ({detail}); при необходимости перезапустите Agent."
                ));
            }
            if !expect_allowed && allowed {
                return Some(
                    "Запущенный Desktop Agent не сбросил предыдущую сессию; перезапустите Agent."
                        .into(),
                );
            }
            None
        }
        Ok(resp) => Some(format!(
            "Запущенный Desktop Agent вернул статус {} при обновлении сессии; при необходимости перезапустите Agent.",
            resp.status().as_u16()
        )),
        Err(err) => Some(format!(
            "Не удалось уведомить запущенный Desktop Agent о смене аккаунта ({err}); при необходимости перезапустите Agent."
        )),
    }
}

// --- Static asset & owner probe handlers ---

async fn serve_index() -> Response {
    with_security_headers(
        (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            PANEL_HTML,
        )
            .into_response(),
    )
}

async fn serve_css() -> Response {
    with_security_headers(
        (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
            PANEL_CSS,
        )
            .into_response(),
    )
}

async fn serve_js() -> Response {
    with_security_headers(
        (
            StatusCode::OK,
            [(
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            )],
            PANEL_JS,
        )
            .into_response(),
    )
}

async fn serve_admin_js() -> Response {
    with_security_headers(
        (
            StatusCode::OK,
            [(
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            )],
            PANEL_ADMIN_JS,
        )
            .into_response(),
    )
}

async fn owner_probe(
    State(state): State<Arc<PanelState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let nonce = params.get("nonce").map(String::as_str).unwrap_or_default();
    let proof = review_owner_proof(&state.token, nonce);
    let mut resp = StatusCode::NO_CONTENT.into_response();
    if let Ok(val) = HeaderValue::from_str(&proof) {
        resp.headers_mut().insert("X-EaW-Review-Owner", val);
    }
    resp
}

// --- API handlers ---

fn parse_display_version(raw: &str) -> Option<[u32; 4]> {
    let trimmed = raw.trim();
    let trimmed = trimmed.strip_suffix("-rs").unwrap_or(trimmed);
    let (base, rev) = trimmed
        .split_once("-beta.")
        .or_else(|| trimmed.split_once('F'))?;
    let parts = base
        .split('.')
        .chain([rev])
        .map(|s| {
            if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
                s.parse::<u32>().ok()
            } else {
                None
            }
        })
        .collect::<Option<Vec<_>>>()?;
    parts.try_into().ok()
}

fn compare_display_versions(installed: &str, remote: &str) -> Option<i8> {
    let a = parse_display_version(installed)?;
    let b = parse_display_version(remote)?;
    Some(match a.cmp(&b) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    })
}

async fn health_check(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<ServerOnlyPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let server = payload.server.trim();
    let checked_at = crate::format_utc_iso(std::time::SystemTime::now());
    let health = match call_hub_api(server, Method::GET, "/health", None, None).await {
        Ok((status, body)) if status.is_success() => body,
        Ok((status, body)) => {
            let detail = body
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| status.to_string());
            return ok_json(json!({
                "serverReachable": false,
                "serverError": detail,
                "clientVersion": DISPLAY_VERSION,
                "clientProtocol": PROTOCOL_VERSION,
                "tokenState": "unknown",
                "checkedAt": checked_at,
            }));
        }
        Err(err) => {
            return ok_json(json!({
                "serverReachable": false,
                "serverError": err,
                "clientVersion": DISPLAY_VERSION,
                "clientProtocol": PROTOCOL_VERSION,
                "tokenState": "unknown",
                "checkedAt": checked_at,
            }));
        }
    };

    let server_version = health
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let server_protocol = health.get("protocol").and_then(Value::as_u64);
    let version_comparison = compare_display_versions(DISPLAY_VERSION, &server_version);

    let (token_state, display_name, roles, confirmed_at) = match read_stored_agent_token(server) {
        Err(_) => ("missing", None, Value::Array(Vec::new()), None),
        Ok(token) => match call_hub_api(
            server,
            Method::GET,
            "/api/auth/me",
            Some(token.as_str()),
            None,
        )
        .await
        {
            Ok((status, body)) if status.is_success() => {
                let user = body.get("user");
                let name = user
                    .and_then(|u| u.get("displayName"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let roles = user
                    .and_then(|u| u.get("roles"))
                    .cloned()
                    .unwrap_or_else(|| Value::Array(Vec::new()));
                let temp_pw = user
                    .and_then(|u| u.get("temporaryPassword"))
                    .and_then(Value::as_bool)
                    == Some(true);
                let state_str = if temp_pw {
                    "temporary-password"
                } else {
                    "valid"
                };
                (
                    state_str,
                    name,
                    roles,
                    Some(crate::format_utc_iso(std::time::SystemTime::now())),
                )
            }
            Ok((StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN, _)) => {
                ("expired", None, Value::Array(Vec::new()), None)
            }
            _ => ("unknown", None, Value::Array(Vec::new()), None),
        },
    };

    ok_json(json!({
        "serverReachable": true,
        "serverVersion": server_version,
        "serverProtocol": server_protocol,
        "clientVersion": DISPLAY_VERSION,
        "clientProtocol": PROTOCOL_VERSION,
        "versionComparison": version_comparison,
        "tokenState": token_state,
        "displayName": display_name,
        "roles": roles,
        "checkedAt": checked_at,
        "confirmedAt": confirmed_at,
    }))
}

async fn get_state(State(state): State<Arc<PanelState>>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let cfg = load_config(&state.state_dir);
    let lang = match eaw_win::UiLanguage::load(Some(&state.state_dir)) {
        eaw_win::UiLanguage::Russian => "ru",
        eaw_win::UiLanguage::English => "en",
    };
    let lang_pref = read_language_preference(&state.state_dir);

    let live = live_session(&state.state_dir).await;
    let inspected = desktop_commands::inspect_registered_agent(&state.state_dir, &state.exe, None)
        .await
        .unwrap_or(RegisteredAgent::None);
    let (agent_running, other_installation, agent_pid) = match inspected {
        RegisteredAgent::Native { pid, .. } => (true, false, Some(pid)),
        RegisteredAgent::LegacyNode { .. } | RegisteredAgent::OtherInstallation => {
            (false, true, None)
        }
        RegisteredAgent::None => (false, false, None),
    };

    let has_stored_token = credentials::target(&cfg.server, "AgentToken")
        .ok()
        .and_then(|target| credentials::read(&target).ok().flatten())
        .is_some_and(|c| !c.secret.is_empty());

    let codex = match codex_executable() {
        Ok(path) => json!({ "installed": true, "path": path.display().to_string() }),
        Err(_) => json!({ "installed": false, "path": null }),
    };

    let git_sync = if !cfg.repo.trim().is_empty() {
        let sync_dir = repository_sync_directory(&state.state_dir, Path::new(cfg.repo.trim()));
        let raw_settings: Option<Value> = read_json_bom(&sync_dir.join("settings.json"));
        let settings = RepositorySyncSettings::from_json(raw_settings.as_ref());
        let status: Option<Value> = read_json_bom(&sync_dir.join("status.json"));
        let checkout = status.as_ref().and_then(|st| {
            let branch = st
                .get("branch")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())?;
            let head = st
                .get("head")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())?;
            Some(json!({
                "branch": branch,
                "head": head,
                "upstream": st.get("upstream").and_then(Value::as_str).unwrap_or_default(),
                "remote": st.get("remote").and_then(Value::as_str).unwrap_or_default(),
                "remoteRef": st.get("remoteRef").and_then(Value::as_str).unwrap_or_default(),
            }))
        });
        json!({ "repo": cfg.repo.trim(), "settings": settings, "status": status, "checkout": checkout })
    } else {
        json!({ "repo": "", "settings": RepositorySyncSettings::default(), "status": null, "checkout": null })
    };

    let update_status: Option<Value> = read_json_bom(&state.state_dir.join("update-status.json"));

    ok_json(json!({
        "version": DISPLAY_VERSION,
        "protocol": PROTOCOL_VERSION,
        "language": lang,
        "languagePreference": lang_pref,
        "afterUpdate": state.after_update,
        "nativeTray": state.native_tray,
        "initialTab": state.initial_tab,
        "config": cfg,
        "autostart": { "enabled": eaw_win::tray::is_autostart_enabled() },
        "codex": codex,
        "account": {
            "server": cfg.server,
            "hasStoredToken": has_stored_token,
        },
        "agent": {
            "running": agent_running,
            "otherInstallation": other_installation,
            "pid": agent_pid,
            "origin": live.as_ref().map(|s| s.origin.as_str()),
            "repository": live.as_ref().map(|s| s.repository.as_str()),
            "workspace": live.as_ref().map(|s| s.workspace.as_str()),
        },
        "gitSync": git_sync,
        "update": update_status,
    }))
}

fn normalize_agent_server_url(raw: &str) -> std::result::Result<String, String> {
    let trimmed = raw.trim();
    // Enforce TLS for remote hosts and allow loopback plaintext via the shared validator.
    normalize_backup_http_base(trimmed)?;
    let mut parsed =
        url::Url::parse(trimmed).map_err(|err| format!("Invalid server URL: {err}"))?;
    let ws_scheme = match parsed.scheme() {
        "https" | "wss" => "wss",
        "http" | "ws" => "ws",
        other => return Err(format!("Unsupported server scheme: {other}")),
    };
    let _ = parsed.set_scheme(ws_scheme);
    let normalized = parsed.to_string();
    Ok(normalized.trim_end_matches('/').to_owned())
}

async fn save_config(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(mut payload): Json<AgentUiConfig>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    payload.server = payload.server.trim().to_owned();
    payload.repo = payload.repo.trim().to_owned();
    payload.user = payload.user.trim().to_owned();
    payload.color = payload.color.trim().to_owned();
    if !payload.server.is_empty() {
        match normalize_agent_server_url(&payload.server) {
            Ok(normalized) => payload.server = normalized,
            Err(err) => return err_json(StatusCode::BAD_REQUEST, err),
        }
    }
    if payload.color.is_empty() {
        payload.color = "#6aa9ff".into();
    }
    let Ok(raw) = serde_json::to_vec_pretty(&payload) else {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Failed to encode config");
    };
    if let Err(err) = write_atomic_bytes(&state.state_dir.join("agent-config.json"), &raw) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string());
    }
    ok_json(json!({ "ok": true, "config": payload }))
}

#[derive(Deserialize)]
struct PickRepoPayload {
    #[serde(default)]
    initial: String,
    #[serde(default)]
    purpose: String,
}

async fn pick_repo(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<PickRepoPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let initial =
        (!payload.initial.trim().is_empty()).then(|| PathBuf::from(payload.initial.trim()));
    let title = match (
        payload.purpose.as_str(),
        eaw_win::UiLanguage::load(Some(&state.state_dir)),
    ) {
        ("backup", eaw_win::UiLanguage::Russian) => "Выберите каталог резервных копий",
        ("backup", eaw_win::UiLanguage::English) => "Select Backup Directory",
        (_, eaw_win::UiLanguage::Russian) => "Выберите каталог репозитория EaW",
        (_, eaw_win::UiLanguage::English) => "Select EaW Repository Folder",
    };
    match tokio::task::spawn_blocking(move || eaw_win::pick_folder(initial.as_deref(), title)).await
    {
        Ok(Ok(path)) => ok_json(json!({ "path": path.map(|p| p.display().to_string()) })),
        Ok(Err(err)) => err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        Err(err) => err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Deserialize)]
struct LanguagePayload {
    preference: String,
}

async fn set_language(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<LanguagePayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    if !matches!(payload.preference.as_str(), "auto" | "ru" | "en") {
        return err_json(StatusCode::BAD_REQUEST, "Expected auto, ru, or en");
    }
    let bytes = json!({ "preference": payload.preference }).to_string();
    if let Err(err) =
        write_atomic_bytes(&state.state_dir.join("ui-language.json"), bytes.as_bytes())
    {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string());
    }
    ok_json(json!({ "ok": true }))
}

#[derive(Deserialize)]
struct AutostartPayload {
    enabled: bool,
}

async fn set_autostart(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<AutostartPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    if let Err(err) = eaw_win::tray::set_autostart(payload.enabled) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string());
    }
    ok_json(json!({ "ok": true, "enabled": payload.enabled }))
}

async fn agent_start(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<AgentUiConfig>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    // Persist latest form values before starting Agent.
    let saved = save_config(State(Arc::clone(&state)), headers.clone(), Json(payload)).await;
    if !saved.status().is_success() {
        return saved;
    }
    if live_session(&state.state_dir).await.is_some() {
        return ok_json(json!({ "ok": true, "alreadyRunning": true }));
    }
    let mut child =
        match desktop_commands::spawn_configured_agent(&state.exe, &state.root, &state.state_dir) {
            Ok(Some(child)) => child,
            Ok(None) => {
                return err_json(
                    StatusCode::BAD_REQUEST,
                    "Fill in server URL, repository folder, and display name first.",
                );
            }
            Err(err) => return err_json(StatusCode::CONFLICT, err.to_string()),
        };
    for _ in 0..100 {
        if live_session(&state.state_dir).await.is_some() {
            return ok_json(json!({ "ok": true }));
        }
        if let Ok(Some(status)) = child.try_wait() {
            return err_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!(
                    "Agent exited early ({status}). Inspect logs in {}",
                    state.state_dir.join("logs").display()
                ),
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    err_json(StatusCode::GATEWAY_TIMEOUT, "Agent startup timed out")
}

async fn agent_stop(State(state): State<Arc<PanelState>>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let target = {
        match desktop_commands::inspect_registered_agent(&state.state_dir, &state.exe, None).await {
            Ok(RegisteredAgent::None) => return ok_json(json!({ "ok": true })),
            Ok(RegisteredAgent::LegacyNode { .. } | RegisteredAgent::OtherInstallation) => {
                return err_json(
                    StatusCode::CONFLICT,
                    "Another installation owns the running Agent",
                );
            }
            Ok(RegisteredAgent::Native { pid, process }) => {
                if process.wait(0).unwrap_or(false) {
                    return ok_json(json!({ "ok": true }));
                }
                let Ok(ticks) = process.started_ticks() else {
                    return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Could not query Agent");
                };
                let Ok(image) = process.image() else {
                    return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Could not query Agent");
                };
                (pid, ticks, image)
            }
            Err(err) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        }
    };
    let (pid, expected_ticks, expected_image) = target;
    if let Err(err) = desktop_commands::shutdown(&state.state_dir, pid).await {
        return err_json(StatusCode::CONFLICT, err.to_string());
    }
    let waited = tokio::task::spawn_blocking(move || -> std::result::Result<bool, String> {
        let Some(proc) = Process::if_running_query_sync(pid).map_err(|e| e.to_string())? else {
            return Ok(true);
        };
        if proc.started_ticks().map_err(|e| e.to_string())? != expected_ticks
            || !desktop::same_image_path(&proc.image().map_err(|e| e.to_string())?, &expected_image)
        {
            return Ok(true);
        }
        proc.wait(10000).map_err(|e| e.to_string())
    })
    .await;
    match waited {
        Ok(Ok(true)) => ok_json(json!({ "ok": true })),
        Ok(Ok(false)) => err_json(StatusCode::CONFLICT, "Agent is still finishing writes"),
        Ok(Err(err)) => err_json(StatusCode::INTERNAL_SERVER_ERROR, err),
        Err(err) => err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn review_open(State(state): State<Arc<PanelState>>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    if let Err(err) = Command::new(&state.exe)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .arg("review")
        .current_dir(&state.root)
        .spawn()
    {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string());
    }
    ok_json(json!({ "ok": true }))
}

async fn codex_install(State(state): State<Arc<PanelState>>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let lang = match eaw_win::UiLanguage::load(Some(&state.state_dir)) {
        eaw_win::UiLanguage::Russian => "ru",
        eaw_win::UiLanguage::English => "en",
    };
    if let Err(err) = Command::new(&state.exe)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .args(["install-codex", "--language", lang])
        .current_dir(&state.root)
        .spawn()
    {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string());
    }
    ok_json(json!({ "ok": true }))
}

async fn get_logs(State(state): State<Arc<PanelState>>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let logs = state.state_dir.join("logs");
    ok_json(json!({
        "out": read_tail(&logs.join("agent.out.log"), 120),
        "err": read_tail(&logs.join("agent.err.log"), 120),
    }))
}

// --- Account / Auth ---

#[derive(Deserialize)]
struct ServerOnlyPayload {
    server: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginPayload {
    server: String,
    display_name: String,
    password: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RedeemPayload {
    server: String,
    invite_code: String,
    display_name: String,
    password: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecoverPasswordPayload {
    server: String,
    display_name: String,
    recovery_code: String,
    new_password: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecoveryConfirmPayload {
    server: String,
    recovery_code: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChangePasswordPayload {
    server: String,
    current_password: String,
    new_password: String,
}

pub(crate) fn read_stored_agent_token(
    server: &str,
) -> std::result::Result<Zeroizing<String>, String> {
    let target = credentials::target(server.trim(), "AgentToken").map_err(|e| e.to_string())?;
    let cred = credentials::read(&target)
        .map_err(|e| e.to_string())?
        .filter(|c| !c.secret.is_empty())
        .ok_or_else(|| "No stored sign-in token for this server".to_owned())?;
    Ok(cred.secret)
}

async fn save_auth_token_and_sanitize(
    state: &PanelState,
    server: &str,
    mut body: Value,
    expected_epoch: u64,
) -> std::result::Result<Value, (StatusCode, String)> {
    let token = Zeroizing::new(
        body.get("token")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                (
                    StatusCode::BAD_GATEWAY,
                    "Server did not return a session token".to_owned(),
                )
            })?
            .to_owned(),
    );
    let user_name = body
        .get("user")
        .and_then(|u| u.get("displayName"))
        .and_then(Value::as_str)
        .unwrap_or("EaW Hub user")
        .to_owned();
    let target = credentials::target(server.trim(), "AgentToken")
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let displaced_admin = {
        // Hold credential_lock while verifying auth_epoch, writing AgentToken, and advancing
        // auth_epoch so a late login can never overwrite a completed logout or newer login.
        let _cred_guard = state.credential_lock.lock().await;
        if state.auth_epoch.load(Ordering::SeqCst) != expected_epoch {
            drop(_cred_guard);
            let _ = call_hub_api(
                server,
                Method::POST,
                "/api/auth/logout",
                Some(token.as_str()),
                Some(&json!({})),
            )
            .await;
            return Err((
                StatusCode::CONFLICT,
                "Account state changed during sign-in; try again.".to_owned(),
            ));
        }
        credentials::write(&target, &user_name, token.as_str())
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        panel_admin::take_admin_session_and_bump_epoch(state).await
    };
    if let Some(old_admin) = displaced_admin {
        panel_admin::revoke_displaced_admin_session(old_admin).await;
    }
    if let Some(obj) = body.as_object_mut() {
        obj.remove("token");
    }
    let mut body = body;
    if let Some(warning) = notify_running_agent_credential_changed(&state.state_dir, true).await
        && let Some(obj) = body.as_object_mut()
    {
        obj.insert("agentSyncWarning".into(), json!(warning));
    }
    Ok(body)
}

async fn account_me(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<ServerOnlyPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let token = match read_stored_agent_token(&payload.server) {
        Ok(t) => t,
        Err(err) => return err_json(StatusCode::UNAUTHORIZED, err),
    };
    match call_hub_api(
        &payload.server,
        Method::GET,
        "/api/auth/me",
        Some(token.as_str()),
        None,
    )
    .await
    {
        Ok((status, body)) if status.is_success() => ok_json(body),
        Ok((status, body)) => with_security_headers((status, Json(body)).into_response()),
        Err(err) => err_json(StatusCode::BAD_GATEWAY, err),
    }
}

async fn account_login(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<LoginPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let start_epoch = state.auth_epoch.load(Ordering::SeqCst);
    let req_body = json!({
        "displayName": payload.display_name.trim(),
        "password": payload.password,
    });
    match call_hub_api(
        &payload.server,
        Method::POST,
        "/api/auth/login",
        None,
        Some(&req_body),
    )
    .await
    {
        Ok((status, body)) if status.is_success() => {
            match save_auth_token_and_sanitize(&state, &payload.server, body, start_epoch).await {
                Ok(sanitized) => ok_json(sanitized),
                Err((code, err)) => err_json(code, err),
            }
        }
        Ok((status, body)) => with_security_headers((status, Json(body)).into_response()),
        Err(err) => err_json(StatusCode::BAD_GATEWAY, err),
    }
}

async fn account_redeem(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<RedeemPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let start_epoch = state.auth_epoch.load(Ordering::SeqCst);
    let req_body = json!({
        "inviteCode": payload.invite_code.trim(),
        "displayName": payload.display_name.trim(),
        "password": payload.password,
    });
    match call_hub_api(
        &payload.server,
        Method::POST,
        "/api/auth/redeem",
        None,
        Some(&req_body),
    )
    .await
    {
        Ok((status, body)) if status.is_success() => {
            match save_auth_token_and_sanitize(&state, &payload.server, body, start_epoch).await {
                Ok(sanitized) => ok_json(sanitized),
                Err((code, err)) => err_json(code, err),
            }
        }
        Ok((status, body)) => with_security_headers((status, Json(body)).into_response()),
        Err(err) => err_json(StatusCode::BAD_GATEWAY, err),
    }
}

async fn account_recover_password(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<RecoverPasswordPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let start_epoch = state.auth_epoch.load(Ordering::SeqCst);
    let req_body = json!({
        "displayName": payload.display_name.trim(),
        "recoveryCode": payload.recovery_code.trim(),
        "newPassword": payload.new_password,
    });
    match call_hub_api(
        &payload.server,
        Method::POST,
        "/api/auth/password/recover",
        None,
        Some(&req_body),
    )
    .await
    {
        Ok((status, body)) if status.is_success() => {
            match save_auth_token_and_sanitize(&state, &payload.server, body, start_epoch).await {
                Ok(sanitized) => ok_json(sanitized),
                Err((code, err)) => err_json(code, err),
            }
        }
        Ok((status, body)) => with_security_headers((status, Json(body)).into_response()),
        Err(err) => err_json(StatusCode::BAD_GATEWAY, err),
    }
}

async fn account_recovery_confirm(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<RecoveryConfirmPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let token = match read_stored_agent_token(&payload.server) {
        Ok(t) => t,
        Err(err) => return err_json(StatusCode::UNAUTHORIZED, err),
    };
    let body = json!({ "recoveryCode": payload.recovery_code.trim() });
    match call_hub_api(
        &payload.server,
        Method::POST,
        "/api/auth/recovery/confirm",
        Some(token.as_str()),
        Some(&body),
    )
    .await
    {
        Ok((status, resp_body)) => with_security_headers((status, Json(resp_body)).into_response()),
        Err(err) => err_json(StatusCode::BAD_GATEWAY, err),
    }
}

async fn account_recovery_discard(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<ServerOnlyPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let token = match read_stored_agent_token(&payload.server) {
        Ok(t) => t,
        Err(err) => return err_json(StatusCode::UNAUTHORIZED, err),
    };
    let body = json!({});
    match call_hub_api(
        &payload.server,
        Method::POST,
        "/api/auth/recovery/discard",
        Some(token.as_str()),
        Some(&body),
    )
    .await
    {
        Ok((status, resp_body)) => with_security_headers((status, Json(resp_body)).into_response()),
        Err(err) => err_json(StatusCode::BAD_GATEWAY, err),
    }
}

async fn account_change_password(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<ChangePasswordPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let token = match read_stored_agent_token(&payload.server) {
        Ok(t) => t,
        Err(err) => return err_json(StatusCode::UNAUTHORIZED, err),
    };
    let body = json!({
        "currentPassword": payload.current_password,
        "newPassword": payload.new_password,
    });
    match call_hub_api(
        &payload.server,
        Method::POST,
        "/api/auth/password/change",
        Some(token.as_str()),
        Some(&body),
    )
    .await
    {
        Ok((status, resp_body)) => with_security_headers((status, Json(resp_body)).into_response()),
        Err(err) => err_json(StatusCode::BAD_GATEWAY, err),
    }
}

async fn account_logout(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<ServerOnlyPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let target = match credentials::target(payload.server.trim(), "AgentToken") {
        Ok(t) => t,
        Err(err) => return err_json(StatusCode::BAD_REQUEST, err.to_string()),
    };
    let (old_agent_token, displaced_admin) = {
        let _cred_guard = state.credential_lock.lock().await;
        let old_token = credentials::read(&target)
            .ok()
            .flatten()
            .filter(|c| !c.secret.is_empty())
            .map(|c| c.secret);
        if let Err(err) = credentials::remove(&target) {
            return err_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not remove stored sign-in token: {err}"),
            );
        }
        let old_admin = panel_admin::take_admin_session_and_bump_epoch(&state).await;
        (old_token, old_admin)
    };
    if let Some(secret) = old_agent_token {
        let body = json!({});
        let _ = call_hub_api(
            &payload.server,
            Method::POST,
            "/api/auth/logout",
            Some(secret.as_str()),
            Some(&body),
        )
        .await;
    }
    if let Some(old_admin) = displaced_admin {
        panel_admin::revoke_displaced_admin_session(old_admin).await;
    }
    let warning = notify_running_agent_credential_changed(&state.state_dir, false).await;
    ok_json(match warning {
        Some(w) => json!({ "ok": true, "agentSyncWarning": w }),
        None => json!({ "ok": true }),
    })
}

// --- Git Sync ---

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GitSyncSettingsPayload {
    repo: String,
    auto_fetch: bool,
    auto_pull: bool,
    interval_minutes: u64,
    sound: bool,
    flash: bool,
    notification: bool,
}

async fn save_git_sync_settings(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<GitSyncSettingsPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    if payload.repo.trim().is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "Select an EaW repository first");
    }
    let settings = RepositorySyncSettings {
        auto_fetch: payload.auto_fetch,
        auto_pull: payload.auto_pull,
        interval_minutes: if matches!(payload.interval_minutes, 1 | 5 | 10 | 15 | 30) {
            payload.interval_minutes
        } else {
            5
        },
        sound: payload.sound,
        flash: payload.flash,
        notification: payload.notification,
    };
    let dir = repository_sync_directory(&state.state_dir, Path::new(payload.repo.trim()));
    let Ok(bytes) = serde_json::to_vec_pretty(&settings) else {
        return err_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to encode settings",
        );
    };
    if let Err(err) = write_atomic_bytes(&dir.join("settings.json"), &bytes) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string());
    }
    ok_json(json!({ "ok": true, "settings": settings }))
}

#[derive(Deserialize)]
struct GitSyncActionPayload {
    repo: String,
    action: String,
    #[serde(default)]
    checkout: Option<Value>,
}

fn same_repository_path(selected: &Path, active: &Path) -> bool {
    match (fs::canonicalize(selected), fs::canonicalize(active)) {
        (Ok(a), Ok(b)) => desktop::same_image_path(&a, &b),
        _ => match (std::path::absolute(selected), std::path::absolute(active)) {
            (Ok(a), Ok(b)) => desktop::same_image_path(&a, &b),
            _ => false,
        },
    }
}

async fn trigger_git_sync_action(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<GitSyncActionPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    if payload.repo.trim().is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "Select an EaW repository first");
    }
    let Some(session) = live_session(&state.state_dir).await else {
        return err_json(StatusCode::CONFLICT, "Start Desktop Agent first");
    };
    if !same_repository_path(
        Path::new(payload.repo.trim()),
        Path::new(&session.repository),
    ) {
        return err_json(
            StatusCode::CONFLICT,
            "Desktop Agent is running for a different repository; save settings and restart Agent first.",
        );
    }
    match payload.action.as_str() {
        "check" => {
            let dir = repository_sync_directory(&state.state_dir, Path::new(&session.repository));
            let req = json!({
                "schema": 1,
                "id": Uuid::new_v4().simple().to_string(),
                "pid": session.pid,
                "action": "check",
            });
            if let Err(err) =
                write_atomic_bytes(&dir.join("request.json"), req.to_string().as_bytes())
            {
                return err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string());
            }
            ok_json(json!({ "ok": true }))
        }
        "update" => {
            let Some(checkout) = payload.checkout.filter(|v| {
                v.get("branch")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                    && v.get("head")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
            }) else {
                return err_json(
                    StatusCode::CONFLICT,
                    "Repository checkout snapshot is unavailable; check the repository first.",
                );
            };
            let Ok(client) = build_http_client(true) else {
                return err_json(StatusCode::INTERNAL_SERVER_ERROR, "HTTP client error");
            };
            let req_body = json!({
                "action": "update",
                "confirmed": true,
                "checkout": checkout,
            });
            match client
                .post(format!("{}/api/repository-sync", session.origin))
                .bearer_auth(&session.token)
                .json(&req_body)
                .send()
                .await
            {
                Ok(r) => match read_bounded_json(r).await {
                    Ok((st, val)) => with_security_headers((st, Json(val)).into_response()),
                    Err(e) => err_json(StatusCode::BAD_GATEWAY, e),
                },
                Err(e) => err_json(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        _ => err_json(StatusCode::BAD_REQUEST, "Expected check or update"),
    }
}

// --- CLI Access proxy ---

async fn proxy_agent_cli(
    state_dir: &Path,
    method: Method,
    route: &str,
    body: Option<Value>,
) -> Response {
    let Some(session) = live_session(state_dir).await else {
        return err_json(StatusCode::CONFLICT, "Start Desktop Agent first");
    };
    let Ok(client) = build_http_client(true) else {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, "HTTP client error");
    };
    let mut req = client
        .request(method, format!("{}{route}", session.origin))
        .bearer_auth(&session.token);
    if let Some(b) = body {
        req = req.json(&b);
    }
    match req.send().await {
        Ok(r) => match read_bounded_json(r).await {
            Ok((st, val)) => with_security_headers((st, Json(val)).into_response()),
            Err(e) => err_json(StatusCode::BAD_GATEWAY, e),
        },
        Err(e) => err_json(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

async fn cli_get_settings(State(state): State<Arc<PanelState>>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    proxy_agent_cli(&state.state_dir, Method::GET, "/api/cli/v1/settings", None).await
}

async fn cli_set_mode(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    proxy_agent_cli(
        &state.state_dir,
        Method::PUT,
        "/api/cli/v1/settings",
        Some(payload),
    )
    .await
}

async fn cli_issue_grant(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    proxy_agent_cli(
        &state.state_dir,
        Method::POST,
        "/api/cli/v1/grants",
        Some(payload),
    )
    .await
}

async fn cli_revoke_grant(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    proxy_agent_cli(
        &state.state_dir,
        Method::DELETE,
        "/api/cli/v1/grants",
        Some(payload),
    )
    .await
}

// --- Client Updater ---

async fn update_check(State(state): State<Arc<PanelState>>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let exe = state.exe.clone();
    let root = state.root.clone();
    let output = tokio::task::spawn_blocking(move || {
        Command::new(&exe)
            .creation_flags(CREATE_NO_WINDOW)
            .args(["update", "--check", "--json", "--project-root"])
            .arg(&root)
            .output()
    })
    .await;
    match output {
        Ok(Ok(out)) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let last_line = stdout.lines().rev().find(|l| !l.trim().is_empty());
            if out.status.success()
                && let Some(line) = last_line
                && let Ok(val) = serde_json::from_str::<Value>(line)
            {
                return ok_json(json!({ "status": val }));
            }
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            err_json(
                StatusCode::BAD_GATEWAY,
                if stderr.is_empty() {
                    "Update check failed".to_owned()
                } else {
                    stderr
                },
            )
        }
        Ok(Err(err)) => err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        Err(err) => err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn update_install(State(state): State<Arc<PanelState>>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let op_id = Uuid::new_v4();
    let pid = std::process::id();
    let ticks = match Process::open_query_sync(pid).and_then(|p| p.started_ticks()) {
        Ok(t) => t,
        Err(err) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };
    let exe = state.exe.clone();
    let root = state.root.clone();
    let op_str = op_id.to_string();
    let output = tokio::task::spawn_blocking(move || {
        Command::new(&exe)
            .creation_flags(CREATE_NO_WINDOW)
            .args([
                "update",
                "--install",
                "--json",
                "--operation-id",
                &op_str,
                "--owner-process-id",
                &pid.to_string(),
                "--owner-started-at-ticks",
                &ticks.to_string(),
                "--project-root",
            ])
            .arg(&root)
            .output()
    })
    .await;
    match output {
        Ok(Ok(out)) if out.status.success() => {
            ok_json(json!({ "ok": true, "operationId": op_id.to_string() }))
        }
        Ok(Ok(out)) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            err_json(
                StatusCode::CONFLICT,
                if stderr.is_empty() {
                    "Could not start update".to_owned()
                } else {
                    stderr
                },
            )
        }
        Ok(Err(err)) => err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        Err(err) => err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CancelUpdatePayload {
    operation_id: String,
}

async fn update_cancel(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<CancelUpdatePayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let Ok(op_id) = payload.operation_id.parse::<Uuid>() else {
        return err_json(StatusCode::BAD_REQUEST, "Invalid operation ID");
    };
    let exe = state.exe.clone();
    let output = tokio::task::spawn_blocking(move || {
        Command::new(&exe)
            .creation_flags(CREATE_NO_WINDOW)
            .args(["update", "--cancel", &op_id.to_string(), "--json"])
            .output()
    })
    .await;
    match output {
        Ok(Ok(out)) if out.status.success() => ok_json(json!({ "ok": true })),
        Ok(Ok(out)) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            err_json(
                StatusCode::CONFLICT,
                if stderr.is_empty() {
                    "Update can no longer be cancelled".to_owned()
                } else {
                    stderr
                },
            )
        }
        Ok(Err(err)) => err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        Err(err) => err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn update_status(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let status: Option<Value> = read_json_bom(&state.state_dir.join("update-status.json"));
    let operation_error = params
        .get("operationId")
        .and_then(|raw| raw.parse::<Uuid>().ok())
        .and_then(|id| {
            read_json_bom::<Value>(&state.state_dir.join(format!("update-op-{id}.json")))
        });
    ok_json(json!({
        "status": status,
        "operationError": operation_error,
    }))
}

fn build_router(state: Arc<PanelState>) -> Router {
    Router::new()
        .route("/", get(serve_index))
        .route("/panel.css", get(serve_css))
        .route("/panel.js", get(serve_js))
        .route("/panel_admin.js", get(serve_admin_js))
        .route(OWNER_PROBE_PATH, head(owner_probe))
        .route("/api/panel/state", get(get_state))
        .route("/api/panel/health-check", post(health_check))
        .route("/api/panel/config", post(save_config))
        .route("/api/panel/pick-repo", post(pick_repo))
        .route("/api/panel/language", post(set_language))
        .route("/api/panel/autostart", post(set_autostart))
        .route("/api/panel/agent/start", post(agent_start))
        .route("/api/panel/agent/stop", post(agent_stop))
        .route("/api/panel/review/open", post(review_open))
        .route("/api/panel/codex/install", post(codex_install))
        .route("/api/panel/logs", get(get_logs))
        .route("/api/panel/account/me", post(account_me))
        .route("/api/panel/account/login", post(account_login))
        .route("/api/panel/account/redeem", post(account_redeem))
        .route(
            "/api/panel/account/password/recover",
            post(account_recover_password),
        )
        .route(
            "/api/panel/account/recovery/confirm",
            post(account_recovery_confirm),
        )
        .route(
            "/api/panel/account/recovery/discard",
            post(account_recovery_discard),
        )
        .route(
            "/api/panel/account/password/change",
            post(account_change_password),
        )
        .route("/api/panel/account/logout", post(account_logout))
        .route("/api/panel/git-sync/settings", post(save_git_sync_settings))
        .route("/api/panel/git-sync/action", post(trigger_git_sync_action))
        .route("/api/panel/cli/settings", get(cli_get_settings))
        .route("/api/panel/cli/mode", post(cli_set_mode))
        .route("/api/panel/cli/grants", post(cli_issue_grant))
        .route("/api/panel/cli/grants", delete(cli_revoke_grant))
        .route("/api/panel/update/check", post(update_check))
        .route("/api/panel/update/install", post(update_install))
        .route("/api/panel/update/cancel", post(update_cancel))
        .route("/api/panel/update/status", get(update_status))
        .merge(panel_admin::admin_routes())
        .layer(DefaultBodyLimit::max(MAX_PANEL_BODY_BYTES))
        .with_state(state)
}

pub(crate) fn locate_install_root(exe: &Path, explicit_root: Option<&str>) -> Result<PathBuf> {
    if let Some(raw) = explicit_root {
        return Ok(std::path::absolute(raw)?);
    }
    let bin = exe.parent().ok_or("Missing executable directory")?;
    if bin.join("review/EaWReview.exe").is_file() || bin.join("client-metadata.json").is_file() {
        return Ok(bin.to_owned());
    }
    bin.ancestors()
        .skip(1)
        .find(|p| p.join("VERSION").is_file() && p.join("rust/Cargo.toml").is_file())
        .map(Path::to_owned)
        .ok_or_else(|| "Missing installation root directory".into())
}

fn locate_root_and_host(exe: &Path, explicit_root: Option<&str>) -> Result<(PathBuf, PathBuf)> {
    let root = locate_install_root(exe, explicit_root)?;
    let bin = exe.parent().ok_or("Missing executable directory")?;
    let host = [
        root.join("review/EaWReview.exe"),
        bin.join("eaw-review.exe"),
        root.join("dist/EawReview/EaWReview.exe"),
        root.join("rust/target/release/eaw-review.exe"),
        root.join("rust/target/debug/eaw-review.exe"),
    ]
    .into_iter()
    .find(|p| p.is_file())
    .ok_or("EaWReview.exe was not found. Build or reinstall the client.")?;
    Ok((root, host))
}

fn try_activate_existing_panel(state_dir: &Path, host_exe: &Path) -> bool {
    let Some(record) = read_json_bom::<PanelWindowRecord>(&state_dir.join("panel-window.json"))
    else {
        return false;
    };
    if record.schema != 1 || record.webview_pid == 0 {
        return false;
    }
    let Ok(Some(proc)) = Process::if_running_query_sync(record.webview_pid) else {
        return false;
    };
    if proc
        .image()
        .is_ok_and(|img| desktop::same_image_path(&img, host_exe))
    {
        return eaw_win::tray::activate_panel(record.webview_pid).is_ok();
    }
    false
}

/// Best-effort WM_CLOSE of the native Control Panel's WebView2 host window, verifying
/// that the recorded PID still matches our installation's `EaWReview.exe` image.
pub(crate) fn close_existing_panel_window(state_dir: &Path, root: &Path, exe: &Path) {
    let Ok((_, host_exe)) = locate_root_and_host(exe, root.to_str()) else {
        return;
    };
    let Some(record) = read_json_bom::<PanelWindowRecord>(&state_dir.join("panel-window.json"))
    else {
        return;
    };
    if record.schema != 1 || record.webview_pid == 0 {
        return;
    }
    let Ok(Some(proc)) = Process::if_running_query_sync(record.webview_pid) else {
        return;
    };
    if proc
        .image()
        .is_ok_and(|img| desktop::same_image_path(&img, &host_exe))
    {
        let _ = proc.close_windows();
    }
}

pub async fn run(args: &[String]) -> Result<()> {
    let mut after_update = false;
    let mut native_tray = false;
    let mut initial_tab = None;
    let mut explicit_root = None;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--after-update" => after_update = true,
            "--native-tray" => native_tray = true,
            "--tab" => {
                i += 1;
                let value = args.get(i).ok_or("Missing value for --tab")?;
                if !matches!(
                    value.as_str(),
                    "agent" | "account" | "git" | "cli" | "updates" | "admin" | "audit" | "backups"
                ) {
                    return Err(format!("Unknown panel tab: {value}").into());
                }
                initial_tab = Some(value.clone());
            }
            "--project-root" => {
                i += 1;
                explicit_root = Some(
                    args.get(i)
                        .ok_or("Missing value for --project-root")?
                        .as_str(),
                );
            }
            other => return Err(format!("Unknown panel argument: {other}").into()),
        }
        i += 1;
    }

    eaw_win::desktop::detach_private_console();
    let state_dir = eaw_win::local_data_dir()?;
    let exe = std::env::current_exe()?;
    let (root, host) = locate_root_and_host(&exe, explicit_root)?;

    let Some(_panel_guard) = MutexGuard::acquire(r"Local\EaWHubControlPanel")? else {
        for _ in 0..20 {
            if try_activate_existing_panel(&state_dir, &host) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        return Ok(());
    };

    let token = Arc::new(Zeroizing::new(random_base64url_token()?));
    let listener =
        TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))).await?;
    let port = listener.local_addr()?.port();
    let origin = format!("http://127.0.0.1:{port}");

    // Publish the exact UTF-16LE HMAC session proof verified by EaWReview.exe.
    let session_dir = state_dir.join("review-host");
    fs::create_dir_all(&session_dir)?;
    let session_path = session_dir.join(format!("{port}.session"));
    let proof = review_host_session_proof(&token, &origin);
    let session_line = format!("{} {proof}\n", std::process::id());
    write_atomic_bytes(&session_path, session_line.as_bytes())?;
    let _session_cleanup = FileCleanupGuard(session_path);

    let panel_state = Arc::new(PanelState {
        exe,
        root,
        state_dir: state_dir.clone(),
        token: Arc::clone(&token),
        port,
        after_update,
        native_tray,
        initial_tab,
        credential_lock: tokio::sync::Mutex::new(()),
        backup_token_lock: tokio::sync::Mutex::new(()),
        auth_epoch: AtomicU64::new(0),
        admin_session: tokio::sync::Mutex::new(None),
    });
    let panel_cleanup_state = Arc::clone(&panel_state);
    let app = build_router(panel_state);
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await;
    });

    let launch_url = Zeroizing::new(format!("{origin}/#token={}&panel=control", token.as_str()));
    let mut webview_child = host_command(&host, &launch_url)
        .current_dir(host.parent().ok_or("Missing Review directory")?)
        .spawn()?;

    let window_record_path = state_dir.join("panel-window.json");
    let window_record = PanelWindowRecord {
        schema: 1,
        pid: std::process::id(),
        webview_pid: webview_child.id().unwrap_or(0),
    };
    let _ = write_atomic_bytes(
        &window_record_path,
        serde_json::to_string(&window_record)?.as_bytes(),
    );
    let _window_cleanup = FileCleanupGuard(window_record_path);

    let _ = webview_child.wait().await;
    panel_admin::close_admin_session(&panel_cleanup_state).await;
    let _ = shutdown_tx.send(());
    let _ = tokio::time::timeout(Duration::from_secs(3), server).await;
    if !native_tray && load_config(&state_dir).keep_in_tray {
        let allow_tray_respawn = eaw_win::desktop::MutexGuard::acquire_timeout(
            crate::desktop_commands::AGENT_START_GATE_MUTEX,
            2_000,
        )
        .ok()
        .flatten()
        .is_some_and(|_gate| {
            !eaw_win::desktop::NamedEvent::is_open_and_signaled(
                crate::desktop_commands::UPDATE_STOPPING_EVENT,
            )
        });
        if allow_tray_respawn {
            let _ = Command::new(&panel_cleanup_state.exe)
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .args(["tray", "--ensure-running"])
                .current_dir(&panel_cleanup_state.root)
                .spawn();
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub(crate) async fn spawn_test_panel_with_state() -> (
        String,
        String,
        Arc<PanelState>,
        tokio::task::JoinHandle<()>,
        PathBuf,
    ) {
        let dir = std::env::temp_dir().join(format!("eaw-panel-test-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let token = random_base64url_token().unwrap();
        let listener = TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(PanelState {
            exe: std::env::current_exe().unwrap(),
            root: dir.clone(),
            state_dir: dir.clone(),
            token: Arc::new(Zeroizing::new(token.clone())),
            port,
            after_update: false,
            native_tray: true,
            initial_tab: Some("git".into()),
            credential_lock: tokio::sync::Mutex::new(()),
            backup_token_lock: tokio::sync::Mutex::new(()),
            auth_epoch: AtomicU64::new(0),
            admin_session: tokio::sync::Mutex::new(None),
        });
        let app = build_router(Arc::clone(&state));
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (
            format!("http://127.0.0.1:{port}"),
            token,
            state,
            handle,
            dir,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn control_panel_enforces_auth_origin_csp_and_persists_settings() {
        let (base, token, _state, server, dir) = test_support::spawn_test_panel_with_state().await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        // Static HTML and JS modules serve strict CSP and no-store headers.
        let html = http.get(format!("{base}/")).send().await.unwrap();
        assert_eq!(html.status(), StatusCode::OK);
        let csp = html
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(csp.contains("script-src 'self'"));
        assert!(csp.contains("frame-ancestors 'none'"));

        let admin_js = http
            .get(format!("{base}/panel_admin.js"))
            .send()
            .await
            .unwrap();
        assert_eq!(admin_js.status(), StatusCode::OK);
        assert!(
            admin_js
                .headers()
                .get(header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("application/javascript")
        );
        assert!(
            admin_js
                .headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("script-src 'self'")
        );

        // Missing token or foreign Origin is rejected.
        let unauth = http
            .get(format!("{base}/api/panel/state"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let bad_origin = http
            .get(format!("{base}/api/panel/state"))
            .bearer_auth(&token)
            .header(header::ORIGIN, "https://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);

        let cross_site = http
            .get(format!("{base}/api/panel/state"))
            .bearer_auth(&token)
            .header("sec-fetch-site", "cross-site")
            .send()
            .await
            .unwrap();
        assert_eq!(cross_site.status(), StatusCode::FORBIDDEN);

        // Non-UTF-8 Origin header is also rejected (regression test).
        let mut raw_headers = HeaderMap::new();
        raw_headers.insert(
            header::ORIGIN,
            HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap(),
        );
        raw_headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        assert_eq!(
            verify_request_auth(&_state, &raw_headers)
                .unwrap_err()
                .status(),
            StatusCode::FORBIDDEN
        );

        // Authorized state request returns expected structure without leaking secrets.
        let st: Value = http
            .get(format!("{base}/api/panel/state"))
            .bearer_auth(&token)
            .header(header::ORIGIN, &base)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(st["protocol"], PROTOCOL_VERSION);
        assert_eq!(st["initialTab"], "git");
        assert!(st["account"].get("token").is_none());

        // Plaintext remote server URL is rejected; valid WSS config persists atomically.
        let bad_cfg = http
            .post(format!("{base}/api/panel/config"))
            .bearer_auth(&token)
            .json(&json!({
                "Server": "http://remote.example:3210",
                "Repo": dir.to_string_lossy(),
                "User": "Tester",
                "Color": "#6aa9ff",
                "KeepInTray": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_cfg.status(), StatusCode::BAD_REQUEST);

        let ok_cfg = http
            .post(format!("{base}/api/panel/config"))
            .bearer_auth(&token)
            .json(&json!({
                "Server": "wss://hub.example:10443",
                "Repo": dir.to_string_lossy(),
                "User": "Tester",
                "Color": "#112233",
                "KeepInTray": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(ok_cfg.status(), StatusCode::OK);
        assert_eq!(load_config(&dir).user, "Tester");

        // Language preference round-trips cleanly and rejects invalid values.
        assert_eq!(
            http.post(format!("{base}/api/panel/language"))
                .bearer_auth(&token)
                .json(&json!({ "preference": "fr" }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            http.post(format!("{base}/api/panel/language"))
                .bearer_auth(&token)
                .json(&json!({ "preference": "en" }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(read_language_preference(&dir), "en");

        // Git sync settings persist to the exact repo_sync directory hash.
        assert_eq!(
            http.post(format!("{base}/api/panel/git-sync/settings"))
                .bearer_auth(&token)
                .json(&json!({
                    "repo": dir.to_string_lossy(),
                    "autoFetch": true,
                    "autoPull": false,
                    "intervalMinutes": 10,
                    "sound": true,
                    "flash": false,
                    "notification": true
                }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let sync_dir = repository_sync_directory(&dir, &dir);
        let saved_sync: Value = read_json_bom(&sync_dir.join("settings.json")).unwrap();
        assert_eq!(saved_sync["autoFetch"], true);
        assert_eq!(saved_sync["intervalMinutes"], 10);

        // Update status returns both update-status.json and isolated update-op-<id>.json.
        let op_id = Uuid::new_v4();
        fs::write(
            dir.join("update-status.json"),
            json!({ "Stage": "complete", "Version": "0.9.0" }).to_string(),
        )
        .unwrap();
        fs::write(
            dir.join(format!("update-op-{op_id}.json")),
            json!({ "Stage": "error", "OperationId": op_id.to_string() }).to_string(),
        )
        .unwrap();
        let upd: Value = http
            .get(format!(
                "{base}/api/panel/update/status?operationId={op_id}"
            ))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(upd["status"]["Stage"], "complete");
        assert_eq!(upd["operationError"]["Stage"], "error");

        // Health check verifies remote /health and compares client vs server version & protocol.
        let mock_listener =
            TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
                .await
                .unwrap();
        let mock_port = mock_listener.local_addr().unwrap().port();
        let mock_app = Router::new().route(
            "/health",
            get(|| async {
                Json(json!({
                    "ok": true,
                    "version": DISPLAY_VERSION,
                    "protocol": PROTOCOL_VERSION,
                }))
            }),
        );
        let mock_server = tokio::spawn(async move {
            let _ = axum::serve(mock_listener, mock_app).await;
        });
        let health: Value = http
            .post(format!("{base}/api/panel/health-check"))
            .bearer_auth(&token)
            .json(&json!({ "server": format!("ws://127.0.0.1:{mock_port}") }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health["serverReachable"], true);
        assert_eq!(health["serverVersion"], DISPLAY_VERSION);
        assert_eq!(health["serverProtocol"], PROTOCOL_VERSION);
        assert_eq!(health["versionComparison"], 0);

        // Admin routes require an active management session (reauthRequired = true).
        let unauthed_admin = http
            .get(format!(
                "{base}/api/panel/admin/users?server=ws://127.0.0.1:{mock_port}"
            ))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(unauthed_admin.status(), StatusCode::UNAUTHORIZED);
        let unauthed_body: Value = unauthed_admin.json().await.unwrap();
        assert_eq!(unauthed_body["reauthRequired"], true);

        // Backup status works without exposing credentials.
        let bstat: Value = http
            .get(format!(
                "{base}/api/panel/admin/backup/status?server=ws://127.0.0.1:{mock_port}"
            ))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(bstat.get("hasBackupToken").is_some());
        assert!(bstat.get("hasPassphrase").is_some());
        assert!(bstat.get("token").is_none());

        // Passphrase shorter than 12 chars is rejected.
        assert_eq!(
            http.post(format!("{base}/api/panel/admin/backup/passphrase"))
                .bearer_auth(&token)
                .json(&json!({ "passphrase": "short" }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );

        mock_server.abort();
        server.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn read_bounded_json_aborts_oversized_chunked_response() {
        let listener = TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = Router::new().route(
            "/big",
            get(|| async {
                let chunk = vec![b'a'; 64 * 1024];
                let stream = futures_util::stream::iter(
                    (0..40).map(move |_| Ok::<Vec<u8>, std::io::Error>(chunk.clone())),
                );
                axum::body::Body::from_stream(stream)
            }),
        );
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = build_http_client(true).unwrap();
        let resp = client
            .get(format!("http://127.0.0.1:{port}/big"))
            .send()
            .await
            .unwrap();
        assert!(resp.content_length().is_none());
        let err = read_bounded_json(resp).await.unwrap_err();
        assert!(err.contains("too large"), "{err}");
        srv.abort();
    }

    #[test]
    fn same_repository_path_distinguishes_different_repos() {
        let base = std::env::temp_dir().join(format!("eaw-repo-cmp-{}", Uuid::new_v4().simple()));
        let repo_a = base.join("repo-a");
        let repo_b = base.join("repo-b");
        fs::create_dir_all(&repo_a).unwrap();
        fs::create_dir_all(&repo_b).unwrap();
        assert!(same_repository_path(&repo_a, &repo_a.join(".")));
        assert!(!same_repository_path(&repo_a, &repo_b));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn locate_install_root_works_without_powershell_scripts() {
        let dir = std::env::temp_dir().join(format!("eaw-pkg-root-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(dir.join("review")).unwrap();
        fs::write(dir.join("client-metadata.json"), "{}").unwrap();
        let fake_exe = dir.join("eaw-agent.exe");
        fs::write(&fake_exe, []).unwrap();
        assert_eq!(locate_install_root(&fake_exe, None).unwrap(), dir);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_agent_server_url_converts_http_schemes_and_rejects_plaintext_remote() {
        assert_eq!(
            normalize_agent_server_url("https://eawhub.example.org:10443/").unwrap(),
            "wss://eawhub.example.org:10443"
        );
        assert_eq!(
            normalize_agent_server_url("http://127.0.0.1:8787").unwrap(),
            "ws://127.0.0.1:8787"
        );
        assert_eq!(
            normalize_agent_server_url("wss://eawhub.example.org:10443").unwrap(),
            "wss://eawhub.example.org:10443"
        );
        assert!(normalize_agent_server_url("http://eawhub.example.org:8080").is_err());
    }
}
