use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use eaw_core::constants::{
    MAX_CRDT_UPDATE_BYTES, MAX_MESSAGE_BYTES, MAX_ROOM_STATE_BYTES, PROTOCOL_VERSION,
};
use eaw_core::merge::wire::{decode_merge_text, encode_merge_text};
use eaw_core::merge::{localisation_selection_changes, set_localisation_selection};
use eaw_core::protocol::validate_server_message;
use eaw_core::text::{
    compute_single_replace, normalise_line_endings, utf8_byte_offset_to_utf16_index,
    without_utf8_bom,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};
use uuid::Uuid;
use yrs::{Assoc, Doc, GetString, ReadTxn, StateVector, Text, TextRef, Transact, UndoManager};

use crate::agent_hub::{AgentHub, NETWORK_TIMEOUT};
use crate::crdt::{decode_outgoing_text_update, decode_text_update, text_document};
use crate::document_disk::{DocumentDisk, MaterialiseError};
use crate::document_recovery::{
    ClearOutcome, LoadedSource, PendingUpdate, PersistError, SaveOutcome,
};
use crate::git::context::current_git_file_blob_async;
use crate::git::run_git_sync_bounded;
use crate::tracked_fs::MAX_TRACKED_TEXT_BYTES;

type RoomSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub(crate) struct DocumentRequest {
    pub path: PathBuf,
    pub message: Value,
    pub reply: mpsc::Sender<Value>,
}

#[derive(Clone)]
pub(crate) struct RoomEndpoint {
    pub tx: mpsc::Sender<DocumentRequest>,
    pub relative: String,
    pub ticket: bool,
    dirty: Arc<AtomicBool>,
    projection_refresh: tokio::sync::watch::Sender<u64>,
    force_resync: tokio::sync::watch::Sender<u64>,
}

impl RoomEndpoint {
    pub(crate) fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }

    pub(crate) fn request_projection_refresh(&self) {
        self.projection_refresh
            .send_modify(|rev| *rev = rev.wrapping_add(1));
    }

    pub(crate) fn projection_refresh_generation(&self) -> u64 {
        *self.projection_refresh.borrow()
    }

    pub(crate) fn request_resync(&self) {
        self.force_resync
            .send_modify(|rev| *rev = rev.wrapping_add(1));
    }
}

struct Client {
    path: PathBuf,
    reply: mpsc::Sender<Value>,
    origin: String,
    undo: UndoManager,
    view_initialized: bool,
    ready: bool,
    desynced: bool,
    force_reset_sync: bool,
}

struct FlushPending {
    id: String,
    deadline: tokio::time::Instant,
    ambiguous_error: bool,
}

struct ProjectionPending {
    id: String,
    deadline: tokio::time::Instant,
    shared_base: Option<(String, String)>,
    git_base: Option<(String, String)>,
    personal_base: Option<(String, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MaterialiseOutcome {
    Written,
    Deferred,
    ExternalChange,
    Skipped,
}

#[derive(Clone)]
struct PendingProjection {
    target_text: String,
    expected_personal: Option<String>,
    expected_shared: String,
    expected_disk: Option<String>,
    workspace: String,
    head: String,
    from_disk_merge: bool,
    sent_on_current_socket: bool,
    verified_needed_on_reconnect: bool,
}

struct PendingMaterialise {
    text: String,
    retry_at: tokio::time::Instant,
    attempts: u8,
    generation: u64,
}

enum CheckoutMatch {
    Current,
    Changed,
    TransientError(String),
}

const MAX_PROJECTION_RETRIES: u8 = 2;
const MAX_PROJECTION_DEFERRALS: u8 = 5;
const MAX_DISK_MERGE_RETRIES: u8 = 3;
const MAX_MATERIALISE_RETRIES: u8 = 5;
const MAX_SEED_AMBIGUOUS_RETRIES: u8 = 3;

#[derive(Clone, PartialEq, Eq)]
struct DiskMergeSnapshot {
    base: String,
    shared: String,
    personal: String,
    external: String,
    initial_unknown: bool,
}

struct DiskMerge {
    id: String,
    snapshot: DiskMergeSnapshot,
    server_personal: Option<String>,
    deadline: tokio::time::Instant,
}

struct DiskResolution {
    revision: String,
    snapshot: DiskMergeSnapshot,
    conflicts: Vec<Value>,
    choices: serde_json::Map<String, Value>,
}

struct Room {
    hub: AgentHub,
    id: String,
    relative: String,
    workspace: String,
    ticket: bool,
    doc: Doc,
    text: TextRef,
    doc_corrupted: bool,
    disk: DocumentDisk,
    recovery: PendingUpdate,
    recovery_sources: Vec<LoadedSource>,
    baseline: Option<String>,
    saved_base: bool,
    ticket_writable: bool,
    ticket_initialised: bool,
    git_base: Option<String>,
    git_mode: bool,
    clients: Vec<Client>,
    server_image: StateVector,
    server_state_bytes: usize,
    confirmed_server_updates: Vec<Vec<u8>>,
    last_server_error: Option<(tokio::time::Instant, String)>,
    shared_pending: bool,
    can_seed: bool,
    pending_seed_text: Option<String>,
    seed_ambiguous: bool,
    seed_ambiguous_attempts: u8,
    flush: Option<FlushPending>,
    projection: Option<ProjectionPending>,
    projection_retries: u8,
    projection_rerun: bool,
    projection_deferrals: u8,
    projection_generation: u64,
    projection_refresh: tokio::sync::watch::Receiver<u64>,
    force_resync: tokio::sync::watch::Receiver<u64>,
    pending_projection: Option<PendingProjection>,
    pending_materialise: Option<PendingMaterialise>,
    personal: Option<String>,
    personal_raw: Option<(String, String)>,
    projection_meta: Value,
    variant_requests: HashMap<String, (mpsc::Sender<Value>, PathBuf, String)>,
    disk_merge: Option<DiskMerge>,
    disk_merge_retry_at: Option<tokio::time::Instant>,
    disk_merge_retries: u8,
    disk_resolution: Option<DiskResolution>,
    synced: bool,
    writable: bool,
    terminal: bool,
    terminal_error: Option<String>,
    disk_changed: bool,
    awaiting_projection: bool,
    dirty: Arc<AtomicBool>,
    head: String,
    revision: u64,
    presence_id: String,
    presences: HashMap<String, Value>,
    directory: Vec<Value>,
    last_git_status: Value,
    discussion_updates: bool,
    reservation_updates: bool,
    reservations: Vec<Value>,
    comment_threads: Vec<Value>,
    suggestions: Vec<Value>,
    anchor_fingerprint: String,
    discussion_requests: HashMap<String, (mpsc::Sender<Value>, PathBuf, tokio::time::Instant)>,
    history: Value,
}

pub(crate) struct BindingContext<'a> {
    pub account: &'a str,
    pub revision: u64,
    pub head: String,
    pub workspace: String,
}

pub(crate) fn start(
    hub: AgentHub,
    id: String,
    relative: String,
    ticket: bool,
    context: BindingContext<'_>,
) -> (RoomEndpoint, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel(1024);
    let dirty = Arc::new(AtomicBool::new(true));
    let (projection_refresh_tx, projection_refresh_rx) = tokio::sync::watch::channel(0u64);
    let (force_resync_tx, force_resync_rx) = tokio::sync::watch::channel(0u64);
    let endpoint = RoomEndpoint {
        tx,
        relative: relative.clone(),
        ticket,
        dirty: Arc::clone(&dirty),
        projection_refresh: projection_refresh_tx,
        force_resync: force_resync_tx,
    };
    let (doc, text) = text_document();
    let disk = DocumentDisk::new(
        hub.options(),
        &context.workspace,
        relative.clone(),
        hub.checkout_gate().clone(),
    );
    let options = hub.options();
    let recovery = PendingUpdate::new(
        &options.state,
        &options.repo,
        &context.workspace,
        &options.server,
        context.account,
        &id,
    );
    let room = Room {
        head: context.head,
        revision: context.revision,
        workspace: context.workspace,
        presence_id: format!("agent-presence-{}", Uuid::new_v4()),
        presences: HashMap::new(),
        directory: Vec::new(),
        last_git_status: Value::Null,
        discussion_updates: false,
        reservation_updates: false,
        reservations: Vec::new(),
        comment_threads: Vec::new(),
        suggestions: Vec::new(),
        anchor_fingerprint: String::new(),
        discussion_requests: HashMap::new(),
        history: json!({"type":"history", "entries":[], "headId":""}),
        hub,
        id,
        relative,
        ticket,
        doc,
        text,
        doc_corrupted: false,
        disk,
        recovery,
        recovery_sources: Vec::new(),
        baseline: None,
        saved_base: false,
        ticket_writable: true,
        ticket_initialised: false,
        git_base: None,
        git_mode: false,
        clients: Vec::new(),
        server_image: StateVector::default(),
        server_state_bytes: 0,
        confirmed_server_updates: Vec::new(),
        last_server_error: None,
        shared_pending: false,
        can_seed: false,
        pending_seed_text: None,
        seed_ambiguous: false,
        seed_ambiguous_attempts: 0,
        flush: None,
        projection: None,
        projection_retries: 0,
        projection_rerun: false,
        projection_deferrals: 0,
        projection_generation: 0,
        projection_refresh: projection_refresh_rx,
        force_resync: force_resync_rx,
        pending_projection: None,
        pending_materialise: None,
        personal: None,
        personal_raw: None,
        projection_meta: Value::Null,
        variant_requests: HashMap::new(),
        disk_merge: None,
        disk_merge_retry_at: None,
        disk_merge_retries: 0,
        disk_resolution: None,
        synced: false,
        writable: false,
        terminal: false,
        terminal_error: None,
        disk_changed: false,
        awaiting_projection: !ticket,
        dirty,
    };
    (endpoint, tokio::spawn(room.run(rx)))
}

impl Room {
    fn update_blocker(&self) {
        let git_status = self.last_git_status["status"].as_str();
        // Match JS `repository-sync.mjs:175-180`: non-writable Git states other than
        // `file-outdated` / `branch-outdated` (e.g. `conflict`, `checking`, `git-unavailable`)
        // independently block Git Sync even after initial projection completes.
        let git_blocked = !self.ticket
            && !self.writable
            && !matches!(git_status, Some("file-outdated" | "branch-outdated"));
        let file_outdated_only =
            !self.ticket && !self.writable && git_status == Some("file-outdated");
        let blocks_projection = self.awaiting_projection && !file_outdated_only;
        let dirty = !self.terminal
            && (!self.synced
                || git_blocked
                || self.shared_pending
                || self.pending_seed_text.is_some()
                || self.seed_ambiguous
                || self.pending_projection.is_some()
                || self.disk_changed
                || blocks_projection
                || self.pending_materialise.is_some());
        self.dirty.store(dirty, Ordering::Release);
    }

    fn rebuild_doc_from_updates(
        &mut self,
        updates: &[Vec<u8>],
        force_client_reset: bool,
    ) -> Result<(), String> {
        let (doc, text) = text_document();
        self.doc = doc;
        self.text = text;
        for client in &mut self.clients {
            let mut undo = UndoManager::with_options(yrs::undo::Options {
                capture_timeout_millis: 500,
                tracked_origins: [client.origin.as_str().into()].into(),
                ..Default::default()
            });
            undo.expand_scope(&self.doc, &self.text);
            client.undo = undo;
            client.view_initialized = false;
            client.ready = false;
            if force_client_reset {
                client.force_reset_sync = true;
            }
        }
        for bytes in updates {
            let update = decode_text_update(bytes).map_err(|error| error.to_string())?;
            self.doc
                .transact_mut()
                .apply_update(update)
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    async fn reset_corrupted_doc(&mut self) -> Result<(), String> {
        // Do NOT pass `force_client_reset = true` here: on transient `PersistError::Io`
        // Review's local `Y.Doc` may still hold the user's unpersisted edit for `replay()`.
        if self.shared_pending {
            let loaded = self.recovery.read_all().await?;
            self.rebuild_doc_from_updates(&loaded.updates, false)?;
            self.recovery_sources = loaded.sources;
        } else {
            self.rebuild_doc_from_updates(&[], false)?;
        }
        self.doc_corrupted = false;
        self.server_image = StateVector::default();
        Ok(())
    }

    fn send_all(&mut self, message: Value) {
        if self.workspace != self.hub.workspace() {
            return;
        }
        self.clients.retain(|client| !client.reply.is_closed());
        for client in &self.clients {
            let mut message = message.clone();
            message["path"] = json!(client.path);
            let _ = client.reply.try_send(message);
        }
    }

    async fn send_batch_to_reply(
        reply: &mpsc::Sender<Value>,
        path: &PathBuf,
        items: Vec<Value>,
    ) -> bool {
        for mut item in items {
            item["path"] = json!(path);
            match reply.try_send(item) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(item)) => {
                    if tokio::time::timeout(Duration::from_secs(2), reply.send(item))
                        .await
                        .is_err()
                    {
                        return false;
                    }
                }
                Err(mpsc::error::TrySendError::Closed(_)) => return false,
            }
        }
        true
    }

    async fn send_batch_all(&mut self, items: Vec<Value>) {
        if self.workspace != self.hub.workspace() || items.is_empty() {
            return;
        }
        self.clients.retain(|client| !client.reply.is_closed());
        let recipients: Vec<(mpsc::Sender<Value>, PathBuf)> = self
            .clients
            .iter()
            .map(|c| (c.reply.clone(), c.path.clone()))
            .collect();
        let mut failed: Vec<mpsc::Sender<Value>> = Vec::new();
        for (reply, path) in recipients {
            if !Self::send_batch_to_reply(&reply, &path, items.clone()).await {
                self.hub.disconnect_stalled_client(&reply);
                failed.push(reply);
            }
        }
        if !failed.is_empty() {
            self.clients
                .retain(|client| !failed.iter().any(|bad| client.reply.same_channel(bad)));
        }
    }

    fn status(&mut self, status: &str) {
        if !matches!(status, "online" | "git-branch-outdated") {
            for client in &mut self.clients {
                client.ready = false;
            }
        }
        self.send_all(json!({"type": "documentStatus", "status": status, "localHead": self.head}));
    }

    fn can_emit_document_ready(&self) -> bool {
        let ready_writable = self.writable || (self.ticket && !self.ticket_writable);
        self.synced
            && ready_writable
            && !self.shared_pending
            && self.pending_seed_text.is_none()
            && !self.seed_ambiguous
            && self.pending_projection.is_none()
            && self.pending_materialise.is_none()
            && !self.disk_changed
            && !self.awaiting_projection
    }

    fn is_unseeded_ticket_reader(&self) -> bool {
        self.ticket
            && self.ticket_writable
            && !self.ticket_initialised
            && !self.hub.can_edit(&self.relative)
            && self.server_image.is_empty()
            && self.text.get_string(&self.doc.transact()).is_empty()
            && self.baseline.as_deref().is_some_and(|b| !b.is_empty())
    }

    fn encode_client_full_sync(&self) -> (String, bool) {
        if self.is_unseeded_ticket_reader()
            && let Some(base) = &self.baseline
        {
            let (preview_doc, preview_text) = text_document();
            let bytes = {
                let mut txn = preview_doc.transact_mut();
                preview_text.insert(&mut txn, 0, base);
                txn.encode_state_as_update_v1(&StateVector::default())
            };
            return (STANDARD.encode(bytes), true);
        }
        let update = self
            .doc
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        (
            STANDARD.encode(update),
            self.ticket && !self.ticket_writable,
        )
    }

    fn publish_document(&mut self) {
        self.clients.retain(|client| !client.reply.is_closed());
        let can_be_ready = self.can_emit_document_ready();
        let full = self
            .clients
            .iter()
            .any(|client| !client.desynced && !client.view_initialized)
            .then(|| self.encode_client_full_sync());
        for client in &mut self.clients {
            if client.desynced {
                continue;
            }
            if !client.view_initialized
                && let Some((full_b64, always_reset)) = &full
            {
                let mut sync_msg = json!({
                    "type": "documentSync", "path": client.path, "documentId": self.id, "updateBase64": full_b64,
                });
                if client.force_reset_sync || *always_reset {
                    sync_msg["reset"] = json!(true);
                }
                if client.reply.try_send(sync_msg).is_ok() {
                    client.view_initialized = true;
                    client.force_reset_sync = false;
                }
            }
            if client.view_initialized && !client.ready && can_be_ready {
                client.ready = client
                    .reply
                    .try_send(json!({
                        "type": "documentReady", "path": client.path, "documentId": self.id,
                        "workspace": self.workspace,
                    }))
                    .is_ok();
            }
        }
    }

    fn publish_update(&mut self, bytes: &[u8], origin: Option<&mpsc::Sender<Value>>) {
        if self.workspace != self.hub.workspace() {
            return;
        }
        let encoded = STANDARD.encode(bytes);
        for client in &mut self.clients {
            if client.view_initialized
                && !client.desynced
                && !origin.is_some_and(|sender| client.reply.same_channel(sender))
                && client.reply.try_send(json!({
                    "type": "documentSync", "path": client.path, "documentId": self.id, "updateBase64": encoded,
                })).is_err()
            {
                client.view_initialized = false;
                client.ready = false;
            }
        }
    }

    async fn reset_disk_baseline(&mut self) -> Result<(), String> {
        if self.ticket {
            self.disk_changed = false;
            self.awaiting_projection = false;
            let ticket = self
                .id
                .split_once(':')
                .and_then(|(namespace, _)| namespace.strip_prefix("ticket-"))
                .ok_or("Некорректный идентификатор тикетного документа.")?;
            let snapshot = self.hub.ticket_file(ticket, &self.relative).await?;
            let ticket_meta = &snapshot["ticket"];
            // Match `apps/server/src/ticket-store.mjs:353`: `archivedAt` is `""` for
            // active draft tickets, so absent / null / empty-string / false all mean NOT archived.
            let is_archived = ticket_meta.get("archivedAt").is_some_and(|v| match v {
                Value::Null | Value::Bool(false) => false,
                Value::String(s) => !s.trim().is_empty(),
                _ => true,
            });
            self.ticket_writable = if ticket_meta.is_object() {
                !is_archived
                    && !matches!(ticket_meta["status"].as_str(), Some("applied" | "closed"))
            } else {
                true
            };
            self.ticket_initialised = snapshot["ticketInitialised"] == true;
            self.baseline = snapshot["text"].as_str().map(normalise_line_endings);
            self.git_base = snapshot["gitBase"].as_str().map(normalise_line_endings);
            return Ok(());
        }
        let repo = self.hub.options().repo.clone();
        let spec = format!("{}:{}", self.head, self.relative);
        let git = tokio::task::spawn_blocking(move || {
            let output =
                run_git_sync_bounded(&["show", &spec], &repo, MAX_TRACKED_TEXT_BYTES as usize)
                    .ok()?;
            (output.status == 0).then(|| normalise_line_endings(without_utf8_bom(&output.stdout)))
        })
        .await
        .ok()
        .flatten();
        let actual = self.disk.read().await.ok();
        let saved = self.disk.saved_base().await;
        match saved {
            Some(saved)
                if (saved.head.is_none()
                    || saved.head.as_deref().is_some_and(|h| h != self.head))
                    && actual.is_some()
                    && actual == git =>
            {
                // Checkout moved to a newer HEAD (or migrated from a legacy JS merge-base
                // without `head`) and the working-tree file cleanly matches current Git HEAD:
                // discard the stale merge-base from the previous commit.
                self.saved_base = false;
                self.baseline = git.clone();
            }
            Some(saved) => {
                self.saved_base = true;
                self.baseline = Some(saved.text);
            }
            None => {
                self.saved_base = false;
                self.baseline = git.clone().filter(|base| actual.as_ref() == Some(base));
            }
        }
        self.git_base = git;
        self.git_mode = self.disk.git_mode().await;
        self.disk_changed = self.baseline.is_none() || self.baseline != actual;
        Ok(())
    }

    async fn run(mut self, mut rx: mpsc::Receiver<DocumentRequest>) {
        struct ClearDirtyOnDrop(Arc<AtomicBool>);
        impl Drop for ClearDirtyOnDrop {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _clear_dirty = ClearDirtyOnDrop(Arc::clone(&self.dirty));
        self.pending_seed_text = self.hub.get_pending_seed(self.revision, &self.id);
        let mut lifecycle = self.hub.lifecycle();
        let mut disk_watch = (!self.ticket).then(|| self.disk.watch().ok()).flatten();
        while let Ok(req) = rx.try_recv() {
            if req.message["type"] == "open" {
                self.attach(req);
            }
        }
        match self.recovery.read_all().await.and_then(|loaded| {
            for bytes in &loaded.updates {
                let update = decode_text_update(bytes).map_err(|error| error.to_string())?;
                self.doc
                    .transact_mut()
                    .apply_update(update)
                    .map_err(|error| error.to_string())?;
            }
            if !loaded.sources.is_empty() {
                self.recovery_sources = loaded.sources;
                self.shared_pending = true;
            }
            Ok(())
        }) {
            Ok(()) => {}
            Err(error) => {
                let msg = format!("Не удалось прочитать восстановление документа: {error}");
                if self.clients.is_empty()
                    && let Ok(Some(req)) =
                        tokio::time::timeout(Duration::from_millis(250), rx.recv()).await
                {
                    if req.message["type"] == "open" {
                        self.attach(req);
                    } else {
                        let _ = req.reply.try_send(json!({
                            "type": "error", "path": req.path, "message": msg,
                        }));
                    }
                }
                while let Ok(req) = rx.try_recv() {
                    if req.message["type"] == "open" {
                        self.attach(req);
                    } else {
                        let _ = req.reply.try_send(json!({
                            "type": "error", "path": req.path, "message": msg,
                        }));
                    }
                }
                self.send_all(json!({
                    "type": "documentStatus", "status": "error", "message": msg,
                }));
                self.send_all(json!({
                    "type": "error", "message": msg,
                }));
                return;
            }
        }
        if !self.ticket {
            let _ = self.reset_disk_baseline().await;
        }
        let mut retry = Duration::from_millis(500);
        loop {
            if self.hub.checkout_gate().is_closing()
                || self.revision != self.hub.revision()
                || self.workspace != self.hub.workspace()
            {
                break;
            }
            if self.ticket
                && let Err(error) = self.reset_disk_baseline().await
            {
                self.status("offline");
                self.send_all(json!({
                    "type": "error",
                    "message": format!("Не удалось загрузить базовый снимок тикета: {error}"),
                }));
                tokio::select! {
                    _ = lifecycle.changed() => {}
                    _ = tokio::time::sleep(retry) => {
                        retry = (retry * 2).min(Duration::from_secs(5));
                    }
                    _ = self.force_resync.changed() => {
                        retry = Duration::from_millis(500);
                    }
                    request = rx.recv() => {
                        let Some(request) = request else { break; };
                        self.register_offline(request);
                    }
                }
                self.clients.retain(|client| !client.reply.is_closed());
                if self.clients.is_empty()
                    && rx.is_empty()
                    && !self.shared_pending
                    && self.pending_seed_text.is_none()
                    && self.pending_projection.is_none()
                {
                    break;
                }
                continue;
            }
            if self.doc_corrupted
                && let Err(error) = self.reset_corrupted_doc().await
            {
                self.send_all(json!({
                    "type": "error",
                    "message": format!("Не удалось восстановить состояние документа: {error}"),
                }));
                break;
            }
            self.synced = false;
            self.writable = false;
            self.can_seed = false;
            self.seed_ambiguous = false;
            if !self.ticket {
                self.awaiting_projection = true;
            }
            for client in &mut self.clients {
                client.view_initialized = false;
                client.ready = false;
            }
            self.projection = None;
            self.projection_retries = 0;
            self.projection_rerun = false;
            self.projection_deferrals = 0;
            self.pending_materialise = None;
            if let Some(pending) = self.pending_projection.as_mut() {
                pending.sent_on_current_socket = false;
                pending.verified_needed_on_reconnect = true;
            }
            self.variant_requests.clear();
            self.disk_merge = None;
            self.disk_merge_retry_at = None;
            self.disk_merge_retries = 0;
            self.disk_resolution = None;
            self.flush = None;
            self.server_image = StateVector::default();
            self.server_state_bytes = 0;
            self.confirmed_server_updates.clear();
            self.last_server_error = None;
            self.update_blocker();
            let connection = tokio::select! {
                biased;
                _ = lifecycle.changed() => continue,
                result = self.connect() => result,
            };
            match connection {
                Ok(mut socket) => {
                    if let Err(error) = self
                        .serve(&mut socket, &mut rx, &mut lifecycle, &mut disk_watch)
                        .await
                    {
                        self.send_all(json!({"type": "error", "message": error}));
                    }
                    let _ =
                        tokio::time::timeout(Duration::from_millis(250), socket.close(None)).await;
                }
                Err(_) => self.status("offline"),
            }
            if self.terminal
                || self.workspace != self.hub.workspace()
                || self.hub.checkout_gate().is_closing()
                || self.revision != self.hub.revision()
                || rx.is_closed()
            {
                break;
            }
            let head = self.hub.head();
            if head != self.head {
                self.head = head;
                self.awaiting_projection = !self.ticket;
                if !self.ticket {
                    let _ = self.reset_disk_baseline().await;
                }
                retry = Duration::from_millis(500);
                continue;
            }
            self.status("offline");
            tokio::select! {
                _ = lifecycle.changed() => {}
                _ = tokio::time::sleep(retry) => {
                    retry = (retry * 2).min(Duration::from_secs(5));
                }
                _ = self.force_resync.changed() => {
                    retry = Duration::from_millis(500);
                }
                request = rx.recv() => {
                    let Some(request) = request else { break; };
                    self.register_offline(request);
                }
            }
            self.clients.retain(|client| !client.reply.is_closed());
            if self.clients.is_empty()
                && rx.is_empty()
                && !self.shared_pending
                && self.pending_seed_text.is_none()
                && self.pending_projection.is_none()
            {
                break;
            }
        }
    }

    fn register_offline(&mut self, request: DocumentRequest) {
        if request.message["type"] == "open" {
            self.attach(request);
            self.status("connecting");
        } else {
            let _ = request.reply.try_send(json!({
                "type": "error", "path": request.path, "message": "Нет соединения с документом.",
            }));
        }
    }

    async fn connect(&self) -> Result<RoomSocket, String> {
        let mut url =
            url::Url::parse(&self.hub.options().server).map_err(|error| error.to_string())?;
        url.query_pairs_mut()
            .append_pair("document", &self.id)
            .append_pair("fastOpen", "1");
        if !self.ticket {
            url.query_pairs_mut().append_pair("head", &self.head);
            if let Ok(blob) =
                current_git_file_blob_async(&self.hub.options().repo, &self.relative).await
            {
                url.query_pairs_mut().append_pair("blob", &blob);
            }
        }
        let mut request = url
            .as_str()
            .into_client_request()
            .map_err(|error| error.to_string())?;
        request.headers_mut().insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {}", self.hub.token().as_str())
                .parse()
                .map_err(|_| "Некорректный токен Hub.")?,
        );
        let mut config = WebSocketConfig::default();
        config.max_message_size = Some(MAX_MESSAGE_BYTES);
        config.max_frame_size = Some(MAX_MESSAGE_BYTES);
        let connect = tokio_tungstenite::connect_async_with_config(request, Some(config), false);
        match tokio::time::timeout(NETWORK_TIMEOUT, connect).await {
            Ok(Ok((socket, _))) => Ok(socket),
            Ok(Err(tokio_tungstenite::tungstenite::Error::Http(response)))
                if matches!(response.status().as_u16(), 401 | 403) =>
            {
                self.hub.reject_session_if_revision(self.revision);
                Err("Сервер отклонил сессию Hub.".into())
            }
            _ => Err("Не удалось подключиться к документу.".into()),
        }
    }

    async fn serve(
        &mut self,
        socket: &mut RoomSocket,
        rx: &mut mpsc::Receiver<DocumentRequest>,
        lifecycle: &mut tokio::sync::watch::Receiver<u64>,
        disk_watch: &mut Option<(
            notify::RecommendedWatcher,
            tokio::sync::watch::Receiver<u64>,
        )>,
    ) -> Result<(), String> {
        use tokio::time::{Instant, sleep_until};
        self.status("syncing");
        let mut idle = Instant::now() + Duration::from_secs(15);
        let mut disk_check_at = None;
        let mut heartbeat = tokio::time::interval(Duration::from_secs(10));
        heartbeat.tick().await;
        loop {
            tokio::select! {
                biased;
                _ = lifecycle.changed() => return Ok(()),
                frame = socket.next() => {
                    let Some(frame) = frame else { return Ok(()); };
                    idle = Instant::now() + Duration::from_secs(15);
                    match frame.map_err(|error| error.to_string())? {
                        Message::Binary(bytes) => {
                            let incoming_len = bytes.len();
                            let was_unseeded_reader = self.is_unseeded_ticket_reader();
                            let update_has_ops;
                            {
                                let update = decode_text_update(&bytes).map_err(|error| error.to_string())?;
                                let sv = update.state_vector();
                                update_has_ops = !sv.is_empty();
                                if !self.synced {
                                    if self.ticket && self.shared_pending {
                                        self.confirmed_server_updates.push(bytes.to_vec());
                                    }
                                    self.server_state_bytes =
                                        self.server_state_bytes.saturating_add(incoming_len);
                                }
                                self.server_image.merge(sv);
                                if let Err(error) = self.doc.transact_mut().apply_update(update) {
                                    self.doc_corrupted = true;
                                    return Err(error.to_string());
                                }
                            }
                            if self.synced {
                                if !self.shared_pending {
                                    let next_est =
                                        self.server_state_bytes.saturating_add(incoming_len);
                                    self.server_state_bytes = if next_est > MAX_ROOM_STATE_BYTES / 2
                                    {
                                        estimate_gc_state_bytes(&self.doc)
                                    } else {
                                        next_est
                                    };
                                } else {
                                    self.server_state_bytes =
                                        self.server_state_bytes.saturating_add(incoming_len);
                                }
                                if was_unseeded_reader && update_has_ops {
                                    // Transition seamlessly from local baseline preview to the
                                    // authoritative server CRDT via `reset: true`.
                                    self.ticket_initialised = true;
                                    for client in &mut self.clients {
                                        client.view_initialized = false;
                                        client.force_reset_sync = true;
                                    }
                                    self.publish_document();
                                } else {
                                    self.publish_update(&bytes, None);
                                    self.publish_document();
                                }
                                self.republish_anchored_collaboration().await;
                                self.publish_presence();
                                self.trigger_projection_refresh(socket).await?;
                            }
                        }
                        Message::Text(raw) => {
                            let message = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
                            validate_server_message(&message)?;
                            self.receive(socket, message).await?;
                            if self.terminal {
                                return Ok(());
                            }
                        }
                        Message::Close(frame) => {
                            if let Some(frame) = frame {
                                let code = u16::from(frame.code);
                                if crate::session::is_session_rejected(code, &frame.reason) {
                                    self.hub.reject_session_if_revision(self.revision);
                                } else if self.shared_pending
                                    && self.flush.is_some()
                                    && is_definite_size_limit_close(
                                        code,
                                        &frame.reason,
                                        self.last_server_error.as_ref(),
                                    )
                                {
                                    self.quarantine_oversized_recovery(&format!(
                                        "Сервер отклонил восстановление по лимиту размера ({}).",
                                        frame.reason
                                    ))
                                    .await;
                                    return Ok(());
                                } else if code == 4002 && !self.ticket {
                                    self.terminal = true;
                                    self.status("git-branch-merged");
                                } else if code == 1001 && self.ticket
                                    && matches!(frame.reason.as_str(), "Ticket deleted" | "Ticket file removed")
                                {
                                    self.terminal = true;
                                    if self.hub.consume_ticket_removal(&self.id, &frame.reason) {
                                        let _ = self.recovery.clear_confirmed(&self.recovery_sources).await?;
                                        self.recovery_sources.clear();
                                    }
                                    let ticket_id = self.id.split_once(':').and_then(|(namespace, _)| namespace.strip_prefix("ticket-"));
                                    self.send_all(json!({"type":"ticketUnavailable","ticketId":ticket_id,
                                        "reason": if frame.reason == "Ticket deleted" { "deleted" } else { "file-removed" }}));
                                }
                            }
                            return Ok(());
                        }
                        Message::Ping(payload) => send(socket, Message::Pong(payload)).await?,
                        _ => {}
                    }
                }
                changed = self.force_resync.changed() => {
                    if changed.is_ok() {
                        return Err("Очередь документа была переполнена; выполняется повторная синхронизация.".into());
                    }
                }
                request = rx.recv() => {
                    let Some(request) = request else { return Ok(()); };
                    self.handle(socket, request).await?;
                }
                changed = async {
                    if let Some((_, events)) = disk_watch {
                        events.changed().await.is_ok()
                    } else {
                        std::future::pending().await
                    }
                } => {
                    if changed {
                        disk_check_at = Some(Instant::now() + Duration::from_millis(100));
                    } else {
                        *disk_watch = None;
                    }
                }
                _ = async {
                    if let Some(deadline) = disk_check_at {
                        sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    disk_check_at = None;
                    if self.check_disk(socket).await? {
                        disk_check_at = Some(Instant::now() + self.hub.materialise_retry_delay());
                    }
                }
                _ = async {
                    if let Some(flush) = &self.flush {
                        sleep_until(flush.deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    return Err("Истекло время подтверждения сохранения документа.".into());
                }
                _ = async {
                    if let Some(proj) = &self.projection {
                        sleep_until(proj.deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    self.projection = None;
                    if self.projection_retries < MAX_PROJECTION_RETRIES {
                        self.projection_retries += 1;
                        self.request_projection(socket).await?;
                    } else {
                        return Err("Истекло время ожидания персональной проекции документа.".into());
                    }
                }
                _ = async {
                    let deadline = self
                        .disk_merge
                        .as_ref()
                        .map(|merge| merge.deadline)
                        .or(self.disk_merge_retry_at);
                    if let Some(deadline) = deadline {
                        sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    self.disk_merge = None;
                    self.disk_merge_retry_at = None;
                    if self.disk_changed {
                        if self.disk_merge_retries < MAX_DISK_MERGE_RETRIES {
                            self.disk_merge_retries += 1;
                            match self.disk.read().await {
                                Ok(disk) => {
                                    self.request_disk_merge(socket, disk).await?;
                                }
                                Err(_) => {
                                    self.disk_merge_retry_at =
                                        Some(Instant::now() + self.hub.disk_merge_timeout());
                                }
                            }
                            if self.disk_changed
                                && self.disk_merge.is_none()
                                && self.disk_merge_retry_at.is_none()
                                && self.pending_projection.is_none()
                                && !self.shared_pending
                            {
                                self.disk_merge_retry_at =
                                    Some(Instant::now() + self.hub.disk_merge_timeout());
                            }
                        } else {
                            return Err("Истекло время ожидания сверки файла с Hub.".into());
                        }
                    }
                }
                _ = async {
                    if let Some(pending) = &self.pending_materialise {
                        sleep_until(pending.retry_at).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    if let Some(pending) = self.pending_materialise.take() {
                        self.retry_materialise(socket, pending).await?;
                    }
                }
                Ok(()) = self.projection_refresh.changed() => {
                    self.trigger_projection_refresh(socket).await?;
                }
                _ = heartbeat.tick() => {
                    self.clients.retain(|client| !client.reply.is_closed());
                    if self.clients.is_empty()
                        && !self.shared_pending
                        && self.pending_projection.is_none()
                    {
                        return Ok(());
                    }
                    if self.synced {
                        send(socket, Message::Ping(Vec::new().into())).await?;
                    }
                    if (disk_watch.is_none() || (self.disk_changed && self.disk_resolution.is_none()))
                        && self.check_disk(socket).await?
                    {
                        disk_check_at = Some(Instant::now() + self.hub.materialise_retry_delay());
                    }
                }
                _ = sleep_until(idle) => return Err("Истекло время ожидания документа Hub.".into()),
            }
        }
    }

    async fn handle_disk_reverted_to_baseline(
        &mut self,
        socket: &mut RoomSocket,
    ) -> Result<(), String> {
        self.disk_resolution = None;
        self.disk_merge = None;
        self.disk_merge_retry_at = None;
        self.disk_merge_retries = 0;
        self.disk_changed = false;
        self.send_all(json!({"type": "externalConflictReset", "source": "disk"}));
        self.update_blocker();
        if self.awaiting_projection {
            self.request_projection(socket).await?;
        } else if self.pending_materialise.is_none() {
            self.publish_document();
        }
        Ok(())
    }

    async fn check_disk(&mut self, socket: &mut RoomSocket) -> Result<bool, String> {
        if self.ticket || !self.hub.can_edit(&self.relative) {
            return Ok(false);
        }
        let disk = match self.disk.read().await {
            Ok(disk) => disk,
            Err(_) => {
                // Transient read failure (e.g. exclusive file lock on Windows) is NOT
                // a confirmed external edit: preserve pending materialisation / merge
                // state and ask the caller to reschedule check_disk() regardless of disk_changed.
                if self.disk_changed
                    && self.disk_merge.is_none()
                    && self.disk_merge_retry_at.is_none()
                    && self.pending_projection.is_none()
                    && !self.shared_pending
                {
                    self.disk_merge_retry_at =
                        Some(tokio::time::Instant::now() + self.hub.disk_merge_timeout());
                }
                return Ok(true);
            }
        };
        let changed = self.baseline.as_deref() != Some(disk.as_str());
        let external_changed = self
            .disk_resolution
            .as_ref()
            .is_some_and(|resolution| resolution.snapshot.external != disk);
        if external_changed {
            self.disk_resolution = None;
            self.disk_merge = None;
            self.disk_merge_retry_at = None;
            self.disk_merge_retries = 0;
            self.send_all(json!({"type": "externalConflictReset", "source": "disk"}));
        }
        if !changed && self.disk_changed {
            self.handle_disk_reverted_to_baseline(socket).await?;
            return Ok(false);
        }
        if changed && !self.disk_changed {
            self.disk_resolution = None;
            self.disk_merge = None;
            self.disk_merge_retry_at = None;
            self.disk_merge_retries = 0;
            self.pending_materialise = None;
            self.send_all(json!({
                "type": "notice", "message": "Файл изменён вне Review. Автоматическая запись приостановлена.",
            }));
        }
        self.disk_changed = changed;
        self.update_blocker();
        if !changed {
            if self.pending_materialise.is_none() {
                self.publish_document();
            }
        } else if self.disk_resolution.is_none() && self.pending_projection.is_none() {
            self.request_disk_merge(socket, disk).await?;
        }
        Ok(false)
    }

    fn attach(&mut self, request: DocumentRequest) {
        if let Some(existing) = self
            .clients
            .iter_mut()
            .find(|client| client.reply.same_channel(&request.reply))
        {
            let was_desynced = existing.desynced;
            existing.path = request.path;
            existing.view_initialized = false;
            existing.ready = false;
            existing.desynced = false;
            if was_desynced {
                existing.force_reset_sync = true;
            }
            return;
        }
        let origin = Uuid::new_v4().to_string();
        let mut undo = UndoManager::with_options(yrs::undo::Options {
            capture_timeout_millis: 500,
            tracked_origins: [origin.as_str().into()].into(),
            ..Default::default()
        });
        undo.expand_scope(&self.doc, &self.text);
        self.clients.push(Client {
            path: request.path,
            reply: request.reply,
            origin,
            undo,
            view_initialized: false,
            ready: false,
            desynced: false,
            force_reset_sync: false,
        });
    }

    fn is_client_desynced(&self, reply: &mpsc::Sender<Value>) -> bool {
        self.clients
            .iter()
            .any(|client| client.reply.same_channel(reply) && client.desynced)
    }

    fn mark_client_desynced(&mut self, reply: &mpsc::Sender<Value>, path: &PathBuf, message: &str) {
        if let Some(client) = self
            .clients
            .iter_mut()
            .find(|client| client.reply.same_channel(reply))
        {
            client.desynced = true;
            client.ready = false;
        }
        let _ = reply.try_send(json!({
            "type": "documentStatus",
            "path": path,
            "status": "crdt-desynced",
            "message": message,
        }));
        let _ = reply.try_send(json!({
            "type": "error",
            "path": path,
            "message": message,
        }));
    }

    async fn handle(
        &mut self,
        socket: &mut RoomSocket,
        request: DocumentRequest,
    ) -> Result<(), String> {
        match request.message["type"].as_str() {
            Some("open") => {
                let path = request.path.clone();
                let reply = request.reply.clone();
                self.attach(request);
                if let Some(msg) = &self.terminal_error {
                    let _ = reply.try_send(json!({
                        "type": "documentStatus",
                        "path": path,
                        "status": "error",
                        "message": msg,
                    }));
                    let _ = reply.try_send(json!({
                        "type": "error",
                        "path": path,
                        "message": msg,
                    }));
                } else if self.synced {
                    self.publish_client_view(&reply, &path).await;
                }
            }
            Some("close") => self
                .clients
                .retain(|client| !client.reply.same_channel(&request.reply)),
            Some(command @ ("reviewUpdate" | "edit" | "snapshot" | "undo" | "redo")) => {
                // Run pure input validation and scratch-doc delta inspection BEFORE checking
                // write permissions or waiting on CheckoutGate so no-op `replay()` frames
                // (including >8 MiB full-state replays up to 12 MiB) are ignored silently
                // without spurious errors for either read-only or editor clients.
                let prepared_review = if command == "reviewUpdate" {
                    if self.is_client_desynced(&request.reply) {
                        let _ = request.reply.try_send(json!({
                            "type": "error", "path": request.path,
                            "message": "Вкладка рассинхронизирована после отклонённой правки; сохраните черновик и перезагрузите вкладку.",
                        }));
                        return Ok(());
                    }
                    if request.message["documentId"] != self.id {
                        let _ = request.reply.try_send(json!({
                            "type": "error", "path": request.path,
                            "message": "CRDT-апдейт относится к другому документу.",
                        }));
                        return Ok(());
                    }
                    let Some(encoded) = request.message["updateBase64"].as_str() else {
                        let _ = request.reply.try_send(json!({
                            "type": "error", "path": request.path,
                            "message": "Отсутствует полезная нагрузка CRDT-апдейта.",
                        }));
                        return Ok(());
                    };
                    if encoded.len() > MAX_MESSAGE_BYTES.div_ceil(3) * 4 {
                        self.mark_client_desynced(
                            &request.reply,
                            &request.path,
                            "CRDT-апдейт превышает допустимый лимит сообщения (12 МиБ); сохраните черновик и перезагрузите вкладку.",
                        );
                        return Ok(());
                    }
                    let bytes = match STANDARD.decode(encoded) {
                        Ok(bytes) => bytes,
                        Err(error) => {
                            let _ = request.reply.try_send(json!({
                                "type": "error", "path": request.path,
                                "message": format!("Некорректный base64 CRDT-апдейта: {error}"),
                            }));
                            return Ok(());
                        }
                    };
                    if bytes.len() > MAX_MESSAGE_BYTES {
                        self.mark_client_desynced(
                            &request.reply,
                            &request.path,
                            "CRDT-апдейт превышает допустимый лимит сообщения (12 МиБ); сохраните черновик и перезагрузите вкладку.",
                        );
                        return Ok(());
                    }
                    if bytes == [0, 0] {
                        return Ok(());
                    }
                    let preview = match self.preview_review_update(&bytes) {
                        Ok(preview) => preview,
                        Err((true, message)) => {
                            self.mark_client_desynced(&request.reply, &request.path, &message);
                            return Ok(());
                        }
                        Err((false, message)) => {
                            let _ = request.reply.try_send(json!({
                                "type": "error", "path": request.path,
                                "message": message,
                            }));
                            return Ok(());
                        }
                    };
                    let Some(diff) = preview else {
                        // No-op replay against current room state: ignore silently.
                        return Ok(());
                    };
                    if diff.len() > MAX_CRDT_UPDATE_BYTES {
                        self.mark_client_desynced(
                            &request.reply,
                            &request.path,
                            "CRDT-апдейт превышает допустимый лимит сервера (8 МиБ); сохраните черновик и перезагрузите вкладку.",
                        );
                        return Ok(());
                    }
                    let decoded_diff = match decode_outgoing_text_update(&diff) {
                        Ok(decoded) => decoded,
                        Err(error) => {
                            self.mark_client_desynced(
                                &request.reply,
                                &request.path,
                                &format!("Некорректный CRDT-апдейт: {error}"),
                            );
                            return Ok(());
                        }
                    };
                    Some((diff, decoded_diff))
                } else {
                    None
                };
                let can_write_now = || {
                    let attached = self.clients.iter().position(|client| {
                        client.reply.same_channel(&request.reply) && !client.desynced
                    });
                    if attached.is_none()
                        || !self.synced
                        || !self.writable
                        || self.seed_ambiguous
                        || self.pending_seed_text.is_some()
                        || self.awaiting_projection
                        || self.disk_changed
                        || self.hub.checkout_gate().is_closing()
                        || self.hub.revision() != self.revision
                        || self.hub.head() != self.head
                        || self.hub.workspace() != self.workspace
                        || !self.hub.workspace_ready()
                        || !self.hub.can_edit(&self.relative)
                    {
                        None
                    } else {
                        attached
                    }
                };
                if can_write_now().is_none() {
                    let _ = request.reply.try_send(json!({
                        "type": "error", "path": request.path, "message": "Запись документа сейчас недоступна.",
                    }));
                    return Ok(());
                }
                let permit = self.hub.checkout_gate().document_write().await;
                let attached = permit.as_ref().and_then(|_| can_write_now());
                let Some(client_index) = attached else {
                    let _ = request.reply.try_send(json!({
                        "type": "error", "path": request.path, "message": "Запись документа сейчас недоступна.",
                    }));
                    return Ok(());
                };
                let client_origin = self.clients[client_index].origin.clone();
                let update = if let Some((diff, decoded_diff)) = prepared_review {
                    let mut txn = self.doc.transact_mut_with(client_origin.as_str());
                    if let Err(error) = txn.apply_update(decoded_diff) {
                        self.doc_corrupted = true;
                        return Err(format!("Не удалось применить CRDT-апдейт: {error}"));
                    }
                    let store = ReadTxn::store(&txn);
                    if txn.encode_update_v1() == [0, 0]
                        && store.pending_update().is_none()
                        && store.pending_ds().is_none()
                    {
                        return Ok(());
                    }
                    diff
                } else if command == "edit" {
                    let applied = (|| -> Result<Option<Vec<u8>>, String> {
                        let position_byte = request.message["positionByte"]
                            .as_u64()
                            .and_then(|v| usize::try_from(v).ok())
                            .ok_or("Некорректное смещение правки.")?;
                        let delete_bytes = match request.message.get("deleteBytes") {
                            None => 0usize,
                            Some(v) => v
                                .as_u64()
                                .and_then(|n| usize::try_from(n).ok())
                                .ok_or("Некорректная длина удаляемого фрагмента.")?,
                        };
                        let inserted = decode_base64_utf8_bounded(
                            &request.message["insertBase64"],
                            MAX_CRDT_UPDATE_BYTES,
                        )?;
                        let source = self.text.get_string(&self.doc.transact());
                        let end_byte = position_byte
                            .checked_add(delete_bytes)
                            .ok_or("Смещение правки выходит за пределы документа.")?;
                        let start = utf8_byte_offset_to_utf16_index(&source, position_byte)
                            .map_err(|e| e.to_string())?;
                        let end = utf8_byte_offset_to_utf16_index(&source, end_byte)
                            .map_err(|e| e.to_string())?;
                        let resulting_bytes = source
                            .len()
                            .saturating_sub(delete_bytes)
                            .saturating_add(inserted.len());
                        if resulting_bytes > MAX_ROOM_STATE_BYTES {
                            return Err("Размер документа превышает допустимый лимит.".into());
                        }
                        if end == start && inserted.is_empty() {
                            return Ok(None);
                        }
                        self.ensure_text_mutation_within_limits(start, end, &inserted)?;
                        let mut txn = self.doc.transact_mut_with(client_origin.as_str());
                        if end > start {
                            self.text
                                .remove_range(&mut txn, start as u32, (end - start) as u32);
                        }
                        if !inserted.is_empty() {
                            self.text.insert(&mut txn, start as u32, &inserted);
                        }
                        let bytes = txn.encode_update_v1();
                        Ok((bytes != [0, 0]).then_some(bytes))
                    })();
                    match applied {
                        Ok(Some(bytes)) => bytes,
                        Ok(None) => return Ok(()),
                        Err(message) => {
                            let _ = request.reply.try_send(json!({
                                "type": "error", "path": request.path, "message": message,
                            }));
                            return Ok(());
                        }
                    }
                } else if command == "snapshot" {
                    let applied = (|| -> Result<Option<Vec<u8>>, String> {
                        let next_text = decode_base64_utf8_bounded(
                            &request.message["textBase64"],
                            MAX_ROOM_STATE_BYTES,
                        )?;
                        let source = self.text.get_string(&self.doc.transact());
                        let Some(edit) = compute_single_replace(&source, &next_text) else {
                            return Ok(None);
                        };
                        if edit.insert_text.len() > MAX_CRDT_UPDATE_BYTES {
                            return Err(
                                "Размер правки превышает допустимый лимит сервера (8 МиБ).".into(),
                            );
                        }
                        let start = utf8_byte_offset_to_utf16_index(&source, edit.position_byte)
                            .map_err(|e| e.to_string())?;
                        let end = utf8_byte_offset_to_utf16_index(
                            &source,
                            edit.position_byte + edit.delete_bytes,
                        )
                        .map_err(|e| e.to_string())?;
                        self.ensure_text_mutation_within_limits(start, end, &edit.insert_text)?;
                        let mut txn = self.doc.transact_mut_with(client_origin.as_str());
                        if end > start {
                            self.text
                                .remove_range(&mut txn, start as u32, (end - start) as u32);
                        }
                        if !edit.insert_text.is_empty() {
                            self.text.insert(&mut txn, start as u32, &edit.insert_text);
                        }
                        let bytes = txn.encode_update_v1();
                        Ok((bytes != [0, 0]).then_some(bytes))
                    })();
                    match applied {
                        Ok(Some(bytes)) => bytes,
                        Ok(None) => return Ok(()),
                        Err(message) => {
                            let _ = request.reply.try_send(json!({
                                "type": "error", "path": request.path, "message": message,
                            }));
                            return Ok(());
                        }
                    }
                } else {
                    let before = self.doc.transact().state_vector();
                    let changed = if command == "undo" {
                        self.clients[client_index].undo.undo_blocking()
                    } else {
                        self.clients[client_index].undo.redo_blocking()
                    };
                    if !changed {
                        return Ok(());
                    }
                    let diff = self.doc.transact().encode_diff_v1(&before);
                    let full_len = self
                        .doc
                        .transact()
                        .encode_state_as_update_v1(&StateVector::default())
                        .len();
                    if diff.len() > MAX_CRDT_UPDATE_BYTES
                        || full_len > MAX_MESSAGE_BYTES
                        || self.server_state_bytes.saturating_add(diff.len()) > MAX_ROOM_STATE_BYTES
                    {
                        // Do NOT attempt a reverse redo/undo: in Yjs/yrs that allocates new
                        // client clocks instead of rolling back the transaction. Mark the live
                        // Doc corrupted so the room reconnects and rebuilds a clean Doc and
                        // UndoManager from confirmed server state + persisted recovery.
                        self.doc_corrupted = true;
                        drop(permit);
                        let msg = "Операция отмены/повтора превышает допустимый лимит CRDT; восстановление подтверждённого состояния.";
                        let _ = request.reply.try_send(json!({
                            "type": "error", "path": request.path,
                            "message": msg,
                        }));
                        return Err(msg.into());
                    }
                    diff
                };
                if update.len() > MAX_CRDT_UPDATE_BYTES {
                    self.doc_corrupted = true;
                    return Err(
                        "Размер CRDT-апдейта превышает допустимый лимит сервера (8 МиБ).".into(),
                    );
                }
                match self.persist_pending().await {
                    Ok(()) => {}
                    Err(PersistError::Oversized(message)) => {
                        self.doc_corrupted = true;
                        drop(permit);
                        let _ = request.reply.try_send(json!({
                            "type": "error", "path": request.path, "message": message,
                        }));
                        return Err(message);
                    }
                    Err(PersistError::MergedNeedResync(message)) => {
                        if let Some(permit) = &permit {
                            self.hub.edit_started(permit);
                        }
                        drop(permit);
                        return Err(message);
                    }
                    Err(PersistError::Io(error)) => {
                        // Roll back unpersisted in-memory mutation via clean reconnect/reset
                        // so the edit is neither silently lost nor misclassified as a no-op replay.
                        self.doc_corrupted = true;
                        drop(permit);
                        let _ = request.reply.try_send(json!({
                            "type": "error", "path": request.path,
                            "message": format!("Не удалось сохранить локальное восстановление: {error}"),
                        }));
                        return Err(error);
                    }
                }
                if let Some(permit) = &permit {
                    self.hub.edit_started(permit);
                }
                self.shared_pending = true;
                self.server_state_bytes = self.server_state_bytes.saturating_add(update.len());
                self.update_blocker();
                drop(permit);
                self.publish_update(
                    &update,
                    (command == "reviewUpdate").then_some(&request.reply),
                );
                send(socket, Message::Binary(update.into())).await?;
                self.request_flush(socket).await?;
                self.publish_document();
                self.republish_anchored_collaboration().await;
            }
            Some("documentVariantsRequest") => self.publish_variants(),
            Some("documentVariantRequest") if self.synced && !self.ticket => {
                self.variant_requests
                    .retain(|_, (reply, _, _)| !reply.is_closed());
                if self.variant_requests.len() >= 32 {
                    return Ok(());
                }
                let id = Uuid::new_v4().to_string();
                let epoch = request.message["variantEpoch"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned();
                self.variant_requests
                    .insert(id.clone(), (request.reply, request.path, epoch));
                send_json(
                    socket,
                    json!({
                        "type":"personal-projection-get","requestId":id,
                        "subjectAuthorId":request.message["authorId"],
                        "author":self.hub.options().user,"color":self.hub.options().color,
                    }),
                )
                .await?;
            }
            Some("personalFileMaterialize")
                if matches!(request.message["mode"].as_str(), Some("git" | "mine"))
                    && !self.is_client_desynced(&request.reply)
                    && !self.ticket
                    && self.writable
                    && !self.disk_changed
                    && self.hub.can_edit(&self.relative) =>
            {
                let git_mode = request.message["mode"] == "git";
                let next = if git_mode {
                    self.git_base.clone()
                } else {
                    self.personal.clone()
                };
                if let Some(next) = next {
                    self.disk.save_mode(git_mode).await?;
                    self.git_mode = git_mode;
                    let outcome = self.materialise(next).await;
                    let deferred = outcome != MaterialiseOutcome::Written;
                    let status_message = match outcome {
                        MaterialiseOutcome::Written if git_mode => {
                            "В рабочий файл записывается чистая версия Git HEAD."
                        }
                        MaterialiseOutcome::Written => {
                            "Рабочий файл содержит Git HEAD и только ваши изменения."
                        }
                        MaterialiseOutcome::Deferred | MaterialiseOutcome::ExternalChange => {
                            "Файл временно занят или изменён; запись будет повторена автоматически."
                        }
                        MaterialiseOutcome::Skipped => {
                            "Ожидается подтверждение текущих правок; режим файла будет применён после синхронизации."
                        }
                    };
                    self.send_all(json!({
                        "type": "personalFileStatus",
                        "mode": request.message["mode"],
                        "deferred": deferred,
                        "message": status_message,
                    }));
                    self.publish_variants();
                }
            }
            Some("personalFileSelectionSet")
                if !self.is_client_desynced(&request.reply)
                    && !self.ticket
                    && self.writable
                    && !self.disk_changed
                    && !self.awaiting_projection
                    && !self.shared_pending
                    && self.pending_projection.is_none()
                    && self.hub.can_edit(&self.relative) =>
            {
                let (Some(git), Some(local)) = (&self.git_base, &self.baseline) else {
                    return Ok(());
                };
                let shared = self.text.get_string(&self.doc.transact());
                if request.message["revision"]
                    != hash_text(&json!([git, shared, local]).to_string())
                {
                    self.publish_variants();
                    return Ok(());
                }
                let change = request.message["changeId"].as_str().unwrap_or("");
                let next = set_localisation_selection(
                    git,
                    &shared,
                    local,
                    change,
                    request.message["include"] == 1,
                )?;
                let expected_disk = self.baseline.clone();
                let expected_personal = self.personal.clone();
                self.disk.save_mode(false).await?;
                self.git_mode = false;
                self.projection = None;
                self.pending_materialise = None;
                self.awaiting_projection = true;
                self.pending_projection = Some(PendingProjection {
                    target_text: next.clone(),
                    expected_personal,
                    expected_shared: shared,
                    expected_disk,
                    workspace: self.workspace.clone(),
                    head: self.head.clone(),
                    from_disk_merge: false,
                    sent_on_current_socket: true,
                    verified_needed_on_reconnect: false,
                });
                self.update_blocker();
                send_json(
                    socket,
                    json!({
                        "type":"personal-projection-set","text":next,
                        "author":self.hub.options().user,"color":self.hub.options().color,
                    }),
                )
                .await?;
                self.request_flush(socket).await?;
            }
            Some("externalConflictResolve") if request.message["source"] == "disk" => {
                if !self
                    .clients
                    .iter()
                    .any(|client| client.reply.same_channel(&request.reply) && !client.desynced)
                {
                    return Ok(());
                }
                let disk = self.disk.read().await?;
                let external_changed = self
                    .disk_resolution
                    .as_ref()
                    .is_some_and(|resolution| resolution.snapshot.external != disk);
                if external_changed {
                    self.disk_resolution = None;
                    self.disk_merge = None;
                    self.disk_merge_retry_at = None;
                    self.disk_merge_retries = 0;
                    self.send_all(json!({"type": "externalConflictReset", "source": "disk"}));
                    self.request_disk_merge(socket, disk).await?;
                    return Ok(());
                }
                if let Some(resolution) = &mut self.disk_resolution
                    && let Some(conflict) = resolution
                        .conflicts
                        .iter()
                        .find(|conflict| conflict["conflictId"] == request.message["conflictId"])
                    && let Some(key) = conflict["key"].as_str()
                {
                    resolution
                        .choices
                        .insert(key.to_owned(), request.message["choice"].clone());
                    // Supersede any in-flight merge check so stale responses are ignored.
                    self.disk_merge = None;
                    self.disk_merge_retry_at = None;
                    self.disk_merge_retries = 0;
                    self.request_disk_merge(socket, disk).await?;
                }
            }
            _ => {
                self.handle_control(socket, request).await?;
            }
        }
        Ok(())
    }

    async fn handle_control(
        &mut self,
        socket: &mut RoomSocket,
        mut request: DocumentRequest,
    ) -> Result<(), String> {
        let is_read_only_control = matches!(
            request.message["type"].as_str(),
            Some("historyRequest" | "cursor" | "activate" | "deactivate")
        );
        if !self.synced
            || !self.clients.iter().any(|client| {
                client.reply.same_channel(&request.reply)
                    && (is_read_only_control || !client.desynced)
            })
        {
            if !is_read_only_control && self.is_client_desynced(&request.reply) {
                let message = "Вкладка рассинхронизирована после отклонённой правки; сохраните черновик и перезагрузите вкладку.";
                let request_id = request.message["requestId"]
                    .as_str()
                    .filter(|id| !id.is_empty());
                let response = if let Some(id) = request_id {
                    let is_reservation = request.message["type"] == "reservationUpdate";
                    json!({
                        "type": if is_reservation { "reservationUpdateResult" } else { "discussionResult" },
                        "path": request.path,
                        "requestId": id,
                        "id": request.message["id"],
                        "status": "error",
                        "message": message,
                    })
                } else {
                    json!({
                        "type": "error",
                        "path": request.path,
                        "message": message,
                    })
                };
                let _ = request.reply.try_send(response);
            }
            return Ok(());
        }
        let control = (|| {
            let txn = self.doc.transact();
            let source = self.text.get_string(&txn);
            crate::document_actions::resolve_review_anchors(
                &self.text,
                &txn,
                &source,
                &self.id,
                &mut request.message,
            )?;
            match request.message["type"].as_str() {
                Some("activate" | "cursor") => {
                    let position = request.message["positionByte"].as_u64().unwrap_or(0) as usize;
                    let anchor = request.message["anchorByte"]
                        .as_u64()
                        .map_or(position, |byte| byte as usize);
                    Ok(Some(json!({"type":"presence", "clientId":self.presence_id,
                        "user":self.hub.options().user, "color":self.hub.options().color,
                        "caretRelative":crate::document_actions::anchor_at(&self.text, &txn, &source, position, Assoc::After)?,
                        "anchorRelative":crate::document_actions::anchor_at(&self.text, &txn, &source, anchor, Assoc::After)?,
                    })))
                }
                Some("deactivate") => Ok(Some(
                    json!({"type":"presence","clientId":self.presence_id,"offline":true}),
                )),
                Some("reservationDeleteAt") => {
                    let caret = request.message["positionByte"].as_u64().unwrap_or(0) as usize;
                    let index = crate::document_actions::Utf16ByteIndex::new(&source);
                    let id = self
                        .reservations
                        .iter()
                        .find_map(|reservation| {
                            if reservation["orphaned"] == true {
                                return None;
                            }
                            let start = crate::document_actions::resolve_anchor_indexed(
                                &self.text,
                                &txn,
                                &index,
                                &reservation["startRelative"],
                            )?;
                            let end = crate::document_actions::resolve_anchor_indexed(
                                &self.text,
                                &txn,
                                &index,
                                &reservation["endRelative"],
                            )?;
                            (start.min(end)..=start.max(end))
                                .contains(&caret)
                                .then(|| reservation["id"].clone())
                        })
                        .ok_or("Под курсором нет брони.")?;
                    Ok(Some(json!({"type":"reservation-delete","id":id})))
                }
                Some("historyRestore") if !self.writable || !self.hub.can_edit(&self.relative) => {
                    Err("Нет разрешения на восстановление версии.".into())
                }
                _ => crate::document_actions::control(
                    &self.text,
                    &txn,
                    &source,
                    &request.message,
                    &self.hub.options().user,
                    &self.hub.options().color,
                ),
            }
        })();
        let request_id = request.message["requestId"]
            .as_str()
            .filter(|id| !id.is_empty());
        let is_reservation = request.message["type"] == "reservationUpdate";
        let reject = |message: &str| {
            let response = if let Some(id) = request_id {
                json!({"type":if is_reservation {"reservationUpdateResult"} else {"discussionResult"},
                    "path":request.path,"requestId":id,"id":request.message["id"],"status":"error","message":message})
            } else {
                json!({"type":"notice", "path":request.path, "message":message})
            };
            let _ = request.reply.try_send(response);
        };
        let output = match control {
            Ok(Some(output)) => output,
            Ok(None) => {
                reject("Команда документа пока недоступна.");
                return Ok(());
            }
            Err(error) => {
                reject(&error);
                return Ok(());
            }
        };
        let operation = output["type"].as_str().unwrap_or("");
        let authorised = crate::review_server::ReviewHubBackend::actor_roles(&self.hub)
            .is_some_and(|roles| {
                eaw_core::permissions::document_control_allowed(
                    Some(&roles),
                    &self.relative,
                    operation,
                )
            });
        if !authorised
            || self.hub.revision() != self.revision
            || self.hub.checkout_gate().is_closing()
        {
            reject("Сессия или права доступа к документу изменились.");
            return Ok(());
        }
        if let Some(id) = request_id {
            self.discussion_requests.retain(|_, (reply, _, expires)| {
                !reply.is_closed() && *expires > tokio::time::Instant::now()
            });
            let supported = if is_reservation {
                self.reservation_updates
            } else {
                self.discussion_updates
            };
            if !supported
                || self.discussion_requests.len() >= 128
                || self
                    .discussion_requests
                    .get(id)
                    .is_some_and(|(reply, _, _)| !reply.same_channel(&request.reply))
            {
                reject("Подтверждённая отправка обсуждения сейчас недоступна.");
                return Ok(());
            }
            self.discussion_requests.insert(
                id.to_owned(),
                (
                    request.reply.clone(),
                    request.path.clone(),
                    tokio::time::Instant::now() + Duration::from_secs(120),
                ),
            );
        }
        if let Err(error) = send_json(socket, output).await {
            if let Some(id) = request_id {
                self.discussion_requests.remove(id);
            }
            reject(&error);
            return Err(error);
        }
        if request.message["type"] == "personalConflictResolve" {
            self.projection = None;
            self.awaiting_projection = true;
            self.update_blocker();
            self.request_projection(socket).await?;
        }
        Ok(())
    }

    async fn request_flush(&mut self, socket: &mut RoomSocket) -> Result<(), String> {
        let id = Uuid::new_v4().to_string();
        let ambiguous_error = self.flush.as_ref().is_some_and(|f| f.ambiguous_error);
        self.flush = Some(FlushPending {
            id: id.clone(),
            deadline: tokio::time::Instant::now() + self.hub.flush_timeout(),
            ambiguous_error,
        });
        send_json(socket, json!({"type": "sync-flush", "requestId": id})).await
    }

    async fn persist_pending(&mut self) -> Result<(), PersistError> {
        let full = self
            .doc
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        match self
            .recovery
            .save_checked(full, &self.recovery_sources)
            .await?
        {
            SaveOutcome::Saved(saved) => {
                if let Some(existing) = self
                    .recovery_sources
                    .iter_mut()
                    .find(|src| src.path == saved.path)
                {
                    existing.digest = saved.digest;
                } else {
                    self.recovery_sources.push(saved);
                }
                Ok(())
            }
            SaveOutcome::ChangedOnDisk => {
                // Recovery file on disk changed since we loaded/saved it: merge the external
                // update into our Doc before saving so no edits are overwritten.
                let loaded = self.recovery.read_all().await.map_err(PersistError::Io)?;
                let before_sv = self.doc.transact().state_vector();
                for bytes in &loaded.updates {
                    let update =
                        decode_text_update(bytes).map_err(|e| PersistError::Io(e.to_string()))?;
                    self.doc
                        .transact_mut()
                        .apply_update(update)
                        .map_err(|e| PersistError::Io(e.to_string()))?;
                }
                let merged_delta = self.doc.transact().encode_state_as_update_v1(&before_sv);
                if merged_delta != [0, 0] {
                    self.publish_update(&merged_delta, None);
                }
                for src in loaded.sources {
                    if let Some(existing) = self
                        .recovery_sources
                        .iter_mut()
                        .find(|item| item.path == src.path)
                    {
                        existing.digest = src.digest;
                    } else {
                        self.recovery_sources.push(src);
                    }
                }
                let merged_full = self
                    .doc
                    .transact()
                    .encode_state_as_update_v1(&StateVector::default());
                match self
                    .recovery
                    .save_checked(merged_full, &self.recovery_sources)
                    .await?
                {
                    SaveOutcome::Saved(saved) => {
                        if let Some(existing) = self
                            .recovery_sources
                            .iter_mut()
                            .find(|src| src.path == saved.path)
                        {
                            existing.digest = saved.digest;
                        } else {
                            self.recovery_sources.push(saved);
                        }
                        self.shared_pending = true;
                        self.doc_corrupted = true;
                        self.update_blocker();
                        Err(PersistError::MergedNeedResync(
                            "Файл восстановления обновлён на диске; повторная синхронизация объединённого состояния."
                                .into(),
                        ))
                    }
                    SaveOutcome::ChangedOnDisk => Err(PersistError::Io(
                        "Файл восстановления изменился во время сохранения.".into(),
                    )),
                }
            }
        }
    }

    async fn quarantine_oversized_recovery(&mut self, reason: &str) {
        let msg = match self
            .recovery
            .quarantine_oversized(&self.recovery_sources)
            .await
        {
            Ok(outcome) => {
                if !outcome.changed_on_disk {
                    self.recovery_sources.clear();
                    self.shared_pending = false;
                }
                if outcome.moved.is_empty() && outcome.changed_on_disk {
                    format!(
                        "{reason} Файл восстановления на диске был обновлён извне и оставлен без изменений."
                    )
                } else if outcome.moved.is_empty() {
                    format!("{reason} Файлов восстановления на диске не обнаружено.")
                } else {
                    let list = outcome
                        .moved
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    if outcome.changed_on_disk {
                        format!(
                            "{reason} Часть файлов отложена в резервную копию ({list}); изменённый извне файл сохранён на диске."
                        )
                    } else {
                        format!("{reason} Файлы отложены в резервную копию: {list}")
                    }
                }
            }
            Err(error) => {
                format!(
                    "{reason} Не удалось переместить файл восстановления в .oversized.bak: {error}"
                )
            }
        };
        self.writable = false;
        self.terminal = true;
        self.terminal_error = Some(msg.clone());
        self.update_blocker();
        self.send_all(json!({
            "type": "documentStatus",
            "status": "error",
            "message": msg,
        }));
        self.send_all(json!({
            "type": "error",
            "message": msg,
        }));
    }

    async fn trigger_projection_refresh(&mut self, socket: &mut RoomSocket) -> Result<(), String> {
        if self.ticket || !self.synced || !self.writable {
            return Ok(());
        }
        // Any newer projection trigger supersedes delayed materialisation of an older projection.
        self.projection_generation = self.projection_generation.wrapping_add(1);
        self.pending_materialise = None;
        if self.shared_pending
            || self
                .pending_projection
                .as_ref()
                .is_some_and(|pending| !pending.verified_needed_on_reconnect)
            || self.projection.is_some()
        {
            self.projection_rerun = true;
            return Ok(());
        }
        self.request_projection(socket).await
    }

    async fn request_projection(&mut self, socket: &mut RoomSocket) -> Result<(), String> {
        self.request_projection_with_bases(socket, true).await
    }

    async fn request_projection_with_bases(
        &mut self,
        socket: &mut RoomSocket,
        use_cached_bases: bool,
    ) -> Result<(), String> {
        if self.ticket
            || !self.synced
            || !self.writable
            || self.shared_pending
            || self.pending_seed_text.is_some()
            || self
                .pending_projection
                .as_ref()
                .is_some_and(|pending| !pending.verified_needed_on_reconnect)
            || self.projection.is_some()
        {
            return Ok(());
        }
        self.projection_generation = self.projection_generation.wrapping_add(1);
        self.pending_materialise = None;
        let id = Uuid::new_v4().to_string();
        let personal_base = if use_cached_bases && !self.awaiting_projection {
            self.personal_raw.clone()
        } else {
            None
        };
        let (shared_base, git_base) = if use_cached_bases && personal_base.is_none() {
            let shared = self.text.get_string(&self.doc.transact());
            let shared_rev = hash_text(&shared);
            let git_pair = self.git_base.as_ref().map(|g| (g.clone(), hash_text(g)));
            (Some((shared, shared_rev)), git_pair)
        } else {
            (None, None)
        };
        let mut req = json!({
            "type": "personal-projection-get",
            "requestId": id,
            "baseRevision": personal_base.as_ref().map(|(_, rev)| rev.as_str()).unwrap_or(""),
            "author": self.hub.options().user,
            "color": self.hub.options().color,
        });
        if let Some((_, ref rev)) = shared_base {
            req["sharedRevision"] = json!(rev);
        }
        if let Some((_, ref rev)) = git_base {
            req["gitBaseRevision"] = json!(rev);
        }
        self.projection = Some(ProjectionPending {
            id,
            deadline: tokio::time::Instant::now() + self.hub.projection_timeout(),
            shared_base,
            git_base,
            personal_base,
        });
        send_json(socket, req).await
    }

    async fn resume_pending_if_writable(&mut self, socket: &mut RoomSocket) -> Result<(), String> {
        if !self.synced || !self.writable || self.flush.is_some() {
            return Ok(());
        }
        if self.shared_pending {
            if !self.hub.can_edit(&self.relative) {
                return Err("Нет разрешения на отправку сохранённых изменений.".into());
            }
            if let Some(permit) = self.hub.checkout_gate().document_write().await {
                if !self.hub.can_edit(&self.relative) {
                    return Err("Нет разрешения на отправку сохранённых изменений.".into());
                }
                match self.checkout_matches_room().await {
                    CheckoutMatch::Current => {
                        let diff = self
                            .doc
                            .transact()
                            .encode_state_as_update_v1(&self.server_image);
                        if diff.len() > MAX_CRDT_UPDATE_BYTES {
                            drop(permit);
                            self.quarantine_oversized_recovery(
                                "Неподтверждённое восстановление превышает лимит сервера (8 МиБ).",
                            )
                            .await;
                            return Ok(());
                        }
                        if self.server_state_bytes.saturating_add(diff.len()) > MAX_ROOM_STATE_BYTES
                        {
                            drop(permit);
                            self.quarantine_oversized_recovery(
                                "Восстановление превышает допустимый бюджет комнаты сервера (12 МиБ).",
                            )
                            .await;
                            return Ok(());
                        }
                        match self.persist_pending().await {
                            Ok(()) => {}
                            Err(PersistError::Oversized(reason)) => {
                                drop(permit);
                                self.quarantine_oversized_recovery(&reason).await;
                                return Ok(());
                            }
                            Err(PersistError::MergedNeedResync(msg)) => {
                                self.hub.edit_started(&permit);
                                drop(permit);
                                return Err(msg);
                            }
                            Err(PersistError::Io(error)) => {
                                return Err(error);
                            }
                        }
                        self.hub.edit_started(&permit);
                        self.server_state_bytes =
                            self.server_state_bytes.saturating_add(diff.len());
                        drop(permit);
                        send(socket, Message::Binary(diff.into())).await?;
                        self.request_flush(socket).await?;
                    }
                    CheckoutMatch::Changed => {
                        // If the room itself is stopping or switching workspace/session, exit quietly;
                        // otherwise a brief external Git flip between AgentHub ticks must reconnect
                        // and re-check rather than leaving shared_pending idle without a flush.
                        if !self.hub.checkout_gate().is_closing()
                            && self.hub.revision() == self.revision
                            && self.hub.workspace() == self.workspace
                        {
                            return Err(
                                "Состояние Git checkout временно не совпадает; переподключение для сверки."
                                    .into(),
                            );
                        }
                    }
                    CheckoutMatch::TransientError(error) => {
                        return Err(format!(
                            "Временная ошибка проверки Git при восстановлении документа: {error}"
                        ));
                    }
                }
            }
            return Ok(());
        }
        if self.pending_seed_text.is_some()
            && (!self.server_image.is_empty()
                || !self.text.get_string(&self.doc.transact()).is_empty()
                || (!self.ticket
                    && (self.disk_changed
                        || self.baseline.as_deref() != self.pending_seed_text.as_deref())))
        {
            // Another peer already initialised the document (even if it was later emptied),
            // or a regular document's local baseline/disk changed before retry.
            self.pending_seed_text = None;
            self.hub.clear_pending_seed(self.revision, &self.id);
        }
        if (self.can_seed || self.pending_seed_text.is_some())
            && !self.disk_changed
            && self.hub.can_edit(&self.relative)
            && self.server_image.is_empty()
            && self.text.get_string(&self.doc.transact()).is_empty()
            && let Some(base) = self
                .pending_seed_text
                .clone()
                .or_else(|| self.baseline.clone())
            && !base.is_empty()
        {
            // Pin unfinished seed intent BEFORE awaiting CheckoutGate for both tickets and
            // regular documents so a transient checkout flip cannot lose `canSeed` and let
            // an empty projection overwrite the working file.
            self.pending_seed_text = Some(base.clone());
            self.hub.record_pending_seed(self.revision, &self.id, &base);
            if let Some(permit) = self.hub.checkout_gate().document_write().await
                && self.hub.can_edit(&self.relative)
            {
                match self.checkout_matches_room().await {
                    CheckoutMatch::Current => {
                        self.can_seed = false;
                        // Ticket rooms are seeded from `ticket.baseCommit` / server snapshot,
                        // never from the local working tree.
                        let can_seed_base = if self.ticket {
                            true
                        } else {
                            let actual = self.disk.read().await.ok();
                            if actual.as_deref() == Some(base.as_str()) {
                                true
                            } else {
                                if actual.is_some() {
                                    // Disk changed externally before the watcher event fired;
                                    // do not seed a stale saved baseline.
                                    self.disk_changed = true;
                                }
                                self.pending_seed_text = None;
                                self.hub.clear_pending_seed(self.revision, &self.id);
                                false
                            }
                        };
                        if can_seed_base {
                            if let Err(msg) = self.ensure_text_mutation_within_limits(0, 0, &base) {
                                drop(permit);
                                self.pending_seed_text = None;
                                self.hub.clear_pending_seed(self.revision, &self.id);
                                self.writable = false;
                                self.terminal = true;
                                self.terminal_error = Some(msg.clone());
                                self.update_blocker();
                                self.send_all(json!({
                                    "type": "documentStatus",
                                    "status": "error",
                                    "message": msg,
                                }));
                                self.send_all(json!({
                                    "type": "error",
                                    "message": msg,
                                }));
                                return Ok(());
                            }
                            // Retain the seed snapshot across transient I/O errors and room
                            // recreations because the server sets `seedClaimed = true` once.
                            self.pending_seed_text = Some(base.clone());
                            self.hub.record_pending_seed(self.revision, &self.id, &base);
                            let update = {
                                let mut txn = self.doc.transact_mut();
                                self.text.insert(&mut txn, 0, &base);
                                txn.encode_update_v1()
                            };
                            match self.persist_pending().await {
                                Ok(()) => {
                                    self.pending_seed_text = None;
                                    self.hub.clear_pending_seed(self.revision, &self.id);
                                }
                                Err(PersistError::Oversized(msg)) => {
                                    self.doc_corrupted = true;
                                    self.pending_seed_text = None;
                                    self.hub.clear_pending_seed(self.revision, &self.id);
                                    self.writable = false;
                                    self.terminal = true;
                                    self.terminal_error = Some(msg.clone());
                                    drop(permit);
                                    self.update_blocker();
                                    self.send_all(json!({
                                        "type": "documentStatus",
                                        "status": "error",
                                        "message": msg,
                                    }));
                                    self.send_all(json!({
                                        "type": "error",
                                        "message": msg,
                                    }));
                                    return Ok(());
                                }
                                Err(PersistError::MergedNeedResync(msg)) => {
                                    self.pending_seed_text = None;
                                    self.hub.clear_pending_seed(self.revision, &self.id);
                                    self.hub.edit_started(&permit);
                                    drop(permit);
                                    return Err(msg);
                                }
                                Err(PersistError::Io(error)) => {
                                    self.doc_corrupted = true;
                                    drop(permit);
                                    self.update_blocker();
                                    return Err(error);
                                }
                            }
                            self.hub.edit_started(&permit);
                            self.shared_pending = true;
                            self.server_state_bytes =
                                self.server_state_bytes.saturating_add(update.len());
                            self.update_blocker();
                            drop(permit);
                            self.publish_update(&update, None);
                            send(socket, Message::Binary(update.into())).await?;
                            self.request_flush(socket).await?;
                        }
                    }
                    CheckoutMatch::Changed => {
                        self.can_seed = false;
                        drop(permit);
                        if !self.hub.checkout_gate().is_closing()
                            && self.hub.revision() == self.revision
                            && self.hub.workspace() == self.workspace
                        {
                            return Err(
                                "Состояние Git checkout изменилось перед инициализацией документа; переподключение."
                                    .into(),
                            );
                        }
                    }
                    CheckoutMatch::TransientError(error) => {
                        return Err(format!(
                            "Временная ошибка проверки Git перед инициализацией документа: {error}"
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    async fn checkout_matches_room(&self) -> CheckoutMatch {
        if self.hub.checkout_gate().is_closing()
            || !self.hub.workspace_ready()
            || self.hub.workspace() != self.workspace
            || self.hub.head() != self.head
            || self.hub.revision() != self.revision
        {
            return CheckoutMatch::Changed;
        }
        if self.ticket {
            return CheckoutMatch::Current;
        }
        let repo = self.hub.options().repo.clone();
        let workspace = self.workspace.clone();
        let head = self.head.clone();
        match tokio::task::spawn_blocking(move || crate::repo_sync::repository_snapshot(&repo))
            .await
        {
            Ok(Ok(snap)) if snap.branch == workspace && snap.head == head => CheckoutMatch::Current,
            Ok(Ok(_)) => CheckoutMatch::Changed,
            Ok(Err(error)) => CheckoutMatch::TransientError(error),
            Err(error) => CheckoutMatch::TransientError(error.to_string()),
        }
    }

    async fn receive(&mut self, socket: &mut RoomSocket, message: Value) -> Result<(), String> {
        match message["type"].as_str() {
            Some("synced") => {
                if message["protocol"].as_u64() != Some(u64::from(PROTOCOL_VERSION))
                    || message["documentId"] != self.id
                {
                    return Err("Несовместимый протокол или идентификатор документа.".into());
                }
                self.synced = true;
                self.discussion_updates = message["discussionUpdates"] == true;
                self.reservation_updates = message["reservationUpdates"] == true;
                self.history = json!({
                    "type":"history", "entries":message["history"].as_array().cloned().unwrap_or_default(),
                    "headId":message["historyHeadId"].as_str().unwrap_or(""),
                });
                self.directory = message["directory"].as_array().cloned().unwrap_or_default();
                self.presences = message["presences"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|presence| {
                        Some((presence["clientId"].as_str()?.to_owned(), presence.clone()))
                    })
                    .collect();
                self.last_git_status = message["git"].clone();
                self.writable = if self.ticket {
                    self.ticket_writable
                } else {
                    matches!(
                        message["git"]["status"].as_str(),
                        None | Some("current" | "branch-outdated"),
                    )
                };
                self.can_seed = if self.ticket && !self.ticket_writable {
                    false
                } else {
                    message["canSeed"] == true
                };
                if self.ticket && !self.ticket_writable {
                    self.pending_seed_text = None;
                    self.hub.clear_pending_seed(self.revision, &self.id);
                    if self.shared_pending {
                        // Ticket became permanently read-only (closed / applied / archived)
                        // while a local edit was unconfirmed: preserve the pending recovery
                        // aside, rebuild the live Doc strictly from confirmed server updates
                        // (dropping unconfirmed recovery edits), and notify the user.
                        let notice = match self
                            .recovery
                            .quarantine_with_tag(&self.recovery_sources, "readonly-ticket")
                            .await
                        {
                            Ok(outcome) => {
                                if outcome.moved.is_empty() && outcome.changed_on_disk {
                                    "Тикет закрыт или архивирован; изменённый извне файл восстановления оставлен на диске."
                                        .to_owned()
                                } else if outcome.moved.is_empty() {
                                    "Тикет перешёл в режим только чтения; неподтверждённые локальные правки не могут быть отправлены."
                                        .to_owned()
                                } else {
                                    let list = outcome
                                        .moved
                                        .iter()
                                        .map(|p| p.display().to_string())
                                        .collect::<Vec<_>>()
                                        .join(", ");
                                    format!(
                                        "Тикет закрыт или архивирован; неподтверждённые правки сохранены отдельно: {list}"
                                    )
                                }
                            }
                            Err(error) => {
                                format!(
                                    "Тикет закрыт или архивирован; не удалось перенести файл восстановления: {error}"
                                )
                            }
                        };
                        // A permanently read-only ticket can never deliver pending edits; clear
                        // active delivery flags unconditionally so the room never stays dirty.
                        self.recovery_sources.clear();
                        self.shared_pending = false;
                        let confirmed = std::mem::take(&mut self.confirmed_server_updates);
                        self.rebuild_doc_from_updates(&confirmed, true)?;
                        self.send_all(json!({ "type": "notice", "message": notice }));
                    }
                    if self.text.get_string(&self.doc.transact()).is_empty()
                        && let Some(base) = self.baseline.clone()
                        && !base.is_empty()
                    {
                        // Archived / applied / closed tickets are strictly read-only: hydrate
                        // the local CRDT view from the verified ticket snapshot without seeding
                        // or mutating server state.
                        let mut txn = self.doc.transact_mut();
                        self.text.insert(&mut txn, 0, &base);
                    }
                }
                self.confirmed_server_updates.clear();
                if self.pending_seed_text.is_some() && !self.server_image.is_empty() {
                    // Server already has CRDT history (including an intentionally emptied doc);
                    // never re-seed over it.
                    self.pending_seed_text = None;
                    self.hub.clear_pending_seed(self.revision, &self.id);
                }
                // Guard against opening an unseeded writable ticket whose earlier client claimed
                // `seedClaimed = true` on the server and failed before delivering any CRDT ops:
                // an intentionally emptied ticket still has a non-empty `server_image` StateVector.
                // Readers (`!can_edit`) on an uninitialised draft ticket (`!ticket_initialised`)
                // view the read-only baseline snapshot instead of triggering `seed_ambiguous`.
                let expected_non_empty = self.baseline.as_deref().is_some_and(|b| !b.is_empty())
                    || self.git_base.as_deref().is_some_and(|b| !b.is_empty());
                if self.ticket
                    && self.ticket_writable
                    && (self.hub.can_edit(&self.relative) || self.ticket_initialised)
                    && !self.shared_pending
                    && !self.can_seed
                    && self.pending_seed_text.is_none()
                    && self.server_image.is_empty()
                    && self.text.get_string(&self.doc.transact()).is_empty()
                    && expected_non_empty
                {
                    self.seed_ambiguous_attempts = self.seed_ambiguous_attempts.saturating_add(1);
                    if self.seed_ambiguous_attempts >= MAX_SEED_AMBIGUOUS_RETRIES {
                        // Stop rapid reconnects so the server's 60s room eviction can reset
                        // stale `seedClaimed` and Git Sync is not blocked indefinitely.
                        self.seed_ambiguous = false;
                        self.writable = false;
                        self.terminal = true;
                        let msg = "Инициализация тикета не завершилась на сервере; закройте вкладку и откройте тикет повторно через минуту."
                            .to_owned();
                        self.terminal_error = Some(msg.clone());
                        self.update_blocker();
                        self.send_all(json!({
                            "type": "documentStatus",
                            "status": "error",
                            "message": msg,
                        }));
                        self.send_all(json!({
                            "type": "error",
                            "message": msg,
                        }));
                        return Ok(());
                    }
                    self.seed_ambiguous = true;
                    self.update_blocker();
                    return Err(
                        "Инициализация тикета ещё не завершена другим клиентом; ожидание базового снимка."
                            .into(),
                    );
                }
                self.seed_ambiguous = false;
                self.seed_ambiguous_attempts = 0;
                if !self.shared_pending {
                    self.server_state_bytes = estimate_gc_state_bytes(&self.doc);
                }
                self.resume_pending_if_writable(socket).await?;
                if self.terminal {
                    return Ok(());
                }
                self.update_blocker();
                self.publish_git_status(&message["git"]);
                self.publish_document();
                self.send_all(self.history.clone());
                self.publish_collaboration(&message).await;
                self.publish_presence();
                self.publish_reservation_targets();
                self.request_projection(socket).await?;
            }
            Some("git-status") => {
                let prev_writable = self.writable;
                self.last_git_status = message.clone();
                self.writable = matches!(
                    message["status"].as_str(),
                    Some("current" | "branch-outdated")
                );
                self.resume_pending_if_writable(socket).await?;
                if self.terminal {
                    return Ok(());
                }
                self.update_blocker();
                self.publish_git_status(&message);
                self.publish_document();
                if self.writable != prev_writable {
                    let (output, _) = self.build_collaboration_messages(true, false, false);
                    let txn = self.doc.transact();
                    let source = self.text.get_string(&txn);
                    let index = crate::document_actions::Utf16ByteIndex::new(&source);
                    self.anchor_fingerprint =
                        self.compute_anchor_fingerprint(&source, &txn, &index);
                    drop(txn);
                    self.send_batch_all(output).await;
                }
                self.request_projection(socket).await?;
            }
            Some("sync-flushed")
                if self.flush.as_ref().is_some_and(|flush| {
                    message["requestId"].as_str() == Some(flush.id.as_str())
                }) =>
            {
                let flush = self.flush.take().expect("matched flush");
                if flush.ambiguous_error {
                    self.update_blocker();
                    return Err(
                        "Получена ошибка во время подтверждения записи; переподключение для сверки."
                            .into(),
                    );
                }
                if self.shared_pending {
                    // Snapshot confirmed server state BEFORE checking/merging any newer on-disk
                    // recovery so `server_image` and `server_state_bytes` reflect only what the
                    // server just flushed (preventing double-counting in `resume_pending_if_writable`).
                    let confirmed_sv = self.doc.transact().state_vector();
                    let confirmed_server_bytes = estimate_gc_state_bytes(&self.doc);
                    match self
                        .recovery
                        .clear_confirmed(&self.recovery_sources)
                        .await?
                    {
                        ClearOutcome::Cleared => {
                            self.recovery_sources.clear();
                            self.shared_pending = false;
                            self.server_image = confirmed_sv;
                            self.server_state_bytes = confirmed_server_bytes;
                        }
                        ClearOutcome::ChangedOnDisk => {
                            self.server_image = confirmed_sv;
                            self.server_state_bytes = confirmed_server_bytes;
                            let loaded = self.recovery.read_all().await?;
                            for bytes in &loaded.updates {
                                let update =
                                    decode_text_update(bytes).map_err(|e| e.to_string())?;
                                self.doc
                                    .transact_mut()
                                    .apply_update(update)
                                    .map_err(|e| e.to_string())?;
                            }
                            let delta = self
                                .doc
                                .transact()
                                .encode_state_as_update_v1(&self.server_image);
                            self.recovery_sources = loaded.sources;
                            self.shared_pending = !self.recovery_sources.is_empty();
                            if delta != [0, 0] {
                                self.publish_update(&delta, None);
                                self.republish_anchored_collaboration().await;
                                self.publish_presence();
                            }
                            if self.shared_pending {
                                self.resume_pending_if_writable(socket).await?;
                                if self.terminal {
                                    return Ok(());
                                }
                            }
                        }
                    }
                } else {
                    self.server_image = self.doc.transact().state_vector();
                    self.server_state_bytes = estimate_gc_state_bytes(&self.doc);
                }
                if let Some(pending) = self.pending_projection.take() {
                    if pending.sent_on_current_socket {
                        if pending.from_disk_merge {
                            self.baseline = pending.expected_disk;
                            self.disk_changed = false;
                        }
                    } else {
                        // Reconnected after a CRDT + projection change; keep pending
                        // projection until the subsequent personal-projection verifies it.
                        self.pending_projection = Some(pending);
                    }
                }
                self.projection_rerun = false;
                self.update_blocker();
                self.publish_document();
                self.request_projection(socket).await?;
            }
            Some("personal-projection")
                if self.projection.as_ref().is_some_and(|proj| {
                    message["requestId"].as_str() == Some(proj.id.as_str())
                }) =>
            {
                let proj = self.projection.take().expect("matched projection");
                self.projection_retries = 0;
                let rerun = std::mem::take(&mut self.projection_rerun);
                if rerun
                    && self.projection_deferrals < MAX_PROJECTION_DEFERRALS
                    && self.pending_projection.is_none()
                {
                    self.projection_deferrals += 1;
                    self.request_projection(socket).await?;
                    return Ok(());
                }
                self.projection_deferrals = 0;
                self.pending_materialise = None;
                let raw_text = match resolve_projection_text(&message, &proj) {
                    Ok(Some(raw_text)) => raw_text,
                    Ok(None) => {
                        // Delta/sameAs base did not match our local snapshot: re-request full snapshot.
                        self.request_projection_with_bases(socket, false).await?;
                        return Ok(());
                    }
                    Err(error) => return Err(error),
                };
                let raw_rev = message["revision"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| hash_text(&raw_text));
                self.personal_raw = Some((raw_text.clone(), raw_rev));
                let text = normalise_line_endings(without_utf8_bom(&raw_text));
                if let Some(mut pending) = self.pending_projection.take() {
                    if text == pending.target_text {
                        if pending.from_disk_merge {
                            self.baseline = pending.expected_disk;
                            self.disk_changed = false;
                        }
                    } else if pending.expected_personal.as_deref() == Some(text.as_str()) {
                        // Server still holds the exact pre-edit personal projection (no other
                        // session updated it concurrently). Re-send only if local context still matches.
                        let current_shared = self.text.get_string(&self.doc.transact());
                        let current_disk = match self.disk.read().await {
                            Ok(disk) => disk,
                            Err(error) => {
                                // Preserve PendingProjection across transient disk-read locks
                                // and trigger reconnect/re-verification.
                                self.pending_projection = Some(pending);
                                return Err(format!(
                                    "Временная ошибка чтения диска при сверке проекции: {error}"
                                ));
                            }
                        };
                        let base_matches = pending.workspace == self.workspace
                            && pending.head == self.head
                            && pending.expected_shared == current_shared
                            && pending.expected_disk.as_deref() == Some(current_disk.as_str())
                            && self.hub.can_edit(&self.relative);
                        if base_matches {
                            match self.checkout_matches_room().await {
                                CheckoutMatch::Current => {
                                    let target = pending.target_text.clone();
                                    pending.sent_on_current_socket = true;
                                    pending.verified_needed_on_reconnect = false;
                                    self.pending_projection = Some(pending);
                                    self.awaiting_projection = true;
                                    self.update_blocker();
                                    send_json(
                                        socket,
                                        json!({
                                            "type": "personal-projection-set", "text": target,
                                            "author": self.hub.options().user, "color": self.hub.options().color,
                                        }),
                                    )
                                    .await?;
                                    self.request_flush(socket).await?;
                                    return Ok(());
                                }
                                CheckoutMatch::TransientError(error) => {
                                    self.pending_projection = Some(pending);
                                    return Err(format!(
                                        "Временная ошибка проверки Git при сверке проекции: {error}"
                                    ));
                                }
                                CheckoutMatch::Changed => {
                                    if !self.hub.checkout_gate().is_closing()
                                        && self.hub.revision() == self.revision
                                        && self.hub.workspace() == self.workspace
                                    {
                                        self.pending_projection = Some(pending);
                                        return Err(
                                            "Состояние Git checkout временно не совпадает; переподключение для сверки."
                                                .into(),
                                        );
                                    }
                                }
                            }
                        }
                        if pending.from_disk_merge {
                            self.disk_changed = true;
                        }
                    } else if pending.from_disk_merge {
                        // Another session independently changed the personal projection;
                        // do not overwrite it with our stale pending choice.
                        self.disk_changed = true;
                    }
                }
                self.personal = Some(text.clone());
                self.projection_meta = message;
                if !self.git_mode
                    && self.projection_meta["gitConflicts"]
                        .as_array()
                        .is_some_and(|conflicts| !conflicts.is_empty())
                {
                    self.awaiting_projection = true;
                    self.publish_variants();
                    self.update_blocker();
                    if rerun {
                        self.request_projection(socket).await?;
                    }
                    return Ok(());
                }
                let text = if self.git_mode {
                    self.git_base.clone().unwrap_or(text)
                } else {
                    text
                };
                if !self.hub.can_edit(&self.relative) {
                    // Read-only users (e.g. mod-contributor) never run disk merges or overwrite
                    // the working tree; mark ready immediately even when the local file is dirty.
                    self.disk_changed = false;
                    self.awaiting_projection = false;
                    self.publish_variants();
                    self.publish_document();
                    self.update_blocker();
                } else if self.baseline.is_none() {
                    // First load without a verified baseline: preserve JS `initialUnknown`
                    // semantics when disk differs from server projection.
                    let disk = self.disk.read().await?;
                    if disk == text {
                        self.baseline = Some(disk);
                        if self
                            .disk
                            .save_base_snapshot(text, self.head.clone())
                            .await
                            .is_ok()
                        {
                            self.saved_base = true;
                        }
                        self.disk_changed = false;
                        self.awaiting_projection = false;
                        self.publish_variants();
                        self.publish_document();
                        self.update_blocker();
                    } else {
                        self.disk_changed = true;
                        self.publish_variants();
                        self.update_blocker();
                        self.request_disk_merge(socket, disk).await?;
                    }
                } else {
                    // Verified baseline exists. Distinguish clean disk (where server
                    // projection differs from baseline) from real external disk edits.
                    let disk = self.disk.read().await?;
                    let clean_disk = self.baseline.as_deref() == Some(disk.as_str());
                    if clean_disk {
                        if disk == text {
                            if !self.saved_base
                                && self
                                    .disk
                                    .save_base_snapshot(text, self.head.clone())
                                    .await
                                    .is_ok()
                            {
                                self.saved_base = true;
                            }
                            self.disk_changed = false;
                            self.awaiting_projection = false;
                            self.publish_variants();
                            self.publish_document();
                            self.update_blocker();
                        } else if self.materialise(text).await == MaterialiseOutcome::ExternalChange
                        {
                            // Disk changed concurrently between read and checked write;
                            // preserve the external file and reconcile via disk merge.
                            self.publish_variants();
                            if let Ok(latest_disk) = self.disk.read().await {
                                self.request_disk_merge(socket, latest_disk).await?;
                            }
                        }
                    } else if disk == text {
                        self.baseline = Some(disk);
                        if self
                            .disk
                            .save_base_snapshot(text, self.head.clone())
                            .await
                            .is_ok()
                        {
                            self.saved_base = true;
                        }
                        self.disk_changed = false;
                        self.awaiting_projection = false;
                        self.disk_resolution = None;
                        self.publish_variants();
                        self.publish_document();
                        self.update_blocker();
                    } else {
                        self.disk_changed = true;
                        self.publish_variants();
                        self.update_blocker();
                        self.request_disk_merge(socket, disk).await?;
                    }
                }
                if rerun {
                    self.request_projection(socket).await?;
                }
            }
            Some("personal-projection") => {
                if let Some(id) = message["requestId"].as_str()
                    && let Some((reply, path, epoch)) = self.variant_requests.remove(id)
                    && let Some(text) = message["textBase64"].as_str()
                {
                    let _ = reply.try_send(json!({
                        "type":"documentVariant", "path":path, "authorId":message["subjectAuthorId"],
                        "variantEpoch":epoch,"textBase64":text,
                    }));
                }
            }
            Some("disk-merge-result")
                if self
                    .disk_merge
                    .as_ref()
                    .is_some_and(|merge| message["requestId"] == merge.id) =>
            {
                self.receive_disk_merge(socket, message).await?;
            }
            Some("tickets-changed") => {
                self.send_all(
                    json!({"type":"ticketCatalogChanged", "revision":message["revision"]}),
                );
            }
            Some("history") => {
                self.history = message;
                self.send_all(self.history.clone());
            }
            Some("history-version") => {
                let mut message = message;
                message["type"] = json!("historyVersion");
                self.send_all(message);
            }
            Some("discussion-result" | "reservation-update-result") => {
                if let Some(id) = message["requestId"].as_str()
                    && let Some((reply, path, _)) = self.discussion_requests.remove(id)
                {
                    let mut message = message;
                    message["type"] = json!(if message["type"] == "reservation-update-result" {
                        "reservationUpdateResult"
                    } else {
                        "discussionResult"
                    });
                    message["path"] = json!(path);
                    let _ = reply.try_send(message);
                }
            }
            Some("review" | "reservations") => self.publish_collaboration(&message).await,
            Some("directory") => {
                self.directory = message["users"].as_array().cloned().unwrap_or_default();
                self.publish_reservation_targets();
            }
            Some("presence") => {
                if let Some(id) = message["clientId"].as_str()
                    && self.presences.len() < 256
                {
                    self.presences.insert(id.to_owned(), message);
                    self.publish_presence();
                    if self.directory.is_empty() {
                        self.publish_reservation_targets();
                    }
                }
            }
            Some("presence-left") => {
                if let Some(id) = message["clientId"].as_str() {
                    self.presences.remove(id);
                    self.publish_presence();
                    if self.directory.is_empty() {
                        self.publish_reservation_targets();
                    }
                }
            }
            Some("error") => {
                if let Some(msg) = message["message"].as_str() {
                    self.last_server_error = Some((tokio::time::Instant::now(), msg.to_owned()));
                }
                if let Some(flush) = self.flush.as_mut() {
                    flush.ambiguous_error = true;
                }
                self.send_all(json!({"type":"error", "message":message["message"]}));
            }
            _ => {}
        }
        Ok(())
    }

    /// Validates an incoming `reviewUpdate` (up to `MAX_MESSAGE_BYTES` for full-state
    /// replays) on a conservative `skip_gc` scratch copy of `self.doc` BEFORE mutating
    /// live state (accounting for live `UndoManager` tombstone retention and server
    /// `stateBudgetBytes + incoming` pre-checks).
    fn preview_review_update(&self, bytes: &[u8]) -> Result<Option<Vec<u8>>, (bool, String)> {
        let update = decode_text_update(bytes)
            .map_err(|error| (false, format!("Некорректный CRDT-апдейт: {error}")))?;
        let (before_sv, current_state) = {
            let txn = self.doc.transact();
            (
                txn.state_vector(),
                txn.encode_state_as_update_v1(&StateVector::default()),
            )
        };
        let scratch = Doc::with_options(yrs::Options {
            offset_kind: yrs::OffsetKind::Utf16,
            skip_gc: true,
            ..Default::default()
        });
        let _ = scratch.get_or_insert_text("content");
        let base = decode_text_update(&current_state).map_err(|error| {
            (
                true,
                format!("Не удалось проверить CRDT-состояние: {error}"),
            )
        })?;
        scratch.transact_mut().apply_update(base).map_err(|error| {
            (
                true,
                format!("Не удалось проверить CRDT-состояние: {error}"),
            )
        })?;
        {
            let mut txn = scratch.transact_mut();
            txn.apply_update(update)
                .map_err(|error| (true, format!("Не удалось применить CRDT-апдейт: {error}")))?;
            let store = ReadTxn::store(&txn);
            if store.pending_update().is_some() || store.pending_ds().is_some() {
                return Err((
                    true,
                    "CRDT-апдейт содержит отсутствующие зависимости; сохраните черновик и перезагрузите вкладку."
                        .into(),
                ));
            }
            if txn.encode_update_v1() == [0, 0] {
                return Ok(None);
            }
        }
        let txn = scratch.transact();
        let diff = txn.encode_state_as_update_v1(&before_sv);
        if diff == [0, 0] {
            return Ok(None);
        }
        if diff.len() > MAX_CRDT_UPDATE_BYTES {
            return Err((
                true,
                "CRDT-апдейт превышает допустимый лимит сервера (8 МиБ); сохраните черновик и перезагрузите вкладку."
                    .into(),
            ));
        }
        if self.server_state_bytes.saturating_add(diff.len()) > MAX_ROOM_STATE_BYTES {
            return Err((
                true,
                "CRDT-апдейт превышает допустимый бюджет комнаты сервера (12 МиБ); сохраните черновик и перезагрузите вкладку."
                    .into(),
            ));
        }
        let resulting_full = txn.encode_state_as_update_v1(&StateVector::default());
        if resulting_full.len() > MAX_MESSAGE_BYTES {
            return Err((
                true,
                "Полное состояние документа превышает допустимый лимит восстановления (12 МиБ); сохраните черновик и перезагрузите вкладку."
                    .into(),
            ));
        }
        if let Err(error) = decode_text_update(&resulting_full) {
            return Err((
                true,
                format!(
                    "Полное состояние документа превышает допустимые структурные лимиты восстановления ({error}); сохраните черновик и перезагрузите вкладку."
                ),
            ));
        }
        Ok(Some(diff))
    }

    /// Pre-checks that applying a text range replacement on `self.doc` keeps the outgoing
    /// CRDT diff <= 8 MiB, server room budget <= 12 MiB, and conservative `skip_gc`
    /// recovery state (matching active `UndoManager` retention) <= 12 MiB before mutating.
    fn ensure_text_mutation_within_limits(
        &self,
        start_utf16: usize,
        end_utf16: usize,
        inserted: &str,
    ) -> Result<(), String> {
        if inserted.len() > MAX_CRDT_UPDATE_BYTES {
            return Err("Размер правки превышает допустимый лимит сервера (8 МиБ).".into());
        }
        let current_state = self
            .doc
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        let estimated_next = current_state
            .len()
            .saturating_add(inserted.len())
            .saturating_add(65_536);
        let estimated_server = self
            .server_state_bytes
            .saturating_add(inserted.len())
            .saturating_add(65_536);
        // Only take the fast heuristic shortcut for pure insertions (no DeleteSet growth).
        // Any range deletion can produce an arbitrarily large DeleteSet across fragmented
        // CRDT clocks and must be measured on a `skip_gc` scratch document.
        if end_utf16 == start_utf16
            && estimated_next <= MAX_MESSAGE_BYTES
            && estimated_server <= MAX_ROOM_STATE_BYTES
            && inserted.len().saturating_add(65_536) <= MAX_CRDT_UPDATE_BYTES
        {
            return Ok(());
        }
        let scratch = Doc::with_options(yrs::Options {
            offset_kind: yrs::OffsetKind::Utf16,
            skip_gc: true,
            ..Default::default()
        });
        let scratch_text = scratch.get_or_insert_text("content");
        let base = decode_text_update(&current_state)
            .map_err(|error| format!("Не удалось проверить CRDT-состояние: {error}"))?;
        scratch
            .transact_mut()
            .apply_update(base)
            .map_err(|error| format!("Не удалось проверить CRDT-состояние: {error}"))?;
        let diff = {
            let mut txn = scratch.transact_mut();
            if end_utf16 > start_utf16 {
                scratch_text.remove_range(
                    &mut txn,
                    start_utf16 as u32,
                    (end_utf16 - start_utf16) as u32,
                );
            }
            if !inserted.is_empty() {
                scratch_text.insert(&mut txn, start_utf16 as u32, inserted);
            }
            txn.encode_update_v1()
        };
        if diff.len() > MAX_CRDT_UPDATE_BYTES {
            return Err("Размер CRDT-апдейта превышает допустимый лимит сервера (8 МиБ).".into());
        }
        if self.server_state_bytes.saturating_add(diff.len()) > MAX_ROOM_STATE_BYTES {
            return Err(
                "Размер CRDT-апдейта превышает допустимый бюджет комнаты сервера (12 МиБ).".into(),
            );
        }
        let full = scratch
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        if full.len() > MAX_MESSAGE_BYTES {
            return Err(
                "Полное состояние документа превышает допустимый лимит восстановления (12 МиБ)."
                    .into(),
            );
        }
        if let Err(error) = decode_text_update(&full) {
            return Err(format!(
                "Полное состояние документа превышает допустимые структурные лимиты восстановления ({error})."
            ));
        }
        Ok(())
    }

    fn build_git_status_messages(&self, git: &Value) -> (String, Vec<Value>) {
        let status = match git["status"].as_str() {
            None | Some("current") => "online",
            Some("checking") => "git-checking",
            Some("branch-outdated") => "git-branch-outdated",
            Some("branch-deleted") => "git-branch-deleted",
            Some("git-unavailable") => "git-unavailable",
            Some("conflict") => "git-conflict",
            _ => "git-file-outdated",
        };
        let mut output = json!({"type":"documentStatus","status":status});
        for field in [
            "branch",
            "localHead",
            "remoteHead",
            "localBlob",
            "remoteBlob",
            "reason",
            "message",
            "changedFiles",
        ] {
            if let Some(value) = git.get(field) {
                output[field] = value.clone();
            }
        }
        let mut messages = vec![
            output,
            json!({"type":"externalConflictReset", "source":"canonical"}),
        ];
        if status == "git-conflict" {
            for item in git["conflicts"].as_array().into_iter().flatten() {
                let mut message = item.clone();
                message["type"] = json!("externalConflict");
                message["source"] = json!("canonical");
                messages.push(message);
            }
        }
        (status.to_owned(), messages)
    }

    fn publish_git_status(&mut self, git: &Value) {
        let (status, messages) = self.build_git_status_messages(git);
        if !matches!(status.as_str(), "online" | "git-branch-outdated") {
            for client in &mut self.clients {
                client.ready = false;
            }
        }
        for msg in messages {
            self.send_all(msg);
        }
    }

    fn build_presence_snapshot(&self) -> Value {
        let presences = {
            let txn = self.doc.transact();
            let source = self.text.get_string(&txn);
            let index = crate::document_actions::Utf16ByteIndex::new(&source);
            self.presences.iter().filter_map(|(id, item)| {
                if id == &self.presence_id { return None; }
                let caret = crate::document_actions::resolve_anchor_indexed(&self.text, &txn, &index, &item["caretRelative"])?;
                let anchor = crate::document_actions::resolve_anchor_indexed(&self.text, &txn, &index, &item["anchorRelative"])?;
                Some(json!({
                    "clientId":id,"user":item["user"],"userId":item["userId"].as_str().unwrap_or(""),
                    "color":item["color"],"positionByte":caret,"anchorByte":anchor,
                    "avatarBase64":item["avatarBase64"].as_str().unwrap_or(""),
                }))
            }).collect::<Vec<_>>()
        };
        json!({"type":"presenceSnapshot","presences":presences})
    }

    fn publish_presence(&mut self) {
        let snapshot = self.build_presence_snapshot();
        self.send_all(snapshot);
    }

    fn build_reservation_targets(&self, client_path: &PathBuf) -> Value {
        let self_id = self.hub.identity_id().unwrap_or_default();
        let self_name = self.hub.options().user.as_str();
        let configured: Vec<Value> = if !self.directory.is_empty() {
            self.directory.clone()
        } else {
            let mut list = vec![json!({
                "id": self_id,
                "displayName": self_name,
                "color": self.hub.options().color,
                "avatarBase64": "",
            })];
            for presence in self.presences.values() {
                list.push(json!({
                    "id": presence["userId"].as_str().unwrap_or(""),
                    "displayName": presence["user"].as_str().unwrap_or(""),
                    "color": presence["color"].as_str().unwrap_or("#6aa9ff"),
                    "avatarBase64": presence["avatarBase64"].as_str().unwrap_or(""),
                }));
            }
            list
        };
        let mut seen = std::collections::HashSet::new();
        let mut targets = Vec::new();
        for user in configured {
            let id = user["id"].as_str().unwrap_or("").to_owned();
            let display_name = user["displayName"].as_str().unwrap_or("").to_owned();
            let dedup_key = if !id.is_empty() {
                id.clone()
            } else {
                display_name.trim().to_lowercase()
            };
            if dedup_key.is_empty() || !seen.insert(dedup_key) {
                continue;
            }
            let is_self = if !id.is_empty() {
                id == self_id
            } else {
                display_name == self_name
            };
            targets.push(json!({
                "type": "reservationTarget",
                "path": client_path,
                "id": id,
                "displayName": display_name,
                "color": user["color"].as_str().unwrap_or("#6aa9ff"),
                "avatarBase64": user["avatarBase64"].as_str().unwrap_or(""),
                "isSelf": is_self,
            }));
        }
        json!({
            "type": "reservationTargetSnapshot",
            "path": client_path,
            "targets": targets,
        })
    }

    fn publish_reservation_targets(&mut self) {
        if self.workspace != self.hub.workspace() {
            return;
        }
        self.clients.retain(|client| !client.reply.is_closed());
        let recipients: Vec<(mpsc::Sender<Value>, PathBuf)> = self
            .clients
            .iter()
            .map(|c| (c.reply.clone(), c.path.clone()))
            .collect();
        for (reply, path) in recipients {
            let snapshot = self.build_reservation_targets(&path);
            let _ = reply.try_send(snapshot);
        }
    }

    fn build_variants_message(&self) -> Option<Value> {
        let (Some(git), Some(mine)) = (&self.git_base, &self.personal) else {
            return None;
        };
        let shared = self.text.get_string(&self.doc.transact());
        let local = self.baseline.as_deref().unwrap_or(mine);
        let selection = localisation_selection_changes(git, &shared, local);
        Some(json!({
            "type":"documentVariants","sharedBase64":STANDARD.encode(&shared),
            "gitBase64":STANDARD.encode(git),"mineBase64":STANDARD.encode(mine),
            "mineRevision":hash_text(mine),
            "localSelectionRevision":hash_text(&json!([git,shared,local]).to_string()),
            "localSelections":selection.entries,
            "localSelectionBlocked":if self.disk_changed { "Сначала согласуйте рабочий файл." } else { &selection.blocked_reason },
            "contributors":self.projection_meta["contributors"].as_array().cloned().unwrap_or_default(),
            "conflicts":self.projection_meta["conflicts"].as_array().cloned().unwrap_or_default(),
            "gitConflicts":self.projection_meta["gitConflicts"].as_array().cloned().unwrap_or_default(),
        }))
    }

    fn publish_variants(&mut self) {
        if let Some(msg) = self.build_variants_message() {
            self.send_all(msg);
        }
    }

    fn resolve_anchor_range_indexed<T: ReadTxn>(
        &self,
        txn: &T,
        index: &crate::document_actions::Utf16ByteIndex,
        item: &Value,
    ) -> Option<(usize, usize)> {
        if item["orphaned"] == true {
            return None;
        }
        let start = crate::document_actions::resolve_anchor_indexed(
            &self.text,
            txn,
            index,
            &item["startRelative"],
        )?;
        let end = crate::document_actions::resolve_anchor_indexed(
            &self.text,
            txn,
            index,
            &item["endRelative"],
        )?;
        Some((start.min(end), start.max(end)))
    }

    fn compute_anchor_fingerprint<T: ReadTxn>(
        &self,
        source: &str,
        txn: &T,
        index: &crate::document_actions::Utf16ByteIndex,
    ) -> String {
        use std::fmt::Write as _;
        let mut fp = String::new();
        let _ = write!(
            fp,
            "w:{}:{};",
            u8::from(self.writable),
            u8::from(self.reservation_updates && self.synced && self.writable)
        );
        for item in &self.reservations {
            let range = self.resolve_anchor_range_indexed(txn, index, item);
            let (start, end) = range.unwrap_or_default();
            let status = match range {
                None => "orphaned",
                Some((s, e)) if s == e => "empty",
                _ => "active",
            };
            let _ = write!(
                fp,
                "r:{}:{start}:{end}:{status};",
                item["id"].as_str().unwrap_or("")
            );
        }
        for (kind, items) in [
            ("commentThread", &self.comment_threads),
            ("suggestion", &self.suggestions),
        ] {
            for item in items {
                let range = self.resolve_anchor_range_indexed(txn, index, item);
                let (start, end) = range.unwrap_or_default();
                let mut resolved_status = item["status"].as_str().unwrap_or("");
                if resolved_status == "open" {
                    if range.is_none() {
                        resolved_status = "orphaned";
                    } else if kind == "suggestion"
                        && source.get(start..end) != item["originalText"].as_str()
                    {
                        resolved_status = "stale";
                    }
                }
                let _ = write!(
                    fp,
                    "{kind}:{}:{start}:{end}:{resolved_status};",
                    item["id"].as_str().unwrap_or("")
                );
            }
        }
        fp
    }

    fn build_collaboration_messages(
        &self,
        include_reservations: bool,
        include_comments: bool,
        include_suggestions: bool,
    ) -> (Vec<Value>, String) {
        let txn = self.doc.transact();
        let source = self.text.get_string(&txn);
        let index = crate::document_actions::Utf16ByteIndex::new(&source);
        let fp = self.compute_anchor_fingerprint(&source, &txn, &index);
        let mut output = Vec::new();
        if include_reservations {
            let records: Vec<_> = self
                .reservations
                .iter()
                .map(|item| {
                    let mut record = item.clone();
                    let range = self.resolve_anchor_range_indexed(&txn, &index, item);
                    let (start, end) = range.unwrap_or_default();
                    let status = match range {
                        None => "orphaned",
                        Some((start, end)) if start == end => "empty",
                        _ => "active",
                    };
                    record["startByte"] = json!(start);
                    record["endByte"] = json!(end);
                    record["keyCount"] = json!(item["initialKeys"].as_array().map_or(0, Vec::len));
                    record["status"] = json!(status);
                    record
                })
                .collect();
            output.push(json!({"type":"reservationSnapshot","reservations":records,
                    "canUpdate":self.reservation_updates && self.synced && self.writable}));
        }
        let has_discussions = include_comments || include_suggestions;
        if has_discussions {
            output.push(json!({"type":"reviewBatchStart"}));
        }
        for (enabled, items, reset, kind, message_type) in [
            (
                include_comments,
                &self.comment_threads,
                "commentReset",
                "commentThread",
                "commentMessage",
            ),
            (
                include_suggestions,
                &self.suggestions,
                "suggestionReset",
                "suggestion",
                "suggestionMessage",
            ),
        ] {
            if !enabled {
                continue;
            }
            output.push(json!({"type":reset, "canUpdate":self.discussion_updates}));
            for item in items {
                let mut record = item.clone();
                let range = self.resolve_anchor_range_indexed(&txn, &index, item);
                let (start, end) = range.unwrap_or_default();
                let messages: Vec<_> = item["messages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|note| note["deleted"] != true)
                    .collect();
                let last = messages.last().copied().unwrap_or(&Value::Null);
                record["type"] = json!(kind);
                record["startByte"] = json!(start);
                record["endByte"] = json!(end);
                record["messageCount"] = json!(messages.len());
                record["summaryBase64"] =
                    json!(STANDARD.encode(last["body"].as_str().unwrap_or("")));
                record["summaryAuthor"] = last["author"]
                    .as_str()
                    .map_or(item["author"].clone(), |author| json!(author));
                record["summaryColor"] = last["color"]
                    .as_str()
                    .map_or(item["color"].clone(), |color| json!(color));
                record["originalBase64"] =
                    json!(STANDARD.encode(item["originalText"].as_str().unwrap_or("")));
                record["replacementBase64"] =
                    json!(STANDARD.encode(item["replacementText"].as_str().unwrap_or("")));
                record["threadBase64"] = json!(
                    STANDARD.encode(
                        messages
                            .iter()
                            .map(|note| {
                                format!(
                                    "{}: {}",
                                    note["author"].as_str().unwrap_or("Unknown"),
                                    note["body"].as_str().unwrap_or("")
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n\n")
                    )
                );
                if item["status"] == "open" {
                    if range.is_none() {
                        record["status"] = json!("orphaned");
                    } else if kind == "suggestion"
                        && source.get(start..end) != item["originalText"].as_str()
                    {
                        record["status"] = json!("stale");
                    }
                }
                output.push(record);
                for message in messages {
                    let mut record = message.clone();
                    record["messageId"] = message["id"].clone();
                    record["id"] = item["id"].clone();
                    record["type"] = json!(message_type);
                    record["bodyBase64"] =
                        json!(STANDARD.encode(message["body"].as_str().unwrap_or("")));
                    output.push(record);
                }
            }
        }
        if has_discussions {
            output.push(json!({"type":"reviewBatchEnd"}));
        }
        (output, fp)
    }

    async fn publish_collaboration(&mut self, message: &Value) {
        let has_reservations = if let Some(reservations) = message["reservations"].as_array() {
            self.reservations = reservations.clone();
            true
        } else {
            false
        };
        let has_comments = if let Some(comments) = message["commentThreads"].as_array() {
            self.comment_threads = comments.clone();
            true
        } else {
            false
        };
        let has_suggestions = if let Some(suggestions) = message["suggestions"].as_array() {
            self.suggestions = suggestions.clone();
            true
        } else {
            false
        };
        let (output, full_fp) =
            self.build_collaboration_messages(has_reservations, has_comments, has_suggestions);
        self.anchor_fingerprint = full_fp;
        self.send_batch_all(output).await;
    }

    async fn republish_anchored_collaboration(&mut self) {
        if self.reservations.is_empty()
            && self.comment_threads.is_empty()
            && self.suggestions.is_empty()
        {
            return;
        }
        let next_fp = {
            let txn = self.doc.transact();
            let source = self.text.get_string(&txn);
            let index = crate::document_actions::Utf16ByteIndex::new(&source);
            self.compute_anchor_fingerprint(&source, &txn, &index)
        };
        if next_fp == self.anchor_fingerprint {
            return;
        }
        let (output, full_fp) = self.build_collaboration_messages(
            !self.reservations.is_empty(),
            !self.comment_threads.is_empty(),
            !self.suggestions.is_empty(),
        );
        self.anchor_fingerprint = full_fp;
        self.send_batch_all(output).await;
    }

    /// Sends the complete current room view (documentSync, git status, history,
    /// reservations, comments, suggestions, presence, reservation targets, variants,
    /// disk conflicts, and documentReady) to a newly attached tab/client.
    async fn publish_client_view(&mut self, reply: &mpsc::Sender<Value>, path: &PathBuf) {
        let mut batch = Vec::new();
        let (_, git_msgs) = self.build_git_status_messages(&self.last_git_status);
        batch.extend(git_msgs);

        let (full_b64, always_reset) = self.encode_client_full_sync();
        let needs_reset = always_reset
            || self
                .clients
                .iter()
                .any(|c| c.reply.same_channel(reply) && c.force_reset_sync);
        let mut sync_msg = json!({
            "type": "documentSync",
            "documentId": self.id,
            "updateBase64": full_b64,
        });
        if needs_reset {
            sync_msg["reset"] = json!(true);
        }
        batch.push(sync_msg);
        batch.push(self.history.clone());

        let (collab_msgs, _) = self.build_collaboration_messages(true, true, true);
        batch.extend(collab_msgs);
        batch.push(self.build_presence_snapshot());
        batch.push(self.build_reservation_targets(path));

        if let Some(variants) = self.build_variants_message() {
            batch.push(variants);
        }
        if let Some(resolution) = &self.disk_resolution {
            batch.push(json!({"type": "externalConflictReset", "source": "disk"}));
            for conflict in &resolution.conflicts {
                let mut output = conflict.clone();
                output["type"] = json!("externalConflict");
                output["source"] = json!("disk");
                batch.push(output);
            }
        }
        let can_be_ready = self.can_emit_document_ready();
        if can_be_ready {
            batch.push(json!({
                "type": "documentReady",
                "documentId": self.id,
                "workspace": self.workspace,
            }));
        }
        let delivered = Self::send_batch_to_reply(reply, path, batch).await;
        if delivered {
            if let Some(client) = self
                .clients
                .iter_mut()
                .find(|client| client.reply.same_channel(reply))
            {
                client.view_initialized = true;
                client.force_reset_sync = false;
                if can_be_ready {
                    client.ready = true;
                }
            }
        } else {
            self.hub.disconnect_stalled_client(reply);
            self.clients
                .retain(|client| !client.reply.same_channel(reply));
        }
    }

    async fn request_disk_merge(
        &mut self,
        socket: &mut RoomSocket,
        external: String,
    ) -> Result<(), String> {
        if self.ticket
            || !self.synced
            || !self.writable
            || self.shared_pending
            || self.pending_projection.is_some()
            || self.disk_merge.is_some()
            || !self.hub.can_edit(&self.relative)
            || self.projection_meta["gitConflicts"]
                .as_array()
                .is_some_and(|conflicts| !conflicts.is_empty())
        {
            return Ok(());
        }
        let effective = if self.git_mode {
            self.git_base.clone()
        } else {
            self.personal.clone()
        };
        let Some(personal) = effective else {
            return Ok(());
        };
        let shared = self.text.get_string(&self.doc.transact());
        let initial_unknown = self.baseline.is_none();
        let base = self.baseline.as_deref().unwrap_or(&shared).to_owned();
        let snapshot = DiskMergeSnapshot {
            base,
            shared,
            personal,
            external,
            initial_unknown,
        };
        if self
            .disk_resolution
            .as_ref()
            .is_some_and(|resolution| resolution.snapshot != snapshot)
        {
            self.disk_resolution = None;
            self.disk_merge_retries = 0;
            self.send_all(json!({"type": "externalConflictReset", "source": "disk"}));
        }
        let encode =
            |text| encode_merge_text(&snapshot.shared, text).map_err(|error| error.to_string());
        let id = Uuid::new_v4().to_string();
        let resolution = self.disk_resolution.as_ref();
        let request = json!({
            "type": "disk-merge-check", "requestId": id, "sharedHash": hash_text(&snapshot.shared),
            "textPatches": {
                "baseText": encode(&snapshot.base)?,
                "externalText": encode(&snapshot.external)?,
                "personalText": encode(&snapshot.personal)?,
            },
            "initialUnknown": snapshot.initial_unknown,
            "resolutionRevision": resolution.map(|state| state.revision.as_str()).unwrap_or(""),
            "resolutions": resolution.map(|state| state.choices.clone()).unwrap_or_default(),
        });
        self.disk_merge_retry_at = None;
        self.disk_merge = Some(DiskMerge {
            id,
            snapshot,
            server_personal: self.personal.clone(),
            deadline: tokio::time::Instant::now() + self.hub.disk_merge_timeout(),
        });
        send_json(socket, request).await
    }

    async fn receive_disk_merge(
        &mut self,
        socket: &mut RoomSocket,
        message: Value,
    ) -> Result<(), String> {
        let Some(merge) = self.disk_merge.take() else {
            return Ok(());
        };
        self.disk_merge_retries = 0;
        let current = self.text.get_string(&self.doc.transact());
        if message["stale"] == true
            || message["sharedHash"] != hash_text(&current)
            || merge.snapshot.shared != current
            || (if self.git_mode {
                &self.git_base
            } else {
                &self.personal
            })
            .as_ref()
                != Some(&merge.snapshot.personal)
            || self.disk.read().await? != merge.snapshot.external
        {
            self.disk_resolution = None;
            self.send_all(json!({"type": "externalConflictReset", "source":"disk"}));
            return Ok(());
        }
        if let Some(error) = message["error"].as_str().filter(|error| !error.is_empty()) {
            self.send_all(json!({"type": "notice", "message": error}));
            return Ok(());
        }
        let conflicts = message["conflicts"].as_array().cloned().unwrap_or_default();
        self.send_all(json!({"type": "externalConflictReset", "source":"disk"}));
        if !conflicts.is_empty() {
            for conflict in &conflicts {
                let mut output = conflict.clone();
                output["type"] = json!("externalConflict");
                output["source"] = json!("disk");
                self.send_all(output);
            }
            let next_revision = message["mergeRevision"].as_str().unwrap_or("").to_owned();
            let preserved_choices = self
                .disk_resolution
                .as_ref()
                .filter(|prev| prev.revision == next_revision && prev.snapshot == merge.snapshot)
                .map(|prev| prev.choices.clone())
                .unwrap_or_default();
            self.disk_resolution = Some(DiskResolution {
                revision: next_revision,
                snapshot: merge.snapshot,
                conflicts,
                choices: preserved_choices,
            });
            return Ok(());
        }
        let decode = |key| {
            let patch = serde_json::from_value(message["textPatches"][key].clone())
                .map_err(|error| error.to_string())?;
            decode_merge_text(&merge.snapshot.shared, &patch).map_err(|error| error.to_string())
        };
        let shared = decode("sharedText")?;
        let personal = decode("personalText")?;
        let Some(permit) = self.hub.checkout_gate().document_write().await else {
            return Ok(());
        };
        if !self.writable || !self.hub.can_edit(&self.relative) {
            return Ok(());
        }
        match self.checkout_matches_room().await {
            CheckoutMatch::Current => {}
            CheckoutMatch::Changed => {
                if !self.hub.checkout_gate().is_closing()
                    && self.hub.revision() == self.revision
                    && self.hub.workspace() == self.workspace
                {
                    self.disk_merge_retry_at =
                        Some(tokio::time::Instant::now() + self.hub.disk_merge_timeout());
                }
                return Ok(());
            }
            CheckoutMatch::TransientError(error) => {
                return Err(format!(
                    "Временная ошибка проверки Git при применении сверки файла: {error}"
                ));
            }
        }
        // Re-verify disk contents, shared text, and personal/git base AFTER acquiring
        // the CheckoutGate permit so concurrent batch replacements or external edits
        // that landed while awaiting the gate are never overwritten by a stale merge.
        let actual_disk = self.disk.read().await?;
        let current_shared = self.text.get_string(&self.doc.transact());
        let personal_still_matches = (if self.git_mode {
            &self.git_base
        } else {
            &self.personal
        })
        .as_ref()
            == Some(&merge.snapshot.personal);
        if actual_disk != merge.snapshot.external
            || current_shared != merge.snapshot.shared
            || !personal_still_matches
        {
            drop(permit);
            if self.baseline.as_deref() != Some(actual_disk.as_str()) {
                self.disk_resolution = None;
                self.send_all(json!({"type": "externalConflictReset", "source": "disk"}));
                self.disk_changed = true;
                self.disk_merge_retry_at =
                    Some(tokio::time::Instant::now() + self.hub.materialise_retry_delay());
                self.update_blocker();
            } else {
                self.handle_disk_reverted_to_baseline(socket).await?;
            }
            return Ok(());
        }
        let update = if let Some(edit) = compute_single_replace(&merge.snapshot.shared, &shared) {
            let start = utf8_byte_offset_to_utf16_index(&merge.snapshot.shared, edit.position_byte)
                .map_err(|err| err.to_string())?;
            let end = utf8_byte_offset_to_utf16_index(
                &merge.snapshot.shared,
                edit.position_byte + edit.delete_bytes,
            )
            .map_err(|err| err.to_string())?;
            if let Err(msg) = self.ensure_text_mutation_within_limits(start, end, &edit.insert_text)
            {
                drop(permit);
                self.disk_resolution = None;
                self.send_all(json!({
                    "type": "error",
                    "message": msg,
                }));
                return Ok(());
            }
            let bytes = {
                let mut txn = self.doc.transact_mut();
                self.text
                    .remove_range(&mut txn, start as u32, (end - start) as u32);
                self.text.insert(&mut txn, start as u32, &edit.insert_text);
                txn.encode_update_v1()
            };
            if bytes.len() > MAX_CRDT_UPDATE_BYTES
                || self.server_state_bytes.saturating_add(bytes.len()) > MAX_ROOM_STATE_BYTES
            {
                self.doc_corrupted = true;
                drop(permit);
                self.disk_resolution = None;
                return Err(
                    "Результат слияния превышает допустимый лимит CRDT сервера (8/12 МиБ).".into(),
                );
            }
            match self.persist_pending().await {
                Ok(()) => {}
                Err(PersistError::Oversized(msg)) => {
                    self.doc_corrupted = true;
                    drop(permit);
                    self.disk_resolution = None;
                    return Err(msg);
                }
                Err(PersistError::MergedNeedResync(msg)) => {
                    self.hub.edit_started(&permit);
                    drop(permit);
                    self.disk_resolution = None;
                    return Err(msg);
                }
                Err(PersistError::Io(error)) => {
                    self.doc_corrupted = true;
                    drop(permit);
                    self.disk_resolution = None;
                    return Err(error);
                }
            }
            self.hub.edit_started(&permit);
            self.shared_pending = true;
            self.server_state_bytes = self.server_state_bytes.saturating_add(bytes.len());
            self.update_blocker();
            Some(bytes)
        } else {
            None
        };
        drop(permit);
        // Record PendingProjection and blocking flags BEFORE the first network send
        // so a transport failure between the binary CRDT update and personal-projection-set
        // still preserves and recovers the user's chosen personal projection.
        self.disk_resolution = None;
        self.disk_merge_retry_at = None;
        self.projection = None;
        self.pending_materialise = None;
        self.pending_projection = Some(PendingProjection {
            target_text: personal.clone(),
            expected_personal: merge.server_personal,
            expected_shared: shared,
            expected_disk: Some(merge.snapshot.external),
            workspace: self.workspace.clone(),
            head: self.head.clone(),
            from_disk_merge: true,
            sent_on_current_socket: true,
            verified_needed_on_reconnect: false,
        });
        self.awaiting_projection = true;
        self.update_blocker();
        if let Some(update) = update {
            self.publish_update(&update, None);
            send(socket, Message::Binary(update.into())).await?;
            self.republish_anchored_collaboration().await;
        }
        send_json(
            socket,
            json!({
                "type": "personal-projection-set", "text": personal,
                "author": self.hub.options().user, "color": self.hub.options().color,
            }),
        )
        .await?;
        self.request_flush(socket).await
    }

    fn materialise_retry_delay_for(&self, next_attempts: u8) -> Duration {
        let base = self.hub.materialise_retry_delay();
        if next_attempts < MAX_MATERIALISE_RETRIES {
            base
        } else {
            (base.saturating_mul(4)).min(Duration::from_secs(5))
        }
    }

    async fn retry_materialise(
        &mut self,
        socket: &mut RoomSocket,
        pending: PendingMaterialise,
    ) -> Result<(), String> {
        if self.ticket
            || !self.synced
            || !self.writable
            || self.shared_pending
            || self.projection.is_some()
            || self.projection_rerun
            || pending.generation != self.projection_generation
        {
            return Ok(());
        }
        let Ok(disk) = self.disk.read().await else {
            let next_attempts = pending
                .attempts
                .saturating_add(1)
                .min(MAX_MATERIALISE_RETRIES);
            self.pending_materialise = Some(PendingMaterialise {
                text: pending.text,
                retry_at: tokio::time::Instant::now()
                    + self.materialise_retry_delay_for(next_attempts),
                attempts: next_attempts,
                generation: pending.generation,
            });
            self.update_blocker();
            return Ok(());
        };
        if self.baseline.as_deref() != Some(disk.as_str()) {
            self.disk_changed = true;
            self.update_blocker();
            self.request_disk_merge(socket, disk).await?;
            return Ok(());
        }
        if self
            .materialise_with_attempt(pending.text, pending.attempts, pending.generation)
            .await
            == MaterialiseOutcome::ExternalChange
            && let Ok(latest_disk) = self.disk.read().await
        {
            self.request_disk_merge(socket, latest_disk).await?;
        }
        Ok(())
    }

    async fn materialise(&mut self, text: String) -> MaterialiseOutcome {
        let generation = self.projection_generation;
        self.materialise_with_attempt(text, 0, generation).await
    }

    async fn materialise_with_attempt(
        &mut self,
        text: String,
        attempts: u8,
        generation: u64,
    ) -> MaterialiseOutcome {
        if !self.writable || self.shared_pending {
            return MaterialiseOutcome::Skipped;
        }
        if !self.hub.can_edit(&self.relative) {
            self.pending_materialise = None;
            self.awaiting_projection = false;
            self.publish_document();
            self.update_blocker();
            return MaterialiseOutcome::Skipped;
        }
        let Some(expected) = self.baseline.clone() else {
            return MaterialiseOutcome::Skipped;
        };
        let text = normalise_line_endings(without_utf8_bom(&text));
        let hub = self.hub.clone();
        let revision = self.revision;
        let head = self.head.clone();
        let workspace = self.workspace.clone();
        let relative = self.relative.clone();
        let outcome = match self
            .disk
            .materialise(expected, text.clone(), head.clone(), move || {
                !hub.checkout_gate().is_closing()
                    && hub.workspace_ready()
                    && hub.workspace() == workspace
                    && hub.revision() == revision
                    && hub.head() == head
                    && hub.can_edit(&relative)
            })
            .await
        {
            Err(MaterialiseError::ExternalChange(error)) => {
                self.pending_materialise = None;
                self.disk_changed = true;
                self.send_all(json!({"type":"error", "message":error}));
                MaterialiseOutcome::ExternalChange
            }
            Err(MaterialiseError::Other(error)) => {
                // Keep disk_changed false when the file itself did not diverge so a
                // transient I/O/lock failure can retry materialisation (fast retries
                // followed by bounded slower backoff) until the lock clears.
                if attempts == 0 || attempts + 1 == MAX_MATERIALISE_RETRIES {
                    self.send_all(json!({"type":"error", "message":error}));
                }
                let next_attempts = attempts.saturating_add(1).min(MAX_MATERIALISE_RETRIES);
                self.pending_materialise = Some(PendingMaterialise {
                    text,
                    retry_at: tokio::time::Instant::now()
                        + self.materialise_retry_delay_for(next_attempts),
                    attempts: next_attempts,
                    generation,
                });
                self.publish_variants();
                MaterialiseOutcome::Deferred
            }
            Ok(()) => {
                self.pending_materialise = None;
                self.baseline = Some(text);
                self.saved_base = true;
                self.disk_changed = false;
                self.awaiting_projection = false;
                self.publish_variants();
                self.publish_document();
                MaterialiseOutcome::Written
            }
        };
        self.update_blocker();
        outcome
    }
}

fn apply_projection_patch(base: &str, patch: &Value) -> Result<String, String> {
    let pos = patch["positionByte"]
        .as_u64()
        .and_then(|v| usize::try_from(v).ok())
        .ok_or("Некорректное смещение патча проекции.")?;
    let del = patch["deleteBytes"]
        .as_u64()
        .and_then(|v| usize::try_from(v).ok())
        .ok_or("Некорректная длина удаления патча проекции.")?;
    let end = pos
        .checked_add(del)
        .ok_or("Смещение патча проекции выходит за пределы строки.")?;
    let prefix = base
        .get(..pos)
        .ok_or("Смещение патча проекции не попадает на границу UTF-8.")?;
    let suffix = base
        .get(end..)
        .ok_or("Конец патча проекции не попадает на границу UTF-8.")?;
    let insert_b64 = patch["insertBase64"].as_str().unwrap_or("");
    let insert_bytes = STANDARD
        .decode(insert_b64)
        .map_err(|error| error.to_string())?;
    let insert = String::from_utf8(insert_bytes).map_err(|error| error.to_string())?;
    let mut out = String::with_capacity(prefix.len() + insert.len() + suffix.len());
    out.push_str(prefix);
    out.push_str(&insert);
    out.push_str(suffix);
    Ok(out)
}

/// Resolves a `personal-projection` server response supporting `sameAs`, `baseSource`,
/// incremental `patch`, and full `textBase64` (matching JS `personal-document.mjs:240-264`).
/// Returns `Ok(None)` when the local base did not match `baseRevision` or `revision` so
/// the caller re-requests a full snapshot with `use_cached_bases = false`.
fn resolve_projection_text(
    message: &Value,
    proj: &ProjectionPending,
) -> Result<Option<String>, String> {
    let expected_rev = message["revision"].as_str().filter(|s| !s.is_empty());
    let base_rev = message["baseRevision"].as_str().unwrap_or("");
    let source = message["sameAs"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| message["baseSource"].as_str().filter(|s| !s.is_empty()));
    let patch = message.get("patch").filter(|v| v.is_object());
    if let Some(source) = source {
        let base_pair = match source {
            "shared" => proj.shared_base.as_ref(),
            "git" => proj.git_base.as_ref(),
            _ => None,
        };
        let Some((base_text, local_rev)) = base_pair else {
            return Ok(None);
        };
        if local_rev != base_rev {
            return Ok(None);
        }
        let projected = match patch {
            Some(patch) => match apply_projection_patch(base_text, patch) {
                Ok(text) => text,
                Err(_) => return Ok(None),
            },
            None => base_text.clone(),
        };
        if let Some(want) = expected_rev
            && hash_text(&projected) != want
        {
            return Ok(None);
        }
        return Ok(Some(projected));
    }
    if let Some(patch) = patch {
        let Some((base_text, local_rev)) = proj.personal_base.as_ref() else {
            return Ok(None);
        };
        if local_rev != base_rev {
            return Ok(None);
        }
        let Ok(projected) = apply_projection_patch(base_text, patch) else {
            return Ok(None);
        };
        if let Some(want) = expected_rev
            && hash_text(&projected) != want
        {
            return Ok(None);
        }
        return Ok(Some(projected));
    }
    let encoded = message["textBase64"]
        .as_str()
        .ok_or("Hub не прислал полный снимок проекции.")?;
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|error| error.to_string())?;
    let text = String::from_utf8(bytes).map_err(|error| error.to_string())?;
    Ok(Some(text))
}

fn decode_base64_utf8_bounded(value: &Value, limit: usize) -> Result<String, String> {
    let encoded = value.as_str().ok_or("Отсутствует текст правки.")?;
    if encoded.len() > limit.div_ceil(3) * 4 {
        return Err("Размер текста превышает допустимый лимит.".into());
    }
    let decoded = STANDARD
        .decode(encoded)
        .map_err(|error| format!("Некорректный base64: {error}"))?;
    if decoded.len() > limit {
        return Err("Размер текста превышает допустимый лимит.".into());
    }
    String::from_utf8(decoded).map_err(|error| format!("Некорректный UTF-8: {error}"))
}

fn hash_text(text: &str) -> String {
    hex::encode(Sha256::digest(text))
}

async fn send(socket: &mut RoomSocket, message: Message) -> Result<(), String> {
    tokio::time::timeout(NETWORK_TIMEOUT, socket.send(message))
        .await
        .map_err(|_| "Истекло время отправки сообщения Hub.".to_owned())?
        .map_err(|error| error.to_string())
}

async fn send_json(socket: &mut RoomSocket, message: Value) -> Result<(), String> {
    let json = message.to_string();
    if json.len() > MAX_MESSAGE_BYTES {
        return Err("Сообщение превышает лимит Hub.".into());
    }
    send(socket, Message::Text(json.into())).await
}

/// Estimates the server's post-persist `stateBudgetBytes` (computed on a GC-enabled `Y.Doc`
/// in `apps/server/src/document-room.mjs:1663`) so repeated confirmed edits with large
/// DeleteSets do not accumulate stale overhead in `Room::server_state_bytes`.
fn estimate_gc_state_bytes(doc: &Doc) -> usize {
    let raw = doc
        .transact()
        .encode_state_as_update_v1(&StateVector::default());
    let Ok(update) = decode_text_update(&raw) else {
        return raw.len();
    };
    let gc_doc = Doc::with_options(yrs::Options {
        offset_kind: yrs::OffsetKind::Utf16,
        skip_gc: false,
        ..Default::default()
    });
    let _ = gc_doc.get_or_insert_text("content");
    if gc_doc.transact_mut().apply_update(update).is_err() {
        return raw.len();
    }
    gc_doc
        .transact()
        .encode_state_as_update_v1(&StateVector::default())
        .len()
}

/// Distinguishes a permanent CRDT/document size-limit rejection (`1009`, explicit size
/// close reason, or `1008` immediately preceded by a server size/persistence limit error)
/// from transient rate-limit closes (`1008` with generic `"Protocol resource limit exceeded"`
/// after `"Document update rate exceeded the server limit"`), so rate limiting never
/// quarantines a valid pending recovery file.
fn is_definite_size_limit_close(
    code: u16,
    reason: &str,
    last_error: Option<&(tokio::time::Instant, String)>,
) -> bool {
    if code == 1009 {
        return true;
    }
    if code != 1008 {
        return false;
    }
    let reason_lower = reason.to_ascii_lowercase();
    if reason_lower.contains("too large")
        || reason_lower.contains("payload")
        || reason_lower.contains("size limit")
        || reason_lower.contains("persistence limit")
    {
        return true;
    }
    if let Some((at, msg)) = last_error
        && at.elapsed() <= Duration::from_secs(5)
    {
        let err = msg.to_ascii_lowercase();
        let is_rate_limit = err.contains("rate") || err.contains("too many");
        let is_size_limit = err.contains("persistence limit")
            || err.contains("size limit")
            || err.contains("too large")
            || err.contains("document state exceeds")
            || err.contains("crdt update exceeds")
            || err.contains("message exceeds");
        return is_size_limit && !is_rate_limit;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    #[test]
    fn rate_limit_1008_close_is_not_misclassified_as_size_limit() {
        let now = tokio::time::Instant::now();
        let rate_err = (
            now,
            "Document update rate exceeded the server limit".to_owned(),
        );
        assert!(!is_definite_size_limit_close(
            1008,
            "Protocol resource limit exceeded",
            Some(&rate_err),
        ));
        assert!(!is_definite_size_limit_close(
            1008,
            "Protocol resource limit exceeded",
            None,
        ));
        let persist_err = (
            now,
            "Document state exceeds the persistence limit".to_owned(),
        );
        assert!(is_definite_size_limit_close(
            1008,
            "Protocol resource limit exceeded",
            Some(&persist_err),
        ));
        assert!(is_definite_size_limit_close(
            1009,
            "Protocol resource limit exceeded",
            None,
        ));
    }

    #[tokio::test]
    async fn reset_corrupted_doc_discards_unpersisted_state_and_rebuilds_undo_managers() {
        let dir = std::env::temp_dir().join(format!("eaw-doc-reset-{}", Uuid::new_v4()));
        let repo = dir.join("repo");
        let state = dir.join("state");
        fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(out.status.success());
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Tester"]);
        git(&["config", "user.email", "tester@example.com"]);
        git(&["commit", "--allow-empty", "-m", "init"]);

        let hub = AgentHub::new(crate::config::AgentOptions {
            server: "ws://127.0.0.1:1".into(),
            repo: repo.clone(),
            user: "Tester".into(),
            color: "#6aa9ff".into(),
            token: String::new(),
            workspace: "main".into(),
            workspace_explicit: true,
            state: state.clone(),
            use_windows_credentials: false,
            review_host_dir: None,
        })
        .unwrap();
        let (doc, text) = text_document();
        let disk = DocumentDisk::new(
            hub.options(),
            "main",
            "localisation/russian/test_l_russian.yml".into(),
            hub.checkout_gate().clone(),
        );
        let recovery = PendingUpdate::new(
            &state,
            &repo,
            "main",
            "ws://127.0.0.1:1",
            "tester",
            "main:localisation/russian/test_l_russian.yml",
        );
        let (_, projection_refresh) = tokio::sync::watch::channel(0u64);
        let (_, force_resync) = tokio::sync::watch::channel(0u64);
        let mut room = Room {
            head: hub.head(),
            revision: hub.revision(),
            workspace: "main".into(),
            presence_id: "p1".into(),
            presences: HashMap::new(),
            directory: Vec::new(),
            last_git_status: Value::Null,
            discussion_updates: false,
            reservation_updates: false,
            reservations: Vec::new(),
            comment_threads: Vec::new(),
            suggestions: Vec::new(),
            anchor_fingerprint: String::new(),
            discussion_requests: HashMap::new(),
            history: json!({"type":"history","entries":[],"headId":""}),
            hub,
            id: "main:localisation/russian/test_l_russian.yml".into(),
            relative: "localisation/russian/test_l_russian.yml".into(),
            ticket: false,
            doc,
            text,
            doc_corrupted: false,
            disk,
            recovery,
            recovery_sources: Vec::new(),
            baseline: None,
            saved_base: false,
            ticket_writable: true,
            ticket_initialised: false,
            git_base: None,
            git_mode: false,
            clients: Vec::new(),
            server_image: StateVector::default(),
            server_state_bytes: 0,
            confirmed_server_updates: Vec::new(),
            last_server_error: None,
            shared_pending: false,
            can_seed: false,
            pending_seed_text: None,
            seed_ambiguous: false,
            seed_ambiguous_attempts: 0,
            flush: None,
            projection: None,
            projection_retries: 0,
            projection_rerun: false,
            projection_deferrals: 0,
            projection_generation: 0,
            projection_refresh,
            force_resync,
            pending_projection: None,
            pending_materialise: None,
            personal: None,
            personal_raw: None,
            projection_meta: Value::Null,
            variant_requests: HashMap::new(),
            disk_merge: None,
            disk_merge_retry_at: None,
            disk_merge_retries: 0,
            disk_resolution: None,
            synced: false,
            writable: false,
            terminal: false,
            terminal_error: None,
            disk_changed: false,
            awaiting_projection: false,
            dirty: Arc::new(AtomicBool::new(false)),
        };

        let (reply_tx, _reply_rx) = mpsc::channel(4);
        room.attach(DocumentRequest {
            path: repo.join("localisation/russian/test_l_russian.yml"),
            message: json!({"type": "open"}),
            reply: reply_tx,
        });
        room.clients[0].view_initialized = true;
        room.clients[0].ready = true;

        // Persist a clean edit, then mutate doc with an unpersisted/corrupted fragment.
        {
            let mut txn = room.doc.transact_mut();
            room.text.insert(&mut txn, 0, "clean_saved");
        }
        room.shared_pending = true;
        room.persist_pending().await.unwrap();
        {
            let mut txn = room.doc.transact_mut();
            room.text.insert(&mut txn, 11, "_corrupted_tail");
        }
        room.doc_corrupted = true;

        room.reset_corrupted_doc().await.unwrap();
        assert!(!room.doc_corrupted);
        assert!(
            !room.clients[0].force_reset_sync,
            "transient PersistError::Io reset must NOT set force_reset_sync=true so Review preserves unpersisted edits"
        );
        assert_eq!(room.text.get_string(&room.doc.transact()), "clean_saved");
        assert!(!room.clients[0].view_initialized);
        assert!(!room.clients[0].ready);

        // Verify the rebuilt UndoManager tracks edits on the fresh Doc.
        let origin = room.clients[0].origin.clone();
        {
            let mut txn = room.doc.transact_mut_with(origin.as_str());
            room.text.insert(&mut txn, 11, "_next");
        }
        assert!(room.clients[0].undo.undo_blocking());
        assert_eq!(room.text.get_string(&room.doc.transact()), "clean_saved");

        let _ = fs::remove_dir_all(&dir);
    }
}
