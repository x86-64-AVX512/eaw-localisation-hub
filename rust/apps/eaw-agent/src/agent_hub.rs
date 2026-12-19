use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::Method;
use base64::{Engine, engine::general_purpose::STANDARD};
use eaw_core::constants::{
    DISPLAY_VERSION, PROTOCOL_ABBREVIATION, PROTOCOL_NAME, PROTOCOL_VERSION,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

use crate::checkout_gate::{CheckoutGate, CheckoutPermit, DocumentWrite};
use crate::cli_api::{CliAuthorizationGuard, CliError, CliGrantRecord, CliHubAccess, CliScope};
use crate::config::AgentOptions;
use crate::document::{DocumentRequest, RoomEndpoint};
use crate::git::context::{current_git_commit_async, english_original_at_commit};
use crate::git::history::is_valid_commit_sha;
use crate::git::run_git_async;
use crate::repo_sync::SyncHubBridge;
use crate::review_server::ReviewHubBackend;
use crate::session::{AgentHttpRequest, build_agent_http_client, request_agent_json};
use crate::tracked_fs::normalise_tracked_path;

type TokenReader = Arc<dyn Fn(&str) -> Result<Zeroizing<String>, String> + Send + Sync>;

#[derive(Clone)]
pub struct AgentHub(Arc<Inner>);

struct Inner {
    options: AgentOptions,
    token_reader: Option<TokenReader>,
    http: reqwest::Client,
    gate: CheckoutGate,
    state: Mutex<HubState>,
    reload_lock: tokio::sync::Mutex<()>,
    lifecycle: watch::Sender<u64>,
    access_lost: watch::Sender<u64>,
    credential_changes: watch::Sender<u64>,
    cli_plans: crate::cli_commands::CliPlans,
    session_connected: AtomicBool,
}

struct HubState {
    token: Zeroizing<String>,
    last_credential_read: Option<Instant>,
    identity: Option<Value>,
    revision: u64,
    server_version: String,
    cli_supported: bool,
    head: String,
    workspace: String,
    workspace_ready: bool,
    workspace_candidate: Option<(String, String)>,
    edit_epoch: u64,
    rooms: HashMap<String, RoomEndpoint>,
    clients: Vec<ClientRooms>,
    stall_aborts: Vec<(mpsc::WeakSender<Value>, watch::Sender<bool>)>,
    ticket_removals: HashMap<String, Vec<TicketRemoval>>,
    pending_seeds: HashMap<String, (u64, String)>,
    tasks: Vec<JoinHandle<()>>,
    flush_timeout: Duration,
    projection_timeout: Duration,
    disk_merge_timeout: Duration,
    materialise_retry_delay: Duration,
}

struct ClientRooms {
    reply: mpsc::WeakSender<Value>,
    session_id: Option<String>,
    paths: HashMap<String, String>,
}

struct TicketRemoval {
    id: uuid::Uuid,
    reason: String,
    expires: Instant,
}

impl AgentHub {
    pub fn new(options: AgentOptions) -> Result<Self, String> {
        let reader: Option<TokenReader> = if options.use_windows_credentials {
            #[cfg(windows)]
            {
                Some(Arc::new(|server: &str| {
                    crate::session::read_windows_agent_token(server).map_err(|e| e.to_string())
                }))
            }
            #[cfg(not(windows))]
            {
                None
            }
        } else {
            None
        };
        Self::build(options, reader)
    }

    pub fn with_token_reader<F>(options: AgentOptions, reader: F) -> Result<Self, String>
    where
        F: Fn(&str) -> Result<Zeroizing<String>, String> + Send + Sync + 'static,
    {
        Self::build(options, Some(Arc::new(reader)))
    }

    fn build(mut options: AgentOptions, token_reader: Option<TokenReader>) -> Result<Self, String> {
        let checkout = crate::repo_sync::repository_snapshot(&options.repo)?;
        let head = checkout.head;
        let workspace = options.workspace.clone();
        let workspace_ready = checkout.branch == workspace;
        let token = Zeroizing::new(std::mem::take(&mut options.token));
        let (lifecycle, _) = watch::channel(0);
        let (access_lost, _) = watch::channel(0);
        let (credential_changes, _) = watch::channel(0);
        Ok(Self(Arc::new(Inner {
            options,
            token_reader,
            http: build_agent_http_client()?,
            gate: CheckoutGate::default(),
            state: Mutex::new(HubState {
                token,
                last_credential_read: None,
                identity: None,
                revision: 0,
                server_version: String::new(),
                cli_supported: false,
                head,
                workspace,
                workspace_ready,
                workspace_candidate: None,
                edit_epoch: 0,
                rooms: HashMap::new(),
                clients: Vec::new(),
                stall_aborts: Vec::new(),
                ticket_removals: HashMap::new(),
                pending_seeds: HashMap::new(),
                tasks: Vec::new(),
                flush_timeout: Duration::from_secs(10),
                projection_timeout: Duration::from_secs(10),
                disk_merge_timeout: Duration::from_secs(10),
                materialise_retry_delay: Duration::from_millis(500),
            }),
            reload_lock: tokio::sync::Mutex::new(()),
            lifecycle,
            access_lost,
            credential_changes,
            cli_plans: Default::default(),
            session_connected: AtomicBool::new(false),
        })))
    }

    pub fn checkout_gate(&self) -> &CheckoutGate {
        &self.0.gate
    }

    pub fn access_changes(&self) -> watch::Receiver<u64> {
        self.0.access_lost.subscribe()
    }

    pub fn credential_changes(&self) -> watch::Receiver<u64> {
        self.0.credential_changes.subscribe()
    }

    pub(crate) fn disconnect_stalled_client(&self, reply: &mpsc::Sender<Value>) {
        let mut state = self.0.state.lock().expect("hub state");
        state
            .stall_aborts
            .retain(|(weak, _)| weak.strong_count() > 0);
        for (weak, abort) in &state.stall_aborts {
            if let Some(sender) = weak.upgrade()
                && sender.same_channel(reply)
            {
                let _ = abort.send(true);
            }
        }
    }

    pub fn has_token_reader(&self) -> bool {
        self.0.token_reader.is_some()
    }

    pub(crate) fn lifecycle(&self) -> watch::Receiver<u64> {
        self.0.lifecycle.subscribe()
    }

    pub(crate) fn options(&self) -> &AgentOptions {
        &self.0.options
    }

    pub(crate) fn token(&self) -> Zeroizing<String> {
        self.0.state.lock().expect("hub state").token.clone()
    }

    pub async fn watch_session(
        &self,
        mut shutdown: watch::Receiver<bool>,
    ) -> crate::session::SessionWatchEvent {
        let mut cred_rx = self.credential_changes();
        let (token, revision) = {
            let state = self.0.state.lock().expect("hub state");
            (state.token.clone(), state.revision)
        };
        if token.is_empty() {
            return crate::session::SessionWatchEvent::Unsupported;
        }
        let (stop_tx, stop_rx) = watch::channel(*shutdown.borrow());
        let relay = tokio::spawn(async move {
            loop {
                if *shutdown.borrow() {
                    let _ = stop_tx.send(true);
                    break;
                }
                tokio::select! {
                    res = shutdown.changed() => {
                        if res.is_err() || *shutdown.borrow() {
                            let _ = stop_tx.send(true);
                            break;
                        }
                    }
                    res = cred_rx.changed() => {
                        if res.is_err() {
                            let _ = stop_tx.send(true);
                            break;
                        }
                        let _ = stop_tx.send(true);
                        break;
                    }
                }
            }
        });
        let event = crate::session::watch_agent_session_once_observed(
            &self.options().server,
            token.as_str(),
            stop_rx,
            Some(&self.0.session_connected),
        )
        .await;
        relay.abort();
        if matches!(event, crate::session::SessionWatchEvent::Rejected { .. }) {
            // Only reject if this token is still active (avoid rejecting a freshly loaded account).
            if self.token().as_str() == token.as_str() {
                self.reject_session_if_revision(revision);
            }
        }
        event
    }

    pub(crate) fn head(&self) -> String {
        self.0.state.lock().expect("hub state").head.clone()
    }

    pub(crate) fn revision(&self) -> u64 {
        self.0.state.lock().expect("hub state").revision
    }

    pub(crate) fn edit_started(&self, _permit: &CheckoutPermit<DocumentWrite>) {
        let mut state = self.0.state.lock().expect("hub state");
        state.edit_epoch = state.edit_epoch.wrapping_add(1);
    }

    pub(crate) fn workspace_ready(&self) -> bool {
        self.0.state.lock().expect("hub state").workspace_ready
    }

    pub fn workspace(&self) -> String {
        self.0.state.lock().expect("hub state").workspace.clone()
    }

    pub(crate) fn cli_supported(&self) -> bool {
        self.0.state.lock().expect("hub state").cli_supported
    }

    pub fn set_flush_timeout(&self, timeout: Duration) {
        self.0.state.lock().expect("hub state").flush_timeout = timeout;
    }

    pub(crate) fn flush_timeout(&self) -> Duration {
        self.0.state.lock().expect("hub state").flush_timeout
    }

    pub fn set_projection_timeout(&self, timeout: Duration) {
        self.0.state.lock().expect("hub state").projection_timeout = timeout;
    }

    pub(crate) fn projection_timeout(&self) -> Duration {
        self.0.state.lock().expect("hub state").projection_timeout
    }

    pub fn set_disk_merge_timeout(&self, timeout: Duration) {
        self.0.state.lock().expect("hub state").disk_merge_timeout = timeout;
    }

    pub(crate) fn disk_merge_timeout(&self) -> Duration {
        self.0.state.lock().expect("hub state").disk_merge_timeout
    }

    pub fn set_materialise_retry_delay(&self, delay: Duration) {
        self.0
            .state
            .lock()
            .expect("hub state")
            .materialise_retry_delay = delay;
    }

    pub(crate) fn materialise_retry_delay(&self) -> Duration {
        self.0
            .state
            .lock()
            .expect("hub state")
            .materialise_retry_delay
    }

    pub fn projection_refresh_generation(&self, relative: &str) -> Option<u64> {
        let state = self.0.state.lock().expect("hub state");
        state
            .rooms
            .values()
            .find(|room| !room.ticket && room.relative == relative)
            .map(|room| room.projection_refresh_generation())
    }

    pub(crate) fn refresh_open_projections(&self, files: &[String]) {
        let state = self.0.state.lock().expect("hub state");
        for room in state.rooms.values() {
            if room.ticket {
                continue;
            }
            if files.is_empty() || files.iter().any(|path| path == &room.relative) {
                room.request_projection_refresh();
            }
        }
    }

    pub fn begin_shutdown(&self) {
        self.0.gate.begin_shutdown();
        self.0
            .lifecycle
            .send_modify(|rev| *rev = rev.wrapping_add(1));
    }

    /// External Git operations do not participate in the agent's checkout gate.
    /// Pause document writes until an externally changed checkout is stable.
    pub async fn refresh_checkout(&self) {
        let Some(_permit) = self.0.gate.document_write().await else {
            return;
        };
        let repo = self.options().repo.clone();
        let workspace = self.workspace();
        let snapshot = tokio::task::spawn_blocking(move || {
            let snapshot = crate::repo_sync::repository_snapshot(&repo).ok()?;
            if snapshot.branch != workspace
                && crate::repo_sync::repository_operation_in_progress(&repo).ok()?
            {
                return None;
            }
            Some(snapshot)
        })
        .await
        .ok()
        .flatten();
        let transition = {
            let mut state = self.0.state.lock().expect("hub state");
            let ready_before = state.workspace_ready;
            let mut head_changed = false;
            let mut transition = None;
            match snapshot {
                Some(snapshot) if snapshot.branch == state.workspace => {
                    state.workspace_candidate = None;
                    state.workspace_ready = true;
                    head_changed = state.head != snapshot.head;
                    state.head = snapshot.head;
                }
                Some(snapshot) if !self.options().workspace_explicit => {
                    let candidate = (snapshot.branch, snapshot.head);
                    state.workspace_ready = false;
                    if state.workspace_candidate.as_ref() == Some(&candidate) {
                        let (workspace, head) = candidate;
                        let previous = std::mem::replace(&mut state.workspace, workspace.clone());
                        state.head = head;
                        state.workspace_candidate = None;
                        state.workspace_ready = true;
                        state.rooms.clear();
                        let clients: Vec<_> = state
                            .clients
                            .iter_mut()
                            .filter_map(|client| {
                                let reply = client.reply.upgrade()?;
                                Some((reply, std::mem::take(&mut client.paths)))
                            })
                            .collect();
                        transition = Some((previous, workspace, clients));
                    } else {
                        state.workspace_candidate = Some(candidate);
                    }
                }
                _ => {
                    state.workspace_candidate = None;
                    state.workspace_ready = false;
                }
            }
            if ready_before != state.workspace_ready || head_changed || transition.is_some() {
                state.edit_epoch = state.edit_epoch.wrapping_add(1);
                self.0
                    .lifecycle
                    .send_modify(|rev| *rev = rev.wrapping_add(1));
            }
            if !state.workspace_ready && ready_before {
                let next = state
                    .workspace_candidate
                    .as_ref()
                    .map_or(state.workspace.as_str(), |candidate| &candidate.0);
                for reply in state
                    .clients
                    .iter()
                    .filter_map(|client| client.reply.upgrade())
                {
                    let _ = reply.try_send(json!({
                        "type":"workspaceChanged","phase":"switching","previousWorkspace":state.workspace,
                        "workspace":next,"message":"Git-ветка переключается. Запись приостановлена.",
                    }));
                }
            }
            if state.workspace_ready && !ready_before && transition.is_none() {
                for reply in state
                    .clients
                    .iter()
                    .filter_map(|client| client.reply.upgrade())
                {
                    let _ = reply.try_send(json!({
                        "type":"workspaceChanged","phase":"ready","previousWorkspace":state.workspace,
                        "workspace":state.workspace,"message":"Рабочая ветка Git снова доступна.",
                    }));
                }
            }
            transition
        };
        if let Some((previous, workspace, clients)) = transition {
            crate::tracked_fs::clear_tracked_line_ending_preferences();
            for (reply, paths) in clients {
                self.on_review_client_connected(&reply);
                let _ = reply.try_send(json!({
                    "type":"workspaceChanged","phase":"ready","previousWorkspace":previous,
                    "workspace":workspace,"message":"Открытые документы переподключаются.",
                }));
                for (relative, old_room) in paths {
                    let path = self.options().repo.join(&relative);
                    let ticket = old_room
                        .split_once(':')
                        .and_then(|(name, _)| name.strip_prefix("ticket-"));
                    if ticket.is_none() && !path.is_file() {
                        let _ = reply.try_send(json!({
                            "type":"documentStatus","path":path,"status":"file-unavailable",
                            "message":"Файл отсутствует в новой рабочей ветке.",
                        }));
                        continue;
                    }
                    let mut open =
                        json!({"type":"open","path":path,"crdt":"yjs-v1","textBase64":""});
                    if let Some(ticket) = ticket {
                        open["ticketId"] = json!(ticket);
                    }
                    let _ = self.dispatch(open, reply.clone());
                }
            }
        }
    }

    pub(crate) fn can_edit(&self, relative: &str) -> bool {
        self.actor_roles().is_some_and(|roles| {
            eaw_core::permissions::require_document_edit(Some(&roles), relative).is_ok()
        })
    }

    pub(crate) fn identity_id(&self) -> Option<String> {
        self.0.state.lock().expect("hub state").identity.as_ref()?["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    }

    pub(crate) fn record_pending_seed(&self, expected_revision: u64, document: &str, text: &str) {
        let mut state = self.0.state.lock().expect("hub state");
        if state.revision == expected_revision {
            state
                .pending_seeds
                .insert(document.to_owned(), (expected_revision, text.to_owned()));
        }
    }

    pub(crate) fn get_pending_seed(
        &self,
        expected_revision: u64,
        document: &str,
    ) -> Option<String> {
        let state = self.0.state.lock().expect("hub state");
        if state.revision != expected_revision {
            return None;
        }
        state
            .pending_seeds
            .get(document)
            .filter(|(rev, _)| *rev == expected_revision)
            .map(|(_, text)| text.clone())
    }

    pub(crate) fn clear_pending_seed(&self, expected_revision: u64, document: &str) {
        let mut state = self.0.state.lock().expect("hub state");
        if state
            .pending_seeds
            .get(document)
            .is_some_and(|(rev, _)| *rev == expected_revision)
        {
            state.pending_seeds.remove(document);
        }
    }

    pub(crate) fn consume_ticket_removal(&self, document: &str, reason: &str) -> bool {
        self.0
            .state
            .lock()
            .expect("hub state")
            .ticket_removals
            .remove(document)
            .is_some_and(|requests| {
                requests
                    .iter()
                    .any(|request| request.reason == reason && request.expires > Instant::now())
            })
    }

    pub fn reject_session(&self) {
        let mut state = self.0.state.lock().expect("hub state");
        state.pending_seeds.clear();
        let had_identity = state.identity.take().is_some();
        state.rooms.clear();
        state.clients.clear();
        // Always bump `revision` even when `identity` was already cleared (e.g., while
        // `refresh_account()` is running async recovery migration) so no late publication
        // can restore a revoked session.
        state.revision = state.revision.wrapping_add(1);
        if had_identity {
            self.0
                .lifecycle
                .send_modify(|rev| *rev = rev.wrapping_add(1));
            self.0
                .access_lost
                .send_modify(|rev| *rev = rev.wrapping_add(1));
        }
    }

    pub(crate) fn reject_session_if_revision(&self, expected_revision: u64) {
        let mut state = self.0.state.lock().expect("hub state");
        if state.revision != expected_revision {
            return;
        }
        state.pending_seeds.clear();
        let had_identity = state.identity.take().is_some();
        state.rooms.clear();
        state.clients.clear();
        state.revision = state.revision.wrapping_add(1);
        if had_identity {
            self.0
                .lifecycle
                .send_modify(|rev| *rev = rev.wrapping_add(1));
            self.0
                .access_lost
                .send_modify(|rev| *rev = rev.wrapping_add(1));
        }
    }

    fn reject_session_if_token(&self, used_token: &str) -> bool {
        if used_token.is_empty() {
            return false;
        }
        let mut state = self.0.state.lock().expect("hub state");
        if state.token.as_str() != used_token {
            return false;
        }
        state.pending_seeds.clear();
        let had_identity = state.identity.take().is_some();
        state.rooms.clear();
        state.clients.clear();
        state.revision = state.revision.wrapping_add(1);
        if had_identity {
            self.0
                .lifecycle
                .send_modify(|rev| *rev = rev.wrapping_add(1));
            self.0
                .access_lost
                .send_modify(|rev| *rev = rev.wrapping_add(1));
        }
        true
    }

    /// Re-reads the stored Windows Credential Manager token (when enabled), invalidates
    /// active rooms/grants/session-watcher if the token changed or was removed, and
    /// refreshes the signed-in identity against `/api/auth/me`.
    async fn reload_review_credential_inner(&self) -> Result<(), (bool, String)> {
        let _reload = self.0.reload_lock.lock().await;
        if self.0.gate.is_closing() {
            return Err((false, "Desktop Agent останавливается.".into()));
        }
        if let Some(reader) = self.0.token_reader.clone() {
            let server = self.options().server.clone();
            {
                self.0.state.lock().expect("hub state").last_credential_read = Some(Instant::now());
            }
            let next_token = tokio::task::spawn_blocking(move || reader(&server))
                .await
                .map_err(|error| (true, error.to_string()))?
                .map_err(|error| (true, error))?;
            if self.0.gate.is_closing() {
                return Err((false, "Desktop Agent останавливается.".into()));
            }
            let mut state = self.0.state.lock().expect("hub state");
            if state.token.as_str() != next_token.as_str() {
                state.token = next_token;
                state.identity = None;
                state.rooms.clear();
                state.clients.clear();
                state.pending_seeds.clear();
                state.revision = state.revision.wrapping_add(1);
                self.0
                    .lifecycle
                    .send_modify(|rev| *rev = rev.wrapping_add(1));
                self.0
                    .access_lost
                    .send_modify(|rev| *rev = rev.wrapping_add(1));
                self.0
                    .credential_changes
                    .send_modify(|rev| *rev = rev.wrapping_add(1));
            }
        }
        if self.token().is_empty() {
            self.reject_session();
            return Err((false, crate::session::REVIEW_LOGIN_REQUIRED.into()));
        }
        self.refresh_account_locked().await.map_err(|e| (false, e))
    }

    pub async fn reload_review_credential(&self) -> Result<(), String> {
        self.reload_review_credential_inner()
            .await
            .map_err(|(_, msg)| msg)
    }

    /// Periodic 15s account check: re-reads Credential Manager at least once per 60s
    /// (even when access is currently allowed so missed notifications self-heal),
    /// otherwise refreshes `/api/auth/me`.
    pub async fn periodic_account_refresh(&self) -> Result<(), String> {
        let should_reload = self.0.token_reader.is_some()
            && self
                .0
                .state
                .lock()
                .expect("hub state")
                .last_credential_read
                .is_none_or(|ts| ts.elapsed() >= Duration::from_secs(60));
        if should_reload {
            self.reload_review_credential().await
        } else {
            self.refresh_account().await
        }
    }

    pub async fn refresh_account(&self) -> Result<(), String> {
        let _reload = self.0.reload_lock.lock().await;
        self.refresh_account_locked().await
    }

    async fn refresh_account_locked(&self) -> Result<(), String> {
        let (revision, used_token) = {
            let state = self.0.state.lock().expect("hub state");
            (state.revision, state.token.clone())
        };
        if used_token.is_empty() {
            self.reject_session_if_revision(revision);
            return Err(crate::session::REVIEW_LOGIN_REQUIRED.into());
        }
        let (account, health) = tokio::join!(
            self.request("/api/auth/me", Method::GET, None),
            self.request("/health", Method::GET, None),
        );
        let account = account?;
        let user = account.get("user").filter(|user| {
            user["id"].as_str().is_some_and(|id| !id.is_empty())
                && user["roles"].is_array()
                && user["temporaryPassword"] != true
        });
        let Some(user) = user else {
            self.reject_session_if_revision(revision);
            return Err("Требуется подтверждённая сессия Hub.".into());
        };
        let (expected_rev_after, migrate_info) = {
            let mut state = self.0.state.lock().expect("hub state");
            if state.revision != revision
                || state.token.as_str() != used_token.as_str()
                || self.0.gate.is_closing()
            {
                return Err("Сессия Hub изменилась.".into());
            }
            let replaced = state
                .identity
                .as_ref()
                .is_some_and(|old| old["id"] != user["id"] || old["roles"] != user["roles"]);
            let first_or_replaced = state.identity.is_none() || replaced;
            if replaced {
                // Immediately revoke old identity/roles and close rooms BEFORE running
                // legacy recovery migration so downgraded permissions cannot linger.
                state.identity = None;
                state.rooms.clear();
                state.clients.clear();
                state.pending_seeds.clear();
                state.revision = state.revision.wrapping_add(1);
                self.0
                    .lifecycle
                    .send_modify(|rev| *rev = rev.wrapping_add(1));
                self.0
                    .access_lost
                    .send_modify(|rev| *rev = rev.wrapping_add(1));
            }
            let info = first_or_replaced.then(|| {
                (
                    self.0.options.state.clone(),
                    self.0.options.repo.clone(),
                    state.workspace.clone(),
                    self.0.options.server.clone(),
                    user["id"].as_str().unwrap_or("").to_owned(),
                )
            });
            (state.revision, info)
        };
        // Complete legacy native recovery migration BEFORE publishing `state.identity`
        // so no newly opened document room can race with file renames.
        if let Some((state_dir, repo, workspace, server, account_id)) = migrate_info
            && !account_id.is_empty()
        {
            let _ = tokio::task::spawn_blocking(move || {
                crate::document_recovery::migrate_legacy_native_updates(
                    &state_dir,
                    &repo,
                    &workspace,
                    &server,
                    &account_id,
                );
            })
            .await;
        }
        {
            let mut state = self.0.state.lock().expect("hub state");
            if state.revision != expected_rev_after
                || state.token.as_str() != used_token.as_str()
                || self.0.gate.is_closing()
            {
                return Err("Сессия Hub изменилась.".into());
            }
            state.identity = Some(user.clone());
            if let Ok(health) = health {
                state.server_version = health["version"].as_str().unwrap_or("").into();
                state.cli_supported = health["cliAutomation"] == true;
            }
        }
        Ok(())
    }

    pub(crate) async fn request(
        &self,
        route: &str,
        method: Method,
        body: Option<String>,
    ) -> Result<Value, String> {
        let revision = self.revision();
        self.request_for_revision(revision, route, method, body)
            .await
    }

    /// Sends an authenticated Hub HTTP request pinned to `expected_revision`, checking
    /// revision atomically with token retrieval so an in-flight operation started under
    /// account A can never execute under account B after a live account switch.
    pub(crate) async fn request_for_revision(
        &self,
        expected_revision: u64,
        route: &str,
        method: Method,
        body: Option<String>,
    ) -> Result<Value, String> {
        let token = {
            let state = self.0.state.lock().expect("hub state");
            if state.revision != expected_revision {
                return Err("Сессия Hub изменилась.".into());
            }
            state.token.clone()
        };
        let timeout_ms = (method != Method::GET).then_some(40_000);
        let result = request_agent_json(
            &self.0.http,
            &self.options().server,
            token.as_str(),
            route,
            AgentHttpRequest {
                method,
                body,
                timeout_ms,
                ..Default::default()
            },
        )
        .await;
        match result {
            Ok(value) => {
                if expected_revision != self.revision() {
                    return Err("Сессия Hub изменилась.".into());
                }
                Ok(value)
            }
            Err(error) => {
                let is_revocation_err = matches!(
                    error.code.as_deref(),
                    Some(
                        "token_required"
                            | "invalid_session"
                            | "expired_session"
                            | "account_disabled"
                            | "temporary_password_change_required"
                    )
                ) || (route == "/api/auth/me"
                    && matches!(error.status, Some(401 | 403)));
                if is_revocation_err && self.reject_session_if_token(token.as_str()) {
                    return Err(error.message);
                }
                if expected_revision != self.revision() {
                    return Err("Сессия Hub изменилась.".into());
                }
                Err(error.message)
            }
        }
    }

    pub(crate) async fn git_text(&self, commit: &str, relative: &str) -> Result<String, String> {
        if !is_valid_commit_sha(commit) || !eaw_core::constants::is_tracked_relative_path(relative)
        {
            return Err("Некорректная версия файла.".into());
        }
        let output = run_git_async(
            &["show", &format!("{commit}:{relative}")],
            &self.options().repo,
            NETWORK_TIMEOUT,
            crate::tracked_fs::MAX_TRACKED_TEXT_BYTES as usize,
        )
        .await
        .map_err(|error| error.to_string())?;
        if output.status != 0 {
            return Err("Базовый коммит или файл отсутствует в локальном репозитории.".into());
        }
        Ok(eaw_core::text::without_utf8_bom(&output.stdout).into())
    }

    pub(crate) async fn ticket_file(&self, id: &str, relative: &str) -> Result<Value, String> {
        if !crate::cli_api::is_cli_uuid(id) {
            return Err("Некорректный идентификатор тикета.".into());
        }
        let encoded_file: String =
            url::form_urlencoded::byte_serialize(relative.as_bytes()).collect();
        let snapshot = self
            .request(
                &format!("/api/tickets/{id}/snapshot?file={encoded_file}"),
                Method::GET,
                None,
            )
            .await?;
        let ticket = &snapshot["ticket"];
        if !ticket["files"]
            .as_array()
            .is_some_and(|files| files.iter().any(|file| file == relative))
        {
            return Err("Файл не входит в выбранный тикет.".into());
        }
        let commit = ticket["baseCommit"]
            .as_str()
            .ok_or("Не указан базовый коммит тикета.")?;
        let base = self.git_text(commit, relative).await?;
        let file = snapshot["files"]
            .as_array()
            .and_then(|files| files.iter().find(|file| file["path"] == relative))
            .ok_or("Файл тикета не найден на сервере.")?;
        let ticket_initialised = file["ticketInitialised"] == true;
        let text = if ticket_initialised {
            let bytes = STANDARD
                .decode(
                    file["ticketTextBase64"]
                        .as_str()
                        .ok_or("Некорректный снимок тикета.")?,
                )
                .map_err(|error| error.to_string())?;
            let text = String::from_utf8(bytes).map_err(|error| error.to_string())?;
            eaw_core::text::without_utf8_bom(&text).to_owned()
        } else {
            base.clone()
        };
        Ok(json!({
            "ticket": ticket,
            "text": text,
            "gitBase": base,
            "ticketInitialised": ticket_initialised,
        }))
    }

    pub async fn close(&self) {
        self.0.gate.begin_shutdown();
        self.0
            .lifecycle
            .send_modify(|rev| *rev = rev.wrapping_add(1));
        let tasks = {
            let mut state = self.0.state.lock().expect("hub state");
            state.rooms.clear();
            std::mem::take(&mut state.tasks)
        };
        for task in tasks {
            let _ = task.await;
        }
        self.0.gate.shutdown().await;
    }

    fn account_command(&self, message: Value, reply: mpsc::Sender<Value>) -> bool {
        let (route, method, body, notice) = match message["type"].as_str() {
            Some("avatarSet") => (
                "/api/auth/avatar",
                Method::PUT,
                Some(json!({"avatarBase64":message["avatarBase64"]})),
                "Аватар обновлён.",
            ),
            Some("avatarDelete") => ("/api/auth/avatar", Method::DELETE, None, "Аватар удалён."),
            Some("recoveryIssue") => (
                "/api/auth/recovery/issue",
                Method::POST,
                Some(json!({})),
                "",
            ),
            Some("recoveryConfirm") => (
                "/api/auth/recovery/confirm",
                Method::POST,
                Some(json!({"recoveryCode":message["recoveryCode"]})),
                "Код восстановления сохранён и активирован.",
            ),
            Some("recoveryDiscard") => (
                "/api/auth/recovery/discard",
                Method::POST,
                Some(json!({})),
                "Несохранённый код аннулирован.",
            ),
            _ => return false,
        };
        let mut state = self.0.state.lock().expect("hub state");
        if self.0.gate.is_closing() || state.identity.is_none() {
            let _ = reply
                .try_send(json!({"type":"error","message":"Требуется подтверждённая сессия Hub."}));
            return true;
        }
        let hub = self.clone();
        let revision = state.revision;
        state.tasks.retain(|task| !task.is_finished());
        state.tasks.push(tokio::spawn(async move {
            if hub.0.gate.is_closing() || hub.revision() != revision || reply.is_closed() {
                return;
            }
            match hub
                .request(route, method, body.map(|body| body.to_string()))
                .await
            {
                Ok(result) => {
                    if let Some(user) = result.get("user") {
                        hub.update_identity(user.clone());
                    }
                    let output = if route == "/api/auth/recovery/issue" {
                        json!({"type":"recoveryCode","recoveryCode":result["code"]})
                    } else {
                        json!({"type":"notice","message":notice})
                    };
                    let _ = reply.try_send(output);
                }
                Err(error) => {
                    let _ = reply.try_send(json!({"type":"error","message":error}));
                }
            }
        }));
        true
    }

    fn dispatch(&self, message: Value, reply: mpsc::Sender<Value>) -> Result<(), String> {
        if self.review_access_denied() {
            return Err("Требуется подтверждённая сессия Hub.".into());
        }
        let path = PathBuf::from(
            message["path"]
                .as_str()
                .ok_or("Сначала откройте документ.")?,
        );
        let relative = normalise_tracked_path(&self.options().repo, &path)
            .map_err(|error| error.to_string())?;
        let mut state = self.0.state.lock().expect("hub state");
        if self.0.gate.is_closing() {
            return Err("Desktop Agent останавливается.".into());
        }
        state.rooms.retain(|_, room| !room.tx.is_closed());
        state.clients.retain(|client| {
            client
                .reply
                .upgrade()
                .is_some_and(|reply| !reply.is_closed())
        });
        let open = message["type"] == "open";
        let close = message["type"] == "close";
        if !close && !state.workspace_ready {
            return Err("Рабочая ветка Git недоступна.".into());
        }
        let ticket = message["ticketId"].as_str().unwrap_or("");
        let client_index = state.clients.iter().position(|client| {
            client
                .reply
                .upgrade()
                .is_some_and(|sender| sender.same_channel(&reply))
        });
        let previous = client_index
            .and_then(|index| state.clients[index].paths.get(&relative))
            .cloned();
        let id = if open {
            let namespace = if ticket.is_empty() {
                state.workspace.clone()
            } else {
                uuid::Uuid::parse_str(ticket).map_err(|_| "Некорректный идентификатор тикета.")?;
                format!("ticket-{ticket}")
            };
            let id = format!("{namespace}:{relative}");
            if !state.rooms.contains_key(&id) {
                if state.rooms.len() >= 128 {
                    return Err("Открыто слишком много документов.".into());
                }
                let account = state
                    .identity
                    .as_ref()
                    .and_then(|identity| identity["id"].as_str())
                    .ok_or("Требуется подтверждённая сессия Hub.")?;
                let (room, task) = crate::document::start(
                    self.clone(),
                    id.clone(),
                    relative.clone(),
                    !ticket.is_empty(),
                    crate::document::BindingContext {
                        account,
                        revision: state.revision,
                        head: state.head.clone(),
                        workspace: state.workspace.clone(),
                    },
                );
                state.tasks.retain(|task| !task.is_finished());
                state.tasks.push(task);
                state.rooms.insert(id.clone(), room);
            }
            id
        } else {
            let id = previous.clone().ok_or("Сначала откройте документ.")?;
            if message["documentId"]
                .as_str()
                .is_some_and(|wanted| wanted != id)
            {
                return Err("Команда относится к другой версии документа.".into());
            }
            id
        };
        let room = state.rooms.get(&id).ok_or("Сначала откройте документ.")?;
        let msg_type = message["type"].as_str().unwrap_or("");
        // Drop ephemeral cursor/presence pings before they can crowd out CRDT updates.
        if matches!(msg_type, "cursor" | "activate") && room.tx.capacity() < 256 {
            return Ok(());
        }
        let is_mutating_crdt = matches!(
            msg_type,
            "reviewUpdate" | "edit" | "snapshot" | "undo" | "redo"
        );
        if let Err(err) = room.tx.try_send(DocumentRequest {
            path: path.clone(),
            message,
            reply: reply.clone(),
        }) {
            if is_mutating_crdt && matches!(err, mpsc::error::TrySendError::Full(_)) {
                room.request_resync();
                let _ = reply.try_send(json!({
                    "type": "documentStatus",
                    "path": path,
                    "status": "offline",
                    "message": "Очередь документа переполнена; выполняется повторная синхронизация.",
                }));
            }
            return Err("Очередь документа занята.".to_owned());
        }
        if open {
            if let Some(previous) = previous.as_deref().filter(|old| *old != id)
                && let Some(room) = state.rooms.get(previous)
            {
                let _ = room.tx.try_send(DocumentRequest {
                    reply: reply.clone(),
                    path,
                    message: json!({"type":"close"}),
                });
            }
            if let Some(index) = client_index {
                state.clients[index].paths.insert(relative, id);
            } else {
                state.clients.push(ClientRooms {
                    reply: reply.downgrade(),
                    session_id: None,
                    paths: HashMap::from([(relative, id)]),
                });
            }
        } else if close && let Some(index) = client_index {
            state.clients[index].paths.remove(&relative);
        }
        Ok(())
    }
}

impl ReviewHubBackend for AgentHub {
    fn active_workspace(&self) -> Option<String> {
        Some(self.workspace())
    }

    fn checkout_gate(&self) -> Option<CheckoutGate> {
        Some(self.0.gate.clone())
    }

    fn register_review_client_abort(
        &self,
        reply: &mpsc::Sender<Value>,
        abort: watch::Sender<bool>,
    ) {
        let mut state = self.0.state.lock().expect("hub state");
        state
            .stall_aborts
            .retain(|(weak, _)| weak.strong_count() > 0);
        state.stall_aborts.push((reply.downgrade(), abort));
    }

    fn review_access_denied(&self) -> bool {
        self.0.gate.is_closing() || self.0.state.lock().expect("hub state").identity.is_none()
    }

    fn require_review_access(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async {
            self.require_review_access_detailed()
                .await
                .map_err(|(_, msg)| msg)
        })
    }

    fn require_review_access_detailed(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<(), (bool, String)>> + Send + '_>> {
        Box::pin(async {
            match self.reload_review_credential_inner().await {
                Ok(()) => Ok(()),
                Err((true, msg)) => Err((true, msg)),
                Err((false, msg)) => {
                    if self.review_access_denied() {
                        Err((false, msg))
                    } else {
                        Ok(())
                    }
                }
            }
        })
    }

    fn actor_roles(&self) -> Option<Vec<String>> {
        let state = self.0.state.lock().expect("hub state");
        Some(
            state.identity.as_ref()?["roles"]
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        )
    }

    fn update_identity(&self, user: Value) {
        let clients = {
            let mut state = self.0.state.lock().expect("hub state");
            let Some(current) = state.identity.as_mut() else {
                return;
            };
            if current["id"] != user["id"] || self.0.gate.is_closing() {
                return;
            }
            let roles_changed = user
                .get("roles")
                .is_some_and(|roles| roles != &current["roles"]);
            if let (Some(current), Some(new)) = (current.as_object_mut(), user.as_object()) {
                current.extend(new.clone());
            }
            if roles_changed {
                state.revision = state.revision.wrapping_add(1);
                state.rooms.clear();
                state.pending_seeds.clear();
                self.0
                    .lifecycle
                    .send_modify(|rev| *rev = rev.wrapping_add(1));
                self.0
                    .access_lost
                    .send_modify(|rev| *rev = rev.wrapping_add(1));
            }
            state
                .clients
                .iter()
                .filter_map(|client| client.reply.upgrade())
                .collect::<Vec<_>>()
        };
        for reply in clients {
            self.on_review_client_connected(&reply);
        }
    }

    fn session_revision(&self) -> u64 {
        self.revision()
    }

    fn assert_canonical_git_head(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>, String>> + Send + '_>> {
        Box::pin(async {
            if self.0.gate.is_closing() || !self.workspace_ready() {
                return Err("Рабочая ветка Git недоступна.".into());
            }
            let revision_before = self.revision();
            let workspace_before = self.workspace();
            let repo = self.options().repo.clone();
            let snapshot_before =
                tokio::task::spawn_blocking(move || crate::repo_sync::repository_snapshot(&repo))
                    .await
                    .map_err(|error| error.to_string())??;
            if snapshot_before.branch != workspace_before {
                return Err("Рабочая ветка Git изменилась.".into());
            }
            let branch: String =
                url::form_urlencoded::byte_serialize(workspace_before.as_bytes()).collect();
            let remote = self
                .request(&format!("/api/git/head?branch={branch}"), Method::GET, None)
                .await?;
            let repo = self.options().repo.clone();
            let snapshot_after =
                tokio::task::spawn_blocking(move || crate::repo_sync::repository_snapshot(&repo))
                    .await
                    .map_err(|error| error.to_string())??;
            if self.0.gate.is_closing()
                || !self.workspace_ready()
                || self.revision() != revision_before
                || self.workspace() != workspace_before
                || snapshot_after.branch != workspace_before
                || snapshot_after.head != snapshot_before.head
            {
                return Err("Рабочая ветка Git или HEAD изменились во время проверки.".into());
            }
            if remote["disabled"] != true
                && remote["commit"].as_str() != Some(snapshot_after.head.as_str())
            {
                return Err("Локальная Git-ветка устарела.".into());
            }
            Ok(Some(snapshot_after.head))
        })
    }

    fn auth_request(
        &self,
        route: String,
        method: Method,
        body: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + '_>> {
        Box::pin(async move { self.request(&route, method, body).await })
    }

    fn auth_request_for_revision(
        &self,
        expected_revision: u64,
        route: String,
        method: Method,
        body: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + '_>> {
        Box::pin(async move {
            self.request_for_revision(expected_revision, &route, method, body)
                .await
        })
    }

    fn english_original(
        &self,
        repo: PathBuf,
        key: String,
        ticket: String,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<crate::git::context::EnglishOriginalResult, String>>
                + Send
                + '_,
        >,
    > {
        Box::pin(async move {
            let head = if ticket.is_empty() {
                current_git_commit_async(&repo).await?
            } else {
                if !crate::cli_api::is_cli_uuid(&ticket) {
                    return Err("Некорректный идентификатор тикета.".into());
                }
                let ticket = self
                    .request(&format!("/api/tickets/{ticket}"), Method::GET, None)
                    .await?;
                ticket["ticket"]["baseCommit"]
                    .as_str()
                    .filter(|commit| is_valid_commit_sha(commit))
                    .ok_or("Не указан базовый коммит тикета.")?
                    .to_owned()
            };
            english_original_at_commit(&repo, &key, &head).await
        })
    }

    fn ticket_bootstrap(
        &self,
        ticket_id: String,
        relative_path: String,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Value>, String>> + Send + '_>> {
        Box::pin(async move { self.ticket_file(&ticket_id, &relative_path).await.map(Some) })
    }

    fn ticket_workflow_action(
        &self,
        action: String,
        id: String,
        file: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + '_>> {
        Box::pin(async move {
            crate::ticket_workflow::execute(self, &action, &id, file.as_deref()).await
        })
    }

    fn on_review_client_connected(&self, reply: &mpsc::Sender<Value>) {
        let mut state = self.0.state.lock().expect("hub state");
        if !state.clients.iter().any(|client| {
            client
                .reply
                .upgrade()
                .is_some_and(|sender| sender.same_channel(reply))
        }) {
            state.clients.push(ClientRooms {
                reply: reply.downgrade(),
                session_id: None,
                paths: HashMap::new(),
            });
        }
        let user = state.identity.as_ref().unwrap_or(&Value::Null);
        let options = self.options();
        let draft_scope = hex::encode(Sha256::digest(
            json!([options.server, options.repo]).to_string(),
        ));
        let _ = reply.try_send(json!({
            "type": "agentHello", "version": DISPLAY_VERSION, "protocol": PROTOCOL_VERSION,
            "protocolName": PROTOCOL_NAME, "protocolAbbreviation": PROTOCOL_ABBREVIATION,
            "documentReadyOnReconnect": true, "workspace": state.workspace,
            "user": user["displayName"].as_str().unwrap_or(&options.user), "color": options.color,
            "roles": user["roles"].as_array().cloned().unwrap_or_default(),
            "userId": user["id"].as_str().unwrap_or(""),
            "avatarBase64": user["avatarBase64"].as_str().unwrap_or(""),
            "temporaryPassword": user["temporaryPassword"] == true,
            "recoveryStatus": user["recoveryStatus"].as_str().unwrap_or(""),
            "trainingProgress": user.get("trainingProgress").cloned().unwrap_or_else(|| json!({})),
            "trainingProgressConfirmed": user.get("trainingProgress").is_some(),
            "serverVersion": state.server_version, "draftScope": draft_scope
        }));
    }

    fn on_review_client_message(
        &self,
        session_id: Option<&str>,
        message: Value,
        reply: &mpsc::Sender<Value>,
    ) {
        if let Some(session_id) = session_id {
            let mut state = self.0.state.lock().expect("hub state");
            if let Some(client) = state.clients.iter_mut().find(|client| {
                client
                    .reply
                    .upgrade()
                    .is_some_and(|sender| sender.same_channel(reply))
            }) {
                client
                    .session_id
                    .get_or_insert_with(|| session_id.to_owned());
            }
        }
        if matches!(
            message["type"].as_str(),
            Some(
                "avatarSet"
                    | "avatarDelete"
                    | "recoveryIssue"
                    | "recoveryConfirm"
                    | "recoveryDiscard"
            )
        ) && self.account_command(message.clone(), reply.clone())
        {
            return;
        }
        let path = message["path"].clone();
        if let Err(error) = self.dispatch(message, reply.clone()) {
            let _ = reply.try_send(json!({"type": "error", "path": path, "message": error}));
        }
    }

    fn prepare_review_session_sleep(
        &self,
        session_id: &str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        let state = self.0.state.lock().expect("hub state");
        let can_sleep = state
            .clients
            .iter()
            .filter(|client| client.session_id.as_deref() == Some(session_id))
            .flat_map(|client| client.paths.values())
            .all(|id| {
                state
                    .rooms
                    .get(id)
                    .is_none_or(|room| room.tx.is_closed() || !room.is_dirty())
            });
        Box::pin(std::future::ready(can_sleep))
    }

    fn on_review_session_deactivate(&self, session_id: &str) {
        let state = self.0.state.lock().expect("hub state");
        for client in state
            .clients
            .iter()
            .filter(|client| client.session_id.as_deref() == Some(session_id))
        {
            let Some(reply) = client.reply.upgrade() else {
                continue;
            };
            for (relative, id) in &client.paths {
                if let Some(room) = state.rooms.get(id) {
                    let _ = room.tx.try_send(DocumentRequest {
                        path: self.options().repo.join(relative),
                        message: json!({"type":"deactivate"}),
                        reply: reply.clone(),
                    });
                }
            }
        }
    }

    fn expect_ticket_removal(
        &self,
        ticket_id: &str,
        remaining: Option<&[String]>,
        reason: &str,
    ) -> Box<dyn FnOnce() + Send> {
        let id = uuid::Uuid::new_v4();
        let prefix = format!("ticket-{ticket_id}:");
        let mut state = self.0.state.lock().expect("hub state");
        let now = Instant::now();
        state.ticket_removals.retain(|_, requests| {
            requests.retain(|request| request.expires > now);
            !requests.is_empty()
        });
        let rooms: Vec<_> = state
            .rooms
            .keys()
            .filter(|room| {
                room.strip_prefix(&prefix).is_some_and(|file| {
                    remaining.is_none_or(|kept| !kept.iter().any(|path| path == file))
                })
            })
            .cloned()
            .collect();
        for room in &rooms {
            state
                .ticket_removals
                .entry(room.clone())
                .or_default()
                .push(TicketRemoval {
                    id,
                    reason: reason.into(),
                    expires: now + Duration::from_secs(60),
                });
        }
        let hub = self.clone();
        Box::new(move || {
            let mut state = hub.0.state.lock().expect("hub state");
            for room in rooms {
                if let Some(requests) = state.ticket_removals.get_mut(&room) {
                    requests.retain(|request| request.id != id);
                    if requests.is_empty() {
                        state.ticket_removals.remove(&room);
                    }
                }
            }
        })
    }
}

impl CliHubAccess for AgentHub {
    fn repository_path(&self) -> PathBuf {
        self.options().repo.clone()
    }
    fn session_revision(&self) -> u64 {
        self.revision()
    }
    fn signed_in_account_id(&self) -> Option<String> {
        Some(
            self.0.state.lock().expect("hub state").identity.as_ref()?["id"]
                .as_str()?
                .into(),
        )
    }
    fn review_access_allowed(&self) -> bool {
        !self.review_access_denied()
    }
    fn has_hub_token(&self) -> bool {
        !self.token().is_empty()
    }
    fn require_review_access(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        ReviewHubBackend::require_review_access(self)
    }
    fn execute_cli_command<'a>(
        &'a self,
        grant: &'a CliGrantRecord,
        input: Value,
        guard: CliAuthorizationGuard,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CliError>> + Send + 'a>> {
        Box::pin(async move {
            guard.ensure_authorized()?;
            match input["command"].as_str() {
                Some("status") => {
                    let state = self.0.state.lock().expect("hub state");
                    let identity = state.identity.as_ref().ok_or_else(|| {
                        CliError::new(
                            "GRANT_REVOKED",
                            "This grant has expired or was revoked.",
                            401,
                        )
                    })?;
                    Ok(json!({
                        "user": identity["displayName"], "roles": identity["roles"],
                        "repository": self.options().repo, "workspace": state.workspace,
                        "server": self.options().server,
                        "serverVersion": (!state.server_version.is_empty()).then_some(&state.server_version),
                        "sessionConnected": self.0.session_connected.load(Ordering::Acquire),
                        "access": if grant.scope == CliScope::Propose { "write" } else { "read" },
                        "expiresAt": crate::format_utc_iso(grant.expires_at),
                    }))
                }
                Some("search") => {
                    crate::cli_commands::search(&self.options().repo, &input, &guard).await
                }
                Some("tickets" | "ticket") => {
                    let catalog = input["command"] == "tickets";
                    let route = if catalog {
                        "/api/tickets?archived=1".to_owned()
                    } else {
                        let id = input["id"]
                            .as_str()
                            .filter(|id| crate::cli_api::is_cli_uuid(id))
                            .ok_or_else(|| {
                                CliError::new("INVALID_ARGUMENT", "Invalid ticket ID.", 400)
                            })?;
                        format!("/api/tickets/{id}")
                    };
                    let result = self
                        .request(&route, Method::GET, None)
                        .await
                        .map_err(|error| CliError::new("REQUEST_FAILED", error, 503))?;
                    guard.ensure_authorized()?;
                    if catalog {
                        let tickets = result["tickets"].as_array().ok_or_else(|| {
                            CliError::new("REQUEST_FAILED", "Invalid ticket catalog.", 503)
                        })?;
                        crate::cli_commands::page(tickets, &input)
                    } else {
                        Ok(result)
                    }
                }
                Some(
                    "read" | "history" | "history-read" | "discussions" | "reservations"
                    | "preview" | "submit" | "reply" | "comment" | "reserve",
                ) => {
                    crate::cli_commands::read_document(
                        self,
                        &input,
                        &guard,
                        grant,
                        &self.0.cli_plans,
                    )
                    .await
                }
                _ => Err(CliError::new(
                    "REQUEST_FAILED",
                    "This CLI command is not connected to the native hub yet.",
                    503,
                )),
            }
        })
    }

    fn remove_cli_grant(&self, grant_id: &str) {
        self.0.cli_plans.revoke(grant_id);
    }
}

impl SyncHubBridge for AgentHub {
    fn active_workspace(&self) -> Option<String> {
        Some(self.workspace())
    }

    fn server_url(&self) -> Option<String> {
        Some(self.options().server.clone())
    }

    fn review_blocker_reason(&self) -> Option<&'static str> {
        self.0
            .state
            .lock()
            .expect("hub state")
            .rooms
            .values()
            .any(|room| !room.tx.is_closed() && room.is_dirty())
            .then_some("syncing")
    }

    fn edit_epoch(&self) -> u64 {
        self.0.state.lock().expect("hub state").edit_epoch
    }
    fn is_closing(&self) -> bool {
        self.0.gate.is_closing()
    }

    fn is_workspace_transitioning(&self) -> bool {
        !self.workspace_ready()
    }

    fn on_fast_forward_completed(&self, new_head: &str) {
        let mut state = self.0.state.lock().expect("hub state");
        state.head = new_head.to_owned();
        self.0
            .lifecycle
            .send_modify(|rev| *rev = rev.wrapping_add(1));
    }
}

pub(crate) const NETWORK_TIMEOUT: Duration = Duration::from_secs(8);
