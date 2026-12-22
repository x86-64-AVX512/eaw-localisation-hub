use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use eaw_core::constants::{MAX_CRDT_UPDATE_BYTES, MAX_ROOM_STATE_BYTES};
use eaw_core::merge::wire::{decode_merge_text, encode_merge_text};
use eaw_core::text::{
    compute_single_replace, normalise_line_endings, utf8_byte_offset_to_utf16_index,
    without_utf8_bom,
};
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;
use yrs::{GetString, Text, Transact};

use crate::document_disk::MaterialiseError;
use crate::document_recovery::PersistError;
use crate::git::run_git_sync_bounded;
use crate::tracked_fs::MAX_TRACKED_TEXT_BYTES;

use super::crdt_ops::hash_text;
use super::protocol::{
    AgentToHub, AgentToReview, ConflictSource, DiskMergeCheckPatches, DiskMergeResultPayload,
    PersonalProjectionPayload, ProjectionBaseSource, ProjectionPatch, TicketFileSnapshot,
    parse_typed_value,
};
use super::state::{
    CheckoutMatch, DiskMerge, DiskMergeSnapshot, DiskResolution, DiskSyncState,
    MAX_MATERIALISE_RETRIES, MaterialiseOutcome, PendingCrdt, PendingMaterialise,
    PendingProjection, ProjectionPending, RoomKind,
};
use super::{Room, RoomSocket, send, send_hub};

impl Room {
    pub(super) async fn reset_disk_baseline(&mut self) -> Result<(), String> {
        if self.kind.is_ticket() {
            let ticket = self
                .id
                .split_once(':')
                .and_then(|(namespace, _)| namespace.strip_prefix("ticket-"))
                .ok_or("Некорректный идентификатор тикетного документа.")?;
            let raw_snapshot = self.hub.ticket_file(ticket, &self.relative).await?;
            let snapshot: TicketFileSnapshot = parse_typed_value(raw_snapshot)?;
            if let Some(t) = self.kind.ticket_mut() {
                t.writable = snapshot.is_writable();
                t.initialised = snapshot.ticket_initialised;
                t.baseline = snapshot.text.as_deref().map(normalise_line_endings);
                t.git_base = snapshot.git_base.as_deref().map(normalise_line_endings);
            }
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
        let Some(reg) = self.kind.regular_mut() else {
            return Ok(());
        };
        let actual_read = reg.disk.read().await;
        let saved = reg.disk.saved_base().await;
        match (&actual_read, saved) {
            (Ok(actual), Some(saved))
                if (saved.head.is_none()
                    || saved.head.as_deref().is_some_and(|h| h != self.head))
                    && git.as_deref() == Some(actual.as_str()) =>
            {
                // Checkout moved to a newer HEAD (or migrated from a legacy JS merge-base
                // without `head`) and the working-tree file cleanly matches current Git HEAD:
                // discard the stale merge-base from the previous commit.
                reg.saved_base = false;
                reg.baseline = git.clone();
            }
            (_, Some(saved)) => {
                reg.saved_base = true;
                reg.baseline = Some(saved.text);
            }
            (Ok(actual), None) => {
                reg.saved_base = false;
                reg.baseline = git.clone().filter(|base| base == actual);
            }
            (Err(_), None) => {
                // Transient disk read error (e.g. exclusive lock on Windows): keep `git`
                // as provisional baseline rather than falsely marking `disk_diverged = true`.
                reg.saved_base = false;
                reg.baseline = git.clone();
            }
        }
        reg.git_base = git;
        reg.git_mode = reg.disk.git_mode().await;
        let diverged = match &actual_read {
            Ok(actual) => reg.baseline.as_deref() != Some(actual.as_str()),
            Err(_) => false,
        };
        match &mut reg.sync {
            DiskSyncState::AwaitingProjection { disk_diverged, .. } => {
                *disk_diverged = diverged;
            }
            _ if diverged => {
                reg.sync = DiskSyncState::external_conflict(false);
            }
            _ => {
                reg.sync = DiskSyncState::Ready;
            }
        }
        Ok(())
    }

    pub(super) async fn handle_disk_reverted_to_baseline(
        &mut self,
        socket: &mut RoomSocket,
    ) -> Result<(), String> {
        let Some(reg) = self.kind.regular_mut() else {
            return Ok(());
        };
        let needs_projection = match &mut reg.sync {
            DiskSyncState::AwaitingProjection {
                disk_diverged,
                pending_set,
            } => {
                *disk_diverged = false;
                pending_set.is_none()
            }
            DiskSyncState::ExternalConflict {
                awaiting_projection,
                ..
            } => {
                let awaiting = *awaiting_projection;
                reg.sync = if awaiting {
                    DiskSyncState::AwaitingProjection {
                        disk_diverged: false,
                        pending_set: None,
                    }
                } else {
                    DiskSyncState::Ready
                };
                awaiting
            }
            DiskSyncState::Ready | DiskSyncState::PendingMaterialise(_) => false,
        };
        self.send_all(&AgentToReview::ExternalConflictReset {
            source: ConflictSource::Disk,
        });
        self.update_blocker();
        if needs_projection {
            self.request_projection(socket).await?;
        } else if self.kind.is_disk_ready() {
            self.publish_document();
        }
        Ok(())
    }

    pub(super) async fn check_disk(&mut self, socket: &mut RoomSocket) -> Result<bool, String> {
        if !self.hub.can_edit(&self.relative) {
            return Ok(false);
        }
        let Some(reg) = self.kind.regular_mut() else {
            return Ok(false);
        };
        let disk = match reg.disk.read().await {
            Ok(disk) => disk,
            Err(_) => {
                // Transient read failure (e.g. exclusive file lock on Windows) is NOT
                // a confirmed external edit: preserve pending materialisation / merge
                // state and ask the caller to reschedule check_disk() regardless of disk_changed.
                if let DiskSyncState::ExternalConflict {
                    in_flight: None,
                    retry_at,
                    ..
                } = &mut reg.sync
                    && retry_at.is_none()
                    && !self.pending_crdt.is_recovery()
                {
                    *retry_at = Some(tokio::time::Instant::now() + self.hub.disk_merge_timeout());
                }
                return Ok(true);
            }
        };
        let changed = reg.baseline.as_deref() != Some(disk.as_str());
        let was_disk_changed = reg.sync.is_disk_changed();
        let external_changed = reg
            .sync
            .disk_resolution()
            .is_some_and(|resolution| resolution.snapshot.external != disk);
        if external_changed {
            let awaiting = matches!(
                reg.sync,
                DiskSyncState::ExternalConflict {
                    awaiting_projection: true,
                    ..
                }
            );
            reg.sync = DiskSyncState::external_conflict(awaiting);
            self.send_all(&AgentToReview::ExternalConflictReset {
                source: ConflictSource::Disk,
            });
        }
        if !changed && was_disk_changed {
            self.handle_disk_reverted_to_baseline(socket).await?;
            return Ok(false);
        }
        if changed && !was_disk_changed {
            if let Some(reg) = self.kind.regular_mut() {
                reg.sync.mark_external_disk_change();
            }
            self.send_all(&AgentToReview::Notice {
                message: "Файл изменён вне Review. Автоматическая запись приостановлена.".into(),
            });
        } else if changed && let Some(reg) = self.kind.regular_mut() {
            reg.sync.mark_external_disk_change();
        }
        if changed {
            self.pause_ready_clients_for_disk_sync();
        }
        self.update_blocker();
        if !changed {
            if self.kind.is_disk_ready() {
                self.publish_document();
            }
        } else if let Some(reg) = self.kind.regular()
            && reg.sync.disk_resolution().is_none()
            && reg.sync.pending_set().is_none()
        {
            self.request_disk_merge(socket, disk).await?;
        }
        Ok(false)
    }

    pub(super) async fn trigger_projection_refresh(
        &mut self,
        socket: &mut RoomSocket,
    ) -> Result<(), String> {
        if !self.phase.is_writable() {
            return Ok(());
        }
        let Some(reg) = self.kind.regular_mut() else {
            return Ok(());
        };
        // Any newer projection trigger supersedes delayed materialisation of an older projection.
        reg.projection_generation = reg.projection_generation.wrapping_add(1);
        if reg.sync.is_pending_materialise() {
            reg.sync = DiskSyncState::AwaitingProjection {
                disk_diverged: false,
                pending_set: None,
            };
        }
        if self.pending_crdt.is_recovery()
            || reg
                .sync
                .pending_set()
                .is_some_and(|pending| !pending.verified_needed_on_reconnect)
            || reg.projection.is_some()
        {
            reg.projection_rerun = true;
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
        if !self.phase.is_writable() || !self.pending_crdt.is_none() {
            return Ok(());
        }
        let shared = self.text.get_string(&self.doc.transact());
        let Some(reg) = self.kind.regular_mut() else {
            return Ok(());
        };
        if reg
            .sync
            .pending_set()
            .is_some_and(|pending| !pending.verified_needed_on_reconnect)
            || reg.projection.is_some()
        {
            return Ok(());
        }
        reg.projection_generation = reg.projection_generation.wrapping_add(1);
        if reg.sync.is_pending_materialise() {
            reg.sync = DiskSyncState::AwaitingProjection {
                disk_diverged: false,
                pending_set: None,
            };
        }
        let id = Uuid::new_v4().to_string();
        let personal_base = if use_cached_bases && !reg.sync.is_awaiting_projection() {
            reg.personal_raw.clone()
        } else {
            None
        };
        let (shared_base, git_base) = if use_cached_bases && personal_base.is_none() {
            let shared_rev = hash_text(&shared);
            let git_pair = reg.git_base.as_ref().map(|g| (g.clone(), hash_text(g)));
            (Some((shared, shared_rev)), git_pair)
        } else {
            (None, None)
        };
        let req = AgentToHub::PersonalProjectionGet {
            request_id: id.clone(),
            base_revision: Some(
                personal_base
                    .as_ref()
                    .map(|(_, rev)| rev.clone())
                    .unwrap_or_default(),
            ),
            shared_revision: shared_base.as_ref().map(|(_, rev)| rev.clone()),
            git_base_revision: git_base.as_ref().map(|(_, rev)| rev.clone()),
            subject_author_id: None,
            author: self.hub.options().user.clone(),
            color: self.hub.options().color.clone(),
        };
        reg.projection = Some(ProjectionPending {
            id,
            deadline: tokio::time::Instant::now() + self.hub.projection_timeout(),
            shared_base,
            git_base,
            personal_base,
        });
        send_hub(socket, &req).await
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
        if self.kind.is_ticket() {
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
        if !self.phase.is_writable()
            || self.pending_crdt.is_recovery()
            || !self.hub.can_edit(&self.relative)
        {
            return Ok(());
        }
        let shared = self.text.get_string(&self.doc.transact());
        let (request, reset_conflicts) = {
            let Some(reg) = self.kind.regular_mut() else {
                return Ok(());
            };
            if reg.sync.pending_set().is_some()
                || reg.sync.disk_merge().is_some()
                || !reg.projection_meta.git_conflicts.is_empty()
            {
                return Ok(());
            }
            let effective = if reg.git_mode {
                reg.git_base.clone()
            } else {
                reg.personal.clone()
            };
            let Some(personal) = effective else {
                return Ok(());
            };
            let initial_unknown = reg.baseline.is_none();
            let base = reg.baseline.as_deref().unwrap_or(&shared).to_owned();
            let snapshot = DiskMergeSnapshot {
                base,
                shared,
                personal,
                external,
                initial_unknown,
            };
            reg.sync.enter_external_conflict();
            let DiskSyncState::ExternalConflict {
                in_flight,
                retry_at,
                retries,
                resolution,
                ..
            } = &mut reg.sync
            else {
                unreachable!("entered ExternalConflict above");
            };
            let mut reset_conflicts = false;
            if resolution
                .as_ref()
                .is_some_and(|res| res.snapshot != snapshot)
            {
                *resolution = None;
                *retries = 0;
                reset_conflicts = true;
            }
            let encode =
                |text| encode_merge_text(&snapshot.shared, text).map_err(|error| error.to_string());
            let id = Uuid::new_v4().to_string();
            let request = AgentToHub::DiskMergeCheck {
                request_id: id.clone(),
                shared_hash: hash_text(&snapshot.shared),
                text_patches: DiskMergeCheckPatches {
                    base_text: encode(&snapshot.base)?,
                    external_text: encode(&snapshot.external)?,
                    personal_text: encode(&snapshot.personal)?,
                },
                initial_unknown: snapshot.initial_unknown,
                resolution_revision: resolution
                    .as_ref()
                    .map(|state| state.revision.clone())
                    .unwrap_or_default(),
                resolutions: resolution
                    .as_ref()
                    .map(|state| state.choices.clone())
                    .unwrap_or_default(),
            };
            *retry_at = None;
            *in_flight = Some(Box::new(DiskMerge {
                id,
                snapshot,
                server_personal: reg.personal.clone(),
                deadline: tokio::time::Instant::now() + self.hub.disk_merge_timeout(),
            }));
            (request, reset_conflicts)
        };
        if reset_conflicts {
            self.send_all(&AgentToReview::ExternalConflictReset {
                source: ConflictSource::Disk,
            });
        }
        send_hub(socket, &request).await
    }

    pub(super) async fn receive_disk_merge(
        &mut self,
        socket: &mut RoomSocket,
        message: DiskMergeResultPayload,
    ) -> Result<(), String> {
        let merge = {
            let Some(reg) = self.kind.regular_mut() else {
                return Ok(());
            };
            let DiskSyncState::ExternalConflict {
                in_flight, retries, ..
            } = &mut reg.sync
            else {
                return Ok(());
            };
            let Some(merge) = in_flight.take() else {
                return Ok(());
            };
            *retries = 0;
            merge
        };
        let current = self.text.get_string(&self.doc.transact());
        let (personal_matches, actual_disk) = {
            let Some(reg) = self.kind.regular() else {
                return Ok(());
            };
            let effective = if reg.git_mode {
                &reg.git_base
            } else {
                &reg.personal
            };
            (
                effective.as_ref() == Some(&merge.snapshot.personal),
                reg.disk.read().await?,
            )
        };
        if message.stale
            || message.shared_hash != hash_text(&current)
            || merge.snapshot.shared != current
            || !personal_matches
            || actual_disk != merge.snapshot.external
        {
            if let Some(reg) = self.kind.regular_mut()
                && let DiskSyncState::ExternalConflict { resolution, .. } = &mut reg.sync
            {
                *resolution = None;
            }
            self.send_all(&AgentToReview::ExternalConflictReset {
                source: ConflictSource::Disk,
            });
            return Ok(());
        }
        if !message.error.is_empty() {
            self.send_all(&AgentToReview::Notice {
                message: message.error,
            });
            return Ok(());
        }
        let conflicts = message.conflicts;
        self.send_all(&AgentToReview::ExternalConflictReset {
            source: ConflictSource::Disk,
        });
        if !conflicts.is_empty() {
            for conflict in &conflicts {
                self.send_all(&AgentToReview::ExternalConflict {
                    source: ConflictSource::Disk,
                    fields: conflict.to_external_conflict_map(),
                });
            }
            let next_revision = message.merge_revision;
            if let Some(reg) = self.kind.regular_mut()
                && let DiskSyncState::ExternalConflict { resolution, .. } = &mut reg.sync
            {
                let preserved_choices = resolution
                    .as_ref()
                    .filter(|prev| {
                        prev.revision == next_revision && prev.snapshot == merge.snapshot
                    })
                    .map(|prev| prev.choices.clone())
                    .unwrap_or_default();
                *resolution = Some(Box::new(DiskResolution {
                    revision: next_revision,
                    snapshot: merge.snapshot,
                    conflicts,
                    choices: preserved_choices,
                }));
            }
            return Ok(());
        }
        let patches = message
            .text_patches
            .ok_or("Сервер не передал патчи сверки файла.")?;
        let shared_patch = patches
            .shared_text
            .ok_or("Сервер не передал патч общего текста сверки.")?;
        let personal_patch = patches
            .personal_text
            .ok_or("Сервер не передал патч персональной проекции сверки.")?;
        let shared = decode_merge_text(&merge.snapshot.shared, &shared_patch)
            .map_err(|error| error.to_string())?;
        let personal = decode_merge_text(&merge.snapshot.shared, &personal_patch)
            .map_err(|error| error.to_string())?;
        let Some(permit) = self.hub.checkout_gate().document_write().await else {
            return Ok(());
        };
        if !self.phase.is_writable() || !self.hub.can_edit(&self.relative) {
            return Ok(());
        }
        match self.checkout_matches_room().await {
            CheckoutMatch::Current => {}
            CheckoutMatch::Changed => {
                if !self.hub.checkout_gate().is_closing()
                    && self.hub.revision() == self.revision
                    && self.hub.workspace() == self.workspace
                    && let Some(reg) = self.kind.regular_mut()
                    && let DiskSyncState::ExternalConflict { retry_at, .. } = &mut reg.sync
                {
                    *retry_at = Some(tokio::time::Instant::now() + self.hub.disk_merge_timeout());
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
        let (actual_disk, personal_still_matches, baseline_matches_disk) = {
            let Some(reg) = self.kind.regular() else {
                return Ok(());
            };
            let disk = reg.disk.read().await?;
            let effective = if reg.git_mode {
                &reg.git_base
            } else {
                &reg.personal
            };
            let matches_personal = effective.as_ref() == Some(&merge.snapshot.personal);
            let matches_base = reg.baseline.as_deref() == Some(disk.as_str());
            (disk, matches_personal, matches_base)
        };
        let current_shared = self.text.get_string(&self.doc.transact());
        if actual_disk != merge.snapshot.external
            || current_shared != merge.snapshot.shared
            || !personal_still_matches
        {
            drop(permit);
            if !baseline_matches_disk {
                if let Some(reg) = self.kind.regular_mut() {
                    let awaiting = matches!(
                        reg.sync,
                        DiskSyncState::ExternalConflict {
                            awaiting_projection: true,
                            ..
                        }
                    );
                    reg.sync = DiskSyncState::ExternalConflict {
                        in_flight: None,
                        retry_at: Some(
                            tokio::time::Instant::now() + self.hub.materialise_retry_delay(),
                        ),
                        retries: 0,
                        resolution: None,
                        awaiting_projection: awaiting,
                    };
                }
                self.send_all(&AgentToReview::ExternalConflictReset {
                    source: ConflictSource::Disk,
                });
                self.pause_ready_clients_for_disk_sync();
                self.update_blocker();
            } else {
                self.handle_disk_reverted_to_baseline(socket).await?;
            }
            return Ok(());
        }
        let clear_resolution = |kind: &mut RoomKind| {
            if let Some(reg) = kind.regular_mut()
                && let DiskSyncState::ExternalConflict { resolution, .. } = &mut reg.sync
            {
                *resolution = None;
            }
        };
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
                clear_resolution(&mut self.kind);
                self.send_all(&AgentToReview::Error { message: msg });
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
                clear_resolution(&mut self.kind);
                return Err(
                    "Результат слияния превышает допустимый лимит CRDT сервера (8/12 МиБ).".into(),
                );
            }
            match self.persist_pending().await {
                Ok(()) => {}
                Err(PersistError::Oversized(msg)) => {
                    self.doc_corrupted = true;
                    drop(permit);
                    clear_resolution(&mut self.kind);
                    return Err(msg);
                }
                Err(PersistError::MergedNeedResync(msg)) => {
                    self.hub.edit_started(&permit);
                    drop(permit);
                    clear_resolution(&mut self.kind);
                    return Err(msg);
                }
                Err(PersistError::Io(error)) => {
                    self.doc_corrupted = true;
                    drop(permit);
                    clear_resolution(&mut self.kind);
                    return Err(error);
                }
            }
            self.hub.edit_started(&permit);
            self.pending_crdt = PendingCrdt::Recovery;
            self.server_state_bytes = self.server_state_bytes.saturating_add(bytes.len());
            self.update_blocker();
            Some(bytes)
        } else {
            None
        };
        drop(permit);
        // Record PendingProjection and transition to AwaitingProjection BEFORE the first
        // network send so a transport failure between the binary CRDT update and
        // personal-projection-set still preserves and recovers the user's chosen projection.
        if let Some(reg) = self.kind.regular_mut() {
            reg.projection = None;
            reg.sync = DiskSyncState::AwaitingProjection {
                disk_diverged: true,
                pending_set: Some(PendingProjection {
                    target_text: personal.clone(),
                    expected_personal: merge.server_personal,
                    expected_shared: shared,
                    expected_disk: Some(merge.snapshot.external),
                    workspace: self.workspace.clone(),
                    head: self.head.clone(),
                    from_disk_merge: true,
                    sent_on_current_socket: true,
                    verified_needed_on_reconnect: false,
                }),
            };
        }
        self.pause_ready_clients_for_disk_sync();
        self.update_blocker();
        if let Some(update) = update {
            self.publish_update(&update, None);
            send(socket, Message::Binary(update.into())).await?;
            self.republish_anchored_collaboration().await;
        }
        send_hub(
            socket,
            &AgentToHub::PersonalProjectionSet {
                text: personal,
                author: self.hub.options().user.clone(),
                color: self.hub.options().color.clone(),
            },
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
        if !self.phase.is_writable() || self.pending_crdt.is_recovery() {
            // `take_pending_materialise()` transitioned to `AwaitingProjection`; refresh
            // blocker so e.g. `file-outdated` immediately clears `dirty` while ensuring
            // projection is re-fetched once writable returns.
            self.update_blocker();
            return Ok(());
        }
        let disk_read = {
            let Some(reg) = self.kind.regular() else {
                return Ok(());
            };
            if reg.projection.is_some()
                || reg.projection_rerun
                || pending.generation != reg.projection_generation
            {
                self.update_blocker();
                return Ok(());
            }
            reg.disk.read().await
        };
        let Ok(disk) = disk_read else {
            let next_attempts = pending
                .attempts
                .saturating_add(1)
                .min(MAX_MATERIALISE_RETRIES);
            let delay = self.materialise_retry_delay_for(next_attempts);
            if let Some(reg) = self.kind.regular_mut() {
                reg.sync = DiskSyncState::PendingMaterialise(PendingMaterialise {
                    text: pending.text,
                    retry_at: tokio::time::Instant::now() + delay,
                    attempts: next_attempts,
                    generation: pending.generation,
                });
            }
            self.update_blocker();
            return Ok(());
        };
        let matches_baseline = self
            .kind
            .regular()
            .is_some_and(|reg| reg.baseline.as_deref() == Some(disk.as_str()));
        if !matches_baseline {
            if let Some(reg) = self.kind.regular_mut() {
                // Unmaterialised projection never landed: preserve `awaiting_projection = true`.
                reg.sync.mark_external_disk_change();
            }
            self.pause_ready_clients_for_disk_sync();
            self.update_blocker();
            self.request_disk_merge(socket, disk).await?;
            return Ok(());
        }
        if self
            .materialise_with_attempt(pending.text, pending.attempts, pending.generation)
            .await
            == MaterialiseOutcome::ExternalChange
        {
            let latest_disk = match self.kind.regular() {
                Some(reg) => reg.disk.read().await.ok(),
                None => None,
            };
            if let Some(latest_disk) = latest_disk {
                self.request_disk_merge(socket, latest_disk).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn materialise(&mut self, text: String) -> MaterialiseOutcome {
        let Some(generation) = self.kind.regular().map(|reg| reg.projection_generation) else {
            return MaterialiseOutcome::Skipped;
        };
        self.materialise_with_attempt(text, 0, generation).await
    }

    async fn materialise_with_attempt(
        &mut self,
        text: String,
        attempts: u8,
        generation: u64,
    ) -> MaterialiseOutcome {
        if !self.phase.is_writable() || self.pending_crdt.is_recovery() {
            return MaterialiseOutcome::Skipped;
        }
        if !self.hub.can_edit(&self.relative) {
            if let Some(reg) = self.kind.regular_mut() {
                reg.sync = DiskSyncState::Ready;
            }
            self.publish_document();
            self.update_blocker();
            return MaterialiseOutcome::Skipped;
        }
        let Some((disk, expected)) = self
            .kind
            .regular()
            .and_then(|reg| Some((reg.disk.clone(), reg.baseline.clone()?)))
        else {
            return MaterialiseOutcome::Skipped;
        };
        let text = normalise_line_endings(without_utf8_bom(&text));
        let hub = self.hub.clone();
        let revision = self.revision;
        let head = self.head.clone();
        let workspace = self.workspace.clone();
        let relative = self.relative.clone();
        let outcome = match disk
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
                if let Some(reg) = self.kind.regular_mut() {
                    // The target projection did not land on disk: require fresh projection
                    // if the external edit is later reverted back to baseline.
                    reg.sync = DiskSyncState::external_conflict(true);
                }
                self.pause_ready_clients_for_disk_sync();
                self.send_all(&AgentToReview::Error { message: error });
                MaterialiseOutcome::ExternalChange
            }
            Err(MaterialiseError::Other(error)) => {
                // Keep disk_changed false when the file itself did not diverge so a
                // transient I/O/lock failure can retry materialisation (fast retries
                // followed by bounded slower backoff) until the lock clears.
                if attempts == 0 || attempts + 1 == MAX_MATERIALISE_RETRIES {
                    self.send_all(&AgentToReview::Error { message: error });
                }
                let next_attempts = attempts.saturating_add(1).min(MAX_MATERIALISE_RETRIES);
                let delay = self.materialise_retry_delay_for(next_attempts);
                if let Some(reg) = self.kind.regular_mut() {
                    reg.sync = DiskSyncState::PendingMaterialise(PendingMaterialise {
                        text,
                        retry_at: tokio::time::Instant::now() + delay,
                        attempts: next_attempts,
                        generation,
                    });
                }
                self.publish_variants();
                MaterialiseOutcome::Deferred
            }
            Ok(()) => {
                if let Some(reg) = self.kind.regular_mut() {
                    reg.baseline = Some(text);
                    reg.saved_base = true;
                    reg.sync = DiskSyncState::Ready;
                }
                self.publish_variants();
                self.publish_document();
                MaterialiseOutcome::Written
            }
        };
        self.update_blocker();
        outcome
    }
}

fn apply_projection_patch(base: &str, patch: &ProjectionPatch) -> Result<String, String> {
    let pos = patch.position_byte;
    let del = patch.delete_bytes;
    let end = pos
        .checked_add(del)
        .ok_or("Смещение патча проекции выходит за пределы строки.")?;
    let prefix = base
        .get(..pos)
        .ok_or("Смещение патча проекции не попадает на границу UTF-8.")?;
    let suffix = base
        .get(end..)
        .ok_or("Конец патча проекции не попадает на границу UTF-8.")?;
    let insert_bytes = STANDARD
        .decode(&patch.insert_base64)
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
    message: &PersonalProjectionPayload,
    proj: &ProjectionPending,
) -> Result<Option<String>, String> {
    let expected_rev = (!message.revision.is_empty()).then_some(message.revision.as_str());
    let base_rev = message.base_revision.as_str();
    let source = message.same_as.or(message.base_source);
    let patch = message.patch.as_ref();
    if let Some(source) = source {
        let base_pair = match source {
            ProjectionBaseSource::Shared => proj.shared_base.as_ref(),
            ProjectionBaseSource::Git => proj.git_base.as_ref(),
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
    let encoded = message
        .text_base64
        .as_deref()
        .ok_or("Сервер не передал текст персональной проекции.")?;
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|error| error.to_string())?;
    let text = String::from_utf8(bytes).map_err(|error| error.to_string())?;
    Ok(Some(text))
}
