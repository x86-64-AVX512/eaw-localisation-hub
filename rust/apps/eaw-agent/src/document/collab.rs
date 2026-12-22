use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use eaw_core::merge::localisation_selection_changes;
use eaw_core::protocol::json_safe_nonneg_int;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use yrs::{Assoc, GetString, ReadTxn, Transact};

use super::crdt_ops::hash_text;
use super::protocol::{
    AgentToHub, AgentToReview, ConflictSource, DirectoryUser, DocumentStatusMessage,
    DocumentVariantsMessage, GitStatusPayload, ReviewPresenceEntry, ReviewReservationTarget,
    sanitise_flattened_fields,
};
use super::state::{ClientViewState, DiskSyncState, DocumentRequest};
use super::{Room, RoomSocket, send_hub, send_hub_value};

enum OutboundControl {
    Typed(Box<AgentToHub>),
    Raw(Value),
}

impl OutboundControl {
    fn operation_type(&self) -> &str {
        match self {
            Self::Typed(msg) => msg.operation_type(),
            Self::Raw(val) => val["type"].as_str().unwrap_or(""),
        }
    }
}

impl Room {
    pub(super) async fn handle_control(
        &mut self,
        socket: &mut RoomSocket,
        mut request: DocumentRequest,
    ) -> Result<(), String> {
        let is_read_only_control = matches!(
            request.message["type"].as_str(),
            Some("historyRequest" | "cursor" | "activate" | "deactivate")
        );
        if !self.phase.is_synced()
            || !self.clients.iter().any(|client| {
                client.reply.same_channel(&request.reply)
                    && (is_read_only_control || !client.view.is_desynced())
            })
        {
            if !is_read_only_control && self.is_client_desynced(&request.reply) {
                let message = "Вкладка рассинхронизирована после отклонённой правки; сохраните черновик и перезагрузите вкладку.";
                let request_id = request.message["requestId"]
                    .as_str()
                    .filter(|id| !id.is_empty());
                let response = if let Some(id) = request_id {
                    let is_reservation = request.message["type"] == "reservationUpdate";
                    AgentToReview::action_error(
                        is_reservation,
                        id.to_owned(),
                        request.message["id"].as_str().unwrap_or("").to_owned(),
                        message.to_owned(),
                    )
                } else {
                    AgentToReview::Error {
                        message: message.to_owned(),
                    }
                };
                Self::send_to_reply(&request.reply, &request.path, &response);
            }
            return Ok(());
        }
        let sender_has_synthetic_preview = self.clients.iter().any(|client| {
            client.reply.same_channel(&request.reply) && client.synthetic_preview_base.is_some()
        });
        let is_presence_control = matches!(
            request.message["type"].as_str(),
            Some("activate" | "cursor")
        );
        if is_presence_control && self.is_unseeded_ticket_reader() {
            // Synthetic read-only preview anchors do not belong to the empty live `Doc`.
            return Ok(());
        }
        let is_anchored_mutation = matches!(
            request.message["type"].as_str(),
            Some(
                "commentCreate"
                    | "suggestionCreate"
                    | "suggestionUpdate"
                    | "reservationCreate"
                    | "reservationUpdate"
                    | "reservationDeleteAt"
            )
        );
        if is_anchored_mutation && self.is_unseeded_ticket_reader() {
            let msg = "Тикет ещё не инициализирован; дождитесь синхронизации документа перед созданием комментария или правки.";
            let request_id = request.message["requestId"]
                .as_str()
                .filter(|id| !id.is_empty());
            let response = if let Some(id) = request_id {
                let is_reservation = request.message["type"] == "reservationUpdate";
                AgentToReview::action_error(
                    is_reservation,
                    id.to_owned(),
                    request.message["id"].as_str().unwrap_or("").to_owned(),
                    msg.to_owned(),
                )
            } else {
                AgentToReview::Notice {
                    message: msg.to_owned(),
                }
            };
            Self::send_to_reply(&request.reply, &request.path, &response);
            return Ok(());
        }
        let control: Result<Option<OutboundControl>, String> = (|| {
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
                    let position = json_safe_nonneg_int(&request.message["positionByte"])
                        .and_then(|v| usize::try_from(v).ok())
                        .ok_or("Некорректная позиция курсора.")?;
                    let anchor = match request.message.get("anchorByte") {
                        None => position,
                        Some(v) => json_safe_nonneg_int(v)
                            .and_then(|byte| usize::try_from(byte).ok())
                            .ok_or("Некорректная позиция выделения.")?,
                    };
                    Ok(Some(OutboundControl::Typed(Box::new(
                        AgentToHub::Presence {
                            client_id: self.presence_id.clone(),
                            user: Some(self.hub.options().user.clone()),
                            color: Some(self.hub.options().color.clone()),
                            caret_relative: Some(crate::document_actions::anchor_at(
                                &self.text,
                                &txn,
                                &source,
                                position,
                                Assoc::After,
                            )?),
                            anchor_relative: Some(crate::document_actions::anchor_at(
                                &self.text,
                                &txn,
                                &source,
                                anchor,
                                Assoc::After,
                            )?),
                            offline: None,
                        },
                    ))))
                }
                Some("deactivate") => Ok(Some(OutboundControl::Typed(Box::new(
                    AgentToHub::Presence {
                        client_id: self.presence_id.clone(),
                        user: None,
                        color: None,
                        caret_relative: None,
                        anchor_relative: None,
                        offline: Some(true),
                    },
                )))),
                Some("reservationDeleteAt") => {
                    let caret = json_safe_nonneg_int(&request.message["positionByte"])
                        .and_then(|v| usize::try_from(v).ok())
                        .ok_or("Некорректная позиция курсора.")?;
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
                                .then(|| reservation["id"].as_str().map(str::to_owned))
                                .flatten()
                        })
                        .ok_or("Под курсором нет брони.")?;
                    Ok(Some(OutboundControl::Typed(Box::new(
                        AgentToHub::ReservationDelete { id },
                    ))))
                }
                Some("historyRestore")
                    if !self.phase.is_writable() || !self.hub.can_edit(&self.relative) =>
                {
                    Err("Нет разрешения на восстановление версии.".into())
                }
                _ => crate::document_actions::control(
                    &self.text,
                    &txn,
                    &source,
                    &request.message,
                    &self.hub.options().user,
                    &self.hub.options().color,
                )
                .map(|opt| opt.map(OutboundControl::Raw)),
            }
        })();
        if is_presence_control && sender_has_synthetic_preview && !self.hub.can_edit(&self.relative)
        {
            if control.is_err() {
                // Suppress stale preview-anchored `activate`/`cursor` frames queued just before
                // a live seed reset the reader's `Y.Doc`.
                return Ok(());
            }
            if let Some(client) = self
                .clients
                .iter_mut()
                .find(|client| client.reply.same_channel(&request.reply))
            {
                client.synthetic_preview_base = None;
            }
        }
        let request_id = request.message["requestId"]
            .as_str()
            .filter(|id| !id.is_empty());
        let is_reservation = request.message["type"] == "reservationUpdate";
        let reject = |message: &str| {
            let response = if let Some(id) = request_id {
                AgentToReview::action_error(
                    is_reservation,
                    id.to_owned(),
                    request.message["id"].as_str().unwrap_or("").to_owned(),
                    message.to_owned(),
                )
            } else {
                AgentToReview::Notice {
                    message: message.to_owned(),
                }
            };
            Self::send_to_reply(&request.reply, &request.path, &response);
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
        let operation = output.operation_type();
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
        let sent = match output {
            OutboundControl::Typed(msg) => send_hub(socket, &msg).await,
            OutboundControl::Raw(val) => send_hub_value(socket, val).await,
        };
        if let Err(error) = sent {
            if let Some(id) = request_id {
                self.discussion_requests.remove(id);
            }
            reject(&error);
            return Err(error);
        }
        if request.message["type"] == "personalConflictResolve" {
            if let Some(reg) = self.kind.regular_mut() {
                reg.projection = None;
                let disk_diverged = reg.sync.is_disk_changed();
                let pending_set = reg.sync.take_pending_set();
                reg.sync = DiskSyncState::AwaitingProjection {
                    disk_diverged,
                    pending_set,
                };
            }
            self.pause_ready_clients_for_disk_sync();
            self.update_blocker();
            self.request_projection(socket).await?;
        }
        Ok(())
    }

    fn build_git_status_messages(
        &self,
        git: Option<&GitStatusPayload>,
    ) -> (String, Vec<AgentToReview>) {
        let status = git.map_or("online", GitStatusPayload::ui_status);
        let status_msg = if let Some(git) = git {
            DocumentStatusMessage {
                status: status.to_owned(),
                branch: git.branch.clone(),
                local_head: git.local_head.clone(),
                remote_head: git.remote_head.clone(),
                local_blob: git.local_blob.clone(),
                remote_blob: git.remote_blob.clone(),
                reason: git.reason.clone(),
                message: git.message.clone(),
                changed_files: git.changed_files.clone(),
            }
        } else {
            DocumentStatusMessage {
                status: status.to_owned(),
                ..Default::default()
            }
        };
        let mut messages = vec![
            AgentToReview::DocumentStatus(Box::new(status_msg)),
            AgentToReview::ExternalConflictReset {
                source: ConflictSource::Canonical,
            },
        ];
        if status == "git-conflict"
            && let Some(git) = git
        {
            for item in &git.conflicts {
                messages.push(AgentToReview::ExternalConflict {
                    source: ConflictSource::Canonical,
                    fields: sanitise_flattened_fields(item.clone(), true),
                });
            }
        }
        (status.to_owned(), messages)
    }

    pub(super) fn publish_git_status(&mut self, git: Option<&GitStatusPayload>) {
        let (status, messages) = self.build_git_status_messages(git);
        if !matches!(status.as_str(), "online" | "git-branch-outdated") {
            for client in &mut self.clients {
                client.view.invalidate_ready();
            }
        }
        for msg in &messages {
            self.send_all(msg);
        }
    }

    fn build_presence_snapshot(&self) -> AgentToReview {
        let presences = {
            let txn = self.doc.transact();
            let source = self.text.get_string(&txn);
            let index = crate::document_actions::Utf16ByteIndex::new(&source);
            self.presences
                .iter()
                .filter_map(|(id, item)| {
                    if id == &self.presence_id {
                        return None;
                    }
                    let caret = crate::document_actions::resolve_anchor_str_indexed(
                        &self.text,
                        &txn,
                        &index,
                        &item.caret_relative,
                    )?;
                    let anchor = crate::document_actions::resolve_anchor_str_indexed(
                        &self.text,
                        &txn,
                        &index,
                        &item.anchor_relative,
                    )?;
                    Some(ReviewPresenceEntry {
                        client_id: id.clone(),
                        user: item.user.clone(),
                        user_id: item.user_id.clone(),
                        color: item.color.clone(),
                        position_byte: caret,
                        anchor_byte: anchor,
                        avatar_base64: item.avatar_base64.clone(),
                    })
                })
                .collect()
        };
        AgentToReview::PresenceSnapshot { presences }
    }

    pub(super) fn publish_presence(&mut self) {
        let snapshot = self.build_presence_snapshot();
        self.send_all(&snapshot);
    }

    fn build_reservation_targets(&self, client_path: &Path) -> AgentToReview {
        let self_id = self.hub.identity_id().unwrap_or_default();
        let self_name = self.hub.options().user.as_str();
        let path_str = client_path.to_string_lossy().into_owned();
        let configured: Vec<DirectoryUser> = if !self.directory.is_empty() {
            self.directory.clone()
        } else {
            let mut list = vec![DirectoryUser {
                id: self_id.clone(),
                display_name: self_name.to_owned(),
                color: self.hub.options().color.clone(),
                avatar_base64: String::new(),
            }];
            for presence in self.presences.values() {
                list.push(DirectoryUser {
                    id: presence.user_id.clone(),
                    display_name: presence.user.clone(),
                    color: if presence.color.is_empty() {
                        "#6aa9ff".into()
                    } else {
                        presence.color.clone()
                    },
                    avatar_base64: presence.avatar_base64.clone(),
                });
            }
            list
        };
        let mut seen = std::collections::HashSet::new();
        let mut targets = Vec::new();
        for user in configured {
            let dedup_key = if !user.id.is_empty() {
                user.id.clone()
            } else {
                user.display_name.trim().to_lowercase()
            };
            if dedup_key.is_empty() || !seen.insert(dedup_key) {
                continue;
            }
            let is_self = if !user.id.is_empty() {
                user.id == self_id
            } else {
                user.display_name == self_name
            };
            targets.push(ReviewReservationTarget {
                kind: "reservationTarget",
                path: path_str.clone(),
                id: user.id,
                display_name: user.display_name,
                color: if user.color.is_empty() {
                    "#6aa9ff".into()
                } else {
                    user.color
                },
                avatar_base64: user.avatar_base64,
                is_self,
            });
        }
        AgentToReview::ReservationTargetSnapshot { targets }
    }

    pub(super) fn publish_reservation_targets(&mut self) {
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
            Self::send_to_reply(&reply, &path, &snapshot);
        }
    }

    fn build_variants_message(&self) -> Option<AgentToReview> {
        let reg = self.kind.regular()?;
        let (Some(git), Some(mine)) = (&reg.git_base, &reg.personal) else {
            return None;
        };
        let shared = self.text.get_string(&self.doc.transact());
        let local = reg.baseline.as_deref().unwrap_or(mine);
        let selection = localisation_selection_changes(git, &shared, local);
        Some(AgentToReview::DocumentVariants(Box::new(
            DocumentVariantsMessage {
                shared_base64: STANDARD.encode(&shared),
                git_base64: STANDARD.encode(git),
                mine_base64: STANDARD.encode(mine),
                mine_revision: hash_text(mine),
                local_selection_revision: hash_text(&json!([git, shared, local]).to_string()),
                local_selections: selection.entries,
                local_selection_blocked: if reg.sync.is_disk_changed() {
                    "Сначала согласуйте рабочий файл.".into()
                } else {
                    selection.blocked_reason
                },
                contributors: reg.projection_meta.contributors.clone(),
                conflicts: reg.projection_meta.conflicts.clone(),
                git_conflicts: reg.projection_meta.git_conflicts.clone(),
            },
        )))
    }

    pub(super) fn publish_variants(&mut self) {
        if let Some(msg) = self.build_variants_message() {
            self.send_all(&msg);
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

    pub(super) fn compute_anchor_fingerprint<T: ReadTxn>(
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
            u8::from(self.phase.is_writable()),
            u8::from(self.reservation_updates && self.phase.is_writable())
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

    pub(super) fn build_collaboration_messages(
        &self,
        include_reservations: bool,
        include_comments: bool,
        include_suggestions: bool,
    ) -> (Vec<AgentToReview>, String) {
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
                    // Server anonymisation sets `assigneeId: null` / `createdById: null`;
                    // `apps/review/src/agent-message.ts` requires string `assigneeId`.
                    record["assigneeId"] = json!(item["assigneeId"].as_str().unwrap_or(""));
                    if record.get("createdById").is_some_and(Value::is_null) {
                        record["createdById"] = json!("");
                    }
                    if record.get("revision").is_some_and(Value::is_null)
                        && let Some(obj) = record.as_object_mut()
                    {
                        obj.remove("revision");
                    }
                    record
                })
                .collect();
            output.push(AgentToReview::ReservationSnapshot {
                reservations: records,
                can_update: self.reservation_updates && self.phase.is_writable(),
            });
        }
        let has_discussions = include_comments || include_suggestions;
        if has_discussions {
            output.push(AgentToReview::ReviewBatchStart);
        }
        let can_update_discussions = self.discussion_updates && !self.is_unseeded_ticket_reader();
        for (enabled, items, is_suggestion) in [
            (include_comments, &self.comment_threads, false),
            (include_suggestions, &self.suggestions, true),
        ] {
            if !enabled {
                continue;
            }
            output.push(if is_suggestion {
                AgentToReview::SuggestionReset {
                    can_update: can_update_discussions,
                }
            } else {
                AgentToReview::CommentReset {
                    can_update: can_update_discussions,
                }
            });
            for item in items {
                let mut fields = sanitise_flattened_fields(
                    item.as_object().cloned().unwrap_or_else(Map::new),
                    false,
                );
                let range = self.resolve_anchor_range_indexed(&txn, &index, item);
                let (start, end) = range.unwrap_or_default();
                let messages: Vec<_> = item["messages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|note| note["deleted"] != true)
                    .collect();
                let last = messages.last().copied().unwrap_or(&Value::Null);
                if fields.get("authorId").is_some_and(Value::is_null) {
                    fields.insert("authorId".into(), json!(""));
                }
                if fields.get("decidedById").is_some_and(Value::is_null) {
                    fields.insert("decidedById".into(), json!(""));
                }
                fields.insert("startByte".into(), json!(start));
                fields.insert("endByte".into(), json!(end));
                fields.insert("messageCount".into(), json!(messages.len()));
                fields.insert(
                    "summaryBase64".into(),
                    json!(STANDARD.encode(last["body"].as_str().unwrap_or(""))),
                );
                fields.insert(
                    "summaryAuthor".into(),
                    last["author"]
                        .as_str()
                        .map_or(item["author"].clone(), |author| json!(author)),
                );
                fields.insert(
                    "summaryColor".into(),
                    last["color"]
                        .as_str()
                        .map_or(item["color"].clone(), |color| json!(color)),
                );
                fields.insert(
                    "originalBase64".into(),
                    json!(STANDARD.encode(item["originalText"].as_str().unwrap_or(""))),
                );
                fields.insert(
                    "replacementBase64".into(),
                    json!(STANDARD.encode(item["replacementText"].as_str().unwrap_or(""))),
                );
                fields.insert(
                    "threadBase64".into(),
                    json!(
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
                    ),
                );
                if item["status"] == "open" {
                    if range.is_none() {
                        fields.insert("status".into(), json!("orphaned"));
                    } else if is_suggestion
                        && source.get(start..end) != item["originalText"].as_str()
                    {
                        fields.insert("status".into(), json!("stale"));
                    }
                }
                output.push(if is_suggestion {
                    AgentToReview::Suggestion { fields }
                } else {
                    AgentToReview::CommentThread { fields }
                });
                for message in messages {
                    let mut msg_fields = sanitise_flattened_fields(
                        message.as_object().cloned().unwrap_or_else(Map::new),
                        false,
                    );
                    msg_fields.insert("messageId".into(), message["id"].clone());
                    msg_fields.insert("id".into(), item["id"].clone());
                    msg_fields.insert(
                        "authorId".into(),
                        json!(message["authorId"].as_str().unwrap_or("")),
                    );
                    for opt_key in ["messageId", "editedAt", "revision", "mergeConflict"] {
                        if msg_fields.get(opt_key).is_some_and(Value::is_null) {
                            msg_fields.remove(opt_key);
                        }
                    }
                    msg_fields.insert(
                        "bodyBase64".into(),
                        json!(STANDARD.encode(message["body"].as_str().unwrap_or(""))),
                    );
                    output.push(if is_suggestion {
                        AgentToReview::SuggestionMessage { fields: msg_fields }
                    } else {
                        AgentToReview::CommentMessage { fields: msg_fields }
                    });
                }
            }
        }
        if has_discussions {
            output.push(AgentToReview::ReviewBatchEnd);
        }
        (output, fp)
    }

    pub(super) async fn publish_collaboration_update(
        &mut self,
        reservations: Option<Vec<Value>>,
        comment_threads: Option<Vec<Value>>,
        suggestions: Option<Vec<Value>>,
    ) {
        let has_reservations = if let Some(reservations) = reservations {
            self.reservations = reservations;
            true
        } else {
            false
        };
        let has_comments = if let Some(comments) = comment_threads {
            self.comment_threads = comments;
            true
        } else {
            false
        };
        let has_suggestions = if let Some(suggestions) = suggestions {
            self.suggestions = suggestions;
            true
        } else {
            false
        };
        let (output, full_fp) =
            self.build_collaboration_messages(has_reservations, has_comments, has_suggestions);
        self.anchor_fingerprint = full_fp;
        self.send_batch_all(output).await;
    }

    pub(super) async fn republish_anchored_collaboration(&mut self) {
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
    pub(super) async fn publish_client_view(&mut self, reply: &mpsc::Sender<Value>, path: &Path) {
        let mut batch = Vec::new();
        let (_, git_msgs) = self.build_git_status_messages(self.last_git_status.as_ref());
        batch.extend(git_msgs);

        let (full_b64, always_reset, synthetic_preview_base) = self.encode_client_full_sync();
        let needs_reset = always_reset
            || self
                .clients
                .iter()
                .any(|c| c.reply.same_channel(reply) && c.view.needs_reset());
        batch.push(AgentToReview::DocumentSync {
            document_id: self.id.clone(),
            update_base64: full_b64,
            reset: needs_reset,
        });
        batch.push(AgentToReview::History(self.history.clone()));

        let (collab_msgs, _) = self.build_collaboration_messages(true, true, true);
        batch.extend(collab_msgs);
        batch.push(self.build_presence_snapshot());
        batch.push(self.build_reservation_targets(path));

        if let Some(variants) = self.build_variants_message() {
            batch.push(variants);
        }
        if let Some(resolution) = self
            .kind
            .regular()
            .and_then(|reg| reg.sync.disk_resolution())
        {
            batch.push(AgentToReview::ExternalConflictReset {
                source: ConflictSource::Disk,
            });
            for conflict in &resolution.conflicts {
                batch.push(AgentToReview::ExternalConflict {
                    source: ConflictSource::Disk,
                    fields: conflict.to_external_conflict_map(),
                });
            }
        }
        let can_be_ready = self.can_emit_document_ready();
        if can_be_ready {
            batch.push(AgentToReview::DocumentReady {
                document_id: self.id.clone(),
                workspace: self.workspace.clone(),
            });
        }
        let delivered = Self::send_batch_to_reply(reply, path, &batch).await;
        if delivered {
            if let Some(client) = self
                .clients
                .iter_mut()
                .find(|client| client.reply.same_channel(reply))
            {
                if synthetic_preview_base.is_some() {
                    client.synthetic_preview_base = synthetic_preview_base;
                }
                client.view = if can_be_ready {
                    ClientViewState::Ready
                } else {
                    ClientViewState::Synced
                };
            }
        } else {
            self.hub.disconnect_stalled_client(reply);
            self.clients
                .retain(|client| !client.reply.same_channel(reply));
        }
    }
}
