mod collab;
mod crdt_ops;
mod disk_sync;
mod protocol;
mod state;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use eaw_core::constants::{
    MAX_CRDT_UPDATE_BYTES, MAX_MESSAGE_BYTES, MAX_ROOM_STATE_BYTES, PROTOCOL_VERSION,
};
use eaw_core::merge::set_localisation_selection;
use eaw_core::protocol::validate_server_message;
use eaw_core::text::{
    compute_single_replace, normalise_line_endings, utf8_byte_offset_to_utf16_index,
    without_utf8_bom,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};
use uuid::Uuid;
use yrs::{Doc, GetString, ReadTxn, StateVector, Text, TextRef, Transact, UndoManager};

use crate::agent_hub::{AgentHub, NETWORK_TIMEOUT};
use crate::crdt::{decode_outgoing_text_update, decode_text_update, text_document};
use crate::document_disk::DocumentDisk;
use crate::document_recovery::{ClearOutcome, LoadedSource, PendingUpdate, PersistError};
use crate::git::context::current_git_file_blob_async;

use self::crdt_ops::{
    PreviewError, decode_base64_utf8_bounded, estimate_gc_state_bytes, hash_text,
    is_definite_size_limit_close,
};
use self::disk_sync::resolve_projection_text;
use self::protocol::{
    AgentToHub, AgentToReview, ClientCommand, ConflictSource, DirectoryUser, DocumentStatusMessage,
    GitStatusPayload, HistoryPayload, HubMessage, HubPresence, MaterializeMode, parse_typed_value,
};
pub(crate) use self::state::{BindingContext, DocumentRequest, RoomEndpoint};
use self::state::{
    CheckoutMatch, Client, ClientViewState, DiskSyncState, FlushPending, MAX_DISK_MERGE_RETRIES,
    MAX_PROJECTION_DEFERRALS, MAX_PROJECTION_RETRIES, MaterialiseOutcome, PendingCrdt,
    PendingProjection, RegularDiskState, RoomKind, RoomPhase, TicketRoomState,
};

pub(super) type RoomSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Room {
    hub: AgentHub,
    id: String,
    relative: String,
    workspace: String,
    kind: RoomKind,
    phase: RoomPhase,
    pending_crdt: PendingCrdt,
    doc: Doc,
    text: TextRef,
    doc_corrupted: bool,
    recovery: PendingUpdate,
    recovery_sources: Vec<LoadedSource>,
    clients: Vec<Client>,
    server_image: StateVector,
    server_state_bytes: usize,
    last_server_error: Option<(tokio::time::Instant, String)>,
    projection_refresh: tokio::sync::watch::Receiver<u64>,
    force_resync: tokio::sync::watch::Receiver<u64>,
    variant_requests: HashMap<String, (mpsc::Sender<Value>, PathBuf, String)>,
    dirty: Arc<AtomicBool>,
    head: String,
    revision: u64,
    presence_id: String,
    presences: HashMap<String, HubPresence>,
    directory: Vec<DirectoryUser>,
    last_git_status: Option<GitStatusPayload>,
    discussion_updates: bool,
    reservation_updates: bool,
    reservations: Vec<Value>,
    comment_threads: Vec<Value>,
    suggestions: Vec<Value>,
    anchor_fingerprint: String,
    discussion_requests: HashMap<String, (mpsc::Sender<Value>, PathBuf, tokio::time::Instant)>,
    history: HistoryPayload,
    disk_paused_clients: bool,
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
    let kind = if ticket {
        RoomKind::Ticket(TicketRoomState::new())
    } else {
        let disk = DocumentDisk::new(
            hub.options(),
            &context.workspace,
            relative.clone(),
            hub.checkout_gate().clone(),
        );
        RoomKind::Regular(Box::new(RegularDiskState::new(disk)))
    };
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
        last_git_status: None,
        discussion_updates: false,
        reservation_updates: false,
        reservations: Vec::new(),
        comment_threads: Vec::new(),
        suggestions: Vec::new(),
        anchor_fingerprint: String::new(),
        discussion_requests: HashMap::new(),
        history: HistoryPayload::default(),
        disk_paused_clients: false,
        hub,
        id,
        relative,
        kind,
        phase: RoomPhase::connecting(),
        pending_crdt: PendingCrdt::None,
        doc,
        text,
        doc_corrupted: false,
        recovery,
        recovery_sources: Vec::new(),
        clients: Vec::new(),
        server_image: StateVector::default(),
        server_state_bytes: 0,
        last_server_error: None,
        projection_refresh: projection_refresh_rx,
        force_resync: force_resync_rx,
        variant_requests: HashMap::new(),
        dirty,
    };
    (endpoint, tokio::spawn(room.run(rx)))
}

impl Room {
    pub(super) fn fail_terminal(&mut self, message: String) {
        self.phase.enter_terminal(Some(message.clone()));
        self.update_blocker();
        self.send_all(&AgentToReview::DocumentStatus(Box::new(
            DocumentStatusMessage {
                status: "error".into(),
                message: Some(message.clone()),
                ..Default::default()
            },
        )));
        self.send_all(&AgentToReview::Error { message });
    }

    fn update_blocker(&self) {
        let dirty = match &self.phase {
            RoomPhase::Terminal { .. } => false,
            RoomPhase::Connecting { .. } | RoomPhase::AwaitingSeed { .. } => true,
            RoomPhase::Synced { writable, .. } => {
                let git_status = self.last_git_status.as_ref().map(|g| g.status.as_str());
                // Match JS `repository-sync.mjs:175-180`: non-writable Git states other than
                // `file-outdated` / `branch-outdated` (e.g. `conflict`, `checking`, `git-unavailable`)
                // independently block Git Sync even after initial projection completes.
                let git_blocked = !self.kind.is_ticket()
                    && !*writable
                    && !matches!(git_status, Some("file-outdated" | "branch-outdated"));
                let file_outdated_only =
                    !self.kind.is_ticket() && !*writable && git_status == Some("file-outdated");
                let disk_dirty = self.kind.regular().is_some_and(|reg| {
                    reg.sync.blocks_git_sync()
                        || (reg.sync.is_awaiting_projection() && !file_outdated_only)
                });
                git_blocked || !self.pending_crdt.is_none() || disk_dirty
            }
        };
        self.dirty.store(dirty, Ordering::Release);
    }

    pub(super) fn send_to_reply(reply: &mpsc::Sender<Value>, path: &Path, message: &AgentToReview) {
        let _ = reply.try_send(message.to_value(path));
    }

    pub(super) fn send_all(&mut self, message: &AgentToReview) {
        if self.workspace != self.hub.workspace() {
            return;
        }
        self.clients.retain(|client| !client.reply.is_closed());
        for client in &self.clients {
            Self::send_to_reply(&client.reply, &client.path, message);
        }
    }

    pub(super) async fn send_batch_to_reply(
        reply: &mpsc::Sender<Value>,
        path: &Path,
        items: &[AgentToReview],
    ) -> bool {
        for item in items {
            let value = item.to_value(path);
            match reply.try_send(value) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(value)) => {
                    if tokio::time::timeout(Duration::from_secs(2), reply.send(value))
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

    pub(super) async fn send_batch_all(&mut self, items: Vec<AgentToReview>) {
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
            if !Self::send_batch_to_reply(&reply, &path, &items).await {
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
                client.view.invalidate_ready();
            }
        }
        self.send_all(&AgentToReview::DocumentStatus(Box::new(
            DocumentStatusMessage {
                status: status.to_owned(),
                local_head: Some(self.head.clone()),
                ..Default::default()
            },
        )));
    }

    /// Demote any `Ready` Review tabs back to `Synced` and pause editing (`syncing`)
    /// whenever `DiskSyncState` temporarily blocks writes (e.g. `AwaitingProjection` or
    /// `ExternalConflict`), guaranteeing a subsequent `documentReady` + `replay()` once
    /// disk reconciliation settles.
    pub(super) fn pause_ready_clients_for_disk_sync(&mut self) {
        if self.can_emit_document_ready() {
            return;
        }
        let had_ready = self
            .clients
            .iter()
            .any(|client| client.view == ClientViewState::Ready);
        if had_ready {
            for client in &mut self.clients {
                if client.view == ClientViewState::Ready {
                    client.awaiting_post_pause_replay = true;
                }
            }
            self.disk_paused_clients = true;
            self.status("syncing");
        }
    }

    fn can_emit_document_ready(&self) -> bool {
        let synced_ready = match &self.phase {
            RoomPhase::Synced { writable, .. } => *writable || self.kind.is_readonly_ticket(),
            _ => false,
        };
        synced_ready && self.pending_crdt.is_none() && self.kind.is_disk_ready()
    }

    pub(super) fn is_unseeded_ticket_reader(&self) -> bool {
        self.kind.ticket().is_some_and(|t| {
            t.writable && !t.initialised && t.baseline.as_deref().is_some_and(|b| !b.is_empty())
        }) && !self.hub.can_edit(&self.relative)
            && self.server_image.is_empty()
            && self.text.get_string(&self.doc.transact()).is_empty()
    }

    pub(super) fn encode_client_full_sync(&self) -> (String, bool, Option<String>) {
        if self.is_unseeded_ticket_reader()
            && let Some(base) = self.kind.baseline()
        {
            let (preview_doc, preview_text) = text_document();
            let bytes = {
                let mut txn = preview_doc.transact_mut();
                preview_text.insert(&mut txn, 0, base);
                txn.encode_state_as_update_v1(&StateVector::default())
            };
            return (STANDARD.encode(bytes), true, Some(base.to_owned()));
        }
        let update = self
            .doc
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        let always_reset = self.kind.is_readonly_ticket()
            || (self.kind.is_ticket() && !self.hub.can_edit(&self.relative));
        (STANDARD.encode(update), always_reset, None)
    }

    fn publish_document(&mut self) {
        self.clients.retain(|client| !client.reply.is_closed());
        let can_be_ready = self.can_emit_document_ready();
        if can_be_ready && self.disk_paused_clients {
            self.disk_paused_clients = false;
            if self
                .last_git_status
                .as_ref()
                .is_some_and(|g| g.ui_status() == "git-branch-outdated")
            {
                let git_snapshot = self.last_git_status.clone();
                self.publish_git_status(git_snapshot.as_ref());
            }
        }
        let full = self
            .clients
            .iter()
            .any(|client| client.view.needs_full_sync())
            .then(|| self.encode_client_full_sync());
        for client in &mut self.clients {
            if let ClientViewState::PendingSync { force_reset } = client.view
                && let Some((full_b64, always_reset, synthetic_preview_base)) = &full
            {
                let sync_msg = AgentToReview::DocumentSync {
                    document_id: self.id.clone(),
                    update_base64: full_b64.clone(),
                    reset: force_reset || *always_reset,
                };
                if client
                    .reply
                    .try_send(sync_msg.to_value(&client.path))
                    .is_ok()
                {
                    if synthetic_preview_base.is_some() {
                        client.synthetic_preview_base = synthetic_preview_base.clone();
                    }
                    client.view = ClientViewState::Synced;
                }
            }
            if client.view == ClientViewState::Synced
                && can_be_ready
                && client
                    .reply
                    .try_send(
                        AgentToReview::DocumentReady {
                            document_id: self.id.clone(),
                            workspace: self.workspace.clone(),
                        }
                        .to_value(&client.path),
                    )
                    .is_ok()
            {
                client.view = ClientViewState::Ready;
            }
        }
    }

    fn publish_update(&mut self, bytes: &[u8], origin: Option<&mpsc::Sender<Value>>) {
        if self.workspace != self.hub.workspace() {
            return;
        }
        let encoded = STANDARD.encode(bytes);
        let msg = AgentToReview::DocumentSync {
            document_id: self.id.clone(),
            update_base64: encoded,
            reset: false,
        };
        for client in &mut self.clients {
            if client.view.is_view_initialized()
                && !origin.is_some_and(|sender| client.reply.same_channel(sender))
                && client.reply.try_send(msg.to_value(&client.path)).is_err()
            {
                client.view = ClientViewState::PendingSync { force_reset: false };
            }
        }
    }

    async fn run(mut self, mut rx: mpsc::Receiver<DocumentRequest>) {
        struct ClearDirtyOnDrop(Arc<AtomicBool>);
        impl Drop for ClearDirtyOnDrop {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _clear_dirty = ClearDirtyOnDrop(Arc::clone(&self.dirty));
        if let Some(seed) = self.hub.get_pending_seed(self.revision, &self.id) {
            self.pending_crdt = PendingCrdt::Seed(seed);
        }
        let mut lifecycle = self.hub.lifecycle();
        let mut disk_watch = self.kind.regular().and_then(|reg| reg.disk.watch().ok());
        while let Ok(req) = rx.try_recv() {
            if req.message["type"] == "open" {
                self.attach(req.path, req.reply);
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
                self.pending_crdt = PendingCrdt::Recovery;
            }
            Ok(())
        }) {
            Ok(()) => {}
            Err(error) => {
                let msg = format!("Не удалось прочитать восстановление документа: {error}");
                let err_msg = AgentToReview::Error {
                    message: msg.clone(),
                };
                if self.clients.is_empty()
                    && let Ok(Some(req)) =
                        tokio::time::timeout(Duration::from_millis(250), rx.recv()).await
                {
                    if req.message["type"] == "open" {
                        self.attach(req.path, req.reply);
                    } else {
                        Self::send_to_reply(&req.reply, &req.path, &err_msg);
                    }
                }
                while let Ok(req) = rx.try_recv() {
                    if req.message["type"] == "open" {
                        self.attach(req.path, req.reply);
                    } else {
                        Self::send_to_reply(&req.reply, &req.path, &err_msg);
                    }
                }
                self.send_all(&AgentToReview::DocumentStatus(Box::new(
                    DocumentStatusMessage {
                        status: "error".into(),
                        message: Some(msg),
                        ..Default::default()
                    },
                )));
                self.send_all(&err_msg);
                return;
            }
        }
        if !self.kind.is_ticket() {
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
            let head = self.hub.head();
            if head != self.head {
                self.head = head;
                if let Some(reg) = self.kind.regular_mut() {
                    reg.sync.reset_for_reconnect();
                    let _ = self.reset_disk_baseline().await;
                }
                retry = Duration::from_millis(500);
            }
            if self.kind.is_ticket()
                && let Err(error) = self.reset_disk_baseline().await
            {
                self.status("offline");
                self.send_all(&AgentToReview::Error {
                    message: format!("Не удалось загрузить базовый снимок тикета: {error}"),
                });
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
                    && self.pending_crdt.is_none()
                    && self
                        .kind
                        .regular()
                        .is_none_or(|r| r.sync.pending_set().is_none())
                {
                    break;
                }
                continue;
            }
            if self.doc_corrupted
                && let Err(error) = self.reset_corrupted_doc().await
            {
                self.send_all(&AgentToReview::Error {
                    message: format!("Не удалось восстановить состояние документа: {error}"),
                });
                break;
            }
            self.phase.begin_connect();
            self.disk_paused_clients = false;
            for client in &mut self.clients {
                client.view.request_resync(false);
            }
            if let Some(reg) = self.kind.regular_mut() {
                reg.projection = None;
                reg.projection_retries = 0;
                reg.projection_rerun = false;
                reg.projection_deferrals = 0;
                reg.sync.reset_for_reconnect();
            }
            self.variant_requests.clear();
            self.server_image = StateVector::default();
            self.server_state_bytes = 0;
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
                        self.send_all(&AgentToReview::Error { message: error });
                    }
                    let _ =
                        tokio::time::timeout(Duration::from_millis(250), socket.close(None)).await;
                }
                Err(_) => self.status("offline"),
            }
            if self.phase.is_terminal()
                || self.workspace != self.hub.workspace()
                || self.hub.checkout_gate().is_closing()
                || self.revision != self.hub.revision()
                || rx.is_closed()
            {
                break;
            }
            if self.hub.head() != self.head {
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
                && self.pending_crdt.is_none()
                && self
                    .kind
                    .regular()
                    .is_none_or(|r| r.sync.pending_set().is_none())
            {
                break;
            }
        }
    }

    fn register_offline(&mut self, request: DocumentRequest) {
        if request.message["type"] == "open" {
            self.attach(request.path, request.reply);
            self.status("connecting");
        } else {
            Self::send_to_reply(
                &request.reply,
                &request.path,
                &AgentToReview::Error {
                    message: "Нет соединения с документом.".into(),
                },
            );
        }
    }

    async fn connect(&self) -> Result<RoomSocket, String> {
        let mut url =
            url::Url::parse(&self.hub.options().server).map_err(|error| error.to_string())?;
        url.query_pairs_mut()
            .append_pair("document", &self.id)
            .append_pair("fastOpen", "1");
        if !self.kind.is_ticket() {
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
                                if let RoomPhase::Connecting {
                                    confirmed_server_updates,
                                    ..
                                } = &mut self.phase
                                {
                                    if self.kind.is_ticket() && self.pending_crdt.is_recovery() {
                                        confirmed_server_updates.push(bytes.to_vec());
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
                            if self.phase.is_synced() {
                                if !self.pending_crdt.is_recovery() {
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
                                    // authoritative server CRDT via `reset: true`, and re-enable
                                    // discussion controls (`canUpdate`) now that live anchors exist.
                                    if let Some(t) = self.kind.ticket_mut() {
                                        t.initialised = true;
                                    }
                                    for client in &mut self.clients {
                                        client.view.request_resync(true);
                                    }
                                    self.publish_document();
                                    let (collab_msgs, full_fp) =
                                        self.build_collaboration_messages(false, true, true);
                                    self.anchor_fingerprint = full_fp;
                                    self.send_batch_all(collab_msgs).await;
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
                            let raw_value: Value =
                                serde_json::from_str(&raw).map_err(|error| error.to_string())?;
                            validate_server_message(&raw_value)?;
                            let message: HubMessage = parse_typed_value(raw_value)?;
                            self.receive(socket, message).await?;
                            if self.phase.is_terminal() {
                                return Ok(());
                            }
                        }
                        Message::Close(frame) => {
                            if let Some(frame) = frame {
                                let code = u16::from(frame.code);
                                if crate::session::is_session_rejected(code, &frame.reason) {
                                    self.hub.reject_session_if_revision(self.revision);
                                } else if self.pending_crdt.is_recovery()
                                    && self.phase.flush().is_some()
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
                                } else if code == 4002 && !self.kind.is_ticket() {
                                    self.phase.enter_terminal(None);
                                    self.status("git-branch-merged");
                                } else if code == 1001 && self.kind.is_ticket()
                                    && matches!(frame.reason.as_str(), "Ticket deleted" | "Ticket file removed")
                                {
                                    self.phase.enter_terminal(None);
                                    if self.hub.consume_ticket_removal(&self.id, &frame.reason) {
                                        let _ = self.recovery.clear_confirmed(&self.recovery_sources).await?;
                                        self.recovery_sources.clear();
                                    }
                                    let ticket_id = self
                                        .id
                                        .split_once(':')
                                        .and_then(|(namespace, _)| namespace.strip_prefix("ticket-"))
                                        .unwrap_or("")
                                        .to_owned();
                                    self.send_all(&AgentToReview::TicketUnavailable {
                                        ticket_id,
                                        reason: if frame.reason == "Ticket deleted" {
                                            "deleted"
                                        } else {
                                            "file-removed"
                                        },
                                    });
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
                    if let Some(flush) = self.phase.flush() {
                        sleep_until(flush.deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    return Err("Истекло время подтверждения сохранения документа.".into());
                }
                _ = async {
                    if let Some(proj) = self.kind.regular().and_then(|r| r.projection.as_ref()) {
                        sleep_until(proj.deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    let retry_projection = if let Some(reg) = self.kind.regular_mut() {
                        reg.projection = None;
                        if reg.projection_retries < MAX_PROJECTION_RETRIES {
                            reg.projection_retries += 1;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if retry_projection {
                        self.request_projection(socket).await?;
                    } else {
                        return Err("Истекло время ожидания персональной проекции документа.".into());
                    }
                }
                _ = async {
                    let deadline = self
                        .kind
                        .regular()
                        .and_then(|r| r.sync.disk_merge_deadline());
                    if let Some(deadline) = deadline {
                        sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    let next_action = if let Some(reg) = self.kind.regular_mut() {
                        if let DiskSyncState::ExternalConflict {
                            in_flight,
                            retry_at,
                            retries,
                            ..
                        } = &mut reg.sync
                        {
                            *in_flight = None;
                            *retry_at = None;
                            if *retries < MAX_DISK_MERGE_RETRIES {
                                *retries += 1;
                                Some(Ok(reg.disk.clone()))
                            } else {
                                Some(Err("Истекло время ожидания сверки файла с Hub.".to_owned()))
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(action) = next_action {
                        let disk_handle = action?;
                        match disk_handle.read().await {
                            Ok(disk) => {
                                self.request_disk_merge(socket, disk).await?;
                            }
                            Err(_) => {
                                if let Some(reg) = self.kind.regular_mut()
                                    && let DiskSyncState::ExternalConflict { retry_at, .. } =
                                        &mut reg.sync
                                {
                                    *retry_at = Some(Instant::now() + self.hub.disk_merge_timeout());
                                }
                            }
                        }
                        if let Some(reg) = self.kind.regular_mut()
                            && let DiskSyncState::ExternalConflict {
                                in_flight: None,
                                retry_at,
                                ..
                            } = &mut reg.sync
                            && retry_at.is_none()
                            && !self.pending_crdt.is_recovery()
                        {
                            *retry_at = Some(Instant::now() + self.hub.disk_merge_timeout());
                        }
                    }
                }
                _ = async {
                    if let Some(pending) = self
                        .kind
                        .regular()
                        .and_then(|r| r.sync.pending_materialise())
                    {
                        sleep_until(pending.retry_at).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    let pending = self
                        .kind
                        .regular_mut()
                        .and_then(|r| r.sync.take_pending_materialise());
                    if let Some(pending) = pending {
                        self.retry_materialise(socket, pending).await?;
                    }
                }
                Ok(()) = self.projection_refresh.changed() => {
                    self.trigger_projection_refresh(socket).await?;
                }
                _ = heartbeat.tick() => {
                    self.clients.retain(|client| !client.reply.is_closed());
                    if self.clients.is_empty()
                        && !self.pending_crdt.is_recovery()
                        && self.kind.regular().is_none_or(|r| r.sync.pending_set().is_none())
                    {
                        return Ok(());
                    }
                    if self.phase.is_synced() {
                        send(socket, Message::Ping(Vec::new().into())).await?;
                    }
                    let should_check_disk = disk_watch.is_none()
                        || self.kind.regular().is_some_and(|r| {
                            r.sync.is_disk_changed() && r.sync.disk_resolution().is_none()
                        });
                    if should_check_disk && self.check_disk(socket).await? {
                        disk_check_at = Some(Instant::now() + self.hub.materialise_retry_delay());
                    }
                }
                _ = sleep_until(idle) => return Err("Истекло время ожидания документа Hub.".into()),
            }
        }
    }

    fn attach(&mut self, path: PathBuf, reply: mpsc::Sender<Value>) {
        if let Some(existing) = self
            .clients
            .iter_mut()
            .find(|client| client.reply.same_channel(&reply))
        {
            existing.path = path;
            existing.synthetic_preview_base = None;
            existing.awaiting_post_pause_replay = false;
            existing.view.reattach();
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
            path,
            reply,
            origin,
            undo,
            view: ClientViewState::PendingSync { force_reset: false },
            synthetic_preview_base: None,
            awaiting_post_pause_replay: false,
        });
    }

    fn is_client_desynced(&self, reply: &mpsc::Sender<Value>) -> bool {
        self.clients
            .iter()
            .any(|client| client.reply.same_channel(reply) && client.view.is_desynced())
    }

    fn mark_client_desynced(&mut self, reply: &mpsc::Sender<Value>, path: &Path, message: &str) {
        if let Some(client) = self
            .clients
            .iter_mut()
            .find(|client| client.reply.same_channel(reply))
        {
            client.view = ClientViewState::Desynced;
        }
        Self::send_to_reply(
            reply,
            path,
            &AgentToReview::DocumentStatus(Box::new(DocumentStatusMessage {
                status: "crdt-desynced".into(),
                message: Some(message.to_owned()),
                ..Default::default()
            })),
        );
        Self::send_to_reply(
            reply,
            path,
            &AgentToReview::Error {
                message: message.to_owned(),
            },
        );
    }

    async fn handle(
        &mut self,
        socket: &mut RoomSocket,
        request: DocumentRequest,
    ) -> Result<(), String> {
        let DocumentRequest {
            path,
            message,
            reply,
        } = request;
        match ClientCommand::parse(message) {
            ClientCommand::Open => {
                self.attach(path.clone(), reply.clone());
                if let Some(msg) = self.phase.terminal_error().map(str::to_owned) {
                    Self::send_to_reply(
                        &reply,
                        &path,
                        &AgentToReview::DocumentStatus(Box::new(DocumentStatusMessage {
                            status: "error".into(),
                            message: Some(msg.clone()),
                            ..Default::default()
                        })),
                    );
                    Self::send_to_reply(&reply, &path, &AgentToReview::Error { message: msg });
                } else if self.phase.is_synced() {
                    self.publish_client_view(&reply, &path).await;
                }
            }
            ClientCommand::Close => self
                .clients
                .retain(|client| !client.reply.same_channel(&reply)),
            command @ (ClientCommand::ReviewUpdate { .. }
            | ClientCommand::Edit { .. }
            | ClientCommand::Snapshot { .. }
            | ClientCommand::Undo
            | ClientCommand::Redo) => {
                let is_review_update = matches!(command, ClientCommand::ReviewUpdate { .. });
                // Run pure input validation and scratch-doc delta inspection BEFORE checking
                // write permissions or waiting on CheckoutGate so no-op `replay()` frames
                // (including >8 MiB full-state replays up to 12 MiB) are ignored silently
                // without spurious errors for either read-only or editor clients.
                let prepared_review = if let ClientCommand::ReviewUpdate {
                    ref document_id,
                    ref update_base64,
                } = command
                {
                    if self.is_client_desynced(&reply) {
                        Self::send_to_reply(
                            &reply,
                            &path,
                            &AgentToReview::Error {
                                message: "Вкладка рассинхронизирована после отклонённой правки; сохраните черновик и перезагрузите вкладку.".into(),
                            },
                        );
                        return Ok(());
                    }
                    if document_id.as_deref() != Some(self.id.as_str()) {
                        Self::send_to_reply(
                            &reply,
                            &path,
                            &AgentToReview::Error {
                                message: "CRDT-апдейт относится к другому документу.".into(),
                            },
                        );
                        return Ok(());
                    }
                    let Some(encoded) = update_base64.as_deref() else {
                        Self::send_to_reply(
                            &reply,
                            &path,
                            &AgentToReview::Error {
                                message: "Отсутствует полезная нагрузка CRDT-апдейта.".into(),
                            },
                        );
                        return Ok(());
                    };
                    if encoded.len() > MAX_MESSAGE_BYTES.div_ceil(3) * 4 {
                        self.mark_client_desynced(
                            &reply,
                            &path,
                            "CRDT-апдейт превышает допустимый лимит сообщения (12 МиБ); сохраните черновик и перезагрузите вкладку.",
                        );
                        return Ok(());
                    }
                    let bytes = match STANDARD.decode(encoded) {
                        Ok(bytes) => bytes,
                        Err(error) => {
                            Self::send_to_reply(
                                &reply,
                                &path,
                                &AgentToReview::Error {
                                    message: format!("Некорректный base64 CRDT-апдейта: {error}"),
                                },
                            );
                            return Ok(());
                        }
                    };
                    if bytes.len() > MAX_MESSAGE_BYTES {
                        self.mark_client_desynced(
                            &reply,
                            &path,
                            "CRDT-апдейт превышает допустимый лимит сообщения (12 МиБ); сохраните черновик и перезагрузите вкладку.",
                        );
                        return Ok(());
                    }
                    if bytes == [0, 0] {
                        return Ok(());
                    }
                    let synthetic_preview_base = if self.is_unseeded_ticket_reader() {
                        self.kind.baseline().map(str::to_owned)
                    } else if !self.hub.can_edit(&self.relative) {
                        self.clients
                            .iter()
                            .find(|c| c.reply.same_channel(&reply))
                            .and_then(|c| c.synthetic_preview_base.clone())
                    } else {
                        None
                    };
                    if let Some(base) = synthetic_preview_base
                        && let Ok(upd) = decode_text_update(&bytes)
                    {
                        let (scratch_doc, scratch_text) = text_document();
                        if scratch_doc.transact_mut().apply_update(upd).is_ok()
                            && scratch_text.get_string(&scratch_doc.transact()) == base
                        {
                            // Ignore Review's automatic `replay()` of the synthetic read-only
                            // baseline preview (both before and immediately after a live seed).
                            return Ok(());
                        }
                    }
                    let temporarily_write_paused = self.disk_paused_clients
                        || !self.phase.is_writable()
                        || self.pending_crdt.seed_text().is_some()
                        || self.kind.regular().is_some_and(|reg| {
                            reg.sync.is_awaiting_projection() || reg.sync.is_disk_changed()
                        })
                        || self.hub.checkout_gate().is_closing()
                        || self.hub.revision() != self.revision
                        || self.hub.head() != self.head
                        || self.hub.workspace() != self.workspace
                        || !self.hub.workspace_ready();
                    let awaiting_replay = self.clients.iter().any(|client| {
                        client.reply.same_channel(&reply) && client.awaiting_post_pause_replay
                    });
                    let preview = match self.preview_review_update(&bytes) {
                        Ok(preview) => preview,
                        Err(PreviewError::MissingDependency(_))
                            if temporarily_write_paused || awaiting_replay =>
                        {
                            // Two or more dependent edits arrived in-flight while the tab was
                            // temporarily paused (`syncing`) or right before its post-pause
                            // full `replay()` arrived: do NOT mark `Desynced` so `replay()`
                            // delivers every buffered edit together without losing dependencies.
                            if let Some(client) = self
                                .clients
                                .iter_mut()
                                .find(|c| c.reply.same_channel(&reply))
                            {
                                client.awaiting_post_pause_replay = true;
                            }
                            if temporarily_write_paused {
                                self.pause_ready_clients_for_disk_sync();
                            }
                            Self::send_to_reply(
                                &reply,
                                &path,
                                &AgentToReview::Error {
                                    message: "Запись документа сейчас недоступна.".into(),
                                },
                            );
                            return Ok(());
                        }
                        Err(PreviewError::MissingDependency(message))
                        | Err(PreviewError::FatalDesync(message)) => {
                            self.mark_client_desynced(&reply, &path, &message);
                            return Ok(());
                        }
                        Err(PreviewError::Invalid(message)) => {
                            Self::send_to_reply(&reply, &path, &AgentToReview::Error { message });
                            return Ok(());
                        }
                    };
                    let Some(diff) = preview else {
                        // No-op replay against current room state: ignore silently and clear
                        // post-pause replay expectation if writes are currently unpaused.
                        if !temporarily_write_paused
                            && let Some(client) = self
                                .clients
                                .iter_mut()
                                .find(|c| c.reply.same_channel(&reply))
                        {
                            client.awaiting_post_pause_replay = false;
                        }
                        return Ok(());
                    };
                    if diff.len() > MAX_CRDT_UPDATE_BYTES {
                        self.mark_client_desynced(
                            &reply,
                            &path,
                            "CRDT-апдейт превышает допустимый лимит сервера (8 МиБ); сохраните черновик и перезагрузите вкладку.",
                        );
                        return Ok(());
                    }
                    let decoded_diff = match decode_outgoing_text_update(&diff) {
                        Ok(decoded) => decoded,
                        Err(error) => {
                            self.mark_client_desynced(
                                &reply,
                                &path,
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
                        client.reply.same_channel(&reply) && !client.view.is_desynced()
                    });
                    let disk_blocks_write = self.kind.regular().is_some_and(|reg| {
                        reg.sync.is_awaiting_projection() || reg.sync.is_disk_changed()
                    });
                    if attached.is_none()
                        || !self.phase.is_writable()
                        || self.pending_crdt.seed_text().is_some()
                        || disk_blocks_write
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
                    if self.hub.can_edit(&self.relative)
                        && let Some(client) = self
                            .clients
                            .iter_mut()
                            .find(|c| c.reply.same_channel(&reply))
                    {
                        client.awaiting_post_pause_replay = true;
                    }
                    self.pause_ready_clients_for_disk_sync();
                    Self::send_to_reply(
                        &reply,
                        &path,
                        &AgentToReview::Error {
                            message: "Запись документа сейчас недоступна.".into(),
                        },
                    );
                    return Ok(());
                }
                let permit = self.hub.checkout_gate().document_write().await;
                let attached = permit.as_ref().and_then(|_| can_write_now());
                let Some(client_index) = attached else {
                    if self.hub.can_edit(&self.relative)
                        && let Some(client) = self
                            .clients
                            .iter_mut()
                            .find(|c| c.reply.same_channel(&reply))
                    {
                        client.awaiting_post_pause_replay = true;
                    }
                    self.pause_ready_clients_for_disk_sync();
                    Self::send_to_reply(
                        &reply,
                        &path,
                        &AgentToReview::Error {
                            message: "Запись документа сейчас недоступна.".into(),
                        },
                    );
                    return Ok(());
                };
                self.clients[client_index].awaiting_post_pause_replay = false;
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
                } else if let ClientCommand::Edit {
                    position_byte,
                    delete_bytes,
                    insert_base64,
                } = command
                {
                    let applied = (|| -> Result<Option<Vec<u8>>, String> {
                        let position_byte = position_byte.ok_or("Некорректное смещение правки.")?;
                        let delete_bytes =
                            delete_bytes.ok_or("Некорректная длина удаляемого фрагмента.")?;
                        let inserted =
                            decode_base64_utf8_bounded(&insert_base64, MAX_CRDT_UPDATE_BYTES)?;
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
                            Self::send_to_reply(&reply, &path, &AgentToReview::Error { message });
                            return Ok(());
                        }
                    }
                } else if let ClientCommand::Snapshot { text_base64 } = command {
                    let applied = (|| -> Result<Option<Vec<u8>>, String> {
                        let next_text =
                            decode_base64_utf8_bounded(&text_base64, MAX_ROOM_STATE_BYTES)?;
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
                            Self::send_to_reply(&reply, &path, &AgentToReview::Error { message });
                            return Ok(());
                        }
                    }
                } else {
                    let before = self.doc.transact().state_vector();
                    let changed = if matches!(command, ClientCommand::Undo) {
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
                        Self::send_to_reply(
                            &reply,
                            &path,
                            &AgentToReview::Error {
                                message: msg.into(),
                            },
                        );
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
                        Self::send_to_reply(
                            &reply,
                            &path,
                            &AgentToReview::Error {
                                message: message.clone(),
                            },
                        );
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
                        Self::send_to_reply(
                            &reply,
                            &path,
                            &AgentToReview::Error {
                                message: format!(
                                    "Не удалось сохранить локальное восстановление: {error}"
                                ),
                            },
                        );
                        return Err(error);
                    }
                }
                if let Some(permit) = &permit {
                    self.hub.edit_started(permit);
                }
                self.pending_crdt = PendingCrdt::Recovery;
                self.server_state_bytes = self.server_state_bytes.saturating_add(update.len());
                self.update_blocker();
                drop(permit);
                self.publish_update(&update, is_review_update.then_some(&reply));
                send(socket, Message::Binary(update.into())).await?;
                self.request_flush(socket).await?;
                self.publish_document();
                self.republish_anchored_collaboration().await;
            }
            ClientCommand::DocumentVariantsRequest => self.publish_variants(),
            ClientCommand::DocumentVariantRequest {
                author_id,
                variant_epoch,
            } if self.phase.is_synced() && !self.kind.is_ticket() => {
                self.variant_requests
                    .retain(|_, (reply, _, _)| !reply.is_closed());
                if self.variant_requests.len() >= 32 {
                    return Ok(());
                }
                let id = Uuid::new_v4().to_string();
                self.variant_requests
                    .insert(id.clone(), (reply, path, variant_epoch));
                send_hub(
                    socket,
                    &AgentToHub::PersonalProjectionGet {
                        request_id: id,
                        base_revision: None,
                        shared_revision: None,
                        git_base_revision: None,
                        subject_author_id: author_id,
                        author: self.hub.options().user.clone(),
                        color: self.hub.options().color.clone(),
                    },
                )
                .await?;
            }
            ClientCommand::PersonalFileMaterialize { mode }
                if !self.is_client_desynced(&reply)
                    && self.phase.is_writable()
                    && self.kind.regular().is_some_and(|reg| {
                        !reg.sync.is_disk_changed() && reg.sync.pending_set().is_none()
                    })
                    && self.hub.can_edit(&self.relative) =>
            {
                let git_mode = mode == MaterializeMode::Git;
                let awaiting_projection = self
                    .kind
                    .regular()
                    .is_some_and(|reg| reg.sync.is_awaiting_projection());
                if awaiting_projection {
                    // Never materialise a stale `reg.personal` or prematurely mark `Ready`
                    // while a fresh projection is in flight; persist the mode preference so
                    // the upcoming `personal-projection` applies it automatically.
                    if let Some(disk) = self.kind.regular().map(|reg| reg.disk.clone()) {
                        disk.save_mode(git_mode).await?;
                        if let Some(reg) = self.kind.regular_mut() {
                            reg.git_mode = git_mode;
                        }
                        self.send_all(&AgentToReview::PersonalFileStatus {
                            mode,
                            deferred: true,
                            message: "Ожидается обновление персональной проекции; режим файла будет применён автоматически.".into(),
                        });
                        self.publish_variants();
                    }
                    return Ok(());
                }
                let next = if let Some(reg) = self.kind.regular() {
                    let chosen = if git_mode {
                        reg.git_base.clone()
                    } else {
                        reg.personal.clone()
                    };
                    chosen.map(|text| (reg.disk.clone(), text))
                } else {
                    None
                };
                if let Some((disk, next)) = next {
                    disk.save_mode(git_mode).await?;
                    if let Some(reg) = self.kind.regular_mut() {
                        reg.git_mode = git_mode;
                    }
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
                    self.send_all(&AgentToReview::PersonalFileStatus {
                        mode,
                        deferred,
                        message: status_message.into(),
                    });
                    self.publish_variants();
                }
            }
            ClientCommand::PersonalFileSelectionSet {
                revision,
                change_id,
                include,
            } if !self.is_client_desynced(&reply)
                && self.phase.is_writable()
                && !self.pending_crdt.is_recovery()
                && self.kind.regular().is_some_and(|reg| reg.sync.is_ready())
                && self.hub.can_edit(&self.relative) =>
            {
                let shared = self.text.get_string(&self.doc.transact());
                let Some((disk, git, local, expected_personal)) =
                    self.kind.regular().and_then(|reg| {
                        Some((
                            reg.disk.clone(),
                            reg.git_base.clone()?,
                            reg.baseline.clone()?,
                            reg.personal.clone(),
                        ))
                    })
                else {
                    return Ok(());
                };
                if revision != hash_text(&json!([&git, &shared, &local]).to_string()) {
                    self.publish_variants();
                    return Ok(());
                }
                let next = set_localisation_selection(&git, &shared, &local, &change_id, include)?;
                disk.save_mode(false).await?;
                if let Some(reg) = self.kind.regular_mut() {
                    reg.git_mode = false;
                    reg.projection = None;
                    reg.sync = DiskSyncState::AwaitingProjection {
                        disk_diverged: false,
                        pending_set: Some(PendingProjection {
                            target_text: next.clone(),
                            expected_personal,
                            expected_shared: shared,
                            expected_disk: Some(local),
                            workspace: self.workspace.clone(),
                            head: self.head.clone(),
                            from_disk_merge: false,
                            sent_on_current_socket: true,
                            verified_needed_on_reconnect: false,
                        }),
                    };
                }
                self.pause_ready_clients_for_disk_sync();
                self.update_blocker();
                send_hub(
                    socket,
                    &AgentToHub::PersonalProjectionSet {
                        text: next,
                        author: self.hub.options().user.clone(),
                        color: self.hub.options().color.clone(),
                    },
                )
                .await?;
                self.request_flush(socket).await?;
            }
            ClientCommand::ExternalDiskConflictResolve {
                conflict_id,
                choice,
            } => {
                if !self
                    .clients
                    .iter()
                    .any(|client| client.reply.same_channel(&reply) && !client.view.is_desynced())
                {
                    return Ok(());
                }
                let Some(disk_handle) = self.kind.regular().map(|reg| reg.disk.clone()) else {
                    return Ok(());
                };
                let disk = disk_handle.read().await?;
                let external_changed = self
                    .kind
                    .regular()
                    .and_then(|reg| reg.sync.disk_resolution())
                    .is_some_and(|resolution| resolution.snapshot.external != disk);
                if external_changed {
                    if let Some(reg) = self.kind.regular_mut() {
                        let awaiting = matches!(
                            reg.sync,
                            DiskSyncState::ExternalConflict {
                                awaiting_projection: true,
                                ..
                            }
                        );
                        reg.sync = DiskSyncState::external_conflict(awaiting);
                    }
                    self.send_all(&AgentToReview::ExternalConflictReset {
                        source: ConflictSource::Disk,
                    });
                    self.pause_ready_clients_for_disk_sync();
                    self.request_disk_merge(socket, disk).await?;
                    return Ok(());
                }
                let mut should_request = false;
                if let Some(reg) = self.kind.regular_mut()
                    && let DiskSyncState::ExternalConflict {
                        in_flight,
                        retry_at,
                        retries,
                        resolution: Some(resolution),
                        ..
                    } = &mut reg.sync
                    && let Some(conflict) = resolution
                        .conflicts
                        .iter()
                        .find(|conflict| conflict.conflict_id == conflict_id)
                {
                    let key = conflict.key.clone();
                    if !key.is_empty() {
                        resolution.choices.insert(key, choice);
                        // Supersede any in-flight merge check so stale responses are ignored.
                        *in_flight = None;
                        *retry_at = None;
                        *retries = 0;
                        should_request = true;
                    }
                }
                if should_request {
                    self.request_disk_merge(socket, disk).await?;
                }
            }
            ClientCommand::DocumentVariantRequest { .. }
            | ClientCommand::PersonalFileMaterialize { .. }
            | ClientCommand::PersonalFileSelectionSet { .. } => {}
            ClientCommand::Control(raw) => {
                self.handle_control(
                    socket,
                    DocumentRequest {
                        path,
                        message: raw,
                        reply,
                    },
                )
                .await?;
            }
        }
        Ok(())
    }

    async fn request_flush(&mut self, socket: &mut RoomSocket) -> Result<(), String> {
        let id = Uuid::new_v4().to_string();
        let ambiguous_error = self.phase.flush().is_some_and(|f| f.ambiguous_error);
        if let RoomPhase::Synced { flush, .. } = &mut self.phase {
            *flush = Some(FlushPending {
                id: id.clone(),
                deadline: tokio::time::Instant::now() + self.hub.flush_timeout(),
                ambiguous_error,
            });
        }
        send_hub(socket, &AgentToHub::SyncFlush { request_id: id }).await
    }

    async fn resume_pending_if_writable(&mut self, socket: &mut RoomSocket) -> Result<(), String> {
        if !self.phase.is_writable() || self.phase.flush().is_some() {
            return Ok(());
        }
        if self.pending_crdt.is_recovery() {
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
        if let Some(pinned) = self.pending_crdt.seed_text().map(str::to_owned) {
            if !self.server_image.is_empty()
                || !self.text.get_string(&self.doc.transact()).is_empty()
            {
                // Another peer already initialised the document (even if it was later emptied).
                self.pending_crdt = PendingCrdt::None;
                self.hub.clear_pending_seed(self.revision, &self.id);
            } else if !self.kind.is_ticket() {
                if self.kind.is_disk_changed() {
                    self.pending_crdt = PendingCrdt::None;
                    self.hub.clear_pending_seed(self.revision, &self.id);
                } else if let Some(current_base) = self.kind.baseline().map(str::to_owned) {
                    if current_base.is_empty() {
                        self.pending_crdt = PendingCrdt::None;
                        self.hub.clear_pending_seed(self.revision, &self.id);
                    } else if current_base != pinned {
                        // Checkout moved cleanly to another HEAD on the same branch while
                        // the server room is still empty: re-target the pending seed to the
                        // new clean baseline rather than allowing an empty projection overwrite.
                        self.pending_crdt = PendingCrdt::Seed(current_base.clone());
                        self.hub
                            .record_pending_seed(self.revision, &self.id, &current_base);
                    }
                } else {
                    self.pending_crdt = PendingCrdt::None;
                    self.hub.clear_pending_seed(self.revision, &self.id);
                }
            }
        }
        if (self.phase.can_seed() || self.pending_crdt.seed_text().is_some())
            && !self.kind.is_disk_changed()
            && self.hub.can_edit(&self.relative)
            && self.server_image.is_empty()
            && self.text.get_string(&self.doc.transact()).is_empty()
            && let Some(base) = self
                .pending_crdt
                .seed_text()
                .or_else(|| self.kind.baseline())
                .map(str::to_owned)
            && !base.is_empty()
        {
            // Pin unfinished seed intent BEFORE awaiting CheckoutGate for both tickets and
            // regular documents so a transient checkout flip cannot lose `canSeed` and let
            // an empty projection overwrite the working file.
            self.pending_crdt = PendingCrdt::Seed(base.clone());
            self.hub.record_pending_seed(self.revision, &self.id, &base);
            if let Some(permit) = self.hub.checkout_gate().document_write().await
                && self.hub.can_edit(&self.relative)
            {
                match self.checkout_matches_room().await {
                    CheckoutMatch::Current => {
                        self.phase.clear_can_seed();
                        // Ticket rooms are seeded from `ticket.baseCommit` / server snapshot,
                        // never from the local working tree.
                        let can_seed_base = if let Some(reg) = self.kind.regular_mut() {
                            match reg.disk.read().await {
                                Ok(actual) if actual == base => true,
                                Ok(_) => {
                                    // Confirmed external disk change before watcher fired:
                                    // do not seed a stale saved baseline.
                                    reg.sync.mark_external_disk_change();
                                    self.pending_crdt = PendingCrdt::None;
                                    self.hub.clear_pending_seed(self.revision, &self.id);
                                    false
                                }
                                Err(error) => {
                                    // Transient read lock (e.g. Windows handle): preserve
                                    // `PendingCrdt::Seed` and reconnect so an empty projection
                                    // never overwrites the working file.
                                    drop(permit);
                                    self.update_blocker();
                                    return Err(format!(
                                        "Временная ошибка чтения файла перед инициализацией документа: {error}"
                                    ));
                                }
                            }
                        } else {
                            true
                        };
                        if can_seed_base {
                            if let Err(msg) = self.ensure_text_mutation_within_limits(0, 0, &base) {
                                drop(permit);
                                self.pending_crdt = PendingCrdt::None;
                                self.hub.clear_pending_seed(self.revision, &self.id);
                                self.fail_terminal(msg);
                                return Ok(());
                            }
                            // Retain the seed snapshot across transient I/O errors and room
                            // recreations because the server sets `seedClaimed = true` once.
                            self.pending_crdt = PendingCrdt::Seed(base.clone());
                            self.hub.record_pending_seed(self.revision, &self.id, &base);
                            let update = {
                                let mut txn = self.doc.transact_mut();
                                self.text.insert(&mut txn, 0, &base);
                                txn.encode_update_v1()
                            };
                            match self.persist_pending().await {
                                Ok(()) => {
                                    self.pending_crdt = PendingCrdt::Recovery;
                                    self.hub.clear_pending_seed(self.revision, &self.id);
                                }
                                Err(PersistError::Oversized(msg)) => {
                                    self.doc_corrupted = true;
                                    self.pending_crdt = PendingCrdt::None;
                                    self.hub.clear_pending_seed(self.revision, &self.id);
                                    drop(permit);
                                    self.fail_terminal(msg);
                                    return Ok(());
                                }
                                Err(PersistError::MergedNeedResync(msg)) => {
                                    self.pending_crdt = PendingCrdt::Recovery;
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
                        self.phase.clear_can_seed();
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

    async fn receive(
        &mut self,
        socket: &mut RoomSocket,
        message: HubMessage,
    ) -> Result<(), String> {
        match message {
            HubMessage::Synced(synced) => {
                if synced.protocol != u64::from(PROTOCOL_VERSION) || synced.document_id != self.id {
                    return Err("Несовместимый протокол или идентификатор документа.".into());
                }
                self.discussion_updates = synced.discussion_updates;
                self.reservation_updates = synced.reservation_updates;
                self.history = HistoryPayload {
                    entries: synced.history,
                    head_id: synced.history_head_id,
                };
                self.directory = synced.directory;
                self.presences = synced
                    .presences
                    .into_iter()
                    .map(|presence| (presence.client_id.clone(), presence))
                    .collect();
                self.last_git_status = synced.git;
                let next_writable = if let Some(t) = self.kind.ticket() {
                    t.writable
                } else {
                    self.last_git_status
                        .as_ref()
                        .is_none_or(GitStatusPayload::is_writable)
                };
                let next_can_seed = if self.kind.is_readonly_ticket() {
                    false
                } else {
                    synced.can_seed
                };
                let confirmed_updates = match &mut self.phase {
                    RoomPhase::Connecting {
                        confirmed_server_updates,
                        ..
                    } => std::mem::take(confirmed_server_updates),
                    _ => Vec::new(),
                };
                if self.kind.is_readonly_ticket() {
                    self.hub.clear_pending_seed(self.revision, &self.id);
                    if self.pending_crdt.is_recovery() {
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
                        self.pending_crdt = PendingCrdt::None;
                        self.rebuild_doc_from_updates(&confirmed_updates, true)?;
                        self.send_all(&AgentToReview::Notice { message: notice });
                    } else {
                        self.pending_crdt = PendingCrdt::None;
                    }
                    if self.text.get_string(&self.doc.transact()).is_empty()
                        && let Some(base) = self.kind.baseline().map(str::to_owned)
                        && !base.is_empty()
                    {
                        // Archived / applied / closed tickets are strictly read-only: hydrate
                        // the local CRDT view from the verified ticket snapshot without seeding
                        // or mutating server state.
                        let mut txn = self.doc.transact_mut();
                        self.text.insert(&mut txn, 0, &base);
                    }
                }
                if self.pending_crdt.seed_text().is_some() && !self.server_image.is_empty() {
                    // Server already has CRDT history (including an intentionally emptied doc);
                    // never re-seed over it.
                    self.pending_crdt = PendingCrdt::None;
                    self.hub.clear_pending_seed(self.revision, &self.id);
                }
                // Guard against opening an unseeded room whose earlier client claimed
                // `seedClaimed = true` on the server and failed before delivering any CRDT ops:
                // an intentionally emptied document still has a non-empty `server_image` StateVector.
                // Applies both to writable tickets and to regular rooms without canonical Git
                // (so an empty server projection can never overwrite a clean non-empty working file).
                let expected_non_empty = self.kind.baseline().is_some_and(|b| !b.is_empty())
                    || self.kind.git_base().is_some_and(|b| !b.is_empty());
                let ticket_seed_ambiguous = self.kind.ticket().is_some_and(|t| {
                    t.writable && (self.hub.can_edit(&self.relative) || t.initialised)
                }) && expected_non_empty;
                let regular_seed_ambiguous = self.last_git_status.is_none()
                    && next_writable
                    && self.hub.can_edit(&self.relative)
                    && self.kind.regular().is_some_and(|reg| {
                        !reg.git_mode
                            && !reg.sync.is_disk_changed()
                            && reg.baseline.as_deref().is_some_and(|b| !b.is_empty())
                    });
                if (ticket_seed_ambiguous || regular_seed_ambiguous)
                    && self.pending_crdt.is_none()
                    && !next_can_seed
                    && self.server_image.is_empty()
                    && self.text.get_string(&self.doc.transact()).is_empty()
                {
                    let is_ticket = self.kind.is_ticket();
                    match self.phase.record_seed_ambiguous(is_ticket) {
                        Ok(_) => {
                            self.update_blocker();
                            let msg = if is_ticket {
                                "Инициализация тикета ещё не завершена другим клиентом; ожидание базового снимка."
                            } else {
                                "Инициализация документа ещё не завершена другим клиентом; ожидание базового содержимого."
                            };
                            return Err(msg.into());
                        }
                        Err(msg) => {
                            self.fail_terminal(msg);
                            return Ok(());
                        }
                    }
                }
                self.phase.enter_synced(next_writable, next_can_seed);
                if !self.pending_crdt.is_recovery() {
                    self.server_state_bytes = estimate_gc_state_bytes(&self.doc);
                }
                self.resume_pending_if_writable(socket).await?;
                if self.phase.is_terminal() {
                    return Ok(());
                }
                self.update_blocker();
                let git_snapshot = self.last_git_status.clone();
                self.publish_git_status(git_snapshot.as_ref());
                self.publish_document();
                let history_msg = AgentToReview::History(self.history.clone());
                self.send_all(&history_msg);
                self.publish_collaboration_update(
                    Some(synced.reservations),
                    Some(synced.comment_threads),
                    Some(synced.suggestions),
                )
                .await;
                self.publish_presence();
                self.publish_reservation_targets();
                self.request_projection(socket).await?;
            }
            HubMessage::GitStatus(git) => {
                let next_writable = git.is_writable();
                self.last_git_status = Some(*git);
                let prev_writable = self.phase.set_writable(next_writable);
                self.resume_pending_if_writable(socket).await?;
                if self.phase.is_terminal() {
                    return Ok(());
                }
                self.update_blocker();
                let git_snapshot = self.last_git_status.clone();
                self.publish_git_status(git_snapshot.as_ref());
                self.publish_document();
                if self.phase.is_writable() != prev_writable {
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
            HubMessage::SyncFlushed { request_id }
                if self
                    .phase
                    .flush()
                    .is_some_and(|flush| request_id == flush.id) =>
            {
                let flush = self.phase.take_flush().expect("matched flush");
                if flush.ambiguous_error {
                    self.update_blocker();
                    return Err(
                        "Получена ошибка во время подтверждения записи; переподключение для сверки."
                            .into(),
                    );
                }
                if self.pending_crdt.is_recovery() {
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
                            self.pending_crdt = PendingCrdt::None;
                            self.server_image = confirmed_sv;
                            self.server_state_bytes = confirmed_server_bytes;
                        }
                        ClearOutcome::ChangedOnDisk => {
                            self.server_image = confirmed_sv;
                            self.server_state_bytes = confirmed_server_bytes;
                            let loaded = self.recovery.read_all().await?;
                            self.recovery_sources = loaded.sources;
                            match self.validate_merged_external_recovery(&loaded.updates) {
                                Ok(checked) => {
                                    for bytes in &loaded.updates {
                                        let update =
                                            decode_text_update(bytes).map_err(|e| e.to_string())?;
                                        self.doc
                                            .transact_mut()
                                            .apply_update(update)
                                            .map_err(|e| e.to_string())?;
                                    }
                                    self.pending_crdt = if self.recovery_sources.is_empty() {
                                        PendingCrdt::None
                                    } else {
                                        PendingCrdt::Recovery
                                    };
                                    if checked.merged_delta_from_doc != [0, 0] {
                                        self.publish_update(&checked.merged_delta_from_doc, None);
                                        self.republish_anchored_collaboration().await;
                                        self.publish_presence();
                                    }
                                    if self.pending_crdt.is_recovery() {
                                        self.resume_pending_if_writable(socket).await?;
                                        if self.phase.is_terminal() {
                                            return Ok(());
                                        }
                                    }
                                }
                                Err(PersistError::Oversized(reason)) => {
                                    // Quarantine the oversized external recovery BEFORE mutating
                                    // `self.doc` or publishing an invalid delta to browser tabs.
                                    self.quarantine_oversized_recovery(&reason).await;
                                    return Ok(());
                                }
                                Err(
                                    PersistError::Io(err) | PersistError::MergedNeedResync(err),
                                ) => {
                                    return Err(err);
                                }
                            }
                        }
                    }
                } else {
                    self.server_image = self.doc.transact().state_vector();
                    self.server_state_bytes = estimate_gc_state_bytes(&self.doc);
                }
                if let Some(reg) = self.kind.regular_mut() {
                    if let Some(pending) = reg.sync.take_pending_set() {
                        if pending.sent_on_current_socket {
                            if pending.from_disk_merge {
                                reg.baseline = pending.expected_disk;
                                if let DiskSyncState::AwaitingProjection { disk_diverged, .. } =
                                    &mut reg.sync
                                {
                                    *disk_diverged = false;
                                }
                            }
                        } else {
                            // Reconnected after a CRDT + projection change; keep pending
                            // projection until the subsequent personal-projection verifies it.
                            let disk_diverged = reg.sync.is_disk_changed();
                            reg.sync = DiskSyncState::AwaitingProjection {
                                disk_diverged,
                                pending_set: Some(pending),
                            };
                        }
                    }
                    reg.projection_rerun = false;
                }
                self.update_blocker();
                self.publish_document();
                self.request_projection(socket).await?;
            }
            HubMessage::SyncFlushed { .. } => {}
            HubMessage::PersonalProjection(message)
                if self
                    .kind
                    .regular()
                    .and_then(|reg| reg.projection.as_ref())
                    .is_some_and(|proj| message.request_id == proj.id) =>
            {
                let (proj, rerun, should_defer) = {
                    let reg = self.kind.regular_mut().expect("regular room");
                    let proj = reg.projection.take().expect("matched projection");
                    reg.projection_retries = 0;
                    let rerun = std::mem::take(&mut reg.projection_rerun);
                    let defer = rerun
                        && reg.projection_deferrals < MAX_PROJECTION_DEFERRALS
                        && reg.sync.pending_set().is_none();
                    if defer {
                        reg.projection_deferrals += 1;
                    } else {
                        reg.projection_deferrals = 0;
                        if reg.sync.is_pending_materialise() {
                            reg.sync = DiskSyncState::AwaitingProjection {
                                disk_diverged: false,
                                pending_set: None,
                            };
                        }
                    }
                    (proj, rerun, defer)
                };
                if should_defer {
                    self.request_projection(socket).await?;
                    return Ok(());
                }
                let raw_text = match resolve_projection_text(&message, &proj) {
                    Ok(Some(raw_text)) => raw_text,
                    Ok(None) => {
                        // Delta/sameAs base did not match our local snapshot: re-request full snapshot.
                        self.request_projection_with_bases(socket, false).await?;
                        return Ok(());
                    }
                    Err(error) => return Err(error),
                };
                let raw_rev = if message.revision.is_empty() {
                    hash_text(&raw_text)
                } else {
                    message.revision.clone()
                };
                let text = normalise_line_endings(without_utf8_bom(&raw_text));
                let pending_set = {
                    let reg = self.kind.regular_mut().expect("regular room");
                    reg.personal_raw = Some((raw_text.clone(), raw_rev));
                    reg.sync.take_pending_set()
                };
                if let Some(mut pending) = pending_set {
                    if text == pending.target_text {
                        if pending.from_disk_merge
                            && let Some(reg) = self.kind.regular_mut()
                        {
                            reg.baseline = pending.expected_disk;
                            if let DiskSyncState::AwaitingProjection { disk_diverged, .. } =
                                &mut reg.sync
                            {
                                *disk_diverged = false;
                            }
                        }
                    } else if pending.expected_personal.as_deref() == Some(text.as_str()) {
                        // Server still holds the exact pre-edit personal projection (no other
                        // session updated it concurrently). Re-send only if local context still matches.
                        let current_shared = self.text.get_string(&self.doc.transact());
                        let disk_handle = self.kind.regular().expect("regular room").disk.clone();
                        let current_disk = match disk_handle.read().await {
                            Ok(disk) => disk,
                            Err(error) => {
                                // Preserve PendingProjection across transient disk-read locks
                                // and trigger reconnect/re-verification.
                                if let Some(reg) = self.kind.regular_mut() {
                                    let disk_diverged = reg.sync.is_disk_changed();
                                    reg.sync = DiskSyncState::AwaitingProjection {
                                        disk_diverged,
                                        pending_set: Some(pending),
                                    };
                                }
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
                                    let from_disk_merge = pending.from_disk_merge;
                                    if let Some(reg) = self.kind.regular_mut() {
                                        reg.sync = DiskSyncState::AwaitingProjection {
                                            disk_diverged: from_disk_merge,
                                            pending_set: Some(pending),
                                        };
                                    }
                                    self.update_blocker();
                                    send_hub(
                                        socket,
                                        &AgentToHub::PersonalProjectionSet {
                                            text: target,
                                            author: self.hub.options().user.clone(),
                                            color: self.hub.options().color.clone(),
                                        },
                                    )
                                    .await?;
                                    self.request_flush(socket).await?;
                                    return Ok(());
                                }
                                CheckoutMatch::TransientError(error) => {
                                    if let Some(reg) = self.kind.regular_mut() {
                                        let disk_diverged = reg.sync.is_disk_changed();
                                        reg.sync = DiskSyncState::AwaitingProjection {
                                            disk_diverged,
                                            pending_set: Some(pending),
                                        };
                                    }
                                    return Err(format!(
                                        "Временная ошибка проверки Git при сверке проекции: {error}"
                                    ));
                                }
                                CheckoutMatch::Changed => {
                                    if !self.hub.checkout_gate().is_closing()
                                        && self.hub.revision() == self.revision
                                        && self.hub.workspace() == self.workspace
                                    {
                                        if let Some(reg) = self.kind.regular_mut() {
                                            let disk_diverged = reg.sync.is_disk_changed();
                                            reg.sync = DiskSyncState::AwaitingProjection {
                                                disk_diverged,
                                                pending_set: Some(pending),
                                            };
                                        }
                                        return Err(
                                            "Состояние Git checkout временно не совпадает; переподключение для сверки."
                                                .into(),
                                        );
                                    }
                                }
                            }
                        }
                        if pending.from_disk_merge {
                            if let Some(reg) = self.kind.regular_mut() {
                                reg.sync.enter_external_conflict();
                            }
                            self.pause_ready_clients_for_disk_sync();
                        } else {
                            self.send_all(&AgentToReview::Notice {
                                message: "Неподтверждённый выбор локальных ключей отменён: рабочий файл или документ изменились во время переподключения. Повторите выбор после согласования."
                                    .into(),
                            });
                        }
                    } else if pending.from_disk_merge {
                        // Another session independently changed the personal projection;
                        // do not overwrite it with our stale pending choice.
                        if let Some(reg) = self.kind.regular_mut() {
                            reg.sync.enter_external_conflict();
                        }
                        self.pause_ready_clients_for_disk_sync();
                    } else {
                        self.send_all(&AgentToReview::Notice {
                            message: "Неподтверждённый выбор локальных ключей отменён: персональная проекция изменилась в другой сессии. Повторите выбор при необходимости."
                                .into(),
                        });
                    }
                }
                let (has_git_conflicts, text, disk_handle, has_baseline) = {
                    let reg = self.kind.regular_mut().expect("regular room");
                    reg.personal = Some(text.clone());
                    reg.projection_meta = message.into_meta();
                    let conflicts = reg.has_git_conflicts();
                    if conflicts {
                        let disk_diverged = reg.sync.is_disk_changed();
                        reg.sync = DiskSyncState::AwaitingProjection {
                            disk_diverged,
                            pending_set: None,
                        };
                    }
                    let effective = if reg.git_mode {
                        reg.git_base.clone().unwrap_or(text)
                    } else {
                        text
                    };
                    (
                        conflicts,
                        effective,
                        reg.disk.clone(),
                        reg.baseline.is_some(),
                    )
                };
                if has_git_conflicts {
                    self.pause_ready_clients_for_disk_sync();
                    self.publish_variants();
                    self.update_blocker();
                    if rerun {
                        self.request_projection(socket).await?;
                    }
                    return Ok(());
                }
                if !self.hub.can_edit(&self.relative) {
                    // Read-only users (e.g. mod-contributor) never run disk merges or overwrite
                    // the working tree; mark ready immediately even when the local file is dirty.
                    if let Some(reg) = self.kind.regular_mut() {
                        reg.sync = DiskSyncState::Ready;
                    }
                    self.publish_variants();
                    self.publish_document();
                    self.update_blocker();
                } else if !has_baseline {
                    // First load without a verified baseline: preserve JS `initialUnknown`
                    // semantics when disk differs from server projection.
                    let disk = disk_handle.read().await?;
                    if disk == text {
                        let saved = disk_handle
                            .save_base_snapshot(text, self.head.clone())
                            .await
                            .is_ok();
                        if let Some(reg) = self.kind.regular_mut() {
                            reg.baseline = Some(disk);
                            if saved {
                                reg.saved_base = true;
                            }
                            reg.sync = DiskSyncState::Ready;
                        }
                        self.publish_variants();
                        self.publish_document();
                        self.update_blocker();
                    } else {
                        if let Some(reg) = self.kind.regular_mut() {
                            reg.sync.enter_external_conflict();
                        }
                        self.pause_ready_clients_for_disk_sync();
                        self.publish_variants();
                        self.update_blocker();
                        self.request_disk_merge(socket, disk).await?;
                    }
                } else {
                    // Verified baseline exists. Distinguish clean disk (where server
                    // projection differs from baseline) from real external disk edits.
                    let disk = disk_handle.read().await?;
                    let clean_disk = self
                        .kind
                        .regular()
                        .is_some_and(|reg| reg.baseline.as_deref() == Some(disk.as_str()));
                    if clean_disk {
                        if disk == text {
                            let need_save = self.kind.regular().is_some_and(|reg| !reg.saved_base);
                            let saved = if need_save {
                                disk_handle
                                    .save_base_snapshot(text, self.head.clone())
                                    .await
                                    .is_ok()
                            } else {
                                false
                            };
                            if let Some(reg) = self.kind.regular_mut() {
                                if saved {
                                    reg.saved_base = true;
                                }
                                reg.sync = DiskSyncState::Ready;
                            }
                            self.publish_variants();
                            self.publish_document();
                            self.update_blocker();
                        } else if text.is_empty()
                            && !disk.is_empty()
                            && self.last_git_status.is_none()
                            && self.server_image.is_empty()
                            && self.pending_crdt.is_none()
                            && self.text.get_string(&self.doc.transact()).is_empty()
                            && self.kind.regular().is_some_and(|reg| !reg.git_mode)
                        {
                            // Second-line defence against wiping a non-empty clean working file
                            // with an empty projection when the first disk read transiently failed.
                            match self.phase.record_seed_ambiguous(false) {
                                Ok(_) => {
                                    self.update_blocker();
                                    return Err(
                                        "Инициализация документа ещё не завершена другим клиентом; ожидание базового содержимого."
                                            .into(),
                                    );
                                }
                                Err(msg) => {
                                    self.fail_terminal(msg);
                                    return Ok(());
                                }
                            }
                        } else if self.materialise(text).await == MaterialiseOutcome::ExternalChange
                        {
                            // Disk changed concurrently between read and checked write;
                            // preserve the external file and reconcile via disk merge.
                            self.publish_variants();
                            if let Ok(latest_disk) = disk_handle.read().await {
                                self.request_disk_merge(socket, latest_disk).await?;
                            }
                        }
                    } else if disk == text {
                        let saved = disk_handle
                            .save_base_snapshot(text, self.head.clone())
                            .await
                            .is_ok();
                        if let Some(reg) = self.kind.regular_mut() {
                            reg.baseline = Some(disk);
                            if saved {
                                reg.saved_base = true;
                            }
                            reg.sync = DiskSyncState::Ready;
                        }
                        self.publish_variants();
                        self.publish_document();
                        self.update_blocker();
                    } else {
                        if let Some(reg) = self.kind.regular_mut() {
                            reg.sync.enter_external_conflict();
                        }
                        self.pause_ready_clients_for_disk_sync();
                        self.publish_variants();
                        self.update_blocker();
                        self.request_disk_merge(socket, disk).await?;
                    }
                }
                if rerun {
                    self.request_projection(socket).await?;
                }
            }
            HubMessage::PersonalProjection(message) => {
                if let Some((reply, path, epoch)) =
                    self.variant_requests.remove(&message.request_id)
                    && let Some(text_base64) = message.text_base64
                {
                    Self::send_to_reply(
                        &reply,
                        &path,
                        &AgentToReview::DocumentVariant {
                            author_id: message.subject_author_id,
                            variant_epoch: epoch,
                            text_base64,
                        },
                    );
                }
            }
            HubMessage::DiskMergeResult(message)
                if self
                    .kind
                    .regular()
                    .and_then(|reg| reg.sync.disk_merge())
                    .is_some_and(|merge| message.request_id == merge.id) =>
            {
                self.receive_disk_merge(socket, *message).await?;
            }
            HubMessage::DiskMergeResult(_) => {}
            HubMessage::TicketsChanged { revision } => {
                self.send_all(&AgentToReview::TicketCatalogChanged { revision });
            }
            HubMessage::History(history) => {
                self.history = history;
                let msg = AgentToReview::History(self.history.clone());
                self.send_all(&msg);
            }
            HubMessage::HistoryVersion {
                document_id,
                id,
                text_base64,
            } => {
                self.send_all(&AgentToReview::HistoryVersion {
                    document_id,
                    id,
                    text_base64,
                });
            }
            HubMessage::DiscussionResult(result) => {
                if let Some((reply, path, _)) = self.discussion_requests.remove(&result.request_id)
                {
                    Self::send_to_reply(
                        &reply,
                        &path,
                        &AgentToReview::from_action_result(false, result),
                    );
                }
            }
            HubMessage::ReservationUpdateResult(result) => {
                if let Some((reply, path, _)) = self.discussion_requests.remove(&result.request_id)
                {
                    Self::send_to_reply(
                        &reply,
                        &path,
                        &AgentToReview::from_action_result(true, result),
                    );
                }
            }
            HubMessage::Review {
                comment_threads,
                suggestions,
            } => {
                self.publish_collaboration_update(None, Some(comment_threads), Some(suggestions))
                    .await;
            }
            HubMessage::Reservations { reservations } => {
                self.publish_collaboration_update(Some(reservations), None, None)
                    .await;
            }
            HubMessage::Directory { users } => {
                self.directory = users;
                self.publish_reservation_targets();
            }
            HubMessage::Presence(presence) => {
                if self.presences.len() < 256 {
                    self.presences.insert(presence.client_id.clone(), *presence);
                    self.publish_presence();
                    if self.directory.is_empty() {
                        self.publish_reservation_targets();
                    }
                }
            }
            HubMessage::PresenceLeft { client_id } => {
                self.presences.remove(&client_id);
                self.publish_presence();
                if self.directory.is_empty() {
                    self.publish_reservation_targets();
                }
            }
            HubMessage::Error { message } => {
                if !message.is_empty() {
                    self.last_server_error = Some((tokio::time::Instant::now(), message.clone()));
                }
                if let Some(flush) = self.phase.flush_mut() {
                    flush.ambiguous_error = true;
                }
                self.send_all(&AgentToReview::Error { message });
            }
        }
        Ok(())
    }
}

async fn send(socket: &mut RoomSocket, message: Message) -> Result<(), String> {
    tokio::time::timeout(NETWORK_TIMEOUT, socket.send(message))
        .await
        .map_err(|_| "Истекло время отправки сообщения Hub.".to_owned())?
        .map_err(|error| error.to_string())
}

async fn send_hub(socket: &mut RoomSocket, message: &AgentToHub) -> Result<(), String> {
    let json = serde_json::to_string(message).map_err(|error| error.to_string())?;
    if json.len() > MAX_MESSAGE_BYTES {
        return Err("Сообщение превышает лимит Hub.".into());
    }
    send(socket, Message::Text(json.into())).await
}

async fn send_hub_value(socket: &mut RoomSocket, message: Value) -> Result<(), String> {
    let json = message.to_string();
    if json.len() > MAX_MESSAGE_BYTES {
        return Err("Сообщение превышает лимит Hub.".into());
    }
    send(socket, Message::Text(json.into())).await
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
            last_git_status: None,
            discussion_updates: false,
            reservation_updates: false,
            reservations: Vec::new(),
            comment_threads: Vec::new(),
            suggestions: Vec::new(),
            anchor_fingerprint: String::new(),
            discussion_requests: HashMap::new(),
            history: HistoryPayload::default(),
            disk_paused_clients: false,
            hub,
            id: "main:localisation/russian/test_l_russian.yml".into(),
            relative: "localisation/russian/test_l_russian.yml".into(),
            kind: RoomKind::Regular(Box::new(RegularDiskState::new(disk))),
            phase: RoomPhase::connecting(),
            pending_crdt: PendingCrdt::None,
            doc,
            text,
            doc_corrupted: false,
            recovery,
            recovery_sources: Vec::new(),
            clients: Vec::new(),
            server_image: StateVector::default(),
            server_state_bytes: 0,
            last_server_error: None,
            projection_refresh,
            force_resync,
            variant_requests: HashMap::new(),
            dirty: Arc::new(AtomicBool::new(false)),
        };

        let (reply_tx, _reply_rx) = mpsc::channel(4);
        room.attach(
            repo.join("localisation/russian/test_l_russian.yml"),
            reply_tx,
        );
        room.clients[0].view = ClientViewState::Ready;

        // Persist a clean edit, then mutate doc with an unpersisted/corrupted fragment.
        {
            let mut txn = room.doc.transact_mut();
            room.text.insert(&mut txn, 0, "clean_saved");
        }
        room.pending_crdt = PendingCrdt::Recovery;
        room.persist_pending().await.unwrap();
        {
            let mut txn = room.doc.transact_mut();
            room.text.insert(&mut txn, 11, "_corrupted_tail");
        }
        room.doc_corrupted = true;

        room.reset_corrupted_doc().await.unwrap();
        assert!(!room.doc_corrupted);
        assert_eq!(room.text.get_string(&room.doc.transact()), "clean_saved");
        assert_eq!(
            room.clients[0].view,
            ClientViewState::PendingSync { force_reset: false },
            "transient PersistError::Io reset must NOT set force_reset=true so Review preserves unpersisted edits"
        );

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
