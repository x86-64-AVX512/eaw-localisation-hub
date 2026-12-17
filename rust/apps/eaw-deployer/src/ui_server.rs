//! Native WebView2 UI server for `eaw-deployer ui` (Stage 3C-3).
//!
//! Replaces `scripts/deploy-server-ui.ps1` using the existing `EaWReview.exe`
//! host (`panel=deployer`). Passwords and SSH key passphrases stay strictly in
//! `Zeroizing` memory and are never persisted to `deployer.json` or logs.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use eaw_core::constants::DISPLAY_VERSION;
use eaw_win::UiLanguage;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, oneshot};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::actions::{resolve_project_root, run_deploy, run_diagnose, run_inspect};
use crate::deployment_core::{RawDeploymentRequest, validate_deployment_request};

const DEPLOYER_HTML: &str = include_str!("ui_assets/index.html");
const DEPLOYER_CSS: &str = include_str!("ui_assets/deployer.css");
const DEPLOYER_JS: &str = include_str!("ui_assets/deployer.js");

const DEPLOYER_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'";
const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_EVENTS: usize = 2_000;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct DeployerConfig {
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_username")]
    pub username: String,
    #[serde(default = "default_remote_root")]
    pub remote_root: String,
    #[serde(default)]
    pub private_key_path: String,
    #[serde(default)]
    pub host_fingerprint: String,
}

fn default_port() -> u16 {
    22
}

fn default_username() -> String {
    "root".to_owned()
}

fn default_remote_root() -> String {
    "/opt/eaw-localisation-hub".to_owned()
}

impl DeployerConfig {
    fn with_defaults() -> Self {
        Self {
            host: String::new(),
            port: default_port(),
            username: default_username(),
            remote_root: default_remote_root(),
            private_key_path: String::new(),
            host_fingerprint: String::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct EventRecord {
    seq: u64,
    at_ms: u64,
    event: String,
    detail: Value,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PendingInspection {
    host: String,
    port: u16,
    username: String,
    remote_root: String,
    private_key_path: String,
    fingerprint: String,
    remote_version: String,
    local_version: String,
}

#[derive(Default)]
struct JobState {
    closing: bool,
    running: bool,
    action: Option<String>,
    exit_ok: Option<bool>,
    events: VecDeque<EventRecord>,
    next_seq: u64,
    pending_inspection: Option<PendingInspection>,
    active_task: Option<tokio::task::JoinHandle<()>>,
}

impl JobState {
    fn push(&mut self, event: &str, detail: Value) {
        self.next_seq += 1;
        let at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        if self.events.len() >= MAX_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(EventRecord {
            seq: self.next_seq,
            at_ms,
            event: event.to_owned(),
            detail,
        });
    }
}

struct UiState {
    project_root: PathBuf,
    state_dir: PathBuf,
    token: Arc<Zeroizing<String>>,
    port: u16,
    job: Arc<Mutex<JobState>>,
}

struct FileCleanupGuard(PathBuf);

impl Drop for FileCleanupGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn random_base64url_token() -> Result<String, String> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    getrandom::fill(bytes.as_mut()).map_err(|err| format!("RNG error: {err}"))?;
    Ok(URL_SAFE_NO_PAD.encode(&bytes[..]))
}

fn host_session_proof(token: &str, port: u16) -> String {
    let origin = if port == 80 {
        "http://127.0.0.1".to_owned()
    } else {
        format!("http://127.0.0.1:{port}")
    };
    let mut key = Zeroizing::new(Vec::with_capacity(token.len() * 2));
    key.extend(token.encode_utf16().flat_map(u16::to_le_bytes));
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).expect("HMAC accepts any key length");
    let message = format!("endpoint\n{origin}\n");
    let bytes: Vec<u8> = message.encode_utf16().flat_map(u16::to_le_bytes).collect();
    mac.update(&bytes);
    hex::encode(mac.finalize().into_bytes())
}

fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("Could not create directory {}: {err}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("tmp-{}", Uuid::new_v4().simple()));
    fs::write(&tmp, bytes).map_err(|err| format!("Could not write {}: {err}", tmp.display()))?;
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
    Err(format!(
        "Could not update {}: {}",
        path.display(),
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error".to_owned())
    ))
}

fn read_json_bom<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim_start_matches('\u{FEFF}').trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str(trimmed).ok()
}

pub fn load_config(state_dir: &Path) -> DeployerConfig {
    let mut cfg = read_json_bom::<DeployerConfig>(&state_dir.join("deployer.json"))
        .unwrap_or_else(DeployerConfig::with_defaults);
    if cfg.port == 0 {
        cfg.port = default_port();
    }
    if cfg.username.trim().is_empty() {
        cfg.username = default_username();
    }
    if cfg.remote_root.trim().is_empty() {
        cfg.remote_root = default_remote_root();
    }
    cfg
}

pub fn save_config(state_dir: &Path, cfg: &DeployerConfig) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(cfg)
        .map_err(|err| format!("Could not serialize deployer.json: {err}"))?;
    write_atomic_bytes(&state_dir.join("deployer.json"), &bytes)
}

fn read_language_preference(state_dir: &Path) -> String {
    let raw: Option<Value> = read_json_bom(&state_dir.join("ui-language.json"));
    match raw
        .as_ref()
        .and_then(|v| v.get("preference"))
        .and_then(Value::as_str)
    {
        Some("ru") => "ru".to_owned(),
        Some("en") => "en".to_owned(),
        _ => "auto".to_owned(),
    }
}

fn effective_language(state_dir: &Path) -> &'static str {
    match UiLanguage::load(Some(state_dir)) {
        UiLanguage::English => "en",
        UiLanguage::Russian => "ru",
    }
}

fn with_security_headers(mut resp: Response) -> Response {
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(DEPLOYER_CSP),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp
}

fn ok_json(value: Value) -> Response {
    with_security_headers((StatusCode::OK, Json(value)).into_response())
}

fn err_json(status: StatusCode, message: impl Into<String>) -> Response {
    with_security_headers((status, Json(json!({ "error": message.into() }))).into_response())
}

fn expected_origin(port: u16) -> String {
    if port == 80 {
        "http://127.0.0.1".to_owned()
    } else {
        format!("http://127.0.0.1:{port}")
    }
}

fn verify_request_auth(state: &UiState, headers: &HeaderMap) -> Result<(), Response> {
    if let Some(origin) = headers.get(header::ORIGIN) {
        let Ok(origin_str) = origin.to_str() else {
            return Err(err_json(StatusCode::FORBIDDEN, "Invalid Origin"));
        };
        if origin_str != expected_origin(state.port) {
            return Err(err_json(StatusCode::FORBIDDEN, "Origin mismatch"));
        }
    }
    if let Some(site) = headers.get("sec-fetch-site")
        && let Ok(val) = site.to_str()
        && !matches!(val, "same-origin" | "none")
    {
        return Err(err_json(
            StatusCode::FORBIDDEN,
            "Cross-site request blocked",
        ));
    }
    let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return Err(err_json(StatusCode::UNAUTHORIZED, "Missing authorization"));
    };
    let Some(presented) = auth.strip_prefix("Bearer ") else {
        return Err(err_json(StatusCode::UNAUTHORIZED, "Invalid authorization"));
    };
    let expected = state.token.as_bytes();
    let got = presented.as_bytes();
    if got.len() != expected.len() || !bool::from(got.ct_eq(expected)) {
        return Err(err_json(StatusCode::UNAUTHORIZED, "Unauthorized"));
    }
    Ok(())
}

// --- Static asset handlers ---

async fn serve_index() -> Response {
    with_security_headers(
        (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            DEPLOYER_HTML,
        )
            .into_response(),
    )
}

async fn serve_css() -> Response {
    with_security_headers(
        (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
            DEPLOYER_CSS,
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
            DEPLOYER_JS,
        )
            .into_response(),
    )
}

// --- API handlers ---

async fn get_state(State(state): State<Arc<UiState>>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let cfg = load_config(&state.state_dir);
    let job = state.job.lock().await;
    ok_json(json!({
        "version": DISPLAY_VERSION,
        "language": effective_language(&state.state_dir),
        "languagePreference": read_language_preference(&state.state_dir),
        "config": cfg,
        "running": job.running,
        "action": job.action,
        "exitOk": job.exit_ok,
        "nextSeq": job.next_seq,
        "pendingInspection": job.pending_inspection,
    }))
}

#[derive(Deserialize)]
struct LanguagePayload {
    preference: String,
}

async fn set_language(
    State(state): State<Arc<UiState>>,
    headers: HeaderMap,
    Json(payload): Json<LanguagePayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let normalized = match payload.preference.as_str() {
        "ru" | "en" | "auto" => payload.preference,
        _ => return err_json(StatusCode::BAD_REQUEST, "Unsupported language preference"),
    };
    let bytes = json!({ "preference": normalized }).to_string().into_bytes();
    if let Err(err) = write_atomic_bytes(&state.state_dir.join("ui-language.json"), &bytes) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, err);
    }
    ok_json(json!({
        "ok": true,
        "language": effective_language(&state.state_dir),
        "languagePreference": normalized,
    }))
}

#[derive(Deserialize)]
struct PickKeyPayload {
    #[serde(default)]
    initial: String,
}

async fn pick_key(
    State(state): State<Arc<UiState>>,
    headers: HeaderMap,
    Json(payload): Json<PickKeyPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let title = if effective_language(&state.state_dir) == "en" {
        "Select private SSH key"
    } else {
        "Выберите приватный SSH-ключ"
    };
    let initial = payload.initial.trim().to_owned();
    let res = tokio::task::spawn_blocking(move || {
        let path_opt = (!initial.is_empty()).then(|| PathBuf::from(&initial));
        eaw_win::pick_file(path_opt.as_deref(), title)
    })
    .await;
    match res {
        Ok(Ok(Some(path))) => ok_json(json!({ "path": path.display().to_string() })),
        Ok(Ok(None)) => ok_json(json!({ "path": Value::Null })),
        Ok(Err(err)) => err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        Err(err) => err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UiActionPayload {
    host: String,
    #[serde(default = "default_port_opt")]
    port: Option<u16>,
    username: String,
    remote_root: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    private_key_path: String,
    #[serde(default)]
    private_key_passphrase: String,
    #[serde(default)]
    host_fingerprint: String,
    #[serde(default)]
    prefer_offline: bool,
}

fn default_port_opt() -> Option<u16> {
    Some(22)
}

impl UiActionPayload {
    fn into_raw(self, accept_new_host_key: bool) -> RawDeploymentRequest {
        RawDeploymentRequest {
            host: Some(self.host),
            port: self.port.map(Value::from),
            username: Some(self.username),
            remote_root: Some(self.remote_root),
            password: (!self.password.is_empty()).then_some(self.password),
            private_key_path: (!self.private_key_path.trim().is_empty())
                .then_some(self.private_key_path),
            private_key_passphrase: (!self.private_key_passphrase.is_empty())
                .then_some(self.private_key_passphrase),
            host_fingerprint: (!self.host_fingerprint.trim().is_empty())
                .then_some(self.host_fingerprint),
            accept_new_host_key,
            prefer_offline: self.prefer_offline,
            process_id: None,
            signal: None,
        }
    }
}

async fn start_action(
    state: Arc<UiState>,
    action: &'static str,
    payload: UiActionPayload,
) -> Response {
    let accept_new_host_key = action == "inspect";
    let request = match validate_deployment_request(payload.into_raw(accept_new_host_key)) {
        Ok(req) => req,
        Err(err) => return err_json(StatusCode::BAD_REQUEST, err),
    };
    if matches!(action, "deploy" | "diagnose") && request.host_fingerprint.is_none() {
        return err_json(
            StatusCode::BAD_REQUEST,
            "Сначала проверьте VPS и подтвердите его SSH-отпечаток.",
        );
    }

    let mut job = state.job.lock().await;
    if job.closing {
        return err_json(StatusCode::SERVICE_UNAVAILABLE, "Deployer is closing.");
    }
    if job.running {
        return err_json(StatusCode::CONFLICT, "Operation is already in progress.");
    }
    job.running = true;
    job.action = Some(action.to_owned());
    job.exit_ok = None;
    if action == "inspect" {
        job.pending_inspection = None;
    }
    job.push("started", json!({ "action": action }));

    let job_arc = Arc::clone(&state.job);
    let project_root = state.project_root.clone();
    let handle = tokio::spawn(async move {
        // Use a channel so synchronous callbacks inside async SSH ops never block a tokio worker.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, Value)>();
        let collector_job = Arc::clone(&job_arc);
        let collector_meta = (
            request.host.clone(),
            request.port,
            request.username.clone(),
            request.remote_root.clone(),
            request
                .private_key_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        );
        let collector = tokio::spawn(async move {
            while let Some((event, detail)) = rx.recv().await {
                let mut guard = collector_job.lock().await;
                if event == "inspection"
                    && let (Some(fp), Some(rv), Some(lv)) = (
                        detail.get("fingerprint").and_then(Value::as_str),
                        detail.get("remoteVersion").and_then(Value::as_str),
                        detail.get("localVersion").and_then(Value::as_str),
                    )
                {
                    guard.pending_inspection = Some(PendingInspection {
                        host: collector_meta.0.clone(),
                        port: collector_meta.1,
                        username: collector_meta.2.clone(),
                        remote_root: collector_meta.3.clone(),
                        private_key_path: collector_meta.4.clone(),
                        fingerprint: fp.to_owned(),
                        remote_version: rv.to_owned(),
                        local_version: lv.to_owned(),
                    });
                }
                guard.push(&event, detail);
            }
        });

        let send_emit = |event: &str, detail: Value| {
            let _ = tx.send((event.to_owned(), detail));
        };

        let result = match action {
            "inspect" => run_inspect(&request, send_emit).await,
            "deploy" => run_deploy(&request, &project_root, send_emit).await,
            "diagnose" => run_diagnose(&request, send_emit).await,
            _ => Err("Unknown action".to_owned()),
        };

        let ok = match result {
            Ok(()) => true,
            Err(message) => {
                let _ = tx.send(("error".to_owned(), json!({ "message": message })));
                false
            }
        };
        drop(tx);
        let _ = collector.await;

        let mut guard = job_arc.lock().await;
        guard.running = false;
        guard.exit_ok = Some(ok);
        guard.push("finished", json!({ "action": action, "ok": ok }));
    });
    job.active_task = Some(handle);
    drop(job);

    ok_json(json!({ "ok": true, "action": action }))
}

async fn api_inspect(
    State(state): State<Arc<UiState>>,
    headers: HeaderMap,
    Json(payload): Json<UiActionPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    start_action(state, "inspect", payload).await
}

async fn api_deploy(
    State(state): State<Arc<UiState>>,
    headers: HeaderMap,
    Json(payload): Json<UiActionPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    start_action(state, "deploy", payload).await
}

async fn api_diagnose(
    State(state): State<Arc<UiState>>,
    headers: HeaderMap,
    Json(payload): Json<UiActionPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    start_action(state, "diagnose", payload).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrustPayload {
    fingerprint: String,
    #[serde(default)]
    accept: bool,
}

async fn trust_fingerprint(
    State(state): State<Arc<UiState>>,
    headers: HeaderMap,
    Json(payload): Json<TrustPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let mut job = state.job.lock().await;
    if job.running {
        return err_json(StatusCode::CONFLICT, "Operation is already in progress.");
    }
    if !payload.accept {
        job.pending_inspection = None;
        return ok_json(json!({ "ok": true, "trusted": false }));
    }
    let Some(pending) = job.pending_inspection.clone() else {
        return err_json(
            StatusCode::CONFLICT,
            "No pending VPS inspection to confirm.",
        );
    };
    if pending.fingerprint != payload.fingerprint.trim() {
        return err_json(
            StatusCode::CONFLICT,
            "Fingerprint does not match the inspected VPS.",
        );
    }
    let cfg = DeployerConfig {
        host: pending.host,
        port: pending.port,
        username: pending.username,
        remote_root: pending.remote_root,
        private_key_path: pending.private_key_path,
        host_fingerprint: pending.fingerprint.clone(),
    };
    if let Err(err) = save_config(&state.state_dir, &cfg) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, err);
    }
    job.pending_inspection = None;
    job.push(
        "trusted",
        json!({
            "fingerprint": pending.fingerprint,
            "remoteVersion": pending.remote_version,
            "localVersion": pending.local_version,
        }),
    );
    ok_json(json!({
        "ok": true,
        "trusted": true,
        "config": cfg,
    }))
}

async fn poll_events(
    State(state): State<Arc<UiState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let since = params
        .get("since")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let job = state.job.lock().await;
    let events: Vec<EventRecord> = job
        .events
        .iter()
        .filter(|e| e.seq > since)
        .cloned()
        .collect();
    ok_json(json!({
        "running": job.running,
        "action": job.action,
        "exitOk": job.exit_ok,
        "nextSeq": job.next_seq,
        "oldestSeq": job.events.front().map(|e| e.seq),
        "pendingInspection": job.pending_inspection,
        "events": events,
    }))
}

fn build_router(state: Arc<UiState>) -> Router {
    Router::new()
        .route("/", get(serve_index))
        .route("/deployer.css", get(serve_css))
        .route("/deployer.js", get(serve_js))
        .route("/api/deployer/state", get(get_state))
        .route("/api/deployer/language", post(set_language))
        .route("/api/deployer/pick-key", post(pick_key))
        .route("/api/deployer/inspect", post(api_inspect))
        .route("/api/deployer/deploy", post(api_deploy))
        .route("/api/deployer/diagnose", post(api_diagnose))
        .route("/api/deployer/trust-fingerprint", post(trust_fingerprint))
        .route("/api/deployer/events", get(poll_events))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

fn locate_review_host(project_root: &Path) -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|err| err.to_string())?;
    let bin = exe.parent().unwrap_or(project_root);
    let candidates = [
        project_root.join("review").join("EaWReview.exe"),
        bin.join("review").join("EaWReview.exe"),
        bin.join("EaWReview.exe"),
        bin.join("eaw-review.exe"),
        project_root
            .join("dist")
            .join("EawReview")
            .join("EaWReview.exe"),
    ];
    candidates.into_iter().find(|p| p.is_file()).ok_or_else(|| {
        "Не найден EaWReview.exe (WebView2-хост). Соберите eaw-review или установите клиент."
            .to_owned()
    })
}

fn spawn_webview_host(host: &Path, launch_url: &str) -> Result<tokio::process::Child, String> {
    let mut cmd = tokio::process::Command::new(host);
    for (k, _) in std::env::vars_os() {
        let upper = k.to_string_lossy().to_ascii_uppercase();
        if upper.starts_with("WEBVIEW2_") {
            cmd.env_remove(&k);
        }
    }
    cmd.arg(launch_url)
        .spawn()
        .map_err(|err| format!("Не удалось запустить {}: {err}", host.display()))
}

async fn begin_shutdown_and_drain(state: &UiState) {
    let active = {
        let mut job = state.job.lock().await;
        job.closing = true;
        job.active_task.take()
    };
    if let Some(handle) = active {
        let _ = handle.await;
    }
}

pub async fn run_ui(project_root_override: Option<PathBuf>) -> Result<(), String> {
    let project_root = resolve_project_root(project_root_override)?;
    let host_exe = locate_review_host(&project_root)?;
    let state_dir = eaw_win::local_data_dir().map_err(|err| err.to_string())?;
    fs::create_dir_all(&state_dir).map_err(|err| err.to_string())?;

    let token = Arc::new(Zeroizing::new(random_base64url_token()?));
    let listener = TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
        .await
        .map_err(|err| format!("Could not bind local UI port: {err}"))?;
    let port = listener.local_addr().map_err(|err| err.to_string())?.port();

    let session_dir = state_dir.join("review-host");
    fs::create_dir_all(&session_dir).map_err(|err| err.to_string())?;
    let session_file = session_dir.join(format!("{port}.session"));
    let proof = host_session_proof(token.as_str(), port);
    let record = format!("{} {proof}\n", std::process::id());
    write_atomic_bytes(&session_file, record.as_bytes())?;
    let _session_cleanup = FileCleanupGuard(session_file);

    let state = Arc::new(UiState {
        project_root,
        state_dir,
        token: Arc::clone(&token),
        port,
        job: Arc::new(Mutex::new(JobState::default())),
    });
    let cleanup_state = Arc::clone(&state);
    let app = build_router(state);
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await;
    });

    let launch_url = Zeroizing::new(format!(
        "http://127.0.0.1:{port}/#token={}&panel=deployer",
        token.as_str()
    ));
    let mut child = spawn_webview_host(&host_exe, launch_url.as_str())?;
    let _ = child.wait().await;
    cleanup_state.job.lock().await.closing = true;
    let _ = shutdown_tx.send(());
    let _ = tokio::time::timeout(Duration::from_secs(3), server).await;
    begin_shutdown_and_drain(&cleanup_state).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn spawn_test_ui() -> (
        String,
        String,
        Arc<UiState>,
        PathBuf,
        tokio::task::JoinHandle<()>,
    ) {
        let dir = std::env::temp_dir().join(format!("eaw-deployer-ui-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let token = random_base64url_token().unwrap();
        let listener = TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(UiState {
            project_root: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.."),
            state_dir: dir.clone(),
            token: Arc::new(Zeroizing::new(token.clone())),
            port,
            job: Arc::new(Mutex::new(JobState::default())),
        });
        let app = build_router(Arc::clone(&state));
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (
            format!("http://127.0.0.1:{port}"),
            token,
            state,
            dir,
            handle,
        )
    }

    #[tokio::test]
    async fn deployer_ui_enforces_auth_origin_csp_and_fingerprint_trust_flow() {
        let (base, token, state, dir, server) = spawn_test_ui().await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        // Static assets serve strict CSP and no-store headers.
        for (path, expected_ct) in [
            ("/", "text/html"),
            ("/deployer.css", "text/css"),
            ("/deployer.js", "application/javascript"),
        ] {
            let resp = http.get(format!("{base}{path}")).send().await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            let ct = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap();
            assert!(ct.starts_with(expected_ct), "{path}: {ct}");
            let csp = resp
                .headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .unwrap()
                .to_str()
                .unwrap();
            assert!(csp.contains("script-src 'self'"));
            assert!(csp.contains("frame-ancestors 'none'"));
        }

        // Auth & Origin enforcement.
        assert_eq!(
            http.get(format!("{base}/api/deployer/state"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            http.get(format!("{base}/api/deployer/state"))
                .bearer_auth(&token)
                .header(header::ORIGIN, "https://evil.example")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );

        // Authorized state returns defaults without secrets.
        let st: Value = http
            .get(format!("{base}/api/deployer/state"))
            .bearer_auth(&token)
            .header(header::ORIGIN, &base)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(st["version"], DISPLAY_VERSION);
        assert_eq!(st["config"]["Port"], 22);
        assert_eq!(st["config"]["Username"], "root");
        assert!(st["config"].get("Password").is_none());

        // Language preference round-trips cleanly.
        assert_eq!(
            http.post(format!("{base}/api/deployer/language"))
                .bearer_auth(&token)
                .json(&json!({ "preference": "de" }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        let lang_resp: Value = http
            .post(format!("{base}/api/deployer/language"))
            .bearer_auth(&token)
            .json(&json!({ "preference": "en" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(lang_resp["language"], "en");
        assert_eq!(read_language_preference(&dir), "en");
        assert_eq!(effective_language(&dir), "en");
        let lang_ru: Value = http
            .post(format!("{base}/api/deployer/language"))
            .bearer_auth(&token)
            .json(&json!({ "preference": "ru" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(lang_ru["language"], "ru");
        assert_eq!(effective_language(&dir), "ru");

        // Deploy without trusted fingerprint is rejected before touching SSH.
        assert_eq!(
            http.post(format!("{base}/api/deployer/deploy"))
                .bearer_auth(&token)
                .json(&json!({
                    "host": "127.0.0.1",
                    "port": 22,
                    "username": "root",
                    "remoteRoot": "/opt/eaw-localisation-hub",
                    "password": "secret"
                }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );

        // Trusting an uninspected fingerprint is rejected; trusting a pending inspection persists
        // deployer.json with exact PascalCase keys and no password.
        assert_eq!(
            http.post(format!("{base}/api/deployer/trust-fingerprint"))
                .bearer_auth(&token)
                .json(&json!({ "fingerprint": "SHA256:fake", "accept": true }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );

        let fp = format!("SHA256:{}", "A".repeat(43));
        state.job.lock().await.pending_inspection = Some(PendingInspection {
            host: "203.0.113.10".to_owned(),
            port: 2222,
            username: "deploy".to_owned(),
            remote_root: "/opt/eaw-hub".to_owned(),
            private_key_path: r"C:\keys\id_ed25519".to_owned(),
            fingerprint: fp.clone(),
            remote_version: "0.8.8".to_owned(),
            local_version: DISPLAY_VERSION.to_owned(),
        });

        assert_eq!(
            http.post(format!("{base}/api/deployer/trust-fingerprint"))
                .bearer_auth(&token)
                .json(&json!({ "fingerprint": "SHA256:wrong", "accept": true }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );

        let trusted_resp = http
            .post(format!("{base}/api/deployer/trust-fingerprint"))
            .bearer_auth(&token)
            .json(&json!({ "fingerprint": fp, "accept": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(trusted_resp.status(), StatusCode::OK);
        let saved = load_config(&dir);
        assert_eq!(saved.host, "203.0.113.10");
        assert_eq!(saved.port, 2222);
        assert_eq!(saved.username, "deploy");
        assert_eq!(saved.remote_root, "/opt/eaw-hub");
        assert_eq!(saved.host_fingerprint, fp);
        let raw_json = fs::read_to_string(dir.join("deployer.json")).unwrap();
        assert!(!raw_json.contains("password"));
        assert!(!raw_json.contains("passphrase"));

        // Events cursor returns the trust event cleanly.
        let ev: Value = http
            .get(format!("{base}/api/deployer/events?since=0"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(ev["events"][0]["event"], "trusted");

        // Concurrent action and trust are rejected while a job is active.
        state.job.lock().await.running = true;
        assert_eq!(
            http.post(format!("{base}/api/deployer/inspect"))
                .bearer_auth(&token)
                .json(&json!({
                    "host": "203.0.113.10",
                    "port": 22,
                    "username": "root",
                    "remoteRoot": "/opt/eaw-localisation-hub",
                    "password": "secret"
                }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            http.post(format!("{base}/api/deployer/trust-fingerprint"))
                .bearer_auth(&token)
                .json(&json!({ "fingerprint": fp, "accept": false }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        state.job.lock().await.running = false;

        // Rejecting a pending inspection clears it without modifying deployer.json.
        state.job.lock().await.pending_inspection = Some(PendingInspection {
            host: "198.51.100.5".to_owned(),
            port: 22,
            username: "root".to_owned(),
            remote_root: "/opt/other".to_owned(),
            private_key_path: String::new(),
            fingerprint: format!("SHA256:{}", "B".repeat(43)),
            remote_version: "0.8.7".to_owned(),
            local_version: DISPLAY_VERSION.to_owned(),
        });
        let rejected = http
            .post(format!("{base}/api/deployer/trust-fingerprint"))
            .bearer_auth(&token)
            .json(&json!({ "fingerprint": format!("SHA256:{}", "B".repeat(43)), "accept": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::OK);
        assert!(state.job.lock().await.pending_inspection.is_none());
        assert_eq!(load_config(&dir).host, "203.0.113.10");

        server.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn shutdown_blocks_new_jobs_drains_active_task_and_events_report_oldest_seq() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (base, token, state, dir, server) = spawn_test_ui().await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        // Fill more than MAX_EVENTS so the ring buffer wraps and oldestSeq advances.
        {
            let mut job = state.job.lock().await;
            for i in 0..(MAX_EVENTS + 5) {
                job.push("progress", json!({ "message": format!("line {i}") }));
            }
        }
        let ev: Value = http
            .get(format!("{base}/api/deployer/events?since=1"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(ev["oldestSeq"], 6);

        // Attach an active task and verify begin_shutdown_and_drain awaits it to completion.
        let completed = Arc::new(AtomicBool::new(false));
        let completed_task = Arc::clone(&completed);
        let handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            completed_task.store(true, Ordering::SeqCst);
        });
        state.job.lock().await.active_task = Some(handle);

        begin_shutdown_and_drain(&state).await;
        assert!(completed.load(Ordering::SeqCst));

        // New actions are rejected once closing = true.
        assert_eq!(
            http.post(format!("{base}/api/deployer/inspect"))
                .bearer_auth(&token)
                .json(&json!({
                    "host": "203.0.113.10",
                    "port": 22,
                    "username": "root",
                    "remoteRoot": "/opt/eaw-localisation-hub",
                    "password": "secret"
                }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );

        server.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_session_proof_is_lowercase_64_hex() {
        let proof = host_session_proof(&"a".repeat(43), 4242);
        assert_eq!(proof.len(), 64);
        assert!(
            proof
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
    }
}
