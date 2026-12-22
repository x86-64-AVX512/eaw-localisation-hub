use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;
use tokio::sync::mpsc;
use yrs::UndoManager;

use crate::document_disk::DocumentDisk;

use super::protocol::{DiskConflict, ProjectionMeta};

pub(super) const MAX_PROJECTION_RETRIES: u8 = 2;
pub(super) const MAX_PROJECTION_DEFERRALS: u8 = 5;
pub(super) const MAX_DISK_MERGE_RETRIES: u8 = 3;
pub(super) const MAX_MATERIALISE_RETRIES: u8 = 5;
pub(super) const MAX_SEED_AMBIGUOUS_RETRIES: u8 = 3;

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
    pub(super) dirty: Arc<AtomicBool>,
    pub(super) projection_refresh: tokio::sync::watch::Sender<u64>,
    pub(super) force_resync: tokio::sync::watch::Sender<u64>,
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

pub(crate) struct BindingContext<'a> {
    pub account: &'a str,
    pub revision: u64,
    pub head: String,
    pub workspace: String,
}

/// Lifecycle of a single attached Review tab/client.
///
/// Encoding the four former booleans (`view_initialized`, `ready`, `desynced`,
/// `force_reset_sync`) as one enum makes invalid combinations unrepresentable:
/// - a `Desynced` tab cannot receive `documentSync`/`documentReady` or run mutations;
/// - `force_reset` exists only while awaiting full sync (`PendingSync`);
/// - explicit re-open (`reattach`) is the only transition out of `Desynced`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClientViewState {
    PendingSync { force_reset: bool },
    Synced,
    Ready,
    Desynced,
}

impl ClientViewState {
    pub(super) fn is_desynced(self) -> bool {
        matches!(self, Self::Desynced)
    }

    pub(super) fn is_view_initialized(self) -> bool {
        matches!(self, Self::Synced | Self::Ready)
    }

    pub(super) fn needs_full_sync(self) -> bool {
        matches!(self, Self::PendingSync { .. })
    }

    pub(super) fn needs_reset(self) -> bool {
        matches!(self, Self::PendingSync { force_reset: true })
    }

    /// Demote `Ready` back to `Synced` when room status leaves online/branch-outdated.
    /// Never disturbs `PendingSync` or `Desynced`.
    pub(super) fn invalidate_ready(&mut self) {
        if *self == Self::Ready {
            *self = Self::Synced;
        }
    }

    /// Request a fresh full `documentSync` (on WS reconnect, Doc rebuild, or reader->live
    /// CRDT transition). Never revives a `Desynced` tab.
    pub(super) fn request_resync(&mut self, force_reset: bool) {
        match self {
            Self::Desynced => {}
            Self::PendingSync {
                force_reset: existing,
            } => {
                *existing = *existing || force_reset;
            }
            Self::Synced | Self::Ready => {
                *self = Self::PendingSync { force_reset };
            }
        }
    }

    /// Explicit tab re-open (`open` message): recovers even a `Desynced` tab by forcing
    /// an authoritative client `reset: true`.
    pub(super) fn reattach(&mut self) {
        let force_reset = self.is_desynced() || self.needs_reset();
        *self = Self::PendingSync { force_reset };
    }
}

pub(super) struct Client {
    pub(super) path: PathBuf,
    pub(super) reply: mpsc::Sender<Value>,
    pub(super) origin: String,
    pub(super) undo: UndoManager,
    pub(super) view: ClientViewState,
    /// When a read-only ticket reader receives a synthetic baseline preview before the
    /// live CRDT is seeded, retains that baseline text so an in-flight `replay()` or
    /// preview-anchored `activate`/`cursor` arriving even AFTER a live seed is silently
    /// absorbed rather than treated as an unauthorised edit or stale selection.
    pub(super) synthetic_preview_base: Option<String>,
    /// True after this tab was paused or had a `reviewUpdate` rejected during a temporary
    /// write pause until a subsequent dependency-free `reviewUpdate` / full `replay()` succeeds.
    /// Prevents in-flight dependent edits from falsely marking the tab `Desynced` even if
    /// `documentReady` was already emitted before the stale incremental frame was drained.
    pub(super) awaiting_post_pause_replay: bool,
}

/// Disk reconciliation state machine for a `RoomKind::Regular` workspace document.
///
/// Replaces eight loose fields (`disk_changed`, `awaiting_projection`, `pending_projection`,
/// `pending_materialise`, `disk_merge`, `disk_merge_retry_at`, `disk_merge_retries`,
/// `disk_resolution`) so impossible combinations (such as simultaneously holding a pending
/// materialise retry and an active external disk conflict) cannot be represented.
pub(super) enum DiskSyncState {
    /// Working file matches the confirmed personal projection; edits and `documentReady`
    /// are allowed. Background `projection` fetches may still refresh without blocking.
    Ready,
    /// Waiting for an authoritative `personal-projection` (initial connect, `gitConflicts`,
    /// `personalFileSelectionSet`, or confirmation of a `disk_merge` apply).
    AwaitingProjection {
        disk_diverged: bool,
        pending_set: Option<PendingProjection>,
    },
    /// Personal projection is ready to write, but the working file was transiently locked
    /// on Windows; retrying checked materialisation with backoff.
    PendingMaterialise(PendingMaterialise),
    /// Working file diverges externally from the confirmed personal projection; reconciling
    /// via `/disk-merge` or waiting for user conflict choices.
    ExternalConflict {
        in_flight: Option<Box<DiskMerge>>,
        retry_at: Option<tokio::time::Instant>,
        retries: u8,
        resolution: Option<Box<DiskResolution>>,
        /// True if we entered `ExternalConflict` before an initial/pending projection
        /// settled, so reverting the file back to baseline must finish projection sync.
        awaiting_projection: bool,
    },
}

impl DiskSyncState {
    pub(super) fn external_conflict(awaiting_projection: bool) -> Self {
        Self::ExternalConflict {
            in_flight: None,
            retry_at: None,
            retries: 0,
            resolution: None,
            awaiting_projection,
        }
    }

    pub(super) fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }

    pub(super) fn is_disk_changed(&self) -> bool {
        matches!(
            self,
            Self::ExternalConflict { .. }
                | Self::AwaitingProjection {
                    disk_diverged: true,
                    ..
                }
        )
    }

    pub(super) fn is_awaiting_projection(&self) -> bool {
        matches!(self, Self::AwaitingProjection { .. })
    }

    pub(super) fn is_pending_materialise(&self) -> bool {
        matches!(self, Self::PendingMaterialise(_))
    }

    pub(super) fn pending_set(&self) -> Option<&PendingProjection> {
        match self {
            Self::AwaitingProjection { pending_set, .. } => pending_set.as_ref(),
            _ => None,
        }
    }

    pub(super) fn take_pending_set(&mut self) -> Option<PendingProjection> {
        match self {
            Self::AwaitingProjection { pending_set, .. } => pending_set.take(),
            _ => None,
        }
    }

    pub(super) fn pending_materialise(&self) -> Option<&PendingMaterialise> {
        match self {
            Self::PendingMaterialise(pending) => Some(pending),
            _ => None,
        }
    }

    /// Take an active `PendingMaterialise` for execution, transitioning to
    /// `AwaitingProjection` (never `Ready`) so cancelling or aborting the retry
    /// cannot falsely mark disk sync ready without re-fetching projection.
    pub(super) fn take_pending_materialise(&mut self) -> Option<PendingMaterialise> {
        if matches!(self, Self::PendingMaterialise(_)) {
            let prev = std::mem::replace(
                self,
                Self::AwaitingProjection {
                    disk_diverged: false,
                    pending_set: None,
                },
            );
            if let Self::PendingMaterialise(pending) = prev {
                return Some(pending);
            }
        }
        None
    }

    pub(super) fn disk_merge(&self) -> Option<&DiskMerge> {
        match self {
            Self::ExternalConflict { in_flight, .. } => in_flight.as_deref(),
            _ => None,
        }
    }

    pub(super) fn disk_resolution(&self) -> Option<&DiskResolution> {
        match self {
            Self::ExternalConflict { resolution, .. } => resolution.as_deref(),
            _ => None,
        }
    }

    pub(super) fn disk_merge_deadline(&self) -> Option<tokio::time::Instant> {
        match self {
            Self::ExternalConflict {
                in_flight,
                retry_at,
                ..
            } => in_flight.as_ref().map(|m| m.deadline).or(*retry_at),
            _ => None,
        }
    }

    /// Record a confirmed external modification of the working-tree file.
    ///
    /// Centralises all transition invariants:
    /// - preserves an unconfirmed `pending_set` (setting `disk_diverged = true`) until
    ///   flush/reconnect verification finishes;
    /// - preserves `awaiting_projection = true` when transitioning out of
    ///   `AwaitingProjection` or `PendingMaterialise` so reverting the file back to
    ///   baseline still completes the unmaterialised projection;
    /// - preserves an existing `ExternalConflict` (including any `DiskResolution`).
    pub(super) fn mark_external_disk_change(&mut self) {
        match self {
            Self::AwaitingProjection {
                disk_diverged,
                pending_set: Some(_),
            } => {
                *disk_diverged = true;
            }
            Self::AwaitingProjection {
                pending_set: None, ..
            }
            | Self::PendingMaterialise(_) => {
                *self = Self::external_conflict(true);
            }
            Self::Ready => {
                *self = Self::external_conflict(false);
            }
            Self::ExternalConflict { .. } => {}
        }
    }

    /// Enter `ExternalConflict` when projection reconciliation sees `disk != text`
    /// (after any `pending_set` has already been handled).
    pub(super) fn enter_external_conflict(&mut self) {
        match self {
            Self::ExternalConflict { .. } => {}
            Self::AwaitingProjection { .. } | Self::PendingMaterialise(_) => {
                *self = Self::external_conflict(true);
            }
            Self::Ready => {
                *self = Self::external_conflict(false);
            }
        }
    }

    /// Reset transient per-socket disk operations when reconnecting the Hub WS, preserving
    /// any unconfirmed `PendingProjection` (flagged for reconnect verification) and whether
    /// the working tree already diverged.
    pub(super) fn reset_for_reconnect(&mut self) {
        let disk_diverged = self.is_disk_changed();
        let mut pending_set = self.take_pending_set();
        if let Some(pending) = pending_set.as_mut() {
            pending.sent_on_current_socket = false;
            pending.verified_needed_on_reconnect = true;
        }
        *self = Self::AwaitingProjection {
            disk_diverged,
            pending_set,
        };
    }

    /// True if disk reconciliation is currently blocking Git fast-forward sync.
    pub(super) fn blocks_git_sync(&self) -> bool {
        matches!(
            self,
            Self::ExternalConflict { .. }
                | Self::PendingMaterialise(_)
                | Self::AwaitingProjection {
                    disk_diverged: true,
                    ..
                }
                | Self::AwaitingProjection {
                    pending_set: Some(_),
                    ..
                }
        )
    }
}

pub(super) struct RegularDiskState {
    pub(super) disk: DocumentDisk,
    pub(super) baseline: Option<String>,
    pub(super) saved_base: bool,
    pub(super) git_base: Option<String>,
    pub(super) git_mode: bool,
    pub(super) sync: DiskSyncState,
    pub(super) projection: Option<ProjectionPending>,
    pub(super) projection_retries: u8,
    pub(super) projection_rerun: bool,
    pub(super) projection_deferrals: u8,
    pub(super) projection_generation: u64,
    pub(super) personal: Option<String>,
    pub(super) personal_raw: Option<(String, String)>,
    pub(super) projection_meta: ProjectionMeta,
}

impl RegularDiskState {
    pub(super) fn new(disk: DocumentDisk) -> Self {
        Self {
            disk,
            baseline: None,
            saved_base: false,
            git_base: None,
            git_mode: false,
            sync: DiskSyncState::AwaitingProjection {
                disk_diverged: false,
                pending_set: None,
            },
            projection: None,
            projection_retries: 0,
            projection_rerun: false,
            projection_deferrals: 0,
            projection_generation: 0,
            personal: None,
            personal_raw: None,
            projection_meta: ProjectionMeta::default(),
        }
    }

    pub(super) fn has_git_conflicts(&self) -> bool {
        !self.git_mode && !self.projection_meta.git_conflicts.is_empty()
    }
}

pub(super) struct TicketRoomState {
    pub(super) writable: bool,
    pub(super) initialised: bool,
    pub(super) baseline: Option<String>,
    pub(super) git_base: Option<String>,
}

impl TicketRoomState {
    pub(super) fn new() -> Self {
        Self {
            writable: true,
            initialised: false,
            baseline: None,
            git_base: None,
        }
    }
}

/// Strictly separates workspace documents (which own a `DocumentDisk`, personal projections,
/// materialisation retries, and disk merge conflicts) from ticket rooms (which operate
/// purely against server snapshots and `baseCommit`, never touching the working tree).
pub(super) enum RoomKind {
    Regular(Box<RegularDiskState>),
    Ticket(TicketRoomState),
}

impl RoomKind {
    pub(super) fn is_ticket(&self) -> bool {
        matches!(self, Self::Ticket(_))
    }

    pub(super) fn regular(&self) -> Option<&RegularDiskState> {
        match self {
            Self::Regular(state) => Some(state),
            Self::Ticket(_) => None,
        }
    }

    pub(super) fn regular_mut(&mut self) -> Option<&mut RegularDiskState> {
        match self {
            Self::Regular(state) => Some(state),
            Self::Ticket(_) => None,
        }
    }

    pub(super) fn ticket(&self) -> Option<&TicketRoomState> {
        match self {
            Self::Ticket(state) => Some(state),
            Self::Regular(_) => None,
        }
    }

    pub(super) fn ticket_mut(&mut self) -> Option<&mut TicketRoomState> {
        match self {
            Self::Ticket(state) => Some(state),
            Self::Regular(_) => None,
        }
    }

    pub(super) fn baseline(&self) -> Option<&str> {
        match self {
            Self::Regular(state) => state.baseline.as_deref(),
            Self::Ticket(state) => state.baseline.as_deref(),
        }
    }

    pub(super) fn git_base(&self) -> Option<&str> {
        match self {
            Self::Regular(state) => state.git_base.as_deref(),
            Self::Ticket(state) => state.git_base.as_deref(),
        }
    }

    pub(super) fn is_disk_changed(&self) -> bool {
        self.regular().is_some_and(|reg| reg.sync.is_disk_changed())
    }

    pub(super) fn is_disk_ready(&self) -> bool {
        match self {
            Self::Ticket(_) => true,
            Self::Regular(reg) => reg.sync.is_ready(),
        }
    }

    pub(super) fn is_readonly_ticket(&self) -> bool {
        self.ticket().is_some_and(|t| !t.writable)
    }
}

pub(super) struct FlushPending {
    pub(super) id: String,
    pub(super) deadline: tokio::time::Instant,
    pub(super) ambiguous_error: bool,
}

/// Durable CRDT work that must survive WebSocket disconnects/reconnects.
///
/// Replaces the two loose fields (`shared_pending: bool`, `pending_seed_text: Option<String>`),
/// enforcing that an initial seed and persisted recovery edits are mutually exclusive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PendingCrdt {
    None,
    /// Unfinished initial seed pinned before `CheckoutGate` / across transient I/O errors.
    Seed(String),
    /// Unconfirmed local CRDT edits saved in recovery and awaiting `sync-flushed`.
    Recovery,
}

impl PendingCrdt {
    pub(super) fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    pub(super) fn is_recovery(&self) -> bool {
        matches!(self, Self::Recovery)
    }

    pub(super) fn seed_text(&self) -> Option<&str> {
        match self {
            Self::Seed(text) => Some(text.as_str()),
            Self::None | Self::Recovery => None,
        }
    }
}

/// Explicit connection and protocol lifecycle of a document `Room`.
///
/// Replaces nine loose fields (`synced`, `writable`, `terminal`, `terminal_error`,
/// `seed_ambiguous`, `seed_ambiguous_attempts`, `flush`, `confirmed_server_updates`,
/// `can_seed`) so impossible combinations cannot be represented:
/// - `flush`, `writable`, and `can_seed` exist ONLY while `Synced`;
/// - `confirmed_server_updates` exists ONLY while `Connecting` (pre-`synced`);
/// - `AwaitingSeed` and `Terminal` can never emit `documentReady` or accept edits.
pub(super) enum RoomPhase {
    /// Disconnected or awaiting the server `synced` handshake.
    Connecting {
        confirmed_server_updates: Vec<Vec<u8>>,
        seed_ambiguous_attempts: u8,
    },
    /// Writable ticket whose server CRDT is empty with `canSeed=false`; waiting for
    /// another peer's seed to arrive across bounded reconnect attempts.
    AwaitingSeed { attempts: u8 },
    /// Live `synced` session on the current WebSocket.
    Synced {
        writable: bool,
        can_seed: bool,
        flush: Option<FlushPending>,
    },
    /// Permanently closed (merged branch, deleted ticket, quarantine, or exhausted seed).
    Terminal { error: Option<String> },
}

impl RoomPhase {
    pub(super) fn connecting() -> Self {
        Self::Connecting {
            confirmed_server_updates: Vec::new(),
            seed_ambiguous_attempts: 0,
        }
    }

    pub(super) fn is_synced(&self) -> bool {
        matches!(self, Self::Synced { .. })
    }

    pub(super) fn is_writable(&self) -> bool {
        matches!(self, Self::Synced { writable: true, .. })
    }

    pub(super) fn is_terminal(&self) -> bool {
        matches!(self, Self::Terminal { .. })
    }

    pub(super) fn terminal_error(&self) -> Option<&str> {
        match self {
            Self::Terminal { error } => error.as_deref(),
            _ => None,
        }
    }

    pub(super) fn flush(&self) -> Option<&FlushPending> {
        match self {
            Self::Synced { flush, .. } => flush.as_ref(),
            _ => None,
        }
    }

    pub(super) fn flush_mut(&mut self) -> Option<&mut FlushPending> {
        match self {
            Self::Synced { flush, .. } => flush.as_mut(),
            _ => None,
        }
    }

    pub(super) fn take_flush(&mut self) -> Option<FlushPending> {
        match self {
            Self::Synced { flush, .. } => flush.take(),
            _ => None,
        }
    }

    pub(super) fn can_seed(&self) -> bool {
        matches!(self, Self::Synced { can_seed: true, .. })
    }

    pub(super) fn clear_can_seed(&mut self) {
        if let Self::Synced { can_seed, .. } = self {
            *can_seed = false;
        }
    }

    pub(super) fn set_writable(&mut self, next_writable: bool) -> bool {
        if let Self::Synced { writable, .. } = self {
            let prev = *writable;
            *writable = next_writable;
            prev
        } else {
            false
        }
    }

    /// Transition into `Connecting` for a fresh WebSocket attempt, carrying forward any
    /// consecutive `seed_ambiguous` retry counter and clearing per-socket state.
    pub(super) fn begin_connect(&mut self) {
        let seed_ambiguous_attempts = match self {
            Self::AwaitingSeed { attempts } => *attempts,
            Self::Connecting {
                seed_ambiguous_attempts,
                ..
            } => *seed_ambiguous_attempts,
            Self::Synced { .. } | Self::Terminal { .. } => 0,
        };
        *self = Self::Connecting {
            confirmed_server_updates: Vec::new(),
            seed_ambiguous_attempts,
        };
    }

    /// Record a failed ambiguous-seed check; returns `Err(terminal_msg)` once
    /// `MAX_SEED_AMBIGUOUS_RETRIES` is reached (transitioning directly to `Terminal`).
    pub(super) fn record_seed_ambiguous(&mut self, is_ticket: bool) -> Result<u8, String> {
        let prev = match self {
            Self::Connecting {
                seed_ambiguous_attempts,
                ..
            } => *seed_ambiguous_attempts,
            Self::AwaitingSeed { attempts } => *attempts,
            Self::Synced { .. } | Self::Terminal { .. } => 0,
        };
        let next = prev.saturating_add(1);
        if next >= MAX_SEED_AMBIGUOUS_RETRIES {
            let msg = if is_ticket {
                "Инициализация тикета не завершилась на сервере; закройте вкладку и откройте тикет повторно через минуту."
            } else {
                "Инициализация документа на сервере не завершилась; сохраните файл и откройте документ повторно через минуту."
            }
            .to_owned();
            *self = Self::Terminal {
                error: Some(msg.clone()),
            };
            Err(msg)
        } else {
            *self = Self::AwaitingSeed { attempts: next };
            Ok(next)
        }
    }

    pub(super) fn enter_synced(&mut self, writable: bool, can_seed: bool) {
        *self = Self::Synced {
            writable,
            can_seed,
            flush: None,
        };
    }

    pub(super) fn enter_terminal(&mut self, error: Option<String>) {
        *self = Self::Terminal { error };
    }
}

pub(super) struct ProjectionPending {
    pub(super) id: String,
    pub(super) deadline: tokio::time::Instant,
    pub(super) shared_base: Option<(String, String)>,
    pub(super) git_base: Option<(String, String)>,
    pub(super) personal_base: Option<(String, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MaterialiseOutcome {
    Written,
    Deferred,
    ExternalChange,
    Skipped,
}

#[derive(Clone)]
pub(super) struct PendingProjection {
    pub(super) target_text: String,
    pub(super) expected_personal: Option<String>,
    pub(super) expected_shared: String,
    pub(super) expected_disk: Option<String>,
    pub(super) workspace: String,
    pub(super) head: String,
    pub(super) from_disk_merge: bool,
    pub(super) sent_on_current_socket: bool,
    pub(super) verified_needed_on_reconnect: bool,
}

pub(super) struct PendingMaterialise {
    pub(super) text: String,
    pub(super) retry_at: tokio::time::Instant,
    pub(super) attempts: u8,
    pub(super) generation: u64,
}

pub(super) enum CheckoutMatch {
    Current,
    Changed,
    TransientError(String),
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct DiskMergeSnapshot {
    pub(super) base: String,
    pub(super) shared: String,
    pub(super) personal: String,
    pub(super) external: String,
    pub(super) initial_unknown: bool,
}

pub(super) struct DiskMerge {
    pub(super) id: String,
    pub(super) snapshot: DiskMergeSnapshot,
    pub(super) server_personal: Option<String>,
    pub(super) deadline: tokio::time::Instant,
}

pub(super) struct DiskResolution {
    pub(super) revision: String,
    pub(super) snapshot: DiskMergeSnapshot,
    pub(super) conflicts: Vec<DiskConflict>,
    pub(super) choices: serde_json::Map<String, Value>,
}

#[cfg(test)]
mod tests {
    use super::{
        ClientViewState, DiskSyncState, FlushPending, MAX_SEED_AMBIGUOUS_RETRIES, PendingCrdt,
        PendingProjection, RoomKind, RoomPhase, TicketRoomState,
    };

    #[test]
    fn desynced_client_ignores_resync_and_ready_invalidation_until_explicit_reattach() {
        let mut view = ClientViewState::Desynced;
        view.invalidate_ready();
        assert_eq!(view, ClientViewState::Desynced);
        view.request_resync(false);
        assert_eq!(view, ClientViewState::Desynced);
        view.request_resync(true);
        assert_eq!(view, ClientViewState::Desynced);
        assert!(!view.is_view_initialized());
        assert!(!view.needs_full_sync());

        // Only explicit `open` (`reattach`) recovers a desynced tab, with `force_reset = true`.
        view.reattach();
        assert_eq!(view, ClientViewState::PendingSync { force_reset: true });
        assert!(view.needs_full_sync());
        assert!(view.needs_reset());
    }

    #[test]
    fn request_resync_preserves_sticky_force_reset_and_demotes_ready() {
        let mut view = ClientViewState::Ready;
        view.invalidate_ready();
        assert_eq!(view, ClientViewState::Synced);
        view.request_resync(true);
        assert_eq!(view, ClientViewState::PendingSync { force_reset: true });
        // A follow-up non-reset resync (e.g. reconnect) must NOT clear `force_reset = true`.
        view.request_resync(false);
        assert_eq!(view, ClientViewState::PendingSync { force_reset: true });
    }

    #[test]
    fn disk_sync_reconnect_preserves_pending_projection_and_divergence() {
        let pending = PendingProjection {
            target_text: "next".into(),
            expected_personal: Some("old".into()),
            expected_shared: "shared".into(),
            expected_disk: Some("disk".into()),
            workspace: "main".into(),
            head: "abc".into(),
            from_disk_merge: true,
            sent_on_current_socket: true,
            verified_needed_on_reconnect: false,
        };
        let mut sync = DiskSyncState::AwaitingProjection {
            disk_diverged: true,
            pending_set: Some(pending),
        };
        assert!(sync.is_disk_changed());
        assert!(sync.blocks_git_sync());
        assert!(!sync.is_ready());

        sync.reset_for_reconnect();
        assert!(sync.is_disk_changed());
        let kept = sync.pending_set().expect("pending_set preserved");
        assert!(!kept.sent_on_current_socket);
        assert!(kept.verified_needed_on_reconnect);
    }

    #[test]
    fn ticket_room_kind_is_always_disk_ready_and_never_disk_changed() {
        let kind = RoomKind::Ticket(TicketRoomState::new());
        assert!(kind.is_ticket());
        assert!(kind.is_disk_ready());
        assert!(!kind.is_disk_changed());
        assert!(kind.regular().is_none());
    }

    #[test]
    fn room_phase_enforces_seed_ambiguous_cap_and_clears_per_socket_state() {
        let mut phase = RoomPhase::connecting();
        assert!(!phase.is_synced());
        assert!(!phase.is_writable());
        assert!(!phase.is_terminal());

        // First two ambiguous-seed attempts enter AwaitingSeed and survive `begin_connect()`.
        assert_eq!(phase.record_seed_ambiguous(true), Ok(1));
        assert!(!phase.is_synced());
        assert!(!phase.is_terminal());
        phase.begin_connect();
        assert_eq!(phase.record_seed_ambiguous(true), Ok(2));
        phase.begin_connect();

        // Third attempt transitions directly to Terminal with an error message.
        let err = phase
            .record_seed_ambiguous(true)
            .expect_err("3rd attempt must become terminal");
        assert!(err.contains("Инициализация тикета не завершилась"));
        assert!(phase.is_terminal());
        assert!(!phase.is_synced());
        assert!(!phase.is_writable());
        assert_eq!(phase.terminal_error(), Some(err.as_str()));
        assert_eq!(MAX_SEED_AMBIGUOUS_RETRIES, 3);
    }

    #[test]
    fn room_phase_synced_clears_flush_on_reconnect_and_terminal() {
        let mut phase = RoomPhase::connecting();
        phase.enter_synced(true, true);
        assert!(phase.is_synced());
        assert!(phase.is_writable());
        assert!(phase.can_seed());
        if let RoomPhase::Synced { flush, .. } = &mut phase {
            *flush = Some(FlushPending {
                id: "f1".into(),
                deadline: tokio::time::Instant::now(),
                ambiguous_error: false,
            });
        }
        assert!(phase.flush().is_some());

        // Reconnect clears flush, writable, and can_seed atomically.
        phase.begin_connect();
        assert!(!phase.is_synced());
        assert!(!phase.is_writable());
        assert!(!phase.can_seed());
        assert!(phase.flush().is_none());

        // Terminal clears everything and preserves optional error.
        phase.enter_synced(true, false);
        phase.enter_terminal(Some("fatal".into()));
        assert!(phase.is_terminal());
        assert!(!phase.is_synced());
        assert!(!phase.is_writable());
        assert_eq!(phase.terminal_error(), Some("fatal"));

        // PendingCrdt keeps Seed and Recovery mutually exclusive.
        let mut pending = PendingCrdt::Seed("base".into());
        assert!(!pending.is_none());
        assert!(!pending.is_recovery());
        assert_eq!(pending.seed_text(), Some("base"));
        pending = PendingCrdt::Recovery;
        assert!(pending.is_recovery());
        assert_eq!(pending.seed_text(), None);
    }

    #[test]
    fn external_disk_change_preserves_pending_set_and_pending_materialise_requirement() {
        let pending = PendingProjection {
            target_text: "with-k1".into(),
            expected_personal: Some("old".into()),
            expected_shared: "shared".into(),
            expected_disk: Some("disk".into()),
            workspace: "main".into(),
            head: "abc".into(),
            from_disk_merge: false,
            sent_on_current_socket: true,
            verified_needed_on_reconnect: false,
        };
        let mut sync = DiskSyncState::AwaitingProjection {
            disk_diverged: false,
            pending_set: Some(pending),
        };
        sync.mark_external_disk_change();
        assert!(sync.is_disk_changed());
        assert!(
            sync.pending_set().is_some(),
            "external disk edit must preserve unconfirmed pending_set"
        );

        let mut mat = DiskSyncState::PendingMaterialise(super::PendingMaterialise {
            text: "proj-b".into(),
            retry_at: tokio::time::Instant::now(),
            attempts: 1,
            generation: 1,
        });
        mat.mark_external_disk_change();
        assert!(matches!(
            mat,
            DiskSyncState::ExternalConflict {
                awaiting_projection: true,
                ..
            }
        ));

        let mut cancelled = DiskSyncState::PendingMaterialise(super::PendingMaterialise {
            text: "proj-b".into(),
            retry_at: tokio::time::Instant::now(),
            attempts: 1,
            generation: 1,
        });
        assert!(cancelled.take_pending_materialise().is_some());
        assert!(
            cancelled.is_awaiting_projection() && !cancelled.is_ready(),
            "taking PendingMaterialise must leave state AwaitingProjection, not Ready"
        );
    }
}
