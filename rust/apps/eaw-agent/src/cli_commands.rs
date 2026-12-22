//! CLI commands over short-lived EHSP automation connections.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use base64::{Engine, engine::general_purpose::STANDARD};
use eaw_core::constants::{MAX_MESSAGE_BYTES, PROTOCOL_VERSION, is_tracked_relative_path};
use eaw_core::localisation::records::{
    is_valid_record_key, localisation_language, read_localisation_line,
};
use eaw_core::localisation::replace::scan_localisation_entries;
use eaw_core::protocol::validate_server_message;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::{
    Message, client::IntoClientRequest, protocol::WebSocketConfig,
};
use yrs::{GetString, ReadTxn, Transact};

use crate::agent_hub::{AgentHub, NETWORK_TIMEOUT};
use crate::cli_api::{
    CliAuthorizationGuard, CliError, CliGrantRecord, CliScope, cli_digest, is_cli_uuid,
};
use crate::git::run_git_async;

#[derive(Default)]
pub(crate) struct CliPlans(Mutex<HashMap<String, CliPlan>>);

#[derive(Clone)]
struct CliPlan {
    grant: String,
    file: String,
    ticket: String,
    workspace: String,
    head: String,
    revision: String,
    expires: SystemTime,
    entry: eaw_core::localisation::replace::LocalisationEntry,
    replacement: String,
    anchors: (String, String),
    submitted: bool,
}

impl CliPlans {
    pub(crate) fn revoke(&self, grant: &str) {
        self.0
            .lock()
            .expect("CLI plans")
            .retain(|_, plan| plan.grant != grant);
    }

    fn get(&self, id: &str, grant: &str) -> Result<CliPlan, CliError> {
        let mut plans = self.0.lock().expect("CLI plans");
        plans.retain(|_, plan| plan.expires > SystemTime::now());
        plans
            .get(id)
            .filter(|plan| plan.grant == grant)
            .cloned()
            .ok_or_else(|| CliError::new("PLAN_EXPIRED", "Preview the suggestion again.", 404))
    }

    fn insert(&self, id: String, plan: CliPlan) -> Result<(), CliError> {
        let mut plans = self.0.lock().expect("CLI plans");
        plans.retain(|_, plan| plan.expires > SystemTime::now());
        if plans.len() >= 128 {
            let finished = plans
                .iter()
                .find(|(_, plan)| plan.submitted)
                .map(|(id, _)| id.clone());
            let Some(finished) = finished else {
                return Err(CliError::new("BUSY", "Too many pending previews.", 429));
            };
            plans.remove(&finished);
        }
        plans.insert(id, plan);
        Ok(())
    }
}

pub(crate) fn page(items: &[Value], input: &Value) -> Result<Value, CliError> {
    let number = |name: &str, default| {
        input
            .get(name)
            .filter(|value| !value.is_null())
            .map_or(Some(default), Value::as_u64)
            .filter(|value| *value <= 9_007_199_254_740_991)
    };
    let (Some(offset), Some(limit @ 1..=50)) = (number("offset", 0), number("limit", 20)) else {
        return Err(CliError::new(
            "INVALID_ARGUMENT",
            "Use a non-negative offset and a limit between 1 and 50.",
            400,
        ));
    };
    let start = usize::try_from(offset)
        .unwrap_or(usize::MAX)
        .min(items.len());
    let end = (start + limit as usize).min(items.len());
    Ok(json!({"items": &items[start..end], "total": items.len(),
        "nextOffset": (end < items.len()).then_some(end)}))
}

pub(crate) async fn search(
    repo: &Path,
    input: &Value,
    guard: &CliAuthorizationGuard,
) -> Result<Value, CliError> {
    let key = input["key"]
        .as_str()
        .filter(|key| key.len() <= 512 && is_valid_record_key(key))
        .ok_or_else(|| CliError::new("INVALID_ARGUMENT", "Invalid localisation key.", 400))?;
    let language = match input["lang"].as_str().unwrap_or("") {
        "ru" | "russian" => Some("russian"),
        "en" | "english" => Some("english"),
        "" => None,
        _ => return Err(CliError::new("INVALID_ARGUMENT", "Use ru or en.", 400)),
    };
    let unavailable = || CliError::new("GIT_UNAVAILABLE", "Could not search Git HEAD.", 503);
    let output = run_git_async(
        &[
            "grep",
            "-n",
            "-z",
            "-I",
            "-F",
            "-e",
            &format!("{key}:"),
            "HEAD",
            "--",
            "localisation",
        ],
        repo,
        NETWORK_TIMEOUT,
        8 * 1024 * 1024,
    )
    .await
    .map_err(|_| unavailable())?;
    if !matches!(output.status, 0 | 1) {
        return Err(unavailable());
    }
    guard.ensure_authorized()?;
    let matches: Vec<_> = output
        .stdout
        .lines()
        .filter_map(|row| {
            let mut fields = row.splitn(3, '\0');
            let file = fields.next()?.strip_prefix("HEAD:")?;
            let line = fields.next()?.parse::<usize>().ok()?;
            let record = read_localisation_line(fields.next()?, line)?;
            if !is_tracked_relative_path(file) || record.key != key {
                return None;
            }
            let file_language = localisation_language(file, "");
            if language.is_some_and(|lang| lang != file_language) {
                return None;
            }
            Some(json!({"file": file, "key": key, "line": line, "language": file_language}))
        })
        .collect();
    let mut result = page(&matches, input)?;
    result["source"] = json!("git-head");
    Ok(result)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DocumentCommand {
    Read,
    History,
    HistoryRead,
    Preview,
    Submit,
    Reply,
    Comment,
    Reserve,
    ReviewList,
}

impl DocumentCommand {
    fn parse(raw: &str) -> Self {
        match raw {
            "read" => Self::Read,
            "history" => Self::History,
            "history-read" => Self::HistoryRead,
            "preview" => Self::Preview,
            "submit" => Self::Submit,
            "reply" => Self::Reply,
            "comment" => Self::Comment,
            "reserve" => Self::Reserve,
            _ => Self::ReviewList,
        }
    }

    fn is_writing(self) -> bool {
        matches!(
            self,
            Self::Submit | Self::Reply | Self::Comment | Self::Reserve
        )
    }

    fn requires_propose_scope(self) -> bool {
        self.is_writing() || self == Self::Preview
    }
}

type CliWsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct DocumentCommandContext<'a> {
    hub: &'a AgentHub,
    input: &'a Value,
    guard: &'a CliAuthorizationGuard,
    grant: &'a CliGrantRecord,
    plans: &'a CliPlans,
    command: DocumentCommand,
    workspace: String,
    pinned_head: String,
    relative: String,
    ticket: String,
    document_id: String,
    key: Option<&'a str>,
    history_id: Option<&'a str>,
    plan_id: Option<&'a str>,
    plan: Option<CliPlan>,
}

struct SyncedDocumentSession {
    socket: CliWsStream,
    doc: yrs::Doc,
    text: yrs::TextRef,
    snapshot: Value,
    verified_head: Option<String>,
}

pub(crate) async fn read_document(
    hub: &AgentHub,
    input: &Value,
    guard: &CliAuthorizationGuard,
    grant: &CliGrantRecord,
    plans: &CliPlans,
) -> Result<Value, CliError> {
    let ctx = prepare_document_context(hub, input, guard, grant, plans).await?;
    let mut session = open_synced_document_session(&ctx).await?;
    ctx.guard.ensure_authorized()?;

    let mut result = json!({
        "file": ctx.relative,
        "workspace": ctx.workspace,
        "ticket": (!ctx.ticket.is_empty()).then_some(ctx.ticket.as_str()),
    });
    if let Some(id) = ctx.history_id {
        result["id"] = json!(id);
        let decoded = STANDARD
            .decode(session.snapshot["textBase64"].as_str().unwrap_or(""))
            .map_err(|_| unavailable())?;
        result["text"] = json!(String::from_utf8(decoded).map_err(|_| unavailable())?);
        return Ok(result);
    }

    let initialised = session.snapshot["initialised"] != false;
    let shared = session.text.get_string(&session.doc.transact());
    result["source"] = json!(if initialised {
        "shared"
    } else if ctx.ticket.is_empty() {
        "git-head"
    } else {
        "ticket-baseline"
    });
    result["revision"] =
        json!(initialised.then(|| cli_digest(&format!("{}\0{shared}", ctx.document_id))));

    if ctx.command.requires_propose_scope() {
        if !initialised {
            return Err(CliError::new(
                "DOCUMENT_NOT_INITIALISED",
                "Open the document in Review to initialise its shared text first.",
                409,
            ));
        }
        let revision = result["revision"].as_str().unwrap_or("").to_owned();
        let entry = ctx.key.map(|key| locate(&shared, key)).transpose()?;
        let roles = extract_actor_roles(&session.snapshot)?;
        if ctx.command == DocumentCommand::Preview {
            return execute_document_preview(
                &ctx,
                &session,
                &shared,
                &revision,
                &roles,
                entry.as_ref(),
                result,
            );
        }
        return execute_document_write(
            &ctx,
            &mut session,
            &shared,
            &revision,
            &roles,
            entry.as_ref(),
            result,
        )
        .await;
    }

    if ctx.command == DocumentCommand::Read {
        execute_document_read(&ctx, shared, initialised, &mut result).await?;
    } else {
        execute_document_listing(&ctx, &session, &shared, initialised, &mut result)?;
    }

    if ctx.ticket.is_empty()
        && (!ctx.hub.workspace_ready()
            || ctx.hub.workspace() != ctx.workspace
            || ctx.hub.head() != ctx.pinned_head)
    {
        return Err(workspace_busy());
    }
    ctx.guard.ensure_authorized()?;
    Ok(result)
}

async fn prepare_document_context<'a>(
    hub: &'a AgentHub,
    input: &'a Value,
    guard: &'a CliAuthorizationGuard,
    grant: &'a CliGrantRecord,
    plans: &'a CliPlans,
) -> Result<DocumentCommandContext<'a>, CliError> {
    let command = DocumentCommand::parse(input["command"].as_str().unwrap_or(""));
    if !hub.workspace_ready() {
        return Err(workspace_busy());
    }
    let workspace = hub.workspace();
    let pinned_head = hub.head();
    if !hub.cli_supported()
        && hub
            .request("/health", axum::http::Method::GET, None)
            .await
            .map_err(|_| unavailable())?["cliAutomation"]
            != true
    {
        return Err(CliError::new(
            "UNSUPPORTED_SERVER",
            "Update the Hub server to use the CLI.",
            409,
        ));
    }
    if command.requires_propose_scope() && grant.scope != CliScope::Propose {
        return Err(CliError::new(
            "READ_ONLY",
            "This CLI grant is read-only.",
            403,
        ));
    }
    let plan_id = (command == DocumentCommand::Submit)
        .then(|| request_uuid(&input["plan"], "plan ID"))
        .transpose()?;
    let plan = plan_id.map(|id| plans.get(id, &grant.id)).transpose()?;
    if let Some(plan) = &plan
        && plan.ticket.is_empty()
        && (plan.workspace != workspace || plan.head != pinned_head)
    {
        return Err(CliError::new(
            "STALE_REVISION",
            "The Git workspace or HEAD changed since preview. Preview again.",
            409,
        ));
    }
    let relative = plan
        .as_ref()
        .map(|plan| plan.file.clone())
        .unwrap_or_else(|| input["file"].as_str().unwrap_or("").replace('\\', "/"));
    let ticket = plan
        .as_ref()
        .map(|plan| plan.ticket.clone())
        .unwrap_or_else(|| input["ticket"].as_str().unwrap_or("").to_owned());
    if !is_tracked_relative_path(&relative) || relative.contains(':') {
        return Err(CliError::new(
            "INVALID_PATH",
            "Use a repository-relative localisation path.",
            400,
        ));
    }
    if !ticket.is_empty() && !is_cli_uuid(&ticket) {
        return Err(CliError::new("INVALID_ARGUMENT", "Invalid ticket ID.", 400));
    }
    if ticket.is_empty() {
        let repo = hub.options().repo.clone();
        let path = repo.join(&relative);
        let canonical = tokio::task::spawn_blocking(move || {
            crate::tracked_fs::open_verified_tracked_file(&repo, &path, false)
                .map(|(_, relative, _, _)| relative)
        })
        .await
        .ok()
        .and_then(Result::ok);
        if canonical.as_deref() != Some(relative.as_str()) {
            return Err(CliError::new(
                "INVALID_PATH",
                "The localisation file is outside the repository or does not exist.",
                400,
            ));
        }
    }
    let key = input
        .get("key")
        .map(|key| {
            key.as_str()
                .filter(|key| key.len() <= 512 && is_valid_record_key(key))
                .ok_or_else(|| CliError::new("INVALID_ARGUMENT", "Invalid localisation key.", 400))
        })
        .transpose()?;
    let history_id = if command == DocumentCommand::HistoryRead {
        Some(
            input["id"]
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= 128)
                .ok_or_else(|| CliError::new("INVALID_ARGUMENT", "Invalid version ID.", 400))?,
        )
    } else {
        None
    };
    let document_id = if ticket.is_empty() {
        format!("{workspace}:{relative}")
    } else {
        format!("ticket-{ticket}:{relative}")
    };
    Ok(DocumentCommandContext {
        hub,
        input,
        guard,
        grant,
        plans,
        command,
        workspace,
        pinned_head,
        relative,
        ticket,
        document_id,
        key,
        history_id,
        plan_id,
        plan,
    })
}

async fn open_synced_document_session(
    ctx: &DocumentCommandContext<'_>,
) -> Result<SyncedDocumentSession, CliError> {
    let writing = ctx.command.is_writing();
    let mut url = url::Url::parse(&ctx.hub.options().server).map_err(|_| unavailable())?;
    url.query_pairs_mut()
        .append_pair("document", &ctx.document_id)
        .append_pair("automation", if writing { "write" } else { "1" });
    let mut verified_head = None;
    if writing && ctx.ticket.is_empty() {
        let repo = &ctx.hub.options().repo;
        let (head, blob) = tokio::join!(
            crate::git::context::current_git_commit_async(repo),
            crate::git::context::current_git_file_blob_async(repo, &ctx.relative),
        );
        let head = head.map_err(|_| {
            CliError::new(
                "GIT_UNAVAILABLE",
                "Could not verify the local Git HEAD before writing.",
                503,
            )
        })?;
        if head != ctx.pinned_head {
            return Err(if ctx.plan.is_some() {
                CliError::new(
                    "STALE_REVISION",
                    "The Git workspace or HEAD changed since preview. Preview again.",
                    409,
                )
            } else {
                workspace_busy()
            });
        }
        let blob = blob.map_err(|_| {
            CliError::new(
                "GIT_UNAVAILABLE",
                "Could not verify the local Git file blob before writing.",
                503,
            )
        })?;
        url.query_pairs_mut()
            .append_pair("head", &head)
            .append_pair("blob", &blob);
        verified_head = Some(head);
    }
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|_| unavailable())?;
    request.headers_mut().insert(
        axum::http::header::AUTHORIZATION,
        format!("Bearer {}", ctx.hub.token().as_str())
            .parse()
            .map_err(|_| unavailable())?,
    );
    ctx.guard.ensure_authorized()?;
    let mut config = WebSocketConfig::default();
    config.max_message_size = Some(MAX_MESSAGE_BYTES);
    config.max_frame_size = Some(MAX_MESSAGE_BYTES);
    let connect = tokio_tungstenite::connect_async_with_config(request, Some(config), false);
    let (mut socket, _) = tokio::time::timeout(NETWORK_TIMEOUT, connect)
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())?;
    let (doc, text) = crate::crdt::text_document();
    let exchange = async {
        let mut synced = false;
        loop {
            let frame = socket
                .next()
                .await
                .ok_or_else(unavailable)?
                .map_err(|_| unavailable())?;
            match frame {
                Message::Binary(bytes) => {
                    let update =
                        crate::crdt::decode_text_update(&bytes).map_err(|_| unavailable())?;
                    doc.transact_mut()
                        .apply_update(update)
                        .map_err(|_| unavailable())?;
                }
                Message::Close(frame) => {
                    return Err(
                        if frame.is_some_and(|frame| u16::from(frame.code) == 1008) {
                            CliError::new(
                                "FORBIDDEN",
                                "The server denied access to this document.",
                                403,
                            )
                        } else {
                            unavailable()
                        },
                    );
                }
                Message::Text(frame) => {
                    let message: Value = serde_json::from_str(&frame).map_err(|_| unavailable())?;
                    validate_server_message(&message).map_err(|_| unavailable())?;
                    match message["type"].as_str() {
                        Some("synced") if !synced => {
                            if message["protocol"].as_u64() != Some(u64::from(PROTOCOL_VERSION))
                                || message[if writing {
                                    "automationWrites"
                                } else {
                                    "automationReadOnly"
                                }] != true
                                || message["documentId"] != ctx.document_id
                            {
                                return Err(CliError::new(
                                    "UNSUPPORTED_SERVER",
                                    "Update the Hub server to use the CLI.",
                                    409,
                                ));
                            }
                            if let Some(id) = ctx.history_id {
                                ctx.guard.ensure_authorized()?;
                                socket
                                    .send(Message::Text(
                                        json!({"type":"history-get","id":id}).to_string().into(),
                                    ))
                                    .await
                                    .map_err(|_| unavailable())?;
                                synced = true;
                            } else {
                                return Ok(message);
                            }
                        }
                        Some("history-version")
                            if synced && message["id"].as_str() == ctx.history_id =>
                        {
                            return Ok(message);
                        }
                        Some("error") if synced => {
                            return Err(CliError::new(
                                "HISTORY_UNAVAILABLE",
                                message["message"]
                                    .as_str()
                                    .unwrap_or("History is unavailable."),
                                404,
                            ));
                        }
                        Some("error") if message["code"] == "DOCUMENT_NOT_INITIALISED" => {
                            return Err(CliError::new(
                                "DOCUMENT_NOT_INITIALISED",
                                message["message"]
                                    .as_str()
                                    .unwrap_or("Document is not initialised."),
                                409,
                            ));
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    };
    let snapshot = tokio::time::timeout(Duration::from_secs(30), exchange)
        .await
        .map_err(|_| unavailable())??;
    Ok(SyncedDocumentSession {
        socket,
        doc,
        text,
        snapshot,
        verified_head,
    })
}

fn extract_actor_roles(snapshot: &Value) -> Result<Vec<String>, CliError> {
    Ok(snapshot["identity"]["roles"]
        .as_array()
        .ok_or_else(|| {
            CliError::new(
                "FORBIDDEN",
                "The server did not confirm the document identity.",
                403,
            )
        })?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect())
}

fn require_document_permission(
    roles: &[String],
    relative: &str,
    operation: &str,
) -> Result<(), CliError> {
    if eaw_core::permissions::document_control_allowed(Some(roles), relative, operation) {
        Ok(())
    } else {
        Err(CliError::new(
            "FORBIDDEN",
            "This account cannot perform that operation on this file.",
            403,
        ))
    }
}

fn encode_document_anchors(
    doc: &yrs::Doc,
    text: &yrs::TextRef,
    shared: &str,
    start: usize,
    end: usize,
) -> Result<(String, String), CliError> {
    use yrs::Assoc;
    let txn = doc.transact();
    let resolve = |index, assoc| {
        crate::document_actions::anchor_at(text, &txn, shared, index, assoc).map_err(|_| {
            CliError::new(
                "STALE_REVISION",
                "The document changed. Read it again.",
                409,
            )
        })
    };
    Ok((
        resolve(
            start,
            if start == end {
                Assoc::Before
            } else {
                Assoc::After
            },
        )?,
        resolve(end, Assoc::Before)?,
    ))
}

fn execute_document_preview(
    ctx: &DocumentCommandContext<'_>,
    session: &SyncedDocumentSession,
    shared: &str,
    revision: &str,
    roles: &[String],
    entry: Option<&eaw_core::localisation::replace::LocalisationEntry>,
    mut result: Value,
) -> Result<Value, CliError> {
    require_document_permission(roles, &ctx.relative, "suggestion-create")?;
    let entry = entry
        .ok_or_else(|| CliError::new("INVALID_ARGUMENT", "Pass --key to preview a value.", 400))?;
    let replacement = preview_value(&ctx.input["text"], entry)?;
    let id = uuid::Uuid::new_v4().to_string();
    let expires = (SystemTime::now() + Duration::from_secs(900)).min(ctx.grant.expires_at);
    ctx.plans.insert(
        id.clone(),
        CliPlan {
            grant: ctx.grant.id.clone(),
            file: ctx.relative.clone(),
            ticket: ctx.ticket.clone(),
            workspace: ctx.workspace.clone(),
            head: ctx.pinned_head.clone(),
            expires,
            revision: revision.into(),
            anchors: encode_document_anchors(
                &session.doc,
                &session.text,
                shared,
                entry.start_byte,
                entry.end_byte,
            )?,
            entry: entry.clone(),
            replacement: replacement.clone(),
            submitted: false,
        },
    )?;
    if ctx.ticket.is_empty()
        && (!ctx.hub.workspace_ready()
            || ctx.hub.workspace() != ctx.workspace
            || ctx.hub.head() != ctx.pinned_head)
    {
        return Err(workspace_busy());
    }
    ctx.guard.ensure_authorized()?;
    result["key"] = json!(entry.key);
    result["line"] = json!(entry.line);
    result["planId"] = json!(id);
    result["expiresAt"] = json!(crate::format_utc_iso(expires));
    result["diff"] = json!({"before": entry.text, "after": replacement});
    Ok(result)
}

fn build_write_payload(
    ctx: &DocumentCommandContext<'_>,
    session: &SyncedDocumentSession,
    shared: &str,
    revision: &str,
    request_id: &str,
    entry: Option<&eaw_core::localisation::replace::LocalisationEntry>,
) -> Result<Value, CliError> {
    let anchors =
        |start, end| encode_document_anchors(&session.doc, &session.text, shared, start, end);
    let mut payload = if let Some(plan) = &ctx.plan {
        let (start, end) = if plan.revision == revision {
            anchors(plan.entry.start_byte, plan.entry.end_byte)?
        } else {
            plan.anchors.clone()
        };
        json!({
            "type": "suggestion-create",
            "id": request_id,
            "expectedRevision": plan.revision,
            "originalText": plan.entry.text,
            "replacementText": plan.replacement,
            "startRelative": start,
            "endRelative": end,
        })
    } else if ctx.command == DocumentCommand::Reply {
        let kind = match ctx.input["kind"].as_str() {
            Some("comment") => "comment-reply",
            Some("suggestion") => "suggestion-reply",
            _ => {
                return Err(CliError::new(
                    "INVALID_ARGUMENT",
                    "Use --kind comment or suggestion.",
                    400,
                ));
            }
        };
        json!({
            "type": kind,
            "id": required(&ctx.input["id"], "discussion ID", 128)?,
            "messageId": request_id,
            "body": required(&ctx.input["text"], "discussion text", 2048)?,
        })
    } else {
        let entry = entry.ok_or_else(|| {
            CliError::new(
                "INVALID_ARGUMENT",
                "Pass --key to anchor this operation.",
                400,
            )
        })?;
        let expected = required(&ctx.input["revision"], "shared revision from read", 64)?;
        if ctx.command == DocumentCommand::Reserve {
            if entry.key.len() > 256 {
                return Err(CliError::new(
                    "INVALID_ARGUMENT",
                    "Pass a key within 256 bytes.",
                    400,
                ));
            }
            let note = ctx
                .input
                .get("text")
                .map(|value| {
                    value
                        .as_str()
                        .filter(|note| {
                            note.len() <= 1024
                                && !note.bytes().any(|byte| byte < 32 || byte == 127)
                        })
                        .ok_or_else(|| {
                            CliError::new(
                                "INVALID_ARGUMENT",
                                "Use a single-line reservation note without control characters, within 1024 bytes.",
                                400,
                            )
                        })
                })
                .transpose()?
                .unwrap_or("");
            let start = shared[..entry.start_byte]
                .rfind('\n')
                .map_or(0, |index| index + 1);
            let end = shared[entry.end_byte..]
                .find('\n')
                .map_or(shared.len(), |index| entry.end_byte + index);
            let (start, end) = anchors(start, end)?;
            json!({
                "type": "reservation-create",
                "id": request_id,
                "comment": note,
                "initialKeys": [entry.key],
                "expectedRevision": expected,
                "startRelative": start,
                "endRelative": end,
            })
        } else {
            let (start, end) = anchors(entry.start_byte, entry.end_byte)?;
            json!({
                "type": "comment-create",
                "id": request_id,
                "messageId": request_id,
                "expectedRevision": expected,
                "body": required(&ctx.input["text"], "discussion text", 2048)?,
                "startRelative": start,
                "endRelative": end,
            })
        }
    };
    payload["requestId"] = json!(request_id);
    Ok(payload)
}

async fn execute_document_write(
    ctx: &DocumentCommandContext<'_>,
    session: &mut SyncedDocumentSession,
    shared: &str,
    revision: &str,
    roles: &[String],
    entry: Option<&eaw_core::localisation::replace::LocalisationEntry>,
    mut result: Value,
) -> Result<Value, CliError> {
    let request_id = if let Some(id) = ctx.plan_id {
        id
    } else {
        request_uuid(&ctx.input["requestId"], "request ID")?
    };
    let payload = build_write_payload(ctx, session, shared, revision, request_id, entry)?;
    require_document_permission(roles, &ctx.relative, payload["type"].as_str().unwrap_or(""))?;

    let _permit = ctx
        .hub
        .checkout_gate()
        .document_write()
        .await
        .ok_or_else(workspace_busy)?;
    if !ctx.hub.workspace_ready()
        || ctx.workspace != ctx.hub.workspace()
        || (ctx.ticket.is_empty()
            && (ctx.hub.head() != ctx.pinned_head
                || session.verified_head.as_deref() != Some(ctx.pinned_head.as_str())))
    {
        return Err(workspace_busy());
    }
    if ctx.ticket.is_empty() {
        let repo = ctx.hub.options().repo.clone();
        let expected_workspace = ctx.workspace.clone();
        let expected_head = ctx.pinned_head.clone();
        let checkout_matches = tokio::task::spawn_blocking(move || {
            crate::repo_sync::repository_snapshot(&repo)
                .is_ok_and(|snap| snap.branch == expected_workspace && snap.head == expected_head)
        })
        .await
        .unwrap_or(false);
        if !checkout_matches {
            return Err(workspace_busy());
        }
    }
    ctx.guard.ensure_authorized()?;

    let confirmation = async {
        session
            .socket
            .send(Message::Text(payload.to_string().into()))
            .await
            .map_err(|_| outcome_unknown())?;
        while let Some(Ok(frame)) = session.socket.next().await {
            match frame {
                Message::Text(frame) => {
                    let reply: Value =
                        serde_json::from_str(&frame).map_err(|_| outcome_unknown())?;
                    validate_server_message(&reply).map_err(|_| outcome_unknown())?;
                    if reply["type"] == "discussion-result" && reply["requestId"] == request_id {
                        return Ok(reply);
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        Err(outcome_unknown())
    };
    let reply = tokio::time::timeout(Duration::from_secs(30), confirmation)
        .await
        .map_err(|_| outcome_unknown())??;
    let message = reply["message"]
        .as_str()
        .filter(|message| !message.is_empty());
    match reply["status"].as_str() {
        Some("saved") => {}
        Some("stale") => {
            return Err(CliError::new(
                "STALE_REVISION",
                "The document or requested operation changed. Read it again.",
                409,
            ));
        }
        Some("deleted") => {
            return Err(match ctx.command {
                DocumentCommand::Reserve => {
                    CliError::new("RESERVATION_DELETED", "The reservation was deleted.", 404)
                }
                DocumentCommand::Submit => {
                    CliError::new("SUGGESTION_DELETED", "The suggestion was deleted.", 404)
                }
                _ => CliError::new(
                    "DISCUSSION_DELETED",
                    "The discussion or message was deleted.",
                    404,
                ),
            });
        }
        _ if reply["code"] == "WRITE_REJECTED" => {
            return Err(CliError::new(
                "WRITE_REJECTED",
                message.unwrap_or("The server rejected the change."),
                409,
            ));
        }
        _ => {
            return Err(CliError::new(
                "WRITE_UNCONFIRMED",
                message.unwrap_or("The server did not confirm the write."),
                503,
            ));
        }
    }
    if let Some(id) = ctx.plan_id
        && let Some(plan) = ctx.plans.0.lock().expect("CLI plans").get_mut(id)
    {
        plan.submitted = true;
    }
    result["id"] = payload["id"].clone();
    result["requestId"] = json!(request_id);
    if let Some(message_id) = payload.get("messageId") {
        result["messageId"] = message_id.clone();
    }
    result["status"] = json!("saved");
    Ok(result)
}

async fn execute_document_read(
    ctx: &DocumentCommandContext<'_>,
    shared: String,
    initialised: bool,
    result: &mut Value,
) -> Result<(), CliError> {
    let source = if initialised {
        shared
    } else if ctx.ticket.is_empty() {
        if !ctx.hub.workspace_ready()
            || ctx.hub.workspace() != ctx.workspace
            || ctx.hub.head() != ctx.pinned_head
        {
            return Err(workspace_busy());
        }
        ctx.hub
            .git_text(&ctx.pinned_head, &ctx.relative)
            .await
            .map_err(|error| CliError::new("GIT_UNAVAILABLE", error, 503))?
    } else {
        let ticket_meta = ctx
            .hub
            .request(
                &format!("/api/tickets/{}", ctx.ticket),
                axum::http::Method::GET,
                None,
            )
            .await
            .map_err(|_| unavailable())?;
        let commit = ticket_meta["ticket"]["baseCommit"]
            .as_str()
            .ok_or_else(unavailable)?;
        if !ticket_meta["ticket"]["files"]
            .as_array()
            .is_some_and(|files| files.iter().any(|file| file == &ctx.relative))
        {
            return Err(CliError::new(
                "TICKET_FILE_UNAVAILABLE",
                "The file or base commit is unavailable.",
                404,
            ));
        }
        ctx.hub
            .git_text(commit, &ctx.relative)
            .await
            .map_err(|error| CliError::new("GIT_UNAVAILABLE", error, 503))?
    };
    if let Some(key) = ctx.key {
        let entry = locate(&source, key)?;
        result["key"] = json!(key);
        result["line"] = json!(entry.line);
        result["text"] = json!(entry.text);
        if localisation_language(&ctx.relative, "") != "english" {
            let english_res = if ctx.ticket.is_empty() {
                crate::git::context::english_original_at_commit(
                    &ctx.hub.options().repo,
                    key,
                    &ctx.pinned_head,
                )
                .await
            } else {
                use crate::review_server::ReviewHubBackend;
                ctx.hub
                    .english_original(
                        ctx.hub.options().repo.clone(),
                        key.to_owned(),
                        ctx.ticket.clone(),
                    )
                    .await
            };
            result["english"] = english_res.ok().map_or(Value::Null, |original| {
                json!({
                    "commit": original.commit,
                    "matches": original.matches.into_iter().take(20).collect::<Vec<_>>(),
                })
            });
        }
    } else {
        result["text"] = json!(source);
    }
    Ok(())
}

fn execute_document_listing(
    ctx: &DocumentCommandContext<'_>,
    session: &SyncedDocumentSession,
    shared: &str,
    initialised: bool,
    result: &mut Value,
) -> Result<(), CliError> {
    let mut items = Vec::new();
    if ctx.command == DocumentCommand::History {
        result["headId"] = json!(
            session.snapshot["historyHeadId"]
                .as_str()
                .filter(|id| !id.is_empty())
        );
        if initialised {
            items = session.snapshot["history"]
                .as_array()
                .cloned()
                .unwrap_or_default();
        }
    } else if initialised {
        items = review_items(
            ctx.input,
            &session.snapshot,
            &session.text,
            &session.doc.transact(),
            shared,
            ctx.key,
        )?;
    }
    if let Some(fields) = page(&items, ctx.input)?.as_object() {
        result
            .as_object_mut()
            .expect("CLI response is an object")
            .extend(fields.clone());
    }
    Ok(())
}

fn unavailable() -> CliError {
    CliError::new(
        "SERVER_UNAVAILABLE",
        "The document server did not respond.",
        503,
    )
}

fn workspace_busy() -> CliError {
    CliError::new(
        "WORKSPACE_BUSY",
        "The Git workspace is switching or unavailable.",
        409,
    )
}

fn outcome_unknown() -> CliError {
    CliError::new(
        "OUTCOME_UNKNOWN",
        "The server did not confirm the write. Retry with the same ID.",
        504,
    )
}

fn required<'a>(value: &'a Value, name: &str, limit: usize) -> Result<&'a str, CliError> {
    value
        .as_str()
        .filter(|value| !value.trim().is_empty() && value.len() <= limit && !value.contains('\0'))
        .ok_or_else(|| CliError::new("INVALID_ARGUMENT", format!("Invalid {name}."), 400))
}

fn request_uuid<'a>(value: &'a Value, name: &str) -> Result<&'a str, CliError> {
    let value = required(value, name, 36)?;
    if !is_cli_uuid(value) {
        return Err(CliError::new(
            "INVALID_ARGUMENT",
            format!("Invalid {name}."),
            400,
        ));
    }
    Ok(value)
}

fn preview_value(
    input: &Value,
    entry: &eaw_core::localisation::replace::LocalisationEntry,
) -> Result<String, CliError> {
    use eaw_core::localisation::language::{ReplacementLanguage, ReplacementMode};
    use eaw_core::localisation::replace::parse_key_replacement_batch;
    let input = input.as_str().filter(|value| !value.contains(['\0','\r','\n']) && value.len() <= 16 * 1024)
        .filter(|_| entry.text.len() <= 16 * 1024)
        .ok_or_else(|| CliError::new("INVALID_ARGUMENT","Supply one localisation value within 16 KiB. Use literal \\n for an in-game newline.",400))?;
    let parsed = parse_key_replacement_batch(
        &format!("{}:0 \"{input}\"", entry.key),
        ReplacementMode::Classic,
        ReplacementLanguage::Russian,
    );
    let value = parsed
        .entries
        .into_iter()
        .next()
        .filter(|_| parsed.errors.is_empty())
        .ok_or_else(|| {
            CliError::new(
                "INVALID_VALUE",
                "The value has invalid quotation or escapes.",
                400,
            )
        })?
        .text;
    if value.len() > 16 * 1024
        || scan_localisation_entries(&format!("{}:0 \"{value}\"", entry.key))
            .entries
            .first()
            .is_none_or(|entry| entry.text != value)
    {
        return Err(CliError::new(
            "INVALID_VALUE",
            "The encoded value exceeds the size limit or leaves an unclosed quote.",
            400,
        ));
    }
    if value == entry.text {
        return Err(CliError::new(
            "NO_CHANGE",
            "The proposed value is identical.",
            400,
        ));
    }
    Ok(value)
}

fn locate(
    source: &str,
    key: &str,
) -> Result<eaw_core::localisation::replace::LocalisationEntry, CliError> {
    let scan = scan_localisation_entries(source);
    let mut entries = scan.entries.into_iter().filter(|entry| entry.key == key);
    let first = entries.next();
    if entries.next().is_some() || scan.ambiguous_entries.iter().any(|entry| entry.key == key) {
        return Err(CliError::new(
            "AMBIGUOUS_KEY",
            "The key is duplicated or its quotes are ambiguous.",
            409,
        ));
    }
    first.ok_or_else(|| {
        CliError::new(
            "KEY_NOT_FOUND",
            "No readable value for this key exists in the shared document.",
            404,
        )
    })
}

fn review_items(
    input: &Value,
    snapshot: &Value,
    text: &yrs::TextRef,
    txn: &impl ReadTxn,
    source: &str,
    key: Option<&str>,
) -> Result<Vec<Value>, CliError> {
    let anchor_range = |item: &Value| {
        if item["orphaned"] == true {
            return None;
        }
        let start =
            crate::document_actions::resolve_anchor(text, txn, source, &item["startRelative"])?;
        let end = crate::document_actions::resolve_anchor(text, txn, source, &item["endRelative"])?;
        Some((start.min(end), start.max(end)))
    };
    let items = |name| snapshot[name].as_array().into_iter().flatten();
    if input["command"] == "reservations" {
        let offsets = eaw_core::localisation::keys::parse_localisation_keys(source);
        return Ok(items("reservations")
            .filter(|item| {
                key.is_none_or(|key| {
                    if let Some((start, end)) = anchor_range(item) {
                        offsets.iter().any(|entry| {
                            entry.key == key && (start..end).contains(&entry.byte_index)
                        })
                    } else {
                        item["initialKeys"]
                            .as_array()
                            .is_some_and(|keys| keys.iter().any(|entry| entry == key))
                    }
                })
            })
            .cloned()
            .map(|mut item| {
                if let Some(fields) = item.as_object_mut() {
                    for field in ["startRelative", "endRelative", "color"] {
                        fields.remove(field);
                    }
                }
                item
            })
            .collect());
    }
    let line = key
        .map(|key| locate(source, key))
        .transpose()?
        .map(|entry| {
            let start = source[..entry.start_byte]
                .rfind('\n')
                .map_or(0, |index| index + 1);
            let end = source[entry.end_byte..]
                .find('\n')
                .map_or(source.len(), |index| entry.end_byte + index);
            (start, end)
        });
    let mut output = Vec::new();
    for (field, kind) in [("commentThreads", "comment"), ("suggestions", "suggestion")] {
        for item in items(field) {
            if input.get("id").is_some_and(|id| id != &item["id"]) {
                continue;
            }
            if let Some((start, end)) = line
                && !anchor_range(item)
                    .is_some_and(|(left, right)| right.max(left + 1) > start && left <= end)
            {
                continue;
            }
            let messages: Vec<_> = item["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|message| message["deleted"] != true)
                .collect();
            let start = if input.get("id").is_none() {
                messages.len().saturating_sub(10)
            } else {
                0
            };
            let visible: Vec<_> = messages[start..].iter().map(|message| json!({
                "id":message["id"],"author":message["author"],"createdAt":message["createdAt"],
                "body":message["body"],"revision":message["revision"],
            })).collect();
            let mut record = json!({
                "kind":kind,"id":item["id"],"status":item["status"],"author":item["author"],
                "createdAt":item["createdAt"],"messageCount":messages.len(),"messages":visible,
            });
            for field in ["originalText", "replacementText"] {
                if let Some(value) = item.get(field) {
                    record[field] = value.clone();
                }
            }
            output.push(record);
        }
    }
    Ok(output)
}
