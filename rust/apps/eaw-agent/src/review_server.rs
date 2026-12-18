//! Loopback-only Axum HTTP + WebSocket Review server (`review-server.mjs`,
//! `review-multiplexer.mjs`, `ticket-review-api.mjs`, `ai-review-api.mjs`,
//! `repository-sync-api.mjs`).

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::body::Body;
use axum::extract::ws::{CloseFrame, Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use eaw_core::ai_localisation::ProofreadingProvider as CoreProvider;
use eaw_core::constants::MAX_KEY_REPLACEMENT_REQUEST_BYTES;
use eaw_core::localisation::language::{ReplacementLanguage, ReplacementMode};
use eaw_core::permissions::require_document_edit;
use eaw_core::protocol::validate_client_message;
use eaw_core::text::without_utf8_bom;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::sync::{Mutex, Notify, mpsc, oneshot, watch};
use url::Url;
use uuid::Uuid;

use crate::cli_api::{
    CLI_ROUTE, CliApi, CliError, MAX_COMMAND_BODY_BYTES, MAX_SETTINGS_BODY_BYTES, is_cli_uuid,
};
use crate::codex::assistant::CodexLocalisationAssistant;
use crate::diff_cache::DiffCache;
use crate::format_utc_iso;
use crate::git::context::{
    EnglishOriginalResult, current_git_commit_async, english_original_at_commit,
};
use crate::git::history::{file_history_diff, is_valid_commit_sha, list_file_history};
use crate::git::run_git_sync_bounded;
use crate::localisation::analysis::inspect_localisation_file;
use crate::localisation::audit::{audit_cache_key, audit_pair, read_audit_pair};
use crate::localisation::key_index::{KeyIndexState, LocalisationKeyIndex};
use crate::localisation::replace_workflow::{
    ExpectedFileHash, apply_key_replacements_bound, bind_preview_file_hash,
    preview_key_replacements,
};
use crate::repo_sync::{RepositorySnapshot, RepositorySyncService};
use crate::review_host::{
    OWNER_PROBE_PATH, PublishedReviewHostEndpoint, ReviewHostLauncher, bind_review_listener,
    is_valid_hex_nonce_32, load_review_endpoint, publish_review_host_endpoint, review_owner_proof,
};
use crate::session::{REVIEW_SESSION_CLOSED, read_ui_language, save_ui_language};
use crate::tracked_fs::{MAX_TRACKED_TEXT_BYTES, normalise_tracked_path, read_tracked_text_file};

const MAX_STATIC_LIST_FILES: usize = 10_000;
const MAX_MULTIPLEX_CHANNELS: usize = 20;
// Local Review <-> Agent JSON envelope must accommodate a 16 MiB tracked file in `open.textBase64`
// (~21.33 MiB Base64) and a 12 MiB CRDT replay (~16 MiB Base64) plus JSON/multiplex overhead.
// Server-side EHSP binary limits (8 MiB outgoing / 12 MiB incoming) remain strictly unchanged.
const LOCAL_REVIEW_WS_MAX_MESSAGE_BYTES: usize = 22 * 1024 * 1024 + 64 * 1024;
const WS_OUTBOUND_CAPACITY: usize = 4096;
const WS_MUX_CHANNEL_CAPACITY: usize = 4096;
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(5);
const WS_CLOSE_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const WS_SLEEP_PREPARE_TIMEOUT: Duration = Duration::from_secs(10);
const CLI_BODY_READ_TIMEOUT: Duration = Duration::from_secs(15);

fn static_asset_for_path(pathname: &str) -> Option<(&'static str, &'static str)> {
    match pathname {
        "/" | "/index.html" => Some(("index.html", "text/html; charset=utf-8")),
        "/app.js" => Some(("app.js", "text/javascript; charset=utf-8")),
        "/app.css" => Some(("app.css", "text/css; charset=utf-8")),
        "/editor.worker.js" => Some(("editor.worker.js", "text/javascript; charset=utf-8")),
        "/spellcheck-worker.js" => Some(("spellcheck-worker.js", "text/javascript; charset=utf-8")),
        "/syntax-worker.js" => Some(("syntax-worker.js", "text/javascript; charset=utf-8")),
        _ => None,
    }
}

pub fn token_matches(actual: &str, expected: &str) -> bool {
    actual.len() == expected.len() && bool::from(actual.as_bytes().ct_eq(expected.as_bytes()))
}

fn extract_bearer(headers: &HeaderMap) -> &str {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("")
}

/// Applies the full Review security header set including strict CSP (`frame-src 'self'`).
pub fn apply_security_headers(headers: &mut HeaderMap, port: u16, content_type: &str) {
    let csp = format!(
        "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self' data:; worker-src 'self' blob:; connect-src 'self' ws://127.0.0.1:{port}; object-src 'none'; base-uri 'none'; form-action 'self'; frame-src 'self'; frame-ancestors 'self'"
    );
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(content_type).expect("valid content-type"),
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
    headers.insert(
        HeaderName::from_static("cross-origin-opener-policy"),
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_str(&csp).expect("valid csp"),
    );
}

fn json_response(status: StatusCode, port: u16, payload: &Value) -> Response {
    let body = serde_json::to_string(payload).unwrap_or_else(|_| "{}".into());
    let mut resp = (status, body).into_response();
    apply_security_headers(resp.headers_mut(), port, "application/json; charset=utf-8");
    resp
}

fn status_only(status: StatusCode) -> Response {
    status.into_response()
}

/// Bridge from `ReviewServer` to the live `AgentHub` (Stage 2B-3 plugs CRDT + server auth here).
pub type ReviewAccessDetailedFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(), (bool, String)>> + Send + 'a>>;

pub trait ReviewHubBackend: Send + Sync {
    fn active_workspace(&self) -> Option<String> {
        None
    }

    fn on_review_client_connected(&self, _reply: &mpsc::Sender<Value>) {}

    fn register_review_client_abort(
        &self,
        _reply: &mpsc::Sender<Value>,
        _abort: watch::Sender<bool>,
    ) {
    }

    fn checkout_gate(&self) -> Option<crate::checkout_gate::CheckoutGate> {
        None
    }

    fn review_access_denied(&self) -> bool {
        false
    }

    fn require_review_access(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }

    /// Detailed variant returning `Err((credential_error, message))` so Control Panel can
    /// distinguish an expected logout (`credential_error = false`) from a Credential Manager
    /// read failure (`credential_error = true`).
    fn require_review_access_detailed(&self) -> ReviewAccessDetailedFuture<'_> {
        Box::pin(async { self.require_review_access().await.map_err(|e| (false, e)) })
    }

    fn actor_roles(&self) -> Option<Vec<String>> {
        None
    }

    fn session_revision(&self) -> u64 {
        0
    }

    /// Asserts the repository checkout matches the canonical Hub branch/HEAD.
    /// Returns `Ok(Some(verified_sha))` when bound to a live Hub session so
    /// callers can pin subsequent writes to that exact commit without a gap.
    fn assert_canonical_git_head(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>, String>> + Send + '_>> {
        Box::pin(async { Ok(None) })
    }

    fn auth_request(
        &self,
        route: String,
        method: Method,
        body: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + '_>> {
        let _ = (route, method, body);
        Box::pin(async { Err("Hub session backend is not connected.".into()) })
    }

    fn auth_request_for_revision(
        &self,
        _expected_revision: u64,
        route: String,
        method: Method,
        body: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + '_>> {
        self.auth_request(route, method, body)
    }

    fn update_identity(&self, _user: Value) {}

    fn ticket_bootstrap(
        &self,
        _ticket_id: String,
        _relative_path: String,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Value>, String>> + Send + '_>> {
        Box::pin(async { Ok(None) })
    }

    fn ticket_workflow_action(
        &self,
        _action: String,
        _ticket_id: String,
        _file: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + '_>> {
        Box::pin(async { Err("Ticket workflow backend is not connected.".into()) })
    }

    fn english_original(
        &self,
        repo: PathBuf,
        key: String,
        _ticket_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<EnglishOriginalResult, String>> + Send + '_>> {
        Box::pin(async move {
            let head = current_git_commit_async(&repo).await?;
            english_original_at_commit(&repo, &key, &head).await
        })
    }

    fn on_review_client_message(
        &self,
        _session_id: Option<&str>,
        _message: Value,
        _reply_tx: &mpsc::Sender<Value>,
    ) {
    }

    fn on_review_session_deactivate(&self, _session_id: &str) {}

    fn prepare_review_session_sleep(
        &self,
        _session_id: &str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(async { true })
    }

    fn expect_ticket_removal(
        &self,
        _ticket_id: &str,
        _remaining_files: Option<&[String]>,
        _reason: &str,
    ) -> Box<dyn FnOnce() + Send> {
        Box::new(|| {})
    }
}

#[derive(Debug, Clone)]
pub struct ReviewServerOptions {
    pub repo: PathBuf,
    pub state: PathBuf,
    pub workspace: String,
    pub user: String,
    pub color: String,
    pub web_root: PathBuf,
    pub review_host_dir: Option<PathBuf>,
    pub review_host_exe: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewDiscoveryRecord {
    pub schema: u32,
    pub pid: u32,
    pub origin: String,
    pub token: String,
    pub repository: String,
    pub workspace: String,
}

struct CachedKeyIndex {
    state: KeyIndexState,
    snapshot: Option<LocalisationKeyIndex>,
    etag: String,
}

struct ReviewServerState {
    checkout_gate: crate::checkout_gate::CheckoutGate,
    port: u16,
    token: String,
    options: ReviewServerOptions,
    backend: Arc<dyn ReviewHubBackend>,
    cli: CliApi,
    diff_cache: Arc<DiffCache>,
    repo_sync: Option<RepositorySyncService>,
    assistant: CodexLocalisationAssistant,
    host_launcher: ReviewHostLauncher,
    key_index: Arc<Mutex<CachedKeyIndex>>,
    access_epoch_tx: watch::Sender<u64>,
    graceful_shutdown_tx: watch::Sender<bool>,
    closing: AtomicBool,
    active_ws: AtomicUsize,
    ws_drained: Notify,
    next_ws_id: AtomicU64,
    ws_tasks: std::sync::Mutex<HashMap<u64, tokio::task::AbortHandle>>,
}

impl ReviewServerState {
    fn workspace(&self) -> String {
        self.backend
            .active_workspace()
            .unwrap_or_else(|| self.options.workspace.clone())
    }
}

pub struct ReviewServerHandle {
    pub port: u16,
    pub token: String,
    pub origin: String,
    pub discovery_path: PathBuf,
    state: Arc<ReviewServerState>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    server_task: Option<tokio::task::JoinHandle<()>>,
    _host_endpoint: Option<PublishedReviewHostEndpoint>,
}

impl ReviewServerHandle {
    pub async fn start(
        options: ReviewServerOptions,
        backend: Arc<dyn ReviewHubBackend>,
        cli: CliApi,
        diff_cache: Arc<DiffCache>,
        repo_sync: Option<RepositorySyncService>,
        assistant: CodexLocalisationAssistant,
    ) -> Result<Self, String> {
        let mut stored = load_review_endpoint(&options.state).map_err(|e| e.to_string())?;
        let listener = bind_review_listener(&mut stored)
            .await
            .map_err(|e| e.to_string())?;
        let port = stored.endpoint.port;
        let token = stored.endpoint.token.clone();
        let origin = format!("http://127.0.0.1:{port}");

        let host_endpoint = if let Some(dir) = &options.review_host_dir {
            Some(publish_review_host_endpoint(dir, &stored.endpoint).map_err(|e| e.to_string())?)
        } else {
            None
        };

        let discovery_path = write_discovery(
            &options.state,
            &ReviewDiscoveryRecord {
                schema: 1,
                pid: std::process::id(),
                origin: origin.clone(),
                token: token.clone(),
                repository: options.repo.to_string_lossy().into_owned(),
                workspace: options.workspace.clone(),
            },
        )
        .map_err(|e| e.to_string())?;

        let (access_epoch_tx, _) = watch::channel(0u64);
        let (graceful_shutdown_tx, _) = watch::channel(false);
        let checkout_gate = repo_sync
            .as_ref()
            .map(|sync| sync.checkout_gate().clone())
            .or_else(|| backend.checkout_gate())
            .unwrap_or_default();
        let state = Arc::new(ReviewServerState {
            checkout_gate,
            port,
            token: token.clone(),
            options,
            backend,
            cli,
            diff_cache,
            repo_sync,
            assistant,
            host_launcher: ReviewHostLauncher::default(),
            key_index: Arc::new(Mutex::new(CachedKeyIndex {
                state: KeyIndexState::default(),
                snapshot: None,
                etag: String::new(),
            })),
            access_epoch_tx,
            graceful_shutdown_tx,
            closing: AtomicBool::new(false),
            active_ws: AtomicUsize::new(0),
            ws_drained: Notify::new(),
            next_ws_id: AtomicU64::new(1),
            ws_tasks: std::sync::Mutex::new(HashMap::new()),
        });

        let app = Router::new()
            .route("/review-socket", get(handle_ws_upgrade))
            .fallback(handle_request)
            .with_state(Arc::clone(&state));

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            let service = app.into_make_service_with_connect_info::<SocketAddr>();
            let _ = axum::serve(listener, service)
                .with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                })
                .await;
        });

        Ok(Self {
            port,
            token,
            origin,
            discovery_path,
            state,
            shutdown_tx: Some(shutdown_tx),
            server_task: Some(server_task),
            _host_endpoint: host_endpoint,
        })
    }

    pub fn notify_access_lost(&self) {
        self.state.cli.clear_grants();
        self.state
            .access_epoch_tx
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    }

    pub fn shutdown_requested(&self) -> watch::Receiver<bool> {
        self.state.graceful_shutdown_tx.subscribe()
    }

    pub fn launcher(&self) -> &ReviewHostLauncher {
        &self.state.host_launcher
    }

    /// Immediately stops accepting new HTTP/WS connections and CheckoutGate permits,
    /// and notifies active Review WebSockets to send close code 4003 before waiting
    /// on background tasks or active checkout permits.
    pub fn begin_shutdown(&mut self) {
        self.state.closing.store(true, Ordering::Release);
        self.state.checkout_gate.begin_shutdown();
        self.state.cli.close();
        self.state.host_launcher.close();
        self.state
            .access_epoch_tx
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }

    pub async fn close(mut self) {
        // 1. Stop accepting new HTTP/WS connections immediately BEFORE awaiting
        //    any background services so no fresh socket can slip past shutdown.
        self.begin_shutdown();
        if let Some(mut task) = self.server_task.take()
            && tokio::time::timeout(std::time::Duration::from_millis(250), &mut task)
                .await
                .is_err()
        {
            task.abort();
            let _ = task.await;
        }
        // Wait briefly for active WebSocket tasks to send their Close frames and exit;
        // if any linger past the deadline, abort them and wait for full unwind
        // BEFORE stopping background services.
        let drained = tokio::time::timeout(Duration::from_secs(1), async {
            while self.state.active_ws.load(Ordering::Acquire) > 0 {
                let notified = self.state.ws_drained.notified();
                if self.state.active_ws.load(Ordering::Acquire) == 0 {
                    break;
                }
                notified.await;
            }
        })
        .await;
        if drained.is_err() {
            if let Ok(tasks) = self.state.ws_tasks.lock() {
                for handle in tasks.values() {
                    handle.abort();
                }
            }
            let force_drained = tokio::time::timeout(Duration::from_secs(2), async {
                while self.state.active_ws.load(Ordering::Acquire) > 0 {
                    let notified = self.state.ws_drained.notified();
                    if self.state.active_ws.load(Ordering::Acquire) == 0 {
                        break;
                    }
                    notified.await;
                }
            })
            .await;
            if force_drained.is_err() {
                eprintln!(
                    "Warning: {} Review WebSocket task(s) did not drain before shutdown.",
                    self.state.active_ws.load(Ordering::Acquire)
                );
            }
        }
        self.state.checkout_gate.shutdown().await;
        if let Some(sync) = &self.state.repo_sync {
            sync.close().await;
        }
        if let Err(err) = self.state.assistant.close().await {
            eprintln!("Warning: Codex assistant cleanup did not complete cleanly: {err}");
        }
        let _ = fs::remove_file(&self.discovery_path);
    }
}

fn write_discovery(state_dir: &Path, value: &ReviewDiscoveryRecord) -> std::io::Result<PathBuf> {
    fs::create_dir_all(state_dir)?;
    let target = state_dir.join("review-session.json");
    let temp = state_dir.join(format!(
        "review-session.json.{}.{}.tmp",
        std::process::id(),
        Uuid::new_v4()
    ));
    struct TmpGuard(Option<PathBuf>);
    impl Drop for TmpGuard {
        fn drop(&mut self) {
            if let Some(p) = &self.0 {
                let _ = fs::remove_file(p);
            }
        }
    }
    let mut guard = TmpGuard(Some(temp.clone()));
    let mut payload = serde_json::to_string(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    payload.push('\n');
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        f.write_all(payload.as_bytes())?;
    }
    fs::rename(&temp, &target)?;
    guard.0 = None;
    Ok(target)
}

fn write_last_review(state_dir: &Path, value: &Value) -> std::io::Result<()> {
    fs::create_dir_all(state_dir)?;
    let target = state_dir.join("last-review.json");
    let temp = state_dir.join(format!(
        "last-review.json.{}.{}.tmp",
        std::process::id(),
        Uuid::new_v4()
    ));
    struct TmpGuard(Option<PathBuf>);
    impl Drop for TmpGuard {
        fn drop(&mut self) {
            if let Some(p) = &self.0 {
                let _ = fs::remove_file(p);
            }
        }
    }
    let mut guard = TmpGuard(Some(temp.clone()));
    let mut payload = serde_json::to_string(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    payload.push('\n');
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        f.write_all(payload.as_bytes())?;
    }
    fs::rename(&temp, &target)?;
    guard.0 = None;
    Ok(())
}

fn request_is_loopback(peer: SocketAddr, headers: &HeaderMap, port: u16) -> bool {
    if peer.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) {
        return false;
    }
    let expected = format!("127.0.0.1:{port}");
    headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|h| h.eq_ignore_ascii_case(&expected))
}

fn origin_matches_optional(headers: &HeaderMap, port: u16) -> bool {
    match headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        None => true,
        Some(origin) => origin == format!("http://127.0.0.1:{port}"),
    }
}

fn origin_matches_required(headers: &HeaderMap, port: u16) -> bool {
    headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|origin| origin == format!("http://127.0.0.1:{port}"))
}

async fn read_json_body(
    body: Body,
    max_bytes: usize,
    too_large_msg: &str,
) -> Result<Value, String> {
    let bytes = axum::body::to_bytes(body, max_bytes)
        .await
        .map_err(|_| too_large_msg.to_owned())?;
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&bytes).map_err(|e| format!("Invalid JSON body: {e}"))
}

fn query_params(url: &Url) -> HashMap<String, String> {
    url.query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

async fn handle_ws_upgrade(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    State(state): State<Arc<ReviewServerState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    if state.closing.load(Ordering::Acquire) {
        return status_only(StatusCode::SERVICE_UNAVAILABLE);
    }
    let port = state.port;
    let query_token = params.get("token").map(String::as_str).unwrap_or("");
    if !request_is_loopback(peer, &headers, port)
        || !origin_matches_required(&headers, port)
        || !token_matches(query_token, &state.token)
    {
        return status_only(StatusCode::FORBIDDEN);
    }
    let multiplex = params.get("multiplex").map(String::as_str) == Some("1");
    let st = Arc::clone(&state);
    ws.max_message_size(LOCAL_REVIEW_WS_MAX_MESSAGE_BYTES)
        .max_frame_size(LOCAL_REVIEW_WS_MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            let ws_id = st.next_ws_id.fetch_add(1, Ordering::Relaxed);
            // Increment active_ws BEFORE starting and register AbortHandle BEFORE
            // releasing `start_tx` so `close()` can never miss a running WS task.
            let active_guard = ActiveWsGuard::enter(&st, ws_id);
            let (start_tx, start_rx) = oneshot::channel::<()>();
            let st_task = Arc::clone(&st);
            let handle = tokio::spawn(async move {
                let _guard = active_guard;
                if start_rx.await.is_err() {
                    return;
                }
                handle_review_ws(socket, st_task, multiplex).await;
            });
            let abort_handle = handle.abort_handle();
            if let Ok(mut tasks) = st.ws_tasks.lock() {
                tasks.insert(ws_id, abort_handle.clone());
            }
            if st.closing.load(Ordering::Acquire) {
                abort_handle.abort();
            } else {
                let _ = start_tx.send(());
            }
            let _ = handle.await;
            if let Ok(mut tasks) = st.ws_tasks.lock() {
                tasks.remove(&ws_id);
            }
        })
}

async fn handle_request(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    State(state): State<Arc<ReviewServerState>>,
    req: Request<Body>,
) -> Response {
    if state.closing.load(Ordering::Acquire) {
        return status_only(StatusCode::SERVICE_UNAVAILABLE);
    }
    let port = state.port;
    let (parts, body) = req.into_parts();
    if !request_is_loopback(peer, &parts.headers, port) {
        return status_only(StatusCode::FORBIDDEN);
    }

    if parts.uri.scheme().is_some()
        || parts.uri.authority().is_some()
        || !parts.uri.path().starts_with('/')
    {
        return status_only(StatusCode::BAD_REQUEST);
    }
    let full_url_str = format!("http://127.0.0.1:{port}{}", parts.uri);
    let Ok(url) = Url::parse(&full_url_str) else {
        return status_only(StatusCode::BAD_REQUEST);
    };
    if url.host_str() != Some("127.0.0.1") || url.port() != Some(port) {
        return status_only(StatusCode::BAD_REQUEST);
    }
    let pathname = url.path();
    let params = query_params(&url);
    let method = parts.method;
    let headers = parts.headers;

    // 1. Owner probe (`HEAD /api/review-endpoint-owner?nonce=...`).
    if method == Method::HEAD && pathname == OWNER_PROBE_PATH {
        let nonce = params.get("nonce").map(String::as_str).unwrap_or("");
        if !is_valid_hex_nonce_32(nonce) {
            return status_only(StatusCode::BAD_REQUEST);
        }
        let proof = review_owner_proof(&state.token, nonce);
        let mut resp = status_only(StatusCode::NO_CONTENT);
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        resp.headers_mut().insert(
            HeaderName::from_static("x-eaw-review-owner"),
            HeaderValue::from_str(&proof).expect("hex proof"),
        );
        return resp;
    }

    let request_session_rev = state.backend.session_revision();

    // 3. CLI v1 routes (`/api/cli/v1/*`).
    if pathname.starts_with(CLI_ROUTE) {
        return handle_cli_route(&state, method, pathname, &params, &headers, body).await;
    }

    // 4. Local graceful shutdown endpoint (non-browser local callers only).
    let bearer = extract_bearer(&headers);
    if pathname == "/api/shutdown" && method == Method::POST {
        if headers.contains_key(header::ORIGIN) || !token_matches(bearer, &state.token) {
            return status_only(StatusCode::FORBIDDEN);
        }
        state.graceful_shutdown_tx.send_replace(true);
        return json_response(
            StatusCode::OK,
            port,
            &json!({ "ok": true, "stopping": true }),
        );
    }

    // 5. Review access gate.
    if pathname == "/api/review-access" && matches!(method, Method::GET | Method::POST) {
        if !origin_matches_optional(&headers, port) || !token_matches(bearer, &state.token) {
            return status_only(StatusCode::FORBIDDEN);
        }
        let rev_before = state.backend.session_revision();
        let outcome = state.backend.require_review_access_detailed().await;
        if state.backend.session_revision() != rev_before {
            state.cli.clear_grants();
            state
                .access_epoch_tx
                .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
        }
        return match outcome {
            Ok(()) => json_response(StatusCode::OK, port, &json!({ "allowed": true })),
            Err((credential_error, err)) => json_response(
                StatusCode::OK,
                port,
                &json!({
                    "allowed": false,
                    "credentialError": credential_error,
                    "error": err,
                }),
            ),
        };
    }

    if state.backend.review_access_denied()
        && pathname.starts_with("/api/")
        && pathname != "/api/ui-language"
    {
        return status_only(StatusCode::UNAUTHORIZED);
    }

    // 5. Native Review launch confirmation.
    if pathname == "/api/review-open-result" && method == Method::POST {
        if !origin_matches_required(&headers, port) || !token_matches(bearer, &state.token) {
            return status_only(StatusCode::FORBIDDEN);
        }
        let result = params.get("result").map(String::as_str).unwrap_or("");
        let launch_id = params.get("launch").map(String::as_str).unwrap_or("");
        let reported = matches!(result, "opened" | "failed")
            && state.host_launcher.report(launch_id, result == "opened");
        return status_only(if reported {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::NOT_FOUND
        });
    }

    // 6. AI proofreading routes (`/api/ai-localisation/*`).
    if pathname.starts_with("/api/ai-localisation/") {
        if !origin_matches_optional(&headers, port) || !token_matches(bearer, &state.token) {
            return status_only(StatusCode::FORBIDDEN);
        }
        return handle_ai_route(&state, method, pathname, &params, body).await;
    }

    // 7. UI language API.
    if pathname == "/api/ui-language" {
        if !origin_matches_optional(&headers, port) {
            return status_only(StatusCode::FORBIDDEN);
        }
        if !token_matches(bearer, &state.token) {
            return status_only(StatusCode::UNAUTHORIZED);
        }
        return match method {
            Method::GET => {
                let payload = read_ui_language(&state.options.state, None);
                json_response(StatusCode::OK, port, &json!(payload))
            }
            Method::POST => match read_json_body(body, 1024, "UI language request is too large")
                .await
            {
                Ok(v) => {
                    let pref = v.get("preference").and_then(Value::as_str).unwrap_or("");
                    match save_ui_language(&state.options.state, pref, None) {
                        Ok(payload) => json_response(StatusCode::OK, port, &json!(payload)),
                        Err(err) => {
                            json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": err }))
                        }
                    }
                }
                Err(err) => json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": err })),
            },
            _ => json_response(
                StatusCode::METHOD_NOT_ALLOWED,
                port,
                &json!({ "error": "Method not allowed" }),
            ),
        };
    }

    // All remaining `/api/*` routes require Bearer token.
    if pathname.starts_with("/api/") {
        if !token_matches(bearer, &state.token) {
            return status_only(StatusCode::UNAUTHORIZED);
        }
        return handle_authenticated_api(
            &state,
            method,
            pathname,
            &url,
            &params,
            &headers,
            body,
            request_session_rev,
        )
        .await;
    }

    // Static Review assets (`/`, `/index.html`, `/app.js`, `/app.css`, workers).
    let Some((file_name, content_type)) = static_asset_for_path(pathname) else {
        return status_only(StatusCode::NOT_FOUND);
    };
    let asset_path = state.options.web_root.join(file_name);
    match tokio::fs::read(&asset_path).await {
        Ok(bytes) => {
            let mut resp = (StatusCode::OK, bytes).into_response();
            apply_security_headers(resp.headers_mut(), port, content_type);
            resp
        }
        Err(_) => {
            let mut resp = (
                StatusCode::SERVICE_UNAVAILABLE,
                "Review application assets are not built.",
            )
                .into_response();
            apply_security_headers(resp.headers_mut(), port, "text/plain; charset=utf-8");
            resp
        }
    }
}

async fn handle_cli_route(
    state: &ReviewServerState,
    method: Method,
    pathname: &str,
    params: &HashMap<String, String>,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    let cli_session_rev = state.cli.session_revision();
    let port = state.port;
    let cli_err = |err: CliError, req_id: Option<&str>| {
        let mut obj = serde_json::Map::new();
        obj.insert("code".into(), json!(err.code));
        obj.insert("message".into(), json!(err.message));
        if let Some(id) = req_id.filter(|v| is_cli_uuid(v)) {
            obj.insert("requestId".into(), json!(id));
        }
        let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::BAD_REQUEST);
        json_response(
            status,
            port,
            &json!({ "ok": false, "error": Value::Object(obj) }),
        )
    };

    if headers.contains_key(header::ORIGIN) || headers.contains_key("sec-fetch-site") {
        return cli_err(
            CliError::new(
                "FORBIDDEN",
                "The CLI API accepts local application requests only.",
                403,
            ),
            None,
        );
    }

    let bearer = extract_bearer(headers);
    if pathname == "/api/cli/v1/settings" || pathname == "/api/cli/v1/grants" {
        if !token_matches(bearer, &state.token) {
            return cli_err(
                CliError::new("FORBIDDEN", "Desktop Agent authorisation is required.", 403),
                None,
            );
        }
        if pathname == "/api/cli/v1/settings" {
            return match method {
                Method::GET => json_response(
                    StatusCode::OK,
                    port,
                    &json!({ "ok": true, "data": state.cli.settings() }),
                ),
                Method::PUT => {
                    let parsed = match read_json_body(
                        body,
                        MAX_SETTINGS_BODY_BYTES,
                        "Request body is too large",
                    )
                    .await
                    {
                        Ok(v) => v,
                        Err(msg) => {
                            return cli_err(CliError::new("INVALID_ARGUMENT", msg, 400), None);
                        }
                    };
                    match state
                        .cli
                        .change_settings(parsed.get("mode").and_then(Value::as_str))
                        .await
                    {
                        Ok(data) => json_response(
                            StatusCode::OK,
                            port,
                            &json!({ "ok": true, "data": data }),
                        ),
                        Err(err) => cli_err(err, None),
                    }
                }
                _ => cli_err(
                    CliError::new("UNKNOWN_COMMAND", "Unsupported method.", 405),
                    None,
                ),
            };
        }
        // `/api/cli/v1/grants`
        return match method {
            Method::GET => json_response(
                StatusCode::OK,
                port,
                &json!({ "ok": true, "data": state.cli.list_grants() }),
            ),
            Method::DELETE => {
                let parsed = match read_json_body(
                    body,
                    MAX_SETTINGS_BODY_BYTES,
                    "Request body is too large",
                )
                .await
                {
                    Ok(v) => v,
                    Err(msg) => return cli_err(CliError::new("INVALID_ARGUMENT", msg, 400), None),
                };
                match state
                    .cli
                    .revoke_grant(parsed.get("id").and_then(Value::as_str))
                {
                    Ok(data) => {
                        json_response(StatusCode::OK, port, &json!({ "ok": true, "data": data }))
                    }
                    Err(err) => cli_err(err, None),
                }
            }
            Method::POST => {
                let parsed = match read_json_body(
                    body,
                    MAX_SETTINGS_BODY_BYTES,
                    "Request body is too large",
                )
                .await
                {
                    Ok(v) => v,
                    Err(msg) => return cli_err(CliError::new("INVALID_ARGUMENT", msg, 400), None),
                };
                match state
                    .cli
                    .create_grant_for_revision(Some(cli_session_rev), &parsed, port)
                    .await
                {
                    Ok(data) => {
                        json_response(StatusCode::OK, port, &json!({ "ok": true, "data": data }))
                    }
                    Err(err) => cli_err(err, None),
                }
            }
            _ => cli_err(
                CliError::new("UNKNOWN_COMMAND", "Unsupported method.", 405),
                None,
            ),
        };
    }

    if pathname == "/api/cli/v1/owner" && method == Method::HEAD {
        let id = params.get("id").map(String::as_str).unwrap_or("");
        let nonce = params.get("nonce").map(String::as_str).unwrap_or("");
        return match state.cli.owner_probe(id, nonce) {
            Ok(Some(proof)) => {
                let mut resp = status_only(StatusCode::NO_CONTENT);
                apply_security_headers(resp.headers_mut(), port, "application/json; charset=utf-8");
                resp.headers_mut().insert(
                    HeaderName::from_static("x-eaw-cli-owner"),
                    HeaderValue::from_str(&proof).expect("hex proof"),
                );
                resp
            }
            Ok(None) => status_only(StatusCode::UNAUTHORIZED),
            Err(err) => cli_err(err, None),
        };
    }

    if pathname != "/api/cli/v1/command" || method != Method::POST {
        return cli_err(
            CliError::new("UNKNOWN_COMMAND", "Unknown CLI route.", 404),
            None,
        );
    }

    // Authenticate grant & reserve a concurrency slot BEFORE reading the request body,
    // and abort body reading immediately if the grant is revoked, expires, or stalls.
    let mut auth = match state.cli.authenticate_command(bearer, port) {
        Ok(auth) => auth,
        Err(err) => return cli_err(err, None),
    };
    let input = tokio::select! {
        biased;
        err = auth.wait_revoked_or_expired() => return cli_err(err, None),
        res = tokio::time::timeout(
            CLI_BODY_READ_TIMEOUT,
            read_json_body(body, MAX_COMMAND_BODY_BYTES, "Request body is too large"),
        ) => {
            match res {
                Ok(Ok(v)) => v,
                Ok(Err(msg)) => return cli_err(CliError::new("INVALID_ARGUMENT", msg, 400), None),
                Err(_) => {
                    return cli_err(
                        CliError::new("INVALID_ARGUMENT", "Timed out reading CLI request body.", 408),
                        None,
                    );
                }
            }
        }
    };
    let req_id = if input.get("command").and_then(Value::as_str) == Some("submit") {
        input.get("plan").and_then(Value::as_str).map(str::to_owned)
    } else {
        input
            .get("requestId")
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    match state.cli.execute_authorized(auth, input).await {
        Ok(data) => json_response(StatusCode::OK, port, &json!({ "ok": true, "data": data })),
        Err(err) => cli_err(err, req_id.as_deref()),
    }
}

async fn handle_ai_route(
    state: &ReviewServerState,
    method: Method,
    pathname: &str,
    params: &HashMap<String, String>,
    body: Body,
) -> Response {
    let port = state.port;
    let provider_str = params
        .get("provider")
        .map(String::as_str)
        .unwrap_or("codex");
    let Some(provider) = CoreProvider::parse(provider_str) else {
        return json_response(
            StatusCode::CONFLICT,
            port,
            &json!({ "error": "Неизвестный провайдер ИИ." }),
        );
    };

    let outcome: Result<Value, String> = match (method, pathname, provider) {
        (Method::GET, "/api/ai-localisation/status", CoreProvider::Codex) => {
            state.assistant.status().await.map(|s| json!(s))
        }
        (Method::GET, "/api/ai-localisation/status", other) => {
            state.assistant.external_status(other).map(|s| json!(s))
        }
        (Method::GET, "/api/ai-localisation/usage", CoreProvider::Codex) => {
            Ok(json!(state.assistant.usage().await))
        }
        (
            Method::POST,
            "/api/ai-localisation/login"
            | "/api/ai-localisation/cancel-login"
            | "/api/ai-localisation/logout",
            CoreProvider::Codex,
        ) => {
            let action = pathname.rsplit('/').next().unwrap_or("");
            state
                .assistant
                .change_account(action)
                .await
                .map(|s| json!(s))
        }
        (Method::POST, "/api/ai-localisation/api-key", other) if other != CoreProvider::Codex => {
            match read_json_body(body, 2048, "Request body is too large").await {
                Ok(v) => {
                    let key = v.get("key").and_then(Value::as_str);
                    state
                        .assistant
                        .set_provider_key(other, key)
                        .await
                        .map(|s| json!(s))
                }
                Err(e) => Err(e),
            }
        }
        (Method::POST, "/api/ai-localisation/run", p) => {
            match read_json_body(body, 96 * 1024, "Request body is too large").await {
                Ok(v) => state.assistant.run(&v, p).await,
                Err(e) => Err(e),
            }
        }
        _ => return status_only(StatusCode::METHOD_NOT_ALLOWED),
    };

    match outcome {
        Ok(payload) => json_response(StatusCode::OK, port, &payload),
        Err(err) => json_response(StatusCode::CONFLICT, port, &json!({ "error": err })),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_authenticated_api(
    state: &Arc<ReviewServerState>,
    method: Method,
    pathname: &str,
    url: &Url,
    params: &HashMap<String, String>,
    headers: &HeaderMap,
    body: Body,
    request_session_rev: u64,
) -> Response {
    let port = state.port;
    let repo = &state.options.repo;

    // `/api/repository-sync`
    if pathname == "/api/repository-sync" {
        let Some(service) = &state.repo_sync else {
            return json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                port,
                &json!({ "error": "Сервис обновления репозитория недоступен." }),
            );
        };
        if service.is_stopped() {
            return json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                port,
                &json!({ "error": "Сервис обновления репозитория недоступен." }),
            );
        }
        return match method {
            Method::GET => json_response(StatusCode::OK, port, &json!(service.review_status())),
            Method::POST => {
                let parsed = match read_json_body(body, 4096, "Request body is too large").await {
                    Ok(v) => v,
                    Err(e) => {
                        return json_response(
                            StatusCode::BAD_REQUEST,
                            port,
                            &json!({ "error": e }),
                        );
                    }
                };
                let ok_action = parsed.get("action").and_then(Value::as_str) == Some("update")
                    && parsed.get("confirmed").and_then(Value::as_bool) == Some(true);
                let checkout: Option<RepositorySnapshot> = parsed
                    .get("checkout")
                    .and_then(|v| serde_json::from_value(v.clone()).ok());
                let Some(checkout) = checkout.filter(|_| ok_action) else {
                    return json_response(
                        StatusCode::BAD_REQUEST,
                        port,
                        &json!({ "error": "Требуется подтверждение обновления текущей Git-ветки." }),
                    );
                };
                match service.request_update(&checkout) {
                    Ok(req_id) => {
                        let mut val = json!(service.review_status());
                        if let Some(obj) = val.as_object_mut() {
                            obj.insert("requestId".into(), json!(req_id));
                        }
                        json_response(StatusCode::ACCEPTED, port, &val)
                    }
                    Err(err) => json_response(StatusCode::CONFLICT, port, &json!({ "error": err })),
                }
            }
            _ => status_only(StatusCode::METHOD_NOT_ALLOWED),
        };
    }

    // `/api/diff-cache`
    if pathname == "/api/diff-cache" {
        return match method {
            Method::GET => match state.diff_cache.stats_async().await {
                Ok(stats) => json_response(StatusCode::OK, port, &json!(stats)),
                Err(e) => json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    port,
                    &json!({ "error": e.to_string() }),
                ),
            },
            Method::DELETE => match state.diff_cache.clear().await {
                Ok(cleared) => {
                    let after = state.diff_cache.stats_async().await.ok();
                    let mut val = after.map(|s| json!(s)).unwrap_or_else(|| json!({}));
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert("cleared".into(), json!(cleared));
                    }
                    json_response(StatusCode::OK, port, &val)
                }
                Err(e) => json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    port,
                    &json!({ "error": e.to_string() }),
                ),
            },
            _ => status_only(StatusCode::METHOD_NOT_ALLOWED),
        };
    }

    // `/api/localisation-files`
    if pathname == "/api/localisation-files" && method == Method::GET {
        let repo_clone = repo.clone();
        let res = tokio::task::spawn_blocking(move || list_localisation_files(&repo_clone)).await;
        return match res {
            Ok(Ok(files)) => json_response(StatusCode::OK, port, &json!({ "files": files })),
            Ok(Err(e)) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                port,
                &json!({ "error": e.to_string() }),
            ),
            Err(e) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                port,
                &json!({ "error": e.to_string() }),
            ),
        };
    }

    // `/api/localisation-key-index` with ETag / 304 (cancel-safe owned lock inside spawn_blocking)
    if pathname == "/api/localisation-key-index" && method == Method::GET {
        let repo_clone = repo.clone();
        let guard = Arc::clone(&state.key_index).lock_owned().await;
        let refresh = tokio::task::spawn_blocking(
            move || -> Result<(LocalisationKeyIndex, String), String> {
                let mut guard = guard;
                let (index, changed) = guard
                    .state
                    .refresh(&repo_clone)
                    .map_err(|e| e.to_string())?;
                if changed || guard.etag.is_empty() {
                    guard.snapshot = Some(index.clone());
                    guard.etag = format!("\"{}\"", Uuid::new_v4());
                }
                Ok((index, guard.etag.clone()))
            },
        )
        .await;
        let (index, etag) = match refresh {
            Ok(Ok(pair)) => pair,
            Ok(Err(e)) => {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    port,
                    &json!({ "error": e }),
                );
            }
            Err(_) => {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    port,
                    &json!({ "error": "Key index worker failed" }),
                );
            }
        };

        let if_none_match = headers
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok());
        if if_none_match == Some(etag.as_str()) {
            let mut resp = status_only(StatusCode::NOT_MODIFIED);
            apply_security_headers(resp.headers_mut(), port, "application/json; charset=utf-8");
            resp.headers_mut()
                .insert(header::ETAG, HeaderValue::from_str(&etag).expect("etag"));
            return resp;
        }
        let mut resp = json_response(StatusCode::OK, port, &json!(index));
        resp.headers_mut()
            .insert(header::ETAG, HeaderValue::from_str(&etag).expect("etag"));
        return resp;
    }

    // `/api/localisation-file-diagnostics`
    if pathname == "/api/localisation-file-diagnostics" && method == Method::GET {
        let requested = params.get("path").cloned().unwrap_or_default();
        let repo_clone = repo.clone();
        let res = tokio::task::spawn_blocking(move || {
            inspect_localisation_file(&repo_clone, Path::new(&requested))
        })
        .await;
        return match res {
            Ok(Ok(report)) => json_response(StatusCode::OK, port, &json!(report)),
            Ok(Err(e)) => json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e })),
            Err(e) => json_response(
                StatusCode::BAD_REQUEST,
                port,
                &json!({ "error": e.to_string() }),
            ),
        };
    }

    // `/api/bootstrap`
    if pathname == "/api/bootstrap" && method == Method::GET {
        return handle_bootstrap(state, params).await;
    }

    // `/api/git-history/head`
    if pathname == "/api/git-history/head" && method == Method::GET {
        let requested = params.get("path").cloned().unwrap_or_default();
        let abs = repo.join(&requested);
        if let Err(e) = normalise_tracked_path(repo, &abs) {
            return json_response(
                StatusCode::BAD_REQUEST,
                port,
                &json!({ "error": e.to_string() }),
            );
        }
        return match current_git_commit_async(repo).await {
            Ok(head_commit) => {
                json_response(StatusCode::OK, port, &json!({ "headCommit": head_commit }))
            }
            Err(e) => json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e })),
        };
    }

    // `/api/git-history`
    if pathname == "/api/git-history" && method == Method::GET {
        let requested = params.get("path").cloned().unwrap_or_default();
        let abs = repo.join(&requested);
        let rel = match normalise_tracked_path(repo, &abs) {
            Ok(r) => r,
            Err(e) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    port,
                    &json!({ "error": e.to_string() }),
                );
            }
        };
        let head_commit = match current_git_commit_async(repo).await {
            Ok(h) => h,
            Err(e) => return json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e })),
        };
        let offset = params
            .get("offset")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        let limit = params
            .get("limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(50);
        let repo_clone = repo.clone();
        let head_clone = head_commit.clone();
        let res = tokio::task::spawn_blocking(move || {
            list_file_history(&repo_clone, &rel, Some(&head_clone), offset, limit)
        })
        .await;
        return match res {
            Ok(Ok(page)) => {
                let mut val = json!(page);
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("headCommit".into(), json!(head_commit));
                }
                json_response(StatusCode::OK, port, &val)
            }
            Ok(Err(e)) => json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e })),
            Err(e) => json_response(
                StatusCode::BAD_REQUEST,
                port,
                &json!({ "error": e.to_string() }),
            ),
        };
    }

    // `/api/git-history/diff`
    if pathname == "/api/git-history/diff" && method == Method::GET {
        return handle_git_history_diff(state, params).await;
    }

    // `/api/localisation-audit`
    if pathname == "/api/localisation-audit" && method == Method::GET {
        let requested = params.get("path").cloned().unwrap_or_default();
        let repo_clone = repo.clone();
        let pair_res = tokio::task::spawn_blocking(move || {
            read_audit_pair(&repo_clone, Path::new(&requested))
        })
        .await;
        let pair = match pair_res {
            Ok(Ok(p)) => p,
            Ok(Err(e)) => {
                return json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e }));
            }
            Err(e) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    port,
                    &json!({ "error": e.to_string() }),
                );
            }
        };
        let cache_key = audit_cache_key(&pair);
        if let Some(cached) = state
            .diff_cache
            .get_async("localisation-audit", &cache_key)
            .await
        {
            return json_response(StatusCode::OK, port, &cached);
        }
        let report_res = tokio::task::spawn_blocking(move || audit_pair(&pair)).await;
        let Ok(report) = report_res else {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                port,
                &json!({ "error": "Audit task failed" }),
            );
        };
        let payload = json!(report);
        let _ = state
            .diff_cache
            .set("localisation-audit", &cache_key, &payload)
            .await;
        return json_response(StatusCode::OK, port, &payload);
    }

    // `/api/key-replacements/preview` and `/api/key-replacements/apply`
    if pathname == "/api/key-replacements/preview" && method == Method::POST {
        let parsed = match read_json_body(
            body,
            MAX_KEY_REPLACEMENT_REQUEST_BYTES,
            "Общий размер запроса замены превышает 1 МиБ.",
        )
        .await
        {
            Ok(v) => v,
            Err(e) => return json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e })),
        };
        let lang = match parse_replacement_lang(parsed.get("language")) {
            Ok(v) => v,
            Err(e) => return json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e })),
        };
        let mode = match parse_replacement_mode(parsed.get("mode")) {
            Ok(v) => v,
            Err(e) => return json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e })),
        };
        if let Err(e) = state.backend.assert_canonical_git_head().await {
            return json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e }));
        }
        let repo_snap_before = repo.clone();
        let snap_before = match tokio::task::spawn_blocking(move || {
            crate::repo_sync::repository_snapshot(&repo_snap_before)
        })
        .await
        {
            Ok(Ok(snap)) => snap,
            Ok(Err(e)) => {
                return json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e }));
            }
            Err(e) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    port,
                    &json!({ "error": e.to_string() }),
                );
            }
        };
        let input = parsed
            .get("input")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let repo_clone = repo.clone();
        let res = tokio::task::spawn_blocking(move || -> Result<_, String> {
            let mut preview = preview_key_replacements(&repo_clone, &input, lang, mode)?;
            let snap_after = crate::repo_sync::repository_snapshot(&repo_clone)?;
            if snap_after.branch != snap_before.branch || snap_after.head != snap_before.head {
                return Err(
                    "Текущая Git-ветка или коммит изменились во время предпросмотра.".to_owned(),
                );
            }
            for file in &mut preview.files {
                file.hash =
                    bind_preview_file_hash(&snap_after.branch, &snap_after.head, &file.hash);
            }
            Ok(preview)
        })
        .await;
        return match res {
            Ok(Ok(preview)) => json_response(StatusCode::OK, port, &json!(preview)),
            Ok(Err(e)) => json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e })),
            Err(e) => json_response(
                StatusCode::BAD_REQUEST,
                port,
                &json!({ "error": e.to_string() }),
            ),
        };
    }

    if pathname == "/api/key-replacements/apply" && method == Method::POST {
        // Pin session revision upon accepting the request so an account switch while
        // reading the body or waiting on CheckoutGate cannot run account A's apply as account B.
        let verified_session_rev = state.backend.session_revision();
        let parsed = match read_json_body(
            body,
            MAX_KEY_REPLACEMENT_REQUEST_BYTES,
            "Общий размер запроса замены превышает 1 МиБ.",
        )
        .await
        {
            Ok(v) => v,
            Err(e) => return json_response(StatusCode::CONFLICT, port, &json!({ "error": e })),
        };
        if state.closing.load(Ordering::Acquire) {
            return status_only(StatusCode::SERVICE_UNAVAILABLE);
        }
        let lang = match parse_replacement_lang(parsed.get("language")) {
            Ok(v) => v,
            Err(e) => return json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e })),
        };
        let mode = match parse_replacement_mode(parsed.get("mode")) {
            Ok(v) => v,
            Err(e) => return json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e })),
        };
        // Serialize batch disk replacements with `RepositorySyncService` so no
        // Git fast-forward can advance HEAD between `assert_canonical_git_head`
        // and the final file rename / rollback.
        let sync_write_guard = match &state.repo_sync {
            Some(sync) => sync.acquire_write_guard().await,
            None => state.checkout_gate.batch_write().await,
        };
        let Some(sync_write_guard) = sync_write_guard else {
            return status_only(StatusCode::SERVICE_UNAVAILABLE);
        };
        if state.closing.load(Ordering::Acquire) {
            return status_only(StatusCode::SERVICE_UNAVAILABLE);
        }
        if state.backend.review_access_denied()
            || state.backend.session_revision() != verified_session_rev
        {
            return json_response(
                StatusCode::UNAUTHORIZED,
                port,
                &json!({ "error": "Сессия Hub изменилась; повторите операцию." }),
            );
        }
        let Some(roles) = state.backend.actor_roles() else {
            return json_response(
                StatusCode::UNAUTHORIZED,
                port,
                &json!({ "error": "Требуется подтверждённая сессия Hub." }),
            );
        };
        let canonical_head = match state.backend.assert_canonical_git_head().await {
            Ok(head) => head,
            Err(e) => return json_response(StatusCode::CONFLICT, port, &json!({ "error": e })),
        };
        if state.backend.review_access_denied()
            || state.backend.session_revision() != verified_session_rev
        {
            return json_response(
                StatusCode::UNAUTHORIZED,
                port,
                &json!({ "error": "Сессия Hub изменилась; повторите операцию." }),
            );
        }
        let repo_for_snap = repo.clone();
        let verified_snapshot = match tokio::task::spawn_blocking(move || {
            crate::repo_sync::repository_snapshot(&repo_for_snap)
        })
        .await
        {
            Ok(Ok(snap)) => snap,
            Ok(Err(e)) => {
                return json_response(StatusCode::CONFLICT, port, &json!({ "error": e }));
            }
            Err(e) => {
                return json_response(
                    StatusCode::CONFLICT,
                    port,
                    &json!({ "error": e.to_string() }),
                );
            }
        };
        if let Some(sha) = canonical_head
            && verified_snapshot.head != sha
        {
            return json_response(
                StatusCode::CONFLICT,
                port,
                &json!({ "error": "Текущий Git-коммит изменился во время проверки." }),
            );
        }
        if let Some(active_ws) = state.backend.active_workspace()
            && verified_snapshot.branch != active_ws
        {
            return json_response(
                StatusCode::CONFLICT,
                port,
                &json!({ "error": "Текущая Git-ветка изменилась во время проверки." }),
            );
        }
        let verified_head = verified_snapshot.head;
        let verified_branch = verified_snapshot.branch;
        let input = parsed
            .get("input")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let expected_files: Vec<ExpectedFileHash> = parsed
            .get("files")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let repo_clone = repo.clone();
        let commit_state = Arc::clone(state);
        let branch_for_commit = verified_branch.clone();
        let branch_for_bind = verified_branch.clone();
        let head_for_bind = verified_head.clone();
        let res = tokio::task::spawn_blocking(move || {
            let _sync_write_guard = sync_write_guard;
            let repo_for_check = repo_clone.clone();
            apply_key_replacements_bound(
                &repo_clone,
                &roles,
                &input,
                &expected_files,
                lang,
                mode,
                Some((&branch_for_bind, &head_for_bind)),
                move |_canonical_rel| {
                    let current = crate::repo_sync::repository_snapshot(&repo_for_check)?;
                    if current.branch != verified_branch || current.head != verified_head {
                        return Err(
                            "Текущая Git-ветка или коммит изменились во время применения замен."
                                .into(),
                        );
                    }
                    Ok(())
                },
                move |actual_rel| {
                    if commit_state.closing.load(Ordering::Acquire) {
                        return Err("Desktop Agent останавливается.".into());
                    }
                    let backend = &commit_state.backend;
                    if backend.review_access_denied()
                        || backend.session_revision() != verified_session_rev
                    {
                        return Err(
                            "Сессия Hub была завершена или изменена перед записью файла.".into(),
                        );
                    }
                    if let Some(active_ws) = backend.active_workspace()
                        && active_ws != branch_for_commit
                    {
                        return Err("Текущая Git-ветка изменилась перед записью файла.".into());
                    }
                    let live_roles = backend
                        .actor_roles()
                        .ok_or_else(|| "Требуется подтверждённая сессия Hub.".to_owned())?;
                    require_document_edit(Some(&live_roles), actual_rel)?;
                    Ok(())
                },
            )
        })
        .await;
        return match res {
            Ok(Ok(applied)) => json_response(StatusCode::OK, port, &json!(applied)),
            Ok(Err(e)) => json_response(StatusCode::CONFLICT, port, &json!({ "error": e })),
            Err(e) => json_response(
                StatusCode::CONFLICT,
                port,
                &json!({ "error": e.to_string() }),
            ),
        };
    }

    // `/api/english-original` and `/api/english-open`
    if pathname == "/api/english-original" && method == Method::GET {
        let key = params.get("key").cloned().unwrap_or_default();
        let ticket = params.get("ticket").cloned().unwrap_or_default();
        return match state
            .backend
            .english_original(repo.clone(), key, ticket)
            .await
        {
            Ok(payload) => json_response(StatusCode::OK, port, &json!(payload)),
            Err(e) => json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e })),
        };
    }

    if pathname == "/api/english-open" && method == Method::POST {
        let parsed = match read_json_body(body, 64 * 1024, "Request body is too large").await {
            Ok(v) => v,
            Err(e) => return json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e })),
        };
        let key = parsed
            .get("key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let ticket = parsed
            .get("ticket")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let pair = parsed
            .get("pair")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let payload = match state
            .backend
            .english_original(repo.clone(), key, ticket)
            .await
        {
            Ok(p) => p,
            Err(e) => return json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e })),
        };
        let Some(first) = payload.matches.first() else {
            return json_response(
                StatusCode::BAD_REQUEST,
                port,
                &json!({ "error": "В английской локализации этот ключ не найден." }),
            );
        };
        let Some(host_exe) = &state.options.review_host_exe else {
            return json_response(
                StatusCode::BAD_REQUEST,
                port,
                &json!({ "error": "EaWReview.exe is missing" }),
            );
        };
        let abs = repo.join(&first.file);
        let origin = format!("http://127.0.0.1:{port}");
        let mut fragment = vec![
            ("token".into(), state.token.clone()),
            ("path".into(), abs.to_string_lossy().into_owned()),
            ("readOnly".into(), "english".into()),
            ("commit".into(), payload.commit.clone()),
            ("line".into(), first.line.to_string()),
        ];
        if !pair.is_empty() {
            fragment.push(("pair".into(), pair));
        }
        return match state.host_launcher.open(host_exe, &origin, &fragment).await {
            Ok(()) => json_response(
                StatusCode::OK,
                port,
                &json!({ "file": first.file, "line": first.line }),
            ),
            Err(e) => json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e })),
        };
    }

    // Remote Hub proxy routes: `/api/deleted-branches*`, `/api/spelling/*`, `/api/training`, `/api/events`
    if method == Method::GET
        && matches!(
            pathname,
            "/api/deleted-branches" | "/api/deleted-branches/document"
        )
    {
        let route = match url.query() {
            Some(q) => format!("{pathname}?{q}"),
            None => pathname.to_owned(),
        };
        return match state.backend.auth_request(route, Method::GET, None).await {
            Ok(payload) => json_response(StatusCode::OK, port, &payload),
            Err(e) => json_response(StatusCode::BAD_GATEWAY, port, &json!({ "error": e })),
        };
    }

    if pathname.starts_with("/api/spelling/") {
        if !matches!(method, Method::GET | Method::PUT) {
            return status_only(StatusCode::METHOD_NOT_ALLOWED);
        }
        let body_str = if method == Method::PUT {
            match read_json_body(body, 128 * 1024, "Request body is too large").await {
                Ok(v) => Some(v.to_string()),
                Err(e) => {
                    return json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e }));
                }
            }
        } else {
            None
        };
        return match state
            .backend
            .auth_request_for_revision(request_session_rev, pathname.to_owned(), method, body_str)
            .await
        {
            Ok(payload) => json_response(StatusCode::OK, port, &payload),
            Err(e) if e == "Сессия Hub изменилась." => {
                json_response(StatusCode::UNAUTHORIZED, port, &json!({ "error": e }))
            }
            Err(e) => json_response(StatusCode::BAD_GATEWAY, port, &json!({ "error": e })),
        };
    }

    if pathname == "/api/training" && method == Method::PUT {
        let parsed = match read_json_body(body, 64 * 1024, "Request body is too large").await {
            Ok(v) => v,
            Err(e) => return json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e })),
        };
        return match state
            .backend
            .auth_request_for_revision(
                request_session_rev,
                "/api/auth/training".into(),
                Method::PUT,
                Some(parsed.to_string()),
            )
            .await
        {
            Ok(payload) => {
                if state.backend.session_revision() == request_session_rev
                    && let Some(user) = payload.get("user")
                {
                    state.backend.update_identity(user.clone());
                }
                json_response(StatusCode::OK, port, &payload)
            }
            Err(e) if e == "Сессия Hub изменилась." => {
                json_response(StatusCode::UNAUTHORIZED, port, &json!({ "error": e }))
            }
            Err(e) => json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e })),
        };
    }

    if pathname == "/api/events" && method == Method::GET {
        let after = params.get("after").map(String::as_str).unwrap_or("0");
        let encoded = url::form_urlencoded::byte_serialize(after.as_bytes()).collect::<String>();
        let route = format!("/api/events?after={encoded}&limit=500");
        return match state.backend.auth_request(route, Method::GET, None).await {
            Ok(payload) => json_response(StatusCode::OK, port, &payload),
            Err(e) => json_response(StatusCode::BAD_GATEWAY, port, &json!({ "error": e })),
        };
    }

    // `/api/tickets*`
    if pathname.starts_with("/api/tickets") {
        return handle_ticket_route(
            state,
            method,
            pathname,
            url,
            params,
            body,
            request_session_rev,
        )
        .await;
    }

    status_only(StatusCode::NOT_FOUND)
}

async fn handle_bootstrap(state: &ReviewServerState, params: &HashMap<String, String>) -> Response {
    let port = state.port;
    let repo = &state.options.repo;
    let requested = params.get("path").map(String::as_str).unwrap_or("");
    let english_readonly = params.get("readonly").map(String::as_str) == Some("english");
    let commit = params
        .get("commit")
        .map(String::as_str)
        .filter(|s| !s.is_empty());
    let ticket_id = params.get("ticket").map(String::as_str).unwrap_or("");
    let workspace_flag = params.get("workspace").map(String::as_str) == Some("1");

    let abs = repo.join(requested);
    let relative = match normalise_tracked_path(repo, &abs) {
        Ok(r) => r,
        Err(e) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                port,
                &json!({ "error": e.to_string() }),
            );
        }
    };
    if english_readonly && !eaw_core::permissions::is_english_document(&relative) {
        return json_response(
            StatusCode::BAD_REQUEST,
            port,
            &json!({ "error": "English file is outside the supported English localisation folders" }),
        );
    }

    let ticket_bootstrap = if !english_readonly && !ticket_id.is_empty() {
        match state
            .backend
            .ticket_bootstrap(ticket_id.to_owned(), relative.clone())
            .await
        {
            Ok(tb) => tb,
            Err(e) => return json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e })),
        }
    } else {
        None
    };

    let text: String = if english_readonly && let Some(sha) = commit {
        if !is_valid_commit_sha(sha) {
            return json_response(
                StatusCode::BAD_REQUEST,
                port,
                &json!({ "error": "Invalid English commit" }),
            );
        }
        let repo_clone = repo.clone();
        let spec = format!("{sha}:{relative}");
        let shown = tokio::task::spawn_blocking(move || {
            run_git_sync_bounded(
                &["show", &spec],
                &repo_clone,
                MAX_TRACKED_TEXT_BYTES as usize,
            )
        })
        .await;
        match shown {
            Ok(Ok(out)) if out.status == 0 => without_utf8_bom(&out.stdout).to_owned(),
            _ => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    port,
                    &json!({ "error": "English file is unavailable in the selected commit" }),
                );
            }
        }
    } else if let Some(tb_text) = ticket_bootstrap
        .as_ref()
        .and_then(|v| v.get("text"))
        .and_then(Value::as_str)
    {
        tb_text.to_owned()
    } else {
        let repo_clone = repo.clone();
        let abs_clone = abs.clone();
        match tokio::task::spawn_blocking(move || read_tracked_text_file(&repo_clone, &abs_clone))
            .await
        {
            Ok(Ok(raw)) => without_utf8_bom(&raw).to_owned(),
            Ok(Err(e)) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    port,
                    &json!({ "error": e.to_string() }),
                );
            }
            Err(e) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    port,
                    &json!({ "error": e.to_string() }),
                );
            }
        }
    };

    let ticket_obj = ticket_bootstrap
        .as_ref()
        .and_then(|v| v.get("ticket"))
        .cloned()
        .unwrap_or(Value::Null);
    if !english_readonly && !workspace_flag {
        let ticket_str = ticket_obj
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let last = json!({
            "schema": 1,
            "path": abs.to_string_lossy(),
            "relativePath": relative,
            "ticket": ticket_str,
            "updatedAt": format_utc_iso(SystemTime::now()),
        });
        let _ = write_last_review(&state.options.state, &last);
    }

    json_response(
        StatusCode::OK,
        port,
        &json!({
            "path": abs.to_string_lossy(),
            "relativePath": relative,
            "workspace": state.workspace(),
            "ticket": ticket_obj,
            "user": state.options.user,
            "color": state.options.color,
            "readOnly": english_readonly,
            "textBase64": BASE64_STANDARD.encode(text.as_bytes()),
        }),
    )
}

async fn handle_git_history_diff(
    state: &ReviewServerState,
    params: &HashMap<String, String>,
) -> Response {
    let port = state.port;
    let repo = &state.options.repo;
    let requested = params.get("path").map(String::as_str).unwrap_or("");
    let abs = repo.join(requested);
    let relative = match normalise_tracked_path(repo, &abs) {
        Ok(r) => r,
        Err(e) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                port,
                &json!({ "error": e.to_string() }),
            );
        }
    };
    let from_commit = params
        .get("from")
        .or_else(|| params.get("commit"))
        .cloned()
        .unwrap_or_default();
    let to_commit = params
        .get("to")
        .cloned()
        .unwrap_or_else(|| "HEAD".to_owned());
    let from_path = params
        .get("fromPath")
        .or_else(|| params.get("historicalPath"))
        .cloned()
        .unwrap_or_else(|| relative.clone());
    let to_path = params
        .get("toPath")
        .cloned()
        .unwrap_or_else(|| relative.clone());
    let head_commit = match current_git_commit_async(repo).await {
        Ok(h) => h,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e })),
    };

    let selected_from = if from_commit == "HEAD" {
        head_commit.clone()
    } else {
        from_commit.clone()
    };
    let selected_to = if to_commit == "HEAD" {
        head_commit.clone()
    } else {
        to_commit.clone()
    };

    let cache_key = json!([
        repo.to_string_lossy(),
        head_commit,
        relative,
        from_commit,
        from_path,
        to_commit,
        to_path,
    ])
    .to_string();

    let payload = if let Some(cached) = state
        .diff_cache
        .get_async("git-history-diff", &cache_key)
        .await
    {
        cached
    } else {
        let repo_clone = repo.clone();
        let rel_clone = relative.clone();
        let res = tokio::task::spawn_blocking(move || {
            file_history_diff(
                &repo_clone,
                &rel_clone,
                &selected_from,
                Some(&from_path),
                Some(&selected_to),
                Some(&to_path),
            )
        })
        .await;
        match res {
            Ok(Ok(diff)) => {
                let val = json!(diff);
                let _ = state
                    .diff_cache
                    .set("git-history-diff", &cache_key, &val)
                    .await;
                val
            }
            Ok(Err(e)) => {
                return json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e }));
            }
            Err(e) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    port,
                    &json!({ "error": e.to_string() }),
                );
            }
        }
    };

    let mut out = payload.clone();
    if let Some(obj) = out.as_object_mut() {
        let base = obj
            .remove("baseText")
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        let head = obj
            .remove("headText")
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        obj.insert(
            "baseBase64".into(),
            json!(BASE64_STANDARD.encode(base.as_bytes())),
        );
        obj.insert(
            "headBase64".into(),
            json!(BASE64_STANDARD.encode(head.as_bytes())),
        );
    }
    json_response(StatusCode::OK, port, &out)
}

async fn handle_ticket_route(
    state: &ReviewServerState,
    method: Method,
    pathname: &str,
    url: &Url,
    params: &HashMap<String, String>,
    body: Body,
    request_session_rev: u64,
) -> Response {
    let port = state.port;
    if pathname == "/api/tickets/revision" && method == Method::GET {
        return match state
            .backend
            .auth_request("/api/tickets/revision".into(), Method::GET, None)
            .await
        {
            Ok(v) => json_response(StatusCode::OK, port, &v),
            Err(e) => json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e })),
        };
    }

    if pathname == "/api/tickets" {
        let outcome = if method == Method::POST {
            match read_json_body(body, 64 * 1024, "Request body is too large").await {
                Ok(mut v) => {
                    let base_commit = current_git_commit_async(&state.options.repo).await;
                    match base_commit {
                        Ok(sha) => {
                            if let Some(obj) = v.as_object_mut() {
                                obj.insert("baseBranch".into(), json!(state.workspace()));
                                obj.insert("baseCommit".into(), json!(sha));
                            }
                            state
                                .backend
                                .auth_request_for_revision(
                                    request_session_rev,
                                    "/api/tickets".into(),
                                    Method::POST,
                                    Some(v.to_string()),
                                )
                                .await
                        }
                        Err(e) => Err(e),
                    }
                }
                Err(e) => Err(e),
            }
        } else if method == Method::GET {
            let route = match url.query() {
                Some(q) => format!("/api/tickets?{q}"),
                None => "/api/tickets".into(),
            };
            state.backend.auth_request(route, Method::GET, None).await
        } else {
            return status_only(StatusCode::METHOD_NOT_ALLOWED);
        };
        return match outcome {
            Ok(v) => json_response(StatusCode::OK, port, &v),
            Err(e) if e == "Сессия Hub изменилась." => {
                json_response(StatusCode::UNAUTHORIZED, port, &json!({ "error": e }))
            }
            Err(e) => json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e })),
        };
    }

    let Some(rest) = pathname.strip_prefix("/api/tickets/") else {
        return status_only(StatusCode::NOT_FOUND);
    };
    let (id, action) = match rest.split_once('/') {
        Some((i, a)) => (i, Some(a)),
        None => (rest, None),
    };
    if !is_cli_uuid(id) {
        return status_only(StatusCode::NOT_FOUND);
    }

    let outcome: Result<Value, String> = match (action, method) {
        (Some("summary"), Method::GET) => {
            state
                .backend
                .ticket_workflow_action("summary".into(), id.into(), None)
                .await
        }
        (Some("diff"), Method::GET) => {
            let file = params.get("file").cloned().unwrap_or_default();
            state
                .backend
                .ticket_workflow_action("diff".into(), id.into(), Some(file))
                .await
        }
        (Some("apply"), Method::POST) => {
            state
                .backend
                .ticket_workflow_action("apply".into(), id.into(), None)
                .await
        }
        (Some("rebase"), Method::POST) => {
            state
                .backend
                .ticket_workflow_action("rebase".into(), id.into(), None)
                .await
        }
        (Some("archive"), Method::POST) => {
            state
                .backend
                .auth_request_for_revision(
                    request_session_rev,
                    format!("/api/tickets/{id}/archive"),
                    Method::POST,
                    Some("{}".into()),
                )
                .await
        }
        (Some("files"), Method::PUT) => {
            match read_json_body(body, 64 * 1024, "Request body is too large").await {
                Ok(v) => {
                    if state.backend.session_revision() != request_session_rev {
                        Err("Сессия Hub изменилась.".into())
                    } else {
                        let remaining: Vec<String> = v
                            .get("files")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .map(|s| s.replace('\\', "/"))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let mut withdraw =
                            WithdrawGuard(Some(state.backend.expect_ticket_removal(
                                id,
                                Some(&remaining),
                                "Ticket file removed",
                            )));
                        let res = state
                            .backend
                            .auth_request_for_revision(
                                request_session_rev,
                                format!("/api/tickets/{id}/files"),
                                Method::PUT,
                                Some(v.to_string()),
                            )
                            .await;
                        if res.is_ok() {
                            withdraw.disarm();
                        }
                        res
                    }
                }
                Err(e) => Err(e),
            }
        }
        (None, Method::DELETE) => {
            let mut withdraw = WithdrawGuard(Some(state.backend.expect_ticket_removal(
                id,
                None,
                "Ticket deleted",
            )));
            let res = state
                .backend
                .auth_request_for_revision(
                    request_session_rev,
                    format!("/api/tickets/{id}"),
                    Method::DELETE,
                    None,
                )
                .await;
            if res.is_ok() {
                withdraw.disarm();
            }
            res
        }
        (None, Method::PATCH) => {
            match read_json_body(body, 64 * 1024, "Request body is too large").await {
                Ok(v) => {
                    state
                        .backend
                        .auth_request_for_revision(
                            request_session_rev,
                            format!("/api/tickets/{id}"),
                            Method::PATCH,
                            Some(v.to_string()),
                        )
                        .await
                }
                Err(e) => Err(e),
            }
        }
        (None, Method::GET) => {
            state
                .backend
                .auth_request(format!("/api/tickets/{id}"), Method::GET, None)
                .await
        }
        _ => return status_only(StatusCode::NOT_FOUND),
    };

    match outcome {
        Ok(v) => json_response(StatusCode::OK, port, &v),
        Err(e) if e == "Сессия Hub изменилась." => {
            json_response(StatusCode::UNAUTHORIZED, port, &json!({ "error": e }))
        }
        Err(e) => json_response(StatusCode::BAD_REQUEST, port, &json!({ "error": e })),
    }
}

fn parse_replacement_lang(raw: Option<&Value>) -> Result<ReplacementLanguage, String> {
    match raw {
        None | Some(Value::Null) => Ok(ReplacementLanguage::Russian),
        Some(Value::String(s)) if s == "russian" => Ok(ReplacementLanguage::Russian),
        Some(Value::String(s)) if s == "english" => Ok(ReplacementLanguage::English),
        _ => Err("Неподдерживаемый язык пакетной замены.".into()),
    }
}

fn parse_replacement_mode(raw: Option<&Value>) -> Result<ReplacementMode, String> {
    match raw {
        None | Some(Value::Null) => Ok(ReplacementMode::Classic),
        Some(Value::String(s)) if s == "classic" => Ok(ReplacementMode::Classic),
        Some(Value::String(s)) if s == "language-filtered" => Ok(ReplacementMode::LanguageFiltered),
        _ => Err("Неподдерживаемый режим пакетной замены.".into()),
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ListedLocalisationFile {
    path: String,
    relative_path: String,
}

fn list_localisation_files(repo: &Path) -> std::io::Result<Vec<ListedLocalisationFile>> {
    let loc_dir = repo.join("localisation");
    if !loc_dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut stack = vec![(loc_dir, 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > 32 || out.len() >= MAX_STATIC_LIST_FILES {
            break;
        }
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let ftype = entry.file_type()?;
            if ftype.is_symlink() {
                continue;
            }
            let abs = entry.path();
            if ftype.is_dir() {
                stack.push((abs, depth + 1));
            } else if ftype.is_file() {
                let lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if (lower.ends_with(".yml") || lower.ends_with(".yaml"))
                    && let Ok(rel) = normalise_tracked_path(repo, &abs)
                {
                    out.push(ListedLocalisationFile {
                        path: abs.to_string_lossy().into_owned(),
                        relative_path: rel,
                    });
                }
            }
            if out.len() >= MAX_STATIC_LIST_FILES {
                break;
            }
        }
    }
    out.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    Ok(out)
}

fn valid_session_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

struct WithdrawGuard(Option<Box<dyn FnOnce() + Send>>);

impl WithdrawGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for WithdrawGuard {
    fn drop(&mut self) {
        if let Some(cb) = self.0.take() {
            cb();
        }
    }
}

struct ActiveWsGuard {
    state: Arc<ReviewServerState>,
    ws_id: u64,
}

impl ActiveWsGuard {
    fn enter(state: &Arc<ReviewServerState>, ws_id: u64) -> Self {
        state.active_ws.fetch_add(1, Ordering::AcqRel);
        Self {
            state: Arc::clone(state),
            ws_id,
        }
    }
}

impl Drop for ActiveWsGuard {
    fn drop(&mut self) {
        if let Ok(mut tasks) = self.state.ws_tasks.lock() {
            tasks.remove(&self.ws_id);
        }
        if self.state.active_ws.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.state.ws_drained.notify_waiters();
        }
    }
}

struct ActiveWsTaskGuard {
    state: Arc<ReviewServerState>,
}

impl ActiveWsTaskGuard {
    fn enter(state: &Arc<ReviewServerState>) -> Self {
        state.active_ws.fetch_add(1, Ordering::AcqRel);
        Self {
            state: Arc::clone(state),
        }
    }
}

impl Drop for ActiveWsTaskGuard {
    fn drop(&mut self) {
        if self.state.active_ws.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.state.ws_drained.notify_waiters();
        }
    }
}

struct WriterGuard(Option<tokio::task::JoinHandle<()>>);

impl Drop for WriterGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

struct MuxChannel {
    instance_id: u64,
    tx: mpsc::Sender<Value>,
    forwarder: tokio::task::JoinHandle<()>,
    sleep_task: Option<tokio::task::JoinHandle<()>>,
    active_sleep_id: Option<u64>,
    epoch: u64,
}

impl MuxChannel {
    /// Cancels any in-flight sleep preparation and returns `true` if a pending
    /// sleep attempt was active (so the caller can send `reviewSessionSleepDenied`).
    fn cancel_sleep(&mut self) -> bool {
        let had_sleep = self.active_sleep_id.take().is_some();
        if let Some(task) = self.sleep_task.take() {
            task.abort();
        }
        had_sleep
    }
}

impl Drop for MuxChannel {
    fn drop(&mut self) {
        self.cancel_sleep();
        self.forwarder.abort();
    }
}

struct SleepOutcome {
    session_id: String,
    instance_id: u64,
    epoch: u64,
    sleep_id: u64,
    allowed: bool,
}

enum MuxStep {
    Continue,
    Invalid,
    Backpressure,
    AccessLost,
}

enum ControlSendOutcome {
    Sent,
    Backpressure,
    AccessLost,
}

async fn send_control_frame(
    out_tx: &mpsc::Sender<Value>,
    msg: Value,
    access_rx: &mut watch::Receiver<u64>,
    initial_epoch: u64,
) -> ControlSendOutcome {
    tokio::select! {
        biased;
        _ = wait_access_lost(access_rx, initial_epoch) => ControlSendOutcome::AccessLost,
        res = tokio::time::timeout(WS_SEND_TIMEOUT, out_tx.send(msg)) => {
            if matches!(res, Ok(Ok(()))) {
                ControlSendOutcome::Sent
            } else {
                ControlSendOutcome::Backpressure
            }
        }
    }
}

async fn wait_access_lost(access_rx: &mut watch::Receiver<u64>, initial_epoch: u64) {
    loop {
        if *access_rx.borrow() != initial_epoch {
            return;
        }
        if access_rx.changed().await.is_err() {
            return;
        }
    }
}

async fn handle_review_ws(mut socket: WebSocket, state: Arc<ReviewServerState>, multiplex: bool) {
    // Subscribe BEFORE checking `closing` and `review_access_denied()` so an
    // access-loss or shutdown signal fired concurrently can never be missed.
    let mut access_rx = state.access_epoch_tx.subscribe();
    let initial_epoch = *access_rx.borrow();
    if state.closing.load(Ordering::Acquire) || state.backend.review_access_denied() {
        let _ = tokio::time::timeout(
            WS_CLOSE_DRAIN_TIMEOUT,
            socket.send(WsMessage::Close(Some(CloseFrame {
                code: REVIEW_SESSION_CLOSED,
                reason: "Hub session ended".into(),
            }))),
        )
        .await;
        return;
    }

    let (out_tx, mut out_rx) = mpsc::channel::<Value>(WS_OUTBOUND_CAPACITY);
    let (stop_tx, mut stop_rx) = oneshot::channel::<Option<(u16, &'static str)>>();
    let (mux_dropped_tx, mut mux_dropped_rx) = mpsc::channel::<String>(32);
    let (sleep_done_tx, mut sleep_done_rx) = mpsc::channel::<SleepOutcome>(32);
    let (mut ws_sink, mut ws_stream) = socket.split();

    let writer_active_guard = ActiveWsTaskGuard::enter(&state);
    let mut writer_guard = WriterGuard(Some(tokio::spawn(async move {
        let _writer_guard = writer_active_guard;
        let close_code = loop {
            tokio::select! {
                biased;
                stop = &mut stop_rx => {
                    break stop.ok().flatten();
                }
                msg = out_rx.recv() => {
                    let Some(msg) = msg else {
                        break None;
                    };
                    if let Ok(text) = serde_json::to_string(&msg) {
                        let send_fut = ws_sink.send(WsMessage::Text(text.into()));
                        tokio::select! {
                            biased;
                            stop = &mut stop_rx => {
                                break stop.ok().flatten();
                            }
                            res = tokio::time::timeout(WS_SEND_TIMEOUT, send_fut) => {
                                if !matches!(res, Ok(Ok(()))) {
                                    break None;
                                }
                            }
                        }
                    }
                }
            }
        };
        if let Some((code, reason)) = close_code {
            let _ = tokio::time::timeout(
                WS_CLOSE_DRAIN_TIMEOUT,
                ws_sink.send(WsMessage::Close(Some(CloseFrame {
                    code,
                    reason: reason.into(),
                }))),
            )
            .await;
        }
    })));

    let (stall_tx, mut stall_rx) = watch::channel(false);
    let mut mux_sessions: HashMap<String, MuxChannel> = HashMap::new();
    if !multiplex {
        state
            .backend
            .register_review_client_abort(&out_tx, stall_tx.clone());
        state.backend.on_review_client_connected(&out_tx);
    }
    let mut active_session = String::new();
    let mut next_channel_instance: u64 = 1;
    let mut next_sleep_id: u64 = 1;
    let mut close_code: Option<(u16, &'static str)> = None;

    loop {
        tokio::select! {
            biased;
            _ = wait_access_lost(&mut access_rx, initial_epoch) => {
                close_code = Some((REVIEW_SESSION_CLOSED, "Hub session ended"));
                break;
            }
            changed = stall_rx.changed() => {
                if changed.is_ok() && *stall_rx.borrow() {
                    close_code = Some((1011, "Outbound queue stalled"));
                    break;
                }
            }
            _ = out_tx.closed() => {
                break;
            }
            Some(dropped_id) = mux_dropped_rx.recv() => {
                if mux_sessions.contains_key(&dropped_id) {
                    close_code = Some((1011, "Outbound queue stalled"));
                    break;
                }
            }
            Some(outcome) = sleep_done_rx.recv() => {
                let Some(ch) = mux_sessions.get_mut(&outcome.session_id) else {
                    continue;
                };
                if ch.instance_id != outcome.instance_id
                    || ch.epoch != outcome.epoch
                    || ch.active_sleep_id != Some(outcome.sleep_id)
                {
                    continue;
                }
                ch.sleep_task = None;
                ch.active_sleep_id = None;
                let still_inactive = active_session.as_str() != outcome.session_id;
                let frame = if outcome.allowed && still_inactive {
                    mux_sessions.remove(&outcome.session_id);
                    json!({
                        "type": "reviewSessionClosed",
                        "sessionId": outcome.session_id,
                        "reason": "sleep"
                    })
                } else {
                    json!({
                        "type": "reviewSessionSleepDenied",
                        "sessionId": outcome.session_id
                    })
                };
                match send_control_frame(&out_tx, frame, &mut access_rx, initial_epoch).await {
                    ControlSendOutcome::Sent => {}
                    ControlSendOutcome::Backpressure => {
                        close_code = Some((1011, "Outbound queue stalled"));
                        break;
                    }
                    ControlSendOutcome::AccessLost => {
                        close_code = Some((REVIEW_SESSION_CLOSED, "Hub session ended"));
                        break;
                    }
                }
            }
            frame = ws_stream.next() => {
                let Some(frame) = frame else {
                    break;
                };
                let Ok(msg) = frame else {
                    break;
                };
                match msg {
                    WsMessage::Text(text) => {
                        if text.len() > LOCAL_REVIEW_WS_MAX_MESSAGE_BYTES {
                            close_code = Some((1009, "Message too large"));
                            break;
                        }
                        if multiplex {
                            match handle_multiplex_frame(
                                &text,
                                &state,
                                &out_tx,
                                &stall_tx,
                                &mux_dropped_tx,
                                &sleep_done_tx,
                                &mut mux_sessions,
                                &mut active_session,
                                &mut next_channel_instance,
                                &mut next_sleep_id,
                                &mut access_rx,
                                initial_epoch,
                            )
                            .await
                            {
                                MuxStep::Continue => {}
                                MuxStep::Invalid => {
                                    close_code = Some((1008, "Invalid workspace command"));
                                    break;
                                }
                                MuxStep::Backpressure => {
                                    close_code = Some((1011, "Outbound queue stalled"));
                                    break;
                                }
                                MuxStep::AccessLost => {
                                    close_code = Some((REVIEW_SESSION_CLOSED, "Hub session ended"));
                                    break;
                                }
                            }
                        } else {
                            let Ok(raw_val) = serde_json::from_str::<Value>(&text) else {
                                let _ = out_tx.try_send(json!({
                                    "type": "error",
                                    "message": "Некорректная команда Review-клиента."
                                }));
                                close_code = Some((1008, "Invalid command"));
                                break;
                            };
                            if validate_client_message(&raw_val).is_err() {
                                let _ = out_tx.try_send(json!({
                                    "type": "error",
                                    "message": "Некорректная команда Review-клиента."
                                }));
                                close_code = Some((1008, "Invalid command"));
                                break;
                            }
                            state.backend.on_review_client_message(None, raw_val, &out_tx);
                        }
                    }
                    WsMessage::Binary(_) => {
                        close_code = Some((1008, "Invalid command"));
                        break;
                    }
                    WsMessage::Close(_) => break,
                    WsMessage::Ping(_) | WsMessage::Pong(_) => {}
                }
            }
        }
    }

    if !active_session.is_empty() {
        state.backend.on_review_session_deactivate(&active_session);
    }
    mux_sessions.clear();
    let _ = stop_tx.send(close_code);
    drop(out_tx);
    // Keep `writer` inside `writer_guard` while awaiting so cancelling
    // `handle_review_ws` mid-wait still aborts `writer` via `WriterGuard::drop`.
    if let Some(writer) = writer_guard.0.as_mut() {
        if tokio::time::timeout(WS_CLOSE_DRAIN_TIMEOUT * 2, writer)
            .await
            .is_ok()
        {
            writer_guard.0 = None;
        } else if let Some(w) = writer_guard.0.take() {
            w.abort();
            let _ = w.await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_multiplex_frame(
    text: &str,
    state: &Arc<ReviewServerState>,
    out_tx: &mpsc::Sender<Value>,
    stall_tx: &watch::Sender<bool>,
    mux_dropped_tx: &mpsc::Sender<String>,
    sleep_done_tx: &mpsc::Sender<SleepOutcome>,
    sessions: &mut HashMap<String, MuxChannel>,
    active: &mut String,
    next_channel_instance: &mut u64,
    next_sleep_id: &mut u64,
    access_rx: &mut watch::Receiver<u64>,
    initial_epoch: u64,
) -> MuxStep {
    let Ok(frame) = serde_json::from_str::<Value>(text) else {
        return MuxStep::Invalid;
    };
    if frame.get("type").and_then(Value::as_str) != Some("reviewSession") {
        return MuxStep::Invalid;
    }
    let Some(id) = frame
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|s| valid_session_id(s))
    else {
        return MuxStep::Invalid;
    };
    let Some(op) = frame.get("operation").and_then(Value::as_str) else {
        return MuxStep::Invalid;
    };

    match op {
        "select" => {
            if active.as_str() != id {
                if !active.is_empty() {
                    state.backend.on_review_session_deactivate(active);
                }
                *active = id.to_owned();
                let mut cancelled_sleep = false;
                if let Some(ch) = sessions.get_mut(id) {
                    cancelled_sleep = ch.cancel_sleep();
                    ch.epoch = ch.epoch.wrapping_add(1);
                }
                if cancelled_sleep {
                    return match send_control_frame(
                        out_tx,
                        json!({
                            "type": "reviewSessionSleepDenied",
                            "sessionId": id
                        }),
                        access_rx,
                        initial_epoch,
                    )
                    .await
                    {
                        ControlSendOutcome::Sent => MuxStep::Continue,
                        ControlSendOutcome::Backpressure => MuxStep::Backpressure,
                        ControlSendOutcome::AccessLost => MuxStep::AccessLost,
                    };
                }
            }
            MuxStep::Continue
        }
        "open" => {
            if sessions.contains_key(id) {
                return MuxStep::Continue;
            }
            if sessions.len() >= MAX_MULTIPLEX_CHANNELS {
                return match send_control_frame(
                    out_tx,
                    json!({
                        "type": "reviewSessionClosed",
                        "sessionId": id,
                        "reason": "limit"
                    }),
                    access_rx,
                    initial_epoch,
                )
                .await
                {
                    ControlSendOutcome::Sent => MuxStep::Continue,
                    ControlSendOutcome::Backpressure => MuxStep::Backpressure,
                    ControlSendOutcome::AccessLost => MuxStep::AccessLost,
                };
            }
            let (ch_tx, mut ch_rx) = mpsc::channel::<Value>(WS_MUX_CHANNEL_CAPACITY);
            let out_clone = out_tx.clone();
            let dropped_clone = mux_dropped_tx.clone();
            let id_owned = id.to_owned();
            let forwarder = tokio::spawn(async move {
                while let Some(msg) = ch_rx.recv().await {
                    let wrapped = json!({
                        "type": "reviewSessionMessage",
                        "sessionId": id_owned,
                        "message": msg
                    });
                    if !matches!(
                        tokio::time::timeout(WS_SEND_TIMEOUT, out_clone.send(wrapped)).await,
                        Ok(Ok(()))
                    ) {
                        let _ = dropped_clone.try_send(id_owned);
                        break;
                    }
                }
            });
            let instance_id = *next_channel_instance;
            *next_channel_instance = next_channel_instance.wrapping_add(1);
            sessions.insert(
                id.to_owned(),
                MuxChannel {
                    instance_id,
                    tx: ch_tx,
                    forwarder,
                    sleep_task: None,
                    active_sleep_id: None,
                    epoch: 1,
                },
            );
            match send_control_frame(
                out_tx,
                json!({ "type": "reviewSessionOpened", "sessionId": id }),
                access_rx,
                initial_epoch,
            )
            .await
            {
                ControlSendOutcome::Sent => {
                    if let Some(channel) = sessions.get(id) {
                        state
                            .backend
                            .register_review_client_abort(&channel.tx, stall_tx.clone());
                        state.backend.on_review_client_connected(&channel.tx);
                    }
                    MuxStep::Continue
                }
                ControlSendOutcome::Backpressure => {
                    sessions.remove(id);
                    MuxStep::Backpressure
                }
                ControlSendOutcome::AccessLost => {
                    sessions.remove(id);
                    MuxStep::AccessLost
                }
            }
        }
        "close" => {
            if active.as_str() == id {
                state.backend.on_review_session_deactivate(id);
                active.clear();
            }
            if sessions.remove(id).is_some() {
                return match send_control_frame(
                    out_tx,
                    json!({
                        "type": "reviewSessionClosed",
                        "sessionId": id,
                        "reason": "closed"
                    }),
                    access_rx,
                    initial_epoch,
                )
                .await
                {
                    ControlSendOutcome::Sent => MuxStep::Continue,
                    ControlSendOutcome::Backpressure => MuxStep::Backpressure,
                    ControlSendOutcome::AccessLost => MuxStep::AccessLost,
                };
            }
            MuxStep::Continue
        }
        "message" => {
            let Some(ch) = sessions.get_mut(id) else {
                return MuxStep::Continue;
            };
            let msg = frame.get("message").cloned().unwrap_or(Value::Null);
            let msg_type = msg.get("type").and_then(Value::as_str).unwrap_or("");
            if validate_client_message(&msg).is_err() {
                return MuxStep::Invalid;
            }
            // Invalidate any in-flight sleep attempt BEFORE filtering inactive
            // `activate`/`cursor` messages (matches JS `review-multiplexer.mjs`).
            let cancelled_sleep = ch.cancel_sleep();
            ch.epoch = ch.epoch.wrapping_add(1);
            let ch_tx = ch.tx.clone();
            if id == active.as_str() || !matches!(msg_type, "activate" | "cursor") {
                state
                    .backend
                    .on_review_client_message(Some(id), msg, &ch_tx);
            }
            if cancelled_sleep {
                return match send_control_frame(
                    out_tx,
                    json!({
                        "type": "reviewSessionSleepDenied",
                        "sessionId": id
                    }),
                    access_rx,
                    initial_epoch,
                )
                .await
                {
                    ControlSendOutcome::Sent => MuxStep::Continue,
                    ControlSendOutcome::Backpressure => MuxStep::Backpressure,
                    ControlSendOutcome::AccessLost => MuxStep::AccessLost,
                };
            }
            MuxStep::Continue
        }
        "sleep" => {
            let Some(ch) = sessions.get_mut(id) else {
                return MuxStep::Continue;
            };
            if active.as_str() == id {
                return match send_control_frame(
                    out_tx,
                    json!({
                        "type": "reviewSessionSleepDenied",
                        "sessionId": id
                    }),
                    access_rx,
                    initial_epoch,
                )
                .await
                {
                    ControlSendOutcome::Sent => MuxStep::Continue,
                    ControlSendOutcome::Backpressure => MuxStep::Backpressure,
                    ControlSendOutcome::AccessLost => MuxStep::AccessLost,
                };
            }
            // Spawn sleep preparation asynchronously with unique (instance_id, epoch, sleep_id)
            // so incoming `select`, `message`, `close`, or repeated `sleep` frames cancel stale results.
            ch.cancel_sleep();
            let instance_id = ch.instance_id;
            let expected_epoch = ch.epoch;
            let sleep_id = *next_sleep_id;
            *next_sleep_id = next_sleep_id.wrapping_add(1);
            ch.active_sleep_id = Some(sleep_id);
            let state_clone = Arc::clone(state);
            let done_tx = sleep_done_tx.clone();
            let sid = id.to_owned();
            ch.sleep_task = Some(tokio::spawn(async move {
                let allowed = tokio::time::timeout(
                    WS_SLEEP_PREPARE_TIMEOUT,
                    state_clone.backend.prepare_review_session_sleep(&sid),
                )
                .await
                .unwrap_or(false);
                let _ = done_tx
                    .send(SleepOutcome {
                        session_id: sid,
                        instance_id,
                        epoch: expected_epoch,
                        sleep_id,
                        allowed,
                    })
                    .await;
            }));
            MuxStep::Continue
        }
        _ => MuxStep::Invalid,
    }
}
