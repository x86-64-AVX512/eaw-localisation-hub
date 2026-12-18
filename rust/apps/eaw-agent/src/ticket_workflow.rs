use std::collections::HashMap;

use axum::http::Method;
use base64::{Engine, engine::general_purpose::STANDARD};
use eaw_core::constants::is_tracked_relative_path;
use eaw_core::localisation::records::read_localisation_line;
use eaw_core::merge::merge_localisation_three_way;
use eaw_core::text::without_utf8_bom;
use indexmap::IndexMap;
use serde_json::{Value, json};

use crate::agent_hub::AgentHub;
use crate::cli_api::is_cli_uuid;
use crate::git::context::current_git_commit_async;
use crate::review_server::ReviewHubBackend;
use crate::tracked_fs::{MAX_TRACKED_TEXT_BYTES, read_tracked_bytes_bounded};

pub(crate) async fn execute(
    hub: &AgentHub,
    action: &str,
    id: &str,
    requested_file: Option<&str>,
) -> Result<Value, String> {
    if !is_cli_uuid(id) {
        return Err("Некорректный идентификатор тикета.".into());
    }
    let revision = hub.revision();
    let route = format!("/api/tickets/{id}");
    if action == "diff" && requested_file.is_none_or(str::is_empty) {
        let payload = hub
            .request_for_revision(revision, &route, Method::GET, None)
            .await?;
        let ticket = &payload["ticket"];
        let paths = ticket["files"]
            .as_array()
            .ok_or("Некорректный список файлов тикета.")?;
        let files: Vec<_> = paths.iter().map(|path| json!({"path":path})).collect();
        return Ok(json!({"ticket":ticket, "files":files}));
    }
    let query = if let Some(file) = requested_file.filter(|file| !file.is_empty()) {
        if !is_tracked_relative_path(file) {
            return Err("Некорректный путь файла тикета.".into());
        }
        format!(
            "?{}",
            url::form_urlencoded::Serializer::new(String::new())
                .append_pair("file", file)
                .finish()
        )
    } else {
        String::new()
    };
    let writes = matches!(action, "apply" | "rebase");
    let actor_roles = if writes {
        let roles = hub
            .actor_roles()
            .ok_or("Требуется подтверждённая сессия Hub.")?;
        if action == "apply" && !eaw_core::permissions::can_decide_suggestions(Some(&roles)) {
            return Err("Для применения тикета требуется роль переводчика.".into());
        }
        Some(roles)
    } else {
        None
    };
    let permit = if writes {
        Some(
            hub.checkout_gate()
                .batch_write()
                .await
                .ok_or("Desktop Agent останавливается.")?,
        )
    } else {
        None
    };
    if hub.revision() != revision || hub.review_access_denied() {
        return Err("Сессия Hub изменилась.".into());
    }
    let snapshot = hub
        .request_for_revision(
            revision,
            &format!("{route}/snapshot{query}"),
            Method::GET,
            None,
        )
        .await?;
    let ticket = &snapshot["ticket"];
    let files = snapshot["files"]
        .as_array()
        .ok_or("Некорректный снимок тикета.")?;
    let base_commit = ticket["baseCommit"]
        .as_str()
        .ok_or("Не указан базовый коммит тикета.")?;
    let workspace = hub.workspace();
    if writes && (ticket["baseBranch"] != workspace || !hub.workspace_ready()) {
        return Err("Тикет относится к другой рабочей ветке.".into());
    }
    let mut output = Vec::new();
    let mut conflicts = Vec::new();
    let mut totals = [0usize; 3];
    let head = if writes {
        Some(current_git_commit_async(&hub.options().repo).await?)
    } else {
        None
    };
    let mut applied_paths = Vec::new();
    for file in files {
        let relative = file["path"]
            .as_str()
            .filter(|path| is_tracked_relative_path(path))
            .ok_or("Некорректный путь файла тикета.")?;
        if action == "rebase"
            && let Some(roles) = actor_roles.as_deref()
        {
            eaw_core::permissions::require_document_edit(Some(roles), relative)
                .map_err(|err| err.to_string())?;
        }
        applied_paths.push(relative.to_owned());
        let base = hub.git_text(base_commit, relative).await?;
        let proposed = snapshot_text(file, "ticketInitialised", "ticketTextBase64", &base)?;
        match action {
            "summary" => {
                let (added, removed, keys) = changed_lines(&base, &proposed);
                let changed = base != proposed;
                totals[0] += added;
                totals[1] += removed;
                totals[2] += usize::from(changed);
                output.push(json!({"path":relative,"added":added,"removed":removed,"changedKeys":keys,"changed":changed}));
            }
            "diff" => output.push(json!({
                "path":relative,"baseTextBase64":STANDARD.encode(&base),
                "ticketTextBase64":STANDARD.encode(&proposed),"changed":base != proposed,
            })),
            "apply" | "rebase" => {
                let no_choices = IndexMap::new();
                let merged = if action == "rebase" {
                    let new_base = hub
                        .git_text(head.as_deref().ok_or("Не определён HEAD.")?, relative)
                        .await?;
                    merge_localisation_three_way(&base, &proposed, &new_base, &no_choices)
                } else {
                    let shared = snapshot_text(file, "mainInitialised", "mainTextBase64", &base)?;
                    let repo = hub.options().repo.clone();
                    let relative_owned = relative.to_owned();
                    let local = tokio::task::spawn_blocking(move || {
                        let (actual, bytes) = read_tracked_bytes_bounded(
                            &repo,
                            &repo.join(&relative_owned),
                            MAX_TRACKED_TEXT_BYTES,
                        )
                        .map_err(|error| error.to_string())?;
                        if actual != relative_owned {
                            return Err("Канонический путь файла изменился.".into());
                        }
                        let text = String::from_utf8(bytes).map_err(|error| error.to_string())?;
                        Ok::<_, String>(without_utf8_bom(&text).to_owned())
                    })
                    .await
                    .map_err(|error| error.to_string())??;
                    let main = merge_localisation_three_way(&base, &shared, &local, &no_choices);
                    if main.conflicts.is_empty() {
                        let proposed = if proposed.is_empty() {
                            &base
                        } else {
                            &proposed
                        };
                        merge_localisation_three_way(&base, proposed, &main.text, &no_choices)
                    } else {
                        main
                    }
                };
                if merged.conflicts.is_empty() {
                    output.push(json!({"path":relative,"ticketHash":file["ticketHash"],"mainHash":file["mainHash"],
                        "textBase64":STANDARD.encode(merged.text)}));
                } else {
                    let keys: Vec<_> = merged
                        .conflicts
                        .into_iter()
                        .map(|conflict| conflict.label)
                        .collect();
                    conflicts.push(json!({"path":relative,"keys":keys}));
                }
            }
            _ => return Err("Неизвестная операция с тикетом.".into()),
        }
    }
    if !writes {
        return if action == "summary" {
            Ok(
                json!({"ticket":ticket,"files":output,"totals":{"added":totals[0],"removed":totals[1],"changedFiles":totals[2]}}),
            )
        } else {
            Ok(json!({"ticket":ticket,"files":output}))
        };
    }
    let checkout_ok = {
        let repo = hub.options().repo.clone();
        let expected_workspace = workspace.clone();
        let expected_head = head.clone();
        tokio::task::spawn_blocking(move || {
            crate::repo_sync::repository_snapshot(&repo).is_ok_and(|snap| {
                snap.branch == expected_workspace
                    && expected_head.as_deref() == Some(snap.head.as_str())
            })
        })
        .await
        .unwrap_or(false)
    };
    if hub.checkout_gate().is_closing()
        || !hub.workspace_ready()
        || hub.workspace() != workspace
        || hub.revision() != revision
        || !checkout_ok
    {
        return Err("Сессия или Git checkout изменились во время операции с тикетом.".into());
    }
    let result = if conflicts.is_empty() {
        let mut body = json!({"results":output});
        if action == "rebase" {
            body["baseBranch"] = json!(workspace);
            body["baseCommit"] = json!(head);
        }
        let payload = hub
            .request_for_revision(
                revision,
                &format!("{route}/{action}"),
                Method::POST,
                Some(body.to_string()),
            )
            .await?;
        if action == "apply" {
            hub.refresh_open_projections(&applied_paths);
            Ok(json!({"ok":true,"ticket":payload["ticket"],"warnings":[]}))
        } else {
            Ok(json!({"ok":true,"ticket":payload["ticket"]}))
        }
    } else {
        let paths: Vec<_> = conflicts.iter().map(|file| file["path"].clone()).collect();
        hub.request_for_revision(
            revision,
            &format!("{route}/conflict"),
            Method::POST,
            Some(json!({"operation":action,"files":paths}).to_string()),
        )
        .await?;
        Ok(json!({"ok":false,"conflicts":conflicts}))
    };
    drop(permit);
    result
}

fn snapshot_text(
    file: &Value,
    initialised: &str,
    payload: &str,
    base: &str,
) -> Result<String, String> {
    if file[initialised] == false {
        return Ok(base.to_owned());
    }
    let encoded = file[payload]
        .as_str()
        .ok_or("Некорректный текст снимка тикета.")?;
    let decoded = STANDARD
        .decode(encoded)
        .map_err(|error| error.to_string())?;
    let text = String::from_utf8(decoded).map_err(|error| error.to_string())?;
    Ok(without_utf8_bom(&text).to_owned())
}

fn changed_lines(before: &str, after: &str) -> (usize, usize, Vec<String>) {
    fn counts(text: &str) -> HashMap<&str, usize> {
        let mut counts = HashMap::new();
        for line in text.split('\n') {
            *counts
                .entry(line.strip_suffix('\r').unwrap_or(line))
                .or_default() += 1;
        }
        counts
    }
    fn keys(text: &str) -> IndexMap<String, &str> {
        text.lines()
            .enumerate()
            .filter_map(|(index, line)| Some((read_localisation_line(line, index + 1)?.key, line)))
            .collect()
    }
    let left = counts(before);
    let right = counts(after);
    let growth = |from: &HashMap<&str, usize>, to: &HashMap<&str, usize>| {
        to.iter()
            .map(|(line, count)| count.saturating_sub(*from.get(line).unwrap_or(&0)))
            .sum()
    };
    let before_keys = keys(before);
    let after_keys = keys(after);
    let changed = before_keys
        .keys()
        .chain(
            after_keys
                .keys()
                .filter(|key| !before_keys.contains_key(*key)),
        )
        .filter(|key| before_keys.get(*key) != after_keys.get(*key))
        .take(200)
        .cloned()
        .collect();
    (growth(&left, &right), growth(&right, &left), changed)
}
