use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use eaw_core::constants::{MAX_CRDT_UPDATE_BYTES, MAX_MESSAGE_BYTES, MAX_ROOM_STATE_BYTES};
use serde_json::Value;
use sha2::{Digest, Sha256};
use yrs::{Doc, ReadTxn, StateVector, Text, Transact, UndoManager};

use crate::crdt::{decode_text_update, text_document};
use crate::document_recovery::{PersistError, SaveOutcome};

use super::Room;
use super::state::PendingCrdt;

pub(super) enum PreviewError {
    /// Rejects the update without marking the tab `Desynced` (e.g. malformed input).
    Invalid(String),
    /// Update depends on a prior CRDT clock absent from `self.doc`. During a temporary
    /// write pause (`syncing`), this MUST NOT mark the tab `Desynced` because the subsequent
    /// `documentReady` + full `replay()` will deliver all buffered edits together.
    MissingDependency(String),
    /// Exceeds CRDT/room size or structural limits; tab must be marked `Desynced`.
    FatalDesync(String),
}

pub(super) struct MergedRecoveryCheck {
    pub(super) merged_full: Vec<u8>,
    pub(super) merged_delta_from_doc: Vec<u8>,
}

impl Room {
    /// Merges externally updated on-disk recovery payloads into a scratch copy of `self.doc`
    /// and verifies structural limits, 12 MiB full-state recovery cap, 8 MiB outgoing diff cap,
    /// and 12 MiB server room budget BEFORE mutating `self.doc` or publishing to any tab.
    pub(super) fn validate_merged_external_recovery(
        &self,
        external_updates: &[Vec<u8>],
    ) -> Result<MergedRecoveryCheck, PersistError> {
        let (before_sv, current_full) = {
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
        let current_upd =
            decode_text_update(&current_full).map_err(|e| PersistError::Io(e.to_string()))?;
        scratch
            .transact_mut()
            .apply_update(current_upd)
            .map_err(|e| PersistError::Io(e.to_string()))?;
        for bytes in external_updates {
            let update = decode_text_update(bytes).map_err(|e| PersistError::Io(e.to_string()))?;
            scratch
                .transact_mut()
                .apply_update(update)
                .map_err(|e| PersistError::Io(e.to_string()))?;
        }
        let (merged_delta_from_doc, outgoing_diff, merged_full) = {
            let txn = scratch.transact();
            (
                txn.encode_state_as_update_v1(&before_sv),
                txn.encode_state_as_update_v1(&self.server_image),
                txn.encode_state_as_update_v1(&StateVector::default()),
            )
        };
        if merged_full.len() > MAX_MESSAGE_BYTES {
            return Err(PersistError::Oversized(
                "Объединённое состояние восстановления превышает допустимый лимит (12 МиБ).".into(),
            ));
        }
        if let Err(error) = decode_text_update(&merged_full) {
            return Err(PersistError::Oversized(format!(
                "Объединённое состояние восстановления превышает допустимые структурные лимиты ({error})."
            )));
        }
        if outgoing_diff.len() > MAX_CRDT_UPDATE_BYTES {
            return Err(PersistError::Oversized(
                "Объединённое восстановление превышает лимит CRDT-апдейта сервера (8 МиБ).".into(),
            ));
        }
        if self.server_state_bytes.saturating_add(outgoing_diff.len()) > MAX_ROOM_STATE_BYTES {
            return Err(PersistError::Oversized(
                "Объединённое восстановление превышает допустимый бюджет комнаты сервера (12 МиБ)."
                    .into(),
            ));
        }
        Ok(MergedRecoveryCheck {
            merged_full,
            merged_delta_from_doc,
        })
    }

    pub(super) fn rebuild_doc_from_updates(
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
            client.view.request_resync(force_client_reset);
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

    pub(super) async fn reset_corrupted_doc(&mut self) -> Result<(), String> {
        // Do NOT pass `force_client_reset = true` here: on transient `PersistError::Io`
        // Review's local `Y.Doc` may still hold the user's unpersisted edit for `replay()`.
        if self.pending_crdt.is_recovery() {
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

    pub(super) async fn persist_pending(&mut self) -> Result<(), PersistError> {
        let full = self
            .doc
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        if let Err(error) = decode_text_update(&full) {
            return Err(PersistError::Oversized(format!(
                "Полное состояние документа превышает допустимые структурные лимиты восстановления ({error})."
            )));
        }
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
                // Recovery file on disk changed since we loaded/saved it: merge on a scratch
                // `Doc`, validate structural/size/budget limits, and atomically save BEFORE
                // mutating `self.doc` or publishing any delta to attached Review tabs.
                let loaded = self.recovery.read_all().await.map_err(PersistError::Io)?;
                let checked = self.validate_merged_external_recovery(&loaded.updates)?;
                let mut merged_sources = self.recovery_sources.clone();
                for src in loaded.sources {
                    if let Some(existing) =
                        merged_sources.iter_mut().find(|item| item.path == src.path)
                    {
                        existing.digest = src.digest;
                    } else {
                        merged_sources.push(src);
                    }
                }
                match self
                    .recovery
                    .save_checked(checked.merged_full, &merged_sources)
                    .await?
                {
                    SaveOutcome::Saved(saved) => {
                        if let Some(existing) =
                            merged_sources.iter_mut().find(|src| src.path == saved.path)
                        {
                            existing.digest = saved.digest;
                        } else {
                            merged_sources.push(saved);
                        }
                        self.recovery_sources = merged_sources;
                        for bytes in &loaded.updates {
                            let update = decode_text_update(bytes)
                                .map_err(|e| PersistError::Io(e.to_string()))?;
                            self.doc
                                .transact_mut()
                                .apply_update(update)
                                .map_err(|e| PersistError::Io(e.to_string()))?;
                        }
                        if checked.merged_delta_from_doc != [0, 0] {
                            self.publish_update(&checked.merged_delta_from_doc, None);
                        }
                        self.pending_crdt = PendingCrdt::Recovery;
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

    pub(super) async fn quarantine_oversized_recovery(&mut self, reason: &str) {
        let msg = match self
            .recovery
            .quarantine_oversized(&self.recovery_sources)
            .await
        {
            Ok(outcome) => {
                if !outcome.changed_on_disk {
                    self.recovery_sources.clear();
                    self.pending_crdt = PendingCrdt::None;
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
        self.fail_terminal(msg);
    }

    /// Validates an incoming `reviewUpdate` (up to `MAX_MESSAGE_BYTES` for full-state
    /// replays) on a conservative `skip_gc` scratch copy of `self.doc` BEFORE mutating
    /// live state (accounting for live `UndoManager` tombstone retention and server
    /// `stateBudgetBytes + incoming` pre-checks).
    pub(super) fn preview_review_update(
        &self,
        bytes: &[u8],
    ) -> Result<Option<Vec<u8>>, PreviewError> {
        let update = decode_text_update(bytes)
            .map_err(|error| PreviewError::Invalid(format!("Некорректный CRDT-апдейт: {error}")))?;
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
            PreviewError::FatalDesync(format!("Не удалось проверить CRDT-состояние: {error}"))
        })?;
        scratch.transact_mut().apply_update(base).map_err(|error| {
            PreviewError::FatalDesync(format!("Не удалось проверить CRDT-состояние: {error}"))
        })?;
        {
            let mut txn = scratch.transact_mut();
            txn.apply_update(update).map_err(|error| {
                PreviewError::FatalDesync(format!("Не удалось применить CRDT-апдейт: {error}"))
            })?;
            let store = ReadTxn::store(&txn);
            if store.pending_update().is_some() || store.pending_ds().is_some() {
                return Err(PreviewError::MissingDependency(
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
            return Err(PreviewError::FatalDesync(
                "CRDT-апдейт превышает допустимый лимит сервера (8 МиБ); сохраните черновик и перезагрузите вкладку."
                    .into(),
            ));
        }
        if self.server_state_bytes.saturating_add(diff.len()) > MAX_ROOM_STATE_BYTES {
            return Err(PreviewError::FatalDesync(
                "CRDT-апдейт превышает допустимый бюджет комнаты сервера (12 МиБ); сохраните черновик и перезагрузите вкладку."
                    .into(),
            ));
        }
        let resulting_full = txn.encode_state_as_update_v1(&StateVector::default());
        if resulting_full.len() > MAX_MESSAGE_BYTES {
            return Err(PreviewError::FatalDesync(
                "Полное состояние документа превышает допустимый лимит восстановления (12 МиБ); сохраните черновик и перезагрузите вкладку."
                    .into(),
            ));
        }
        if let Err(error) = decode_text_update(&resulting_full) {
            return Err(PreviewError::FatalDesync(format!(
                "Полное состояние документа превышает допустимые структурные лимиты восстановления ({error}); сохраните черновик и перезагрузите вкладку."
            )));
        }
        Ok(Some(diff))
    }

    /// Pre-checks that applying a text range replacement on `self.doc` keeps the outgoing
    /// CRDT diff <= 8 MiB, server room budget <= 12 MiB, and conservative `skip_gc`
    /// recovery state (matching active `UndoManager` retention) <= 12 MiB before mutating.
    pub(super) fn ensure_text_mutation_within_limits(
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
}

pub(super) fn decode_base64_utf8_bounded(value: &Value, limit: usize) -> Result<String, String> {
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

pub(super) fn hash_text(text: &str) -> String {
    hex::encode(Sha256::digest(text))
}

/// Estimates the server's post-persist `stateBudgetBytes` (computed on a GC-enabled `Y.Doc`
/// in `apps/server/src/document-room.mjs:1663`) so repeated confirmed edits with large
/// DeleteSets do not accumulate stale overhead in `Room::server_state_bytes`.
pub(super) fn estimate_gc_state_bytes(doc: &Doc) -> usize {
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
pub(super) fn is_definite_size_limit_close(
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
