use std::path::PathBuf;
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use eaw_core::merge::localisation_selection_changes;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use yrs::{Assoc, GetString, ReadTxn, Transact};

use super::crdt_ops::hash_text;
use super::state::{ClientViewState, DiskSyncState, DocumentRequest};
use super::{Room, RoomSocket, send_json};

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
                    json!({
                        "type": if is_reservation { "reservationUpdateResult" } else { "discussionResult" },
                        "path": request.path,
                        "requestId": id,
                        "id": request.message["id"].as_str().unwrap_or(""),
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
                    "path":request.path,"requestId":id,"id":request.message["id"].as_str().unwrap_or(""),"status":"error","message":message})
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
            if let Some(reg) = self.kind.regular_mut() {
                reg.projection = None;
                let disk_diverged = reg.sync.is_disk_changed();
                let pending_set = reg.sync.take_pending_set();
                reg.sync = DiskSyncState::AwaitingProjection {
                    disk_diverged,
                    pending_set,
                };
            }
            self.update_blocker();
            self.request_projection(socket).await?;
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

    pub(super) fn publish_git_status(&mut self, git: &Value) {
        let (status, messages) = self.build_git_status_messages(git);
        if !matches!(status.as_str(), "online" | "git-branch-outdated") {
            for client in &mut self.clients {
                client.view.invalidate_ready();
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

    pub(super) fn publish_presence(&mut self) {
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
            let _ = reply.try_send(snapshot);
        }
    }

    fn build_variants_message(&self) -> Option<Value> {
        let reg = self.kind.regular()?;
        let (Some(git), Some(mine)) = (&reg.git_base, &reg.personal) else {
            return None;
        };
        let shared = self.text.get_string(&self.doc.transact());
        let local = reg.baseline.as_deref().unwrap_or(mine);
        let selection = localisation_selection_changes(git, &shared, local);
        Some(json!({
            "type":"documentVariants","sharedBase64":STANDARD.encode(&shared),
            "gitBase64":STANDARD.encode(git),"mineBase64":STANDARD.encode(mine),
            "mineRevision":hash_text(mine),
            "localSelectionRevision":hash_text(&json!([git,shared,local]).to_string()),
            "localSelections":selection.entries,
            "localSelectionBlocked":if reg.sync.is_disk_changed() { "Сначала согласуйте рабочий файл." } else { &selection.blocked_reason },
            "contributors":reg.projection_meta["contributors"].as_array().cloned().unwrap_or_default(),
            "conflicts":reg.projection_meta["conflicts"].as_array().cloned().unwrap_or_default(),
            "gitConflicts":reg.projection_meta["gitConflicts"].as_array().cloned().unwrap_or_default(),
        }))
    }

    pub(super) fn publish_variants(&mut self) {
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
                    "canUpdate":self.reservation_updates && self.phase.is_writable()}));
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

    pub(super) async fn publish_collaboration(&mut self, message: &Value) {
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
    pub(super) async fn publish_client_view(
        &mut self,
        reply: &mpsc::Sender<Value>,
        path: &PathBuf,
    ) {
        let mut batch = Vec::new();
        let (_, git_msgs) = self.build_git_status_messages(&self.last_git_status);
        batch.extend(git_msgs);

        let (full_b64, always_reset) = self.encode_client_full_sync();
        let needs_reset = always_reset
            || self
                .clients
                .iter()
                .any(|c| c.reply.same_channel(reply) && c.view.needs_reset());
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
        if let Some(resolution) = self
            .kind
            .regular()
            .and_then(|reg| reg.sync.disk_resolution())
        {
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
