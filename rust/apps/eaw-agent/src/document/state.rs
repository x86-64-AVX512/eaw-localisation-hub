use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;
use tokio::sync::mpsc;
use yrs::UndoManager;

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
}

pub(super) struct FlushPending {
    pub(super) id: String,
    pub(super) deadline: tokio::time::Instant,
    pub(super) ambiguous_error: bool,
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
    pub(super) conflicts: Vec<Value>,
    pub(super) choices: serde_json::Map<String, Value>,
}

#[cfg(test)]
mod tests {
    use super::ClientViewState;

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
}
