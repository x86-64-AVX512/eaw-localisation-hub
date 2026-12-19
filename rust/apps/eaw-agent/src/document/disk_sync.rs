use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use eaw_core::constants::{MAX_CRDT_UPDATE_BYTES, MAX_ROOM_STATE_BYTES};
use eaw_core::merge::wire::{decode_merge_text, encode_merge_text};
use eaw_core::text::{
    compute_single_replace, normalise_line_endings, utf8_byte_offset_to_utf16_index,
    without_utf8_bom,
};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;
use yrs::{GetString, Text, Transact};

use crate::document_disk::MaterialiseError;
use crate::document_recovery::PersistError;
use crate::git::run_git_sync_bounded;
use crate::tracked_fs::MAX_TRACKED_TEXT_BYTES;

use super::crdt_ops::hash_text;
use super::state::{
    CheckoutMatch, DiskMerge, DiskMergeSnapshot, DiskResolution, MAX_MATERIALISE_RETRIES,
    MaterialiseOutcome, PendingMaterialise, PendingProjection, ProjectionPending,
};
use super::{Room, RoomSocket, send, send_json};

impl Room {
    pub(super) async fn reset_disk_baseline(&mut self) -> Result<(), String> {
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

    pub(super) async fn handle_disk_reverted_to_baseline(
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

    pub(super) async fn check_disk(&mut self, socket: &mut RoomSocket) -> Result<bool, String> {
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

    pub(super) async fn trigger_projection_refresh(
        &mut self,
        socket: &mut RoomSocket,
    ) -> Result<(), String> {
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

    pub(super) async fn request_projection(
        &mut self,
        socket: &mut RoomSocket,
    ) -> Result<(), String> {
        self.request_projection_with_bases(socket, true).await
    }

    pub(super) async fn request_projection_with_bases(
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

    pub(super) async fn checkout_matches_room(&self) -> CheckoutMatch {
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

    pub(super) async fn request_disk_merge(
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

    pub(super) async fn receive_disk_merge(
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

    pub(super) async fn retry_materialise(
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

    pub(super) async fn materialise(&mut self, text: String) -> MaterialiseOutcome {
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
pub(super) fn resolve_projection_text(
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
