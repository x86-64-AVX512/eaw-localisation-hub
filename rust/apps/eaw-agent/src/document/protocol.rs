use std::path::Path;

use eaw_core::merge::SelectionChangeEntry;
use eaw_core::merge::wire::MergeTextPatch;
use eaw_core::protocol::json_safe_nonneg_int;
use serde::de::{DeserializeOwned, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

fn is_false(value: &bool) -> bool {
    !*value
}

// ---------------------------------------------------------------------------
// Shared wire enums & helper structs
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum ConflictSource {
    Canonical,
    Disk,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum MaterializeMode {
    Git,
    Mine,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum ProjectionBaseSource {
    Shared,
    Git,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ProjectionMeta {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) contributors: Vec<Value>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) conflicts: Vec<Value>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) git_conflicts: Vec<Value>,
}

// ---------------------------------------------------------------------------
// Ticket snapshot HTTP DTO (`GET /api/tickets/:id/file`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct TicketMeta {
    #[serde(default)]
    pub(super) status: Option<String>,
    #[serde(default)]
    pub(super) archived_at: Option<Value>,
}

impl TicketMeta {
    /// Matches `apps/server/src/ticket-store.mjs:353`: `archivedAt` is `""` for
    /// active draft tickets, so absent / `null` / `""` / `false` all mean NOT archived.
    pub(super) fn is_archived(&self) -> bool {
        self.archived_at.as_ref().is_some_and(|v| match v {
            Value::Null | Value::Bool(false) => false,
            Value::String(s) => !s.trim().is_empty(),
            _ => true,
        })
    }

    pub(super) fn is_writable(&self) -> bool {
        !self.is_archived() && !matches!(self.status.as_deref(), Some("applied" | "closed"))
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct TicketFileSnapshot {
    #[serde(default)]
    pub(super) ticket: Option<TicketMeta>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) ticket_initialised: bool,
    #[serde(default)]
    pub(super) text: Option<String>,
    #[serde(default)]
    pub(super) git_base: Option<String>,
}

impl TicketFileSnapshot {
    pub(super) fn is_writable(&self) -> bool {
        self.ticket.as_ref().is_none_or(TicketMeta::is_writable)
    }
}

// ---------------------------------------------------------------------------
// Hub -> Agent WebSocket messages (validated by `validate_server_message` first)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DirectoryUser {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) display_name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) color: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) avatar_base64: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct HubPresence {
    pub(super) client_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) user: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) user_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) color: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) caret_relative: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) anchor_relative: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) avatar_base64: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GitStatusPayload {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) status: String,
    #[serde(default)]
    pub(super) branch: Option<String>,
    #[serde(default)]
    pub(super) local_head: Option<String>,
    #[serde(default)]
    pub(super) remote_head: Option<String>,
    #[serde(default)]
    pub(super) local_blob: Option<String>,
    #[serde(default)]
    pub(super) remote_blob: Option<String>,
    #[serde(default)]
    pub(super) reason: Option<String>,
    #[serde(default)]
    pub(super) message: Option<String>,
    #[serde(default)]
    pub(super) changed_files: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) conflicts: Vec<Map<String, Value>>,
}

impl GitStatusPayload {
    pub(super) fn ui_status(&self) -> &'static str {
        match self.status.as_str() {
            "current" => "online",
            "checking" => "git-checking",
            "branch-outdated" => "git-branch-outdated",
            "branch-deleted" => "git-branch-deleted",
            "git-unavailable" => "git-unavailable",
            "conflict" => "git-conflict",
            _ => "git-file-outdated",
        }
    }

    pub(super) fn is_writable(&self) -> bool {
        matches!(self.status.as_str(), "current" | "branch-outdated")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct HistoryPayload {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) entries: Vec<Value>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) head_id: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ProjectionPatch {
    pub(super) position_byte: usize,
    pub(super) delete_bytes: usize,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) insert_base64: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PersonalProjectionPayload {
    pub(super) request_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) subject_author_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) revision: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) base_revision: String,
    #[serde(default)]
    pub(super) same_as: Option<ProjectionBaseSource>,
    #[serde(default)]
    pub(super) base_source: Option<ProjectionBaseSource>,
    #[serde(default)]
    pub(super) patch: Option<ProjectionPatch>,
    #[serde(default)]
    pub(super) text_base64: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) contributors: Vec<Value>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) conflicts: Vec<Value>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) git_conflicts: Vec<Value>,
}

impl PersonalProjectionPayload {
    pub(super) fn into_meta(self) -> ProjectionMeta {
        ProjectionMeta {
            contributors: self.contributors,
            conflicts: self.conflicts,
            git_conflicts: self.git_conflicts,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DiskMergeResultPatches {
    #[serde(default)]
    pub(super) shared_text: Option<MergeTextPatch>,
    #[serde(default)]
    pub(super) personal_text: Option<MergeTextPatch>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DiskConflict {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) conflict_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) key: String,
    #[serde(flatten)]
    pub(super) extra: Map<String, Value>,
}

impl DiskConflict {
    pub(super) fn to_external_conflict_map(&self) -> Map<String, Value> {
        let mut map = self.extra.clone();
        map.remove("type");
        map.remove("source");
        map.remove("path");
        map.insert("conflictId".into(), Value::String(self.conflict_id.clone()));
        map.insert("key".into(), Value::String(self.key.clone()));
        map
    }
}

pub(super) fn sanitise_flattened_fields(
    mut map: Map<String, Value>,
    strip_source: bool,
) -> Map<String, Value> {
    map.remove("type");
    map.remove("path");
    if strip_source {
        map.remove("source");
    }
    map
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DiskMergeResultPayload {
    pub(super) request_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) shared_hash: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) stale: bool,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) error: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) merge_revision: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) conflicts: Vec<DiskConflict>,
    #[serde(default)]
    pub(super) text_patches: Option<DiskMergeResultPatches>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ActionResultPayload {
    pub(super) request_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) id: String,
    pub(super) status: String,
    #[serde(default)]
    pub(super) revision: Option<u64>,
    #[serde(default)]
    pub(super) message: Option<String>,
    #[serde(default)]
    pub(super) code: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SyncedPayload {
    pub(super) protocol: u64,
    pub(super) document_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) can_seed: bool,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) discussion_updates: bool,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) reservation_updates: bool,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) history: Vec<Value>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) history_head_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) directory: Vec<DirectoryUser>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) presences: Vec<HubPresence>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) reservations: Vec<Value>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) comment_threads: Vec<Value>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub(super) suggestions: Vec<Value>,
    #[serde(default)]
    pub(super) git: Option<GitStatusPayload>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type")]
pub(super) enum HubMessage {
    #[serde(rename = "synced")]
    Synced(Box<SyncedPayload>),
    #[serde(rename = "git-status")]
    GitStatus(Box<GitStatusPayload>),
    #[serde(rename = "sync-flushed", rename_all = "camelCase")]
    SyncFlushed { request_id: String },
    #[serde(rename = "personal-projection")]
    PersonalProjection(Box<PersonalProjectionPayload>),
    #[serde(rename = "disk-merge-result")]
    DiskMergeResult(Box<DiskMergeResultPayload>),
    #[serde(rename = "tickets-changed")]
    TicketsChanged {
        #[serde(default)]
        revision: Option<String>,
    },
    #[serde(rename = "history")]
    History(HistoryPayload),
    #[serde(rename = "history-version", rename_all = "camelCase")]
    HistoryVersion {
        #[serde(default)]
        document_id: Option<String>,
        id: String,
        text_base64: String,
    },
    #[serde(rename = "discussion-result")]
    DiscussionResult(ActionResultPayload),
    #[serde(rename = "reservation-update-result")]
    ReservationUpdateResult(ActionResultPayload),
    #[serde(rename = "review", rename_all = "camelCase")]
    Review {
        #[serde(default, deserialize_with = "deserialize_null_default")]
        comment_threads: Vec<Value>,
        #[serde(default, deserialize_with = "deserialize_null_default")]
        suggestions: Vec<Value>,
    },
    #[serde(rename = "reservations", rename_all = "camelCase")]
    Reservations {
        #[serde(default, deserialize_with = "deserialize_null_default")]
        reservations: Vec<Value>,
    },
    #[serde(rename = "directory")]
    Directory {
        #[serde(default, deserialize_with = "deserialize_null_default")]
        users: Vec<DirectoryUser>,
    },
    #[serde(rename = "presence")]
    Presence(Box<HubPresence>),
    #[serde(rename = "presence-left", rename_all = "camelCase")]
    PresenceLeft { client_id: String },
    #[serde(rename = "error")]
    Error {
        #[serde(default, deserialize_with = "deserialize_null_default")]
        message: String,
    },
}

// ---------------------------------------------------------------------------
// Agent -> Hub WebSocket messages
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DiskMergeCheckPatches {
    pub(super) base_text: MergeTextPatch,
    pub(super) external_text: MergeTextPatch,
    pub(super) personal_text: MergeTextPatch,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type")]
pub(super) enum AgentToHub {
    #[serde(rename = "sync-flush", rename_all = "camelCase")]
    SyncFlush { request_id: String },
    #[serde(rename = "personal-projection-get", rename_all = "camelCase")]
    PersonalProjectionGet {
        request_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        base_revision: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        shared_revision: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        git_base_revision: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        subject_author_id: Option<String>,
        author: String,
        color: String,
    },
    #[serde(rename = "personal-projection-set", rename_all = "camelCase")]
    PersonalProjectionSet {
        text: String,
        author: String,
        color: String,
    },
    #[serde(rename = "disk-merge-check", rename_all = "camelCase")]
    DiskMergeCheck {
        request_id: String,
        shared_hash: String,
        text_patches: DiskMergeCheckPatches,
        initial_unknown: bool,
        resolution_revision: String,
        resolutions: Map<String, Value>,
    },
    #[serde(rename = "presence", rename_all = "camelCase")]
    Presence {
        client_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        user: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        color: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        caret_relative: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        anchor_relative: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        offline: Option<bool>,
    },
    #[serde(rename = "reservation-delete")]
    ReservationDelete { id: String },
}

impl AgentToHub {
    pub(super) fn operation_type(&self) -> &'static str {
        match self {
            Self::SyncFlush { .. } => "sync-flush",
            Self::PersonalProjectionGet { .. } => "personal-projection-get",
            Self::PersonalProjectionSet { .. } => "personal-projection-set",
            Self::DiskMergeCheck { .. } => "disk-merge-check",
            Self::Presence { .. } => "presence",
            Self::ReservationDelete { .. } => "reservation-delete",
        }
    }
}

// ---------------------------------------------------------------------------
// Agent -> Review WebSocket messages (conforming to `apps/review/src/agent-message.ts`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ReviewPresenceEntry {
    pub(super) client_id: String,
    pub(super) user: String,
    pub(super) user_id: String,
    pub(super) color: String,
    pub(super) position_byte: usize,
    pub(super) anchor_byte: usize,
    pub(super) avatar_base64: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ReviewReservationTarget {
    #[serde(rename = "type")]
    pub(super) kind: &'static str,
    pub(super) path: String,
    pub(super) id: String,
    pub(super) display_name: String,
    pub(super) color: String,
    pub(super) avatar_base64: String,
    pub(super) is_self: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DocumentStatusMessage {
    pub(super) status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) local_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) remote_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) local_blob: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) remote_blob: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) changed_files: Option<Vec<String>>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DocumentVariantsMessage {
    pub(super) shared_base64: String,
    pub(super) git_base64: String,
    pub(super) mine_base64: String,
    pub(super) mine_revision: String,
    pub(super) local_selection_revision: String,
    pub(super) local_selections: Vec<SelectionChangeEntry>,
    pub(super) local_selection_blocked: String,
    pub(super) contributors: Vec<Value>,
    pub(super) conflicts: Vec<Value>,
    pub(super) git_conflicts: Vec<Value>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(super) enum AgentToReview {
    DocumentStatus(Box<DocumentStatusMessage>),
    #[serde(rename_all = "camelCase")]
    DocumentSync {
        document_id: String,
        update_base64: String,
        #[serde(skip_serializing_if = "is_false")]
        reset: bool,
    },
    #[serde(rename_all = "camelCase")]
    DocumentReady {
        document_id: String,
        workspace: String,
    },
    Error {
        message: String,
    },
    Notice {
        message: String,
    },
    #[serde(rename_all = "camelCase")]
    TicketUnavailable {
        ticket_id: String,
        reason: &'static str,
    },
    TicketCatalogChanged {
        #[serde(skip_serializing_if = "Option::is_none")]
        revision: Option<String>,
    },
    ExternalConflictReset {
        source: ConflictSource,
    },
    ExternalConflict {
        source: ConflictSource,
        #[serde(flatten)]
        fields: Map<String, Value>,
    },
    PresenceSnapshot {
        presences: Vec<ReviewPresenceEntry>,
    },
    ReservationTargetSnapshot {
        targets: Vec<ReviewReservationTarget>,
    },
    #[serde(rename_all = "camelCase")]
    ReservationSnapshot {
        reservations: Vec<Value>,
        can_update: bool,
    },
    ReviewBatchStart,
    ReviewBatchEnd,
    #[serde(rename_all = "camelCase")]
    CommentReset {
        can_update: bool,
    },
    #[serde(rename_all = "camelCase")]
    SuggestionReset {
        can_update: bool,
    },
    #[serde(rename_all = "camelCase")]
    DiscussionResult {
        request_id: String,
        id: String,
        status: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        revision: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        code: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    ReservationUpdateResult {
        request_id: String,
        id: String,
        status: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        revision: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    DocumentVariants(Box<DocumentVariantsMessage>),
    #[serde(rename_all = "camelCase")]
    DocumentVariant {
        author_id: String,
        variant_epoch: String,
        text_base64: String,
    },
    #[serde(rename_all = "camelCase")]
    PersonalFileStatus {
        mode: MaterializeMode,
        deferred: bool,
        message: String,
    },
    History(HistoryPayload),
    #[serde(rename_all = "camelCase")]
    HistoryVersion {
        #[serde(skip_serializing_if = "Option::is_none")]
        document_id: Option<String>,
        id: String,
        text_base64: String,
    },
    CommentThread {
        #[serde(flatten)]
        fields: Map<String, Value>,
    },
    CommentMessage {
        #[serde(flatten)]
        fields: Map<String, Value>,
    },
    Suggestion {
        #[serde(flatten)]
        fields: Map<String, Value>,
    },
    SuggestionMessage {
        #[serde(flatten)]
        fields: Map<String, Value>,
    },
}

impl AgentToReview {
    pub(super) fn action_error(
        is_reservation: bool,
        request_id: String,
        id: String,
        message: String,
    ) -> Self {
        if is_reservation {
            Self::ReservationUpdateResult {
                request_id,
                id,
                status: "error".into(),
                revision: None,
                message: Some(message),
            }
        } else {
            Self::DiscussionResult {
                request_id,
                id,
                status: "error".into(),
                revision: None,
                message: Some(message),
                code: None,
            }
        }
    }

    pub(super) fn from_action_result(is_reservation: bool, result: ActionResultPayload) -> Self {
        if is_reservation {
            Self::ReservationUpdateResult {
                request_id: result.request_id,
                id: result.id,
                status: result.status,
                revision: result.revision,
                message: result.message,
            }
        } else {
            Self::DiscussionResult {
                request_id: result.request_id,
                id: result.id,
                status: result.status,
                revision: result.revision,
                message: result.message,
                code: result.code,
            }
        }
    }

    pub(super) fn to_value(&self, path: &Path) -> Value {
        let mut value =
            serde_json::to_value(self).expect("AgentToReview serialization is infallible");
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "path".into(),
                Value::String(path.to_string_lossy().into_owned()),
            );
        }
        value
    }
}

// ---------------------------------------------------------------------------
// Review -> Agent command classification at `Room::handle` boundary
// ---------------------------------------------------------------------------

pub(super) enum ClientCommand {
    Open,
    Close,
    ReviewUpdate {
        document_id: Option<String>,
        update_base64: Option<String>,
    },
    Edit {
        position_byte: Option<usize>,
        delete_bytes: Option<usize>,
        insert_base64: Value,
    },
    Snapshot {
        text_base64: Value,
    },
    Undo,
    Redo,
    DocumentVariantsRequest,
    DocumentVariantRequest {
        author_id: Option<String>,
        variant_epoch: String,
    },
    PersonalFileMaterialize {
        mode: MaterializeMode,
    },
    PersonalFileSelectionSet {
        revision: String,
        change_id: String,
        include: bool,
    },
    ExternalDiskConflictResolve {
        conflict_id: String,
        choice: Value,
    },
    Control(Value),
}

impl ClientCommand {
    pub(super) fn parse(message: Value) -> Self {
        match message["type"].as_str() {
            Some("open") => Self::Open,
            Some("close") => Self::Close,
            Some("reviewUpdate") => Self::ReviewUpdate {
                document_id: message["documentId"].as_str().map(str::to_owned),
                update_base64: message["updateBase64"].as_str().map(str::to_owned),
            },
            Some("edit") => {
                let position_byte = json_safe_nonneg_int(&message["positionByte"])
                    .and_then(|v| usize::try_from(v).ok());
                let delete_bytes = match message.get("deleteBytes") {
                    None => Some(0usize),
                    Some(v) => json_safe_nonneg_int(v).and_then(|n| usize::try_from(n).ok()),
                };
                Self::Edit {
                    position_byte,
                    delete_bytes,
                    insert_base64: message["insertBase64"].clone(),
                }
            }
            Some("snapshot") => Self::Snapshot {
                text_base64: message["textBase64"].clone(),
            },
            Some("undo") => Self::Undo,
            Some("redo") => Self::Redo,
            Some("documentVariantsRequest") => Self::DocumentVariantsRequest,
            Some("documentVariantRequest") => Self::DocumentVariantRequest {
                author_id: message["authorId"].as_str().map(str::to_owned),
                variant_epoch: message["variantEpoch"].as_str().unwrap_or("").to_owned(),
            },
            Some("personalFileMaterialize")
                if matches!(message["mode"].as_str(), Some("git" | "mine")) =>
            {
                let mode = if message["mode"] == "git" {
                    MaterializeMode::Git
                } else {
                    MaterializeMode::Mine
                };
                Self::PersonalFileMaterialize { mode }
            }
            Some("personalFileSelectionSet") => Self::PersonalFileSelectionSet {
                revision: message["revision"].as_str().unwrap_or("").to_owned(),
                change_id: message["changeId"].as_str().unwrap_or("").to_owned(),
                include: json_safe_nonneg_int(&message["include"]) == Some(1),
            },
            Some("externalConflictResolve") if message["source"] == "disk" => {
                Self::ExternalDiskConflictResolve {
                    conflict_id: message["conflictId"].as_str().unwrap_or("").to_owned(),
                    choice: message["choice"].clone(),
                }
            }
            _ => Self::Control(message),
        }
    }
}

pub(super) fn parse_typed_value<T: DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::json;

    use super::{
        ActionResultPayload, AgentToHub, AgentToReview, ConflictSource, DiskConflict,
        DocumentStatusMessage, HubMessage, MaterializeMode, ReviewPresenceEntry,
        TicketFileSnapshot, parse_typed_value,
    };

    #[test]
    fn ticket_file_snapshot_treats_empty_null_and_false_archived_at_as_writable() {
        for raw in [
            json!({"ticket": {"status": "draft", "archivedAt": ""}, "ticketInitialised": false, "text": "a"}),
            json!({"ticket": {"status": "draft", "archivedAt": null}, "ticketInitialised": true}),
            json!({"ticket": {"status": "draft", "archivedAt": false}}),
            json!({"ticket": {"status": "draft"}}),
            json!({"text": "legacy"}),
        ] {
            let snap: TicketFileSnapshot = parse_typed_value(raw).unwrap();
            assert!(snap.is_writable());
        }
        for raw in [
            json!({"ticket": {"status": "draft", "archivedAt": "2026-12-19T00:00:00Z"}}),
            json!({"ticket": {"status": "applied", "archivedAt": ""}}),
            json!({"ticket": {"status": "closed", "archivedAt": ""}}),
        ] {
            let snap: TicketFileSnapshot = parse_typed_value(raw).unwrap();
            assert!(!snap.is_writable());
        }
    }

    #[test]
    fn hub_message_handles_null_optional_fields_and_empty_disk_merge_patches() {
        let synced: HubMessage = parse_typed_value(json!({
            "type": "synced",
            "protocol": 21,
            "version": "0.8.9-beta.7",
            "documentId": "main:test.yml",
            "canSeed": false,
            "reservations": [],
            "commentThreads": [],
            "suggestions": [],
            "history": null,
            "historyHeadId": null,
            "presences": [],
            "directory": [],
            "git": null
        }))
        .unwrap();
        assert!(matches!(synced, HubMessage::Synced(s) if s.git.is_none() && s.history.is_empty()));

        let stale_merge: HubMessage = parse_typed_value(json!({
            "type": "disk-merge-result",
            "requestId": "req-1",
            "sharedHash": "abc",
            "stale": true,
            "error": null,
            "conflicts": [],
            "textPatches": {}
        }))
        .unwrap();
        assert!(matches!(stale_merge, HubMessage::DiskMergeResult(m) if m.stale));
    }

    #[test]
    fn agent_to_review_conforms_to_review_agent_message_schema() {
        let path = Path::new("C:/repo/localisation/russian/test_l_russian.yml");

        // `reset: false` must be omitted (not serialized as false or null).
        let sync = AgentToReview::DocumentSync {
            document_id: "doc-1".into(),
            update_base64: "AAA=".into(),
            reset: false,
        }
        .to_value(path);
        assert_eq!(sync["type"], "documentSync");
        assert_eq!(sync["documentId"], "doc-1");
        assert_eq!(sync["updateBase64"], "AAA=");
        assert!(sync.get("reset").is_none());
        assert!(sync["path"].is_string());

        // `ticketCatalogChanged` without revision must omit `revision` (never `null`).
        let cat = AgentToReview::TicketCatalogChanged { revision: None }.to_value(path);
        assert_eq!(cat["type"], "ticketCatalogChanged");
        assert!(cat.get("revision").is_none());

        // `discussionResult` / `reservationUpdateResult` always carry string `id` and omit null optionals.
        let disc = AgentToReview::from_action_result(
            false,
            ActionResultPayload {
                request_id: "req-1".into(),
                id: String::new(),
                status: "error".into(),
                revision: None,
                message: Some("fail".into()),
                code: None,
            },
        )
        .to_value(path);
        assert_eq!(disc["type"], "discussionResult");
        assert_eq!(disc["requestId"], "req-1");
        assert_eq!(disc["id"], "");
        assert_eq!(disc["status"], "error");
        assert!(disc.get("revision").is_none());
        assert!(disc.get("code").is_none());

        // `ticketUnavailable` always carries string `ticketId`.
        let unavail = AgentToReview::TicketUnavailable {
            ticket_id: "t1".into(),
            reason: "deleted",
        }
        .to_value(path);
        assert_eq!(unavail["type"], "ticketUnavailable");
        assert_eq!(unavail["ticketId"], "t1");

        // `documentStatus` omits absent optional fields instead of emitting `null`.
        let status = AgentToReview::DocumentStatus(Box::new(DocumentStatusMessage {
            status: "online".into(),
            local_head: Some("deadbeef".into()),
            ..Default::default()
        }))
        .to_value(path);
        assert_eq!(status["type"], "documentStatus");
        assert_eq!(status["status"], "online");
        assert!(status.get("branch").is_none());
        assert!(status.get("changedFiles").is_none());

        // `presenceSnapshot` entries carry all required string/number fields.
        let pres = AgentToReview::PresenceSnapshot {
            presences: vec![ReviewPresenceEntry {
                client_id: "c1".into(),
                user: "Alice".into(),
                user_id: "u1".into(),
                color: "#6aa9ff".into(),
                position_byte: 4,
                anchor_byte: 4,
                avatar_base64: String::new(),
            }],
        }
        .to_value(path);
        assert_eq!(pres["type"], "presenceSnapshot");
        assert_eq!(pres["presences"][0]["clientId"], "c1");
        assert_eq!(pres["presences"][0]["user"], "Alice");

        // `externalConflict` flattens conflict fields alongside `source`.
        let conflict = DiskConflict {
            conflict_id: "cid-1".into(),
            key: "k1".into(),
            extra: serde_json::from_value(json!({"label": "k1"})).unwrap(),
        };
        let ext = AgentToReview::ExternalConflict {
            source: ConflictSource::Disk,
            fields: conflict.to_external_conflict_map(),
        }
        .to_value(path);
        assert_eq!(ext["type"], "externalConflict");
        assert_eq!(ext["source"], "disk");
        assert_eq!(ext["conflictId"], "cid-1");
        assert_eq!(ext["key"], "k1");
        assert_eq!(ext["label"], "k1");

        // `personalFileStatus` serializes mode as `"git"` / `"mine"`.
        let pfs = AgentToReview::PersonalFileStatus {
            mode: MaterializeMode::Git,
            deferred: false,
            message: "ok".into(),
        }
        .to_value(path);
        assert_eq!(pfs["mode"], "git");
    }

    #[test]
    fn agent_to_hub_omits_optional_projection_fields_when_none() {
        let msg = serde_json::to_value(AgentToHub::PersonalProjectionGet {
            request_id: "req-1".into(),
            base_revision: Some(String::new()),
            shared_revision: None,
            git_base_revision: None,
            subject_author_id: None,
            author: "Alice".into(),
            color: "#6aa9ff".into(),
        })
        .unwrap();
        assert_eq!(msg["type"], "personal-projection-get");
        assert_eq!(msg["baseRevision"], "");
        assert!(msg.get("subjectAuthorId").is_none());
        assert!(msg.get("sharedRevision").is_none());
        assert!(msg.get("gitBaseRevision").is_none());
    }

    #[test]
    fn client_command_accepts_float_encoded_safe_integers_and_rejects_fractions() {
        match super::ClientCommand::parse(json!({
            "type": "edit",
            "positionByte": 120.0,
            "deleteBytes": 4.0,
            "insertBase64": ""
        })) {
            super::ClientCommand::Edit {
                position_byte,
                delete_bytes,
                ..
            } => {
                assert_eq!(position_byte, Some(120));
                assert_eq!(delete_bytes, Some(4));
            }
            _ => panic!("expected Edit"),
        }
        match super::ClientCommand::parse(json!({
            "type": "edit",
            "positionByte": 120.5,
            "insertBase64": ""
        })) {
            super::ClientCommand::Edit { position_byte, .. } => {
                assert_eq!(position_byte, None);
            }
            _ => panic!("expected Edit"),
        }
        match super::ClientCommand::parse(json!({
            "type": "personalFileSelectionSet",
            "revision": "r1",
            "changeId": "k1",
            "include": 1.0
        })) {
            super::ClientCommand::PersonalFileSelectionSet { include, .. } => {
                assert!(include);
            }
            _ => panic!("expected PersonalFileSelectionSet"),
        }
    }

    #[test]
    fn empty_git_status_object_is_neither_online_nor_writable() {
        let git = super::GitStatusPayload::default();
        assert_eq!(git.ui_status(), "git-file-outdated");
        assert!(!git.is_writable());

        let current = super::GitStatusPayload {
            status: "current".into(),
            ..Default::default()
        };
        assert_eq!(current.ui_status(), "online");
        assert!(current.is_writable());
    }
}
