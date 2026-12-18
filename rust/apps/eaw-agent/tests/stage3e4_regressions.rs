#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::WebSocketUpgrade;
use axum::extract::ws::Message as ServerWsMsg;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use eaw_agent::agent_hub::AgentHub;
use eaw_agent::cli_api::CliApi;
use eaw_agent::codex::assistant::CodexLocalisationAssistant;
use eaw_agent::config::AgentOptions;
use eaw_agent::diff_cache::DiffCache;
use eaw_agent::review_server::{ReviewServerHandle, ReviewServerOptions};
use eaw_core::merge::wire::encode_merge_text;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Message as ClientWsMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use yrs::{GetString, ReadTxn, StateVector, Text, Transact};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("eaw-3e4-{prefix}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git invocation");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write_bom_file(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, format!("\u{feff}{body}")).unwrap();
}

fn init_repo(tmp: &TempDir, rel: &str, content: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    let web = tmp.path().join("web");
    let file = repo.join(rel);
    git_ok(tmp.path(), &["init", "-b", "main", repo.to_str().unwrap()]);
    git_ok(&repo, &["config", "user.name", "Tester"]);
    git_ok(&repo, &["config", "user.email", "tester@example.com"]);
    write_bom_file(&file, content);
    git_ok(&repo, &["add", "."]);
    git_ok(&repo, &["commit", "-m", "Initial"]);
    fs::create_dir_all(&web).unwrap();
    fs::write(web.join("index.html"), "<!doctype html>").unwrap();
    (repo, state, web, file)
}

fn sha256_hex(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

type ReviewWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect_review_ws(server: &ReviewServerHandle) -> ReviewWs {
    let ws_url = format!(
        "ws://127.0.0.1:{}/review-socket?token={}",
        server.port, server.token
    );
    let mut req = ws_url.into_client_request().unwrap();
    req.headers_mut()
        .insert("Origin", server.origin.parse().unwrap());
    let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    ws
}

async fn recv_json_matching<F>(ws: &mut ReviewWs, mut pred: F) -> Value
where
    F: FnMut(&Value) -> bool,
{
    tokio::time::timeout(Duration::from_secs(6), async {
        while let Some(Ok(frame)) = ws.next().await {
            if let ClientWsMsg::Text(txt) = frame
                && let Ok(val) = serde_json::from_str::<Value>(&txt)
                && pred(&val)
            {
                return val;
            }
        }
        panic!("WebSocket closed before matching message arrived");
    })
    .await
    .expect("timed out waiting for WebSocket message")
}

async fn start_agent(
    server_url: String,
    repo: PathBuf,
    state: PathBuf,
    web: PathBuf,
) -> (Arc<AgentHub>, ReviewServerHandle) {
    let hub = Arc::new(
        AgentHub::new(AgentOptions {
            server: server_url,
            repo: repo.clone(),
            user: "Tester".into(),
            color: "#6aa9ff".into(),
            token: "tok".into(),
            workspace: "main".into(),
            workspace_explicit: true,
            state: state.clone(),
            use_windows_credentials: false,
            review_host_dir: None,
        })
        .unwrap(),
    );
    hub.refresh_account().await.unwrap();
    let cli = CliApi::new(hub.clone(), state.clone());
    let server = ReviewServerHandle::start(
        ReviewServerOptions {
            repo,
            state: state.clone(),
            workspace: "main".into(),
            user: "Tester".into(),
            color: "#6aa9ff".into(),
            web_root: web,
            review_host_dir: None,
            review_host_exe: None,
        },
        hub.clone(),
        cli,
        Arc::new(DiffCache::new(state.join("diff-cache"))),
        None,
        CodexLocalisationAssistant::new(None, None, None),
    )
    .await
    .unwrap();
    (hub, server)
}

/// Regression #1: Switching accounts via `reload_review_credential()` while a batch
/// replacement HTTP request is queued on `CheckoutGate` aborts the queued operation
/// instead of executing account A's request under account B's credentials.
#[tokio::test]
async fn account_switch_while_awaiting_checkout_gate_aborts_pending_batch_apply() {
    let tmp = TempDir::new("acct-gate");
    let rel = "localisation/russian/gate_l_russian.yml";
    let (repo, state, web, file) = init_repo(&tmp, rel, "l_russian:\n k1:0 \"Old\"\n");

    let active_token = Arc::new(Mutex::new("token-A".to_owned()));
    let app = Router::new()
        .route(
            "/api/auth/me",
            get(|headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth == "Bearer token-A" {
                    Json(json!({
                        "user": { "id": "user-a", "displayName": "Alice", "roles": ["translator"] }
                    }))
                } else {
                    Json(json!({
                        "user": { "id": "user-b", "displayName": "Bob", "roles": ["translator"] }
                    }))
                }
            }),
        )
        .route(
            "/api/git/head",
            get(|| async { Json(json!({ "disabled": true })) }),
        )
        .route(
            "/health",
            get(|| async { Json(json!({ "ok": true, "version": "0.8.9-beta.7" })) }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let token_reader_store = Arc::clone(&active_token);
    let hub = Arc::new(
        AgentHub::with_token_reader(
            AgentOptions {
                server: format!("ws://127.0.0.1:{port}"),
                repo: repo.clone(),
                user: "Alice".into(),
                color: "#6aa9ff".into(),
                token: "token-A".into(),
                workspace: "main".into(),
                workspace_explicit: true,
                state: state.clone(),
                use_windows_credentials: false,
                review_host_dir: None,
            },
            move |_server| {
                Ok(zeroize::Zeroizing::new(
                    token_reader_store.lock().unwrap().clone(),
                ))
            },
        )
        .unwrap(),
    );
    hub.refresh_account().await.unwrap();

    let cli = CliApi::new(hub.clone(), state.clone());
    let sync = eaw_agent::repo_sync::RepositorySyncService::with_checkout_gate(
        state.clone(),
        repo.clone(),
        "main".into(),
        hub.clone(),
        hub.checkout_gate().clone(),
    );
    let server = ReviewServerHandle::start(
        ReviewServerOptions {
            repo: repo.clone(),
            state: state.clone(),
            workspace: "main".into(),
            user: "Alice".into(),
            color: "#6aa9ff".into(),
            web_root: web,
            review_host_dir: None,
            review_host_exe: None,
        },
        hub.clone(),
        cli,
        Arc::new(DiffCache::new(state.join("diff-cache"))),
        Some(sync),
        CodexLocalisationAssistant::new(None, None, None),
    )
    .await
    .unwrap();

    let client = reqwest::Client::new();
    let preview: Value = client
        .post(format!(
            "http://127.0.0.1:{}/api/key-replacements/preview",
            server.port
        ))
        .bearer_auth(&server.token)
        .json(&json!({
            "language": "russian",
            "mode": "classic",
            "input": "k1:0 \"NewByAlice\"",
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Hold CheckoutGate so Alice's apply request queues after reading body & pinning revision.
    let doc_permit = hub.checkout_gate().document_write().await.unwrap();
    let apply_port = server.port;
    let apply_tok = server.token.clone();
    let apply_files = preview["files"].clone();
    let apply_task = tokio::spawn(async move {
        reqwest::Client::new()
            .post(format!(
                "http://127.0.0.1:{apply_port}/api/key-replacements/apply"
            ))
            .bearer_auth(&apply_tok)
            .json(&json!({
                "language": "russian",
                "mode": "classic",
                "input": "k1:0 \"NewByAlice\"",
                "files": apply_files,
            }))
            .send()
            .await
            .unwrap()
    });
    // Wait deterministically until Alice's apply request has pinned revision and is
    // actively queued waiting on CheckoutGate (no fixed 120 ms sleep race).
    tokio::time::timeout(Duration::from_secs(5), async {
        while hub.checkout_gate().waiting_acquires() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("queued batch apply must reach CheckoutGate");

    // Switch credential to Bob while Alice is waiting on CheckoutGate.
    *active_token.lock().unwrap() = "token-B".to_owned();
    hub.reload_review_credential().await.unwrap();
    drop(doc_permit);

    let resp = apply_task.await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "account A's queued batch apply must fail with 401 after session switched to account B"
    );
    assert!(
        fs::read_to_string(&file).unwrap().contains("\"Old\""),
        "file on disk must remain untouched"
    );

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regressions #2 & #9: When BOTH a native pending `.update` and a legacy JS `.update`
/// (including trailing-slash server URL variant) exist for the same document, Agent merges
/// BOTH commutatively and deletes ONLY confirmed loaded sources after `sync-flushed`.
#[tokio::test]
async fn merges_native_and_legacy_updates_and_preserves_unrelated_files() {
    let tmp = TempDir::new("merge-recovery");
    let rel = "localisation/russian/dual_l_russian.yml";
    let base = "l_russian:\n k1:0 \"A\"\n k2:0 \"B\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, base);

    let merged_text = Arc::new(Mutex::new(String::new()));
    let merged_store = Arc::clone(&merged_text);

    let (srv_doc, srv_text) = eaw_agent::crdt::text_document();
    let base_update = {
        let mut txn = srv_doc.transact_mut();
        srv_text.insert(&mut txn, 0, base);
        txn.encode_state_as_update_v1(&StateVector::default())
    };
    let base_update_ws = base_update.clone();

    // Fork two concurrent CRDT edits from the same base: native edits k1, legacy edits k2.
    let (doc_native, text_native) = eaw_agent::crdt::text_document();
    doc_native
        .transact_mut()
        .apply_update(eaw_agent::crdt::decode_text_update(&base_update).unwrap())
        .unwrap();
    let native_bytes = {
        let mut txn = doc_native.transact_mut();
        let pos = base.find("\"A\"").unwrap() as u32;
        text_native.remove_range(&mut txn, pos, 3);
        text_native.insert(&mut txn, pos, "\"NativeA\"");
        txn.encode_state_as_update_v1(&StateVector::default())
    };

    let (doc_legacy, text_legacy) = eaw_agent::crdt::text_document();
    doc_legacy
        .transact_mut()
        .apply_update(eaw_agent::crdt::decode_text_update(&base_update).unwrap())
        .unwrap();
    let legacy_bytes = {
        let mut txn = doc_legacy.transact_mut();
        let pos = base.find("\"B\"").unwrap() as u32;
        text_legacy.remove_range(&mut txn, pos, 3);
        text_legacy.insert(&mut txn, pos, "\"LegacyB\"");
        txn.encode_state_as_update_v1(&StateVector::default())
    };

    let app = Router::new()
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({
                    "user": { "id": "u1", "displayName": "Tester", "roles": ["translator"] }
                }))
            }),
        )
        .route(
            "/health",
            get(|| async { Json(json!({ "ok": true, "version": "0.8.9-beta.7" })) }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let base_update_ws = base_update_ws.clone();
                let merged_store = Arc::clone(&merged_store);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = format!("main:{rel}");
                        let (sdoc, stext) = eaw_agent::crdt::text_document();
                        sdoc.transact_mut()
                            .apply_update(
                                eaw_agent::crdt::decode_text_update(&base_update_ws).unwrap(),
                            )
                            .unwrap();
                        let _ = socket
                            .send(ServerWsMsg::Binary(base_update_ws.into()))
                            .await;
                        let _ = socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type": "synced",
                                    "protocol": 21,
                                    "version": "test",
                                    "documentId": doc_id,
                                    "canSeed": false,
                                    "reservations": [],
                                    "commentThreads": [],
                                    "suggestions": [],
                                    "presences": [],
                                    "directory": [],
                                    "identity": { "id": "u1", "displayName": "Tester", "roles": ["translator"] }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        while let Some(Ok(frame)) = socket.next().await {
                            match frame {
                                ServerWsMsg::Binary(bytes) if bytes.len() > 2 => {
                                    let upd = eaw_agent::crdt::decode_text_update(&bytes).unwrap();
                                    sdoc.transact_mut().apply_update(upd).unwrap();
                                    *merged_store.lock().unwrap() =
                                        stext.get_string(&sdoc.transact());
                                }
                                ServerWsMsg::Text(txt) => {
                                    let val: Value = serde_json::from_str(&txt).unwrap_or_default();
                                    if val["type"] == "sync-flush" {
                                        let _ = socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type": "sync-flushed",
                                                    "requestId": val["requestId"]
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await;
                                    } else if val["type"] == "personal-projection-get" {
                                        let cur = stext.get_string(&sdoc.transact());
                                        let _ = socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type": "personal-projection",
                                                    "documentId": doc_id,
                                                    "requestId": val["requestId"],
                                                    "subjectAuthorId": "u1",
                                                    "revision": sha256_hex(&cur),
                                                    "textBase64": BASE64.encode(&cur)
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await;
                                    }
                                }
                                _ => {}
                            }
                        }
                    })
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_url = format!("ws://127.0.0.1:{port}");
    let srv_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // Write native pending update + legacy JS pending update (with trailing `/` on server URL!).
    let doc_id = format!("main:{rel}");
    let prefix = hex::encode(Sha256::digest(json!([&repo, "main"]).to_string()));
    let native_id = hex::encode(Sha256::digest(
        json!([&server_url, "u1", &doc_id]).to_string(),
    ));
    let native_path = state
        .join("native-pending-document-updates")
        .join(format!("{prefix}-{native_id}.update"));
    fs::create_dir_all(native_path.parent().unwrap()).unwrap();
    fs::write(&native_path, &native_bytes).unwrap();

    let repo_str = std::path::absolute(&repo)
        .unwrap()
        .to_string_lossy()
        .replace('/', "\\");
    let legacy_url_with_slash = format!("{server_url}/");
    let legacy_digest = hex::encode(Sha256::digest(
        json!([repo_str, legacy_url_with_slash, &doc_id]).to_string(),
    ));
    let legacy_path = state
        .join("pending-document-updates")
        .join(format!("{legacy_digest}.update"));
    fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
    fs::write(&legacy_path, &legacy_bytes).unwrap();

    let unrelated_legacy = state
        .join("pending-document-updates")
        .join("unrelated-other-doc.update");
    fs::write(&unrelated_legacy, b"keep-me").unwrap();

    let (hub, server) = start_agent(server_url, repo, state, web).await;
    let mut ws = connect_review_ws(&server).await;
    let _ = recv_json_matching(&mut ws, |v| v["type"] == "agentHello").await;
    ws.send(ClientWsMsg::Text(
        json!({ "type": "open", "path": file, "textBase64": "", "crdt": "yjs-v1" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();

    let _ = recv_json_matching(&mut ws, |v| v["type"] == "documentReady").await;
    let combined = merged_text.lock().unwrap().clone();
    assert!(
        combined.contains("\"NativeA\"") && combined.contains("\"LegacyB\""),
        "both native and legacy pending edits must be merged commutatively, got: {combined}"
    );
    assert!(
        !native_path.exists(),
        "confirmed native update must be removed"
    );
    assert!(
        !legacy_path.exists(),
        "confirmed legacy update must be removed"
    );
    assert!(
        unrelated_legacy.is_file(),
        "unrelated legacy update must NOT be touched"
    );

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regressions #4 & #5:
/// - Temporary 503 on `/api/tickets/{id}/snapshot` retries instead of opening an empty ticket.
/// - Archived/closed tickets open strictly read-only with snapshot text, zero server seeding,
///   and reject write attempts.
#[tokio::test]
async fn ticket_snapshot_retries_on_error_and_closed_ticket_is_strictly_readonly() {
    let tmp = TempDir::new("ticket-ro");
    let rel = "localisation/russian/tkt_l_russian.yml";
    let base_text = "l_russian:\n k1:0 \"TicketBase\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, base_text);
    let base_commit = git_ok(&repo, &["rev-parse", "HEAD"]);

    let ticket_id = uuid::Uuid::new_v4().to_string();
    let snapshot_calls = Arc::new(AtomicUsize::new(0));
    let binary_received = Arc::new(AtomicUsize::new(0));

    let calls_http = Arc::clone(&snapshot_calls);
    let bin_ws = Arc::clone(&binary_received);
    let ticket_http = ticket_id.clone();
    let ticket_ws = ticket_id.clone();
    let commit_http = base_commit.clone();

    let app = Router::new()
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({
                    "user": { "id": "u1", "displayName": "Tester", "roles": ["translator"] }
                }))
            }),
        )
        .route(
            "/health",
            get(|| async { Json(json!({ "ok": true, "version": "0.8.9-beta.7" })) }),
        )
        .route(
            &format!("/api/tickets/{ticket_http}/snapshot"),
            get(move || {
                let calls = Arc::clone(&calls_http);
                let ticket_http = ticket_http.clone();
                let commit_http = commit_http.clone();
                async move {
                    let n = calls.fetch_add(1, Ordering::AcqRel) + 1;
                    if n == 1 {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({ "error": "temporary 503" })),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "ticket": {
                                "id": ticket_http,
                                "status": "closed",
                                "archivedAt": "2026-01-01T00:00:00.000Z",
                                "baseCommit": commit_http,
                                "files": [rel]
                            },
                            "files": [{
                                "path": rel,
                                "ticketInitialised": false
                            }]
                        })),
                    )
                }
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let ticket_ws = ticket_ws.clone();
                let bin_ws = Arc::clone(&bin_ws);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = format!("ticket-{ticket_ws}:{rel}");
                        let _ = socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type": "synced",
                                    "protocol": 21,
                                    "version": "test",
                                    "documentId": doc_id,
                                    "canSeed": true,
                                    "reservations": [],
                                    "commentThreads": [],
                                    "suggestions": [],
                                    "presences": [],
                                    "directory": [],
                                    "identity": { "id": "u1", "displayName": "Tester", "roles": ["translator"] }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        while let Some(Ok(frame)) = socket.next().await {
                            if let ServerWsMsg::Binary(bytes) = frame
                                && bytes.len() > 2
                            {
                                bin_ws.fetch_add(1, Ordering::AcqRel);
                            }
                        }
                    })
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (hub, server) = start_agent(format!("ws://127.0.0.1:{port}"), repo, state, web).await;
    let mut ws = connect_review_ws(&server).await;
    let _ = recv_json_matching(&mut ws, |v| v["type"] == "agentHello").await;
    ws.send(ClientWsMsg::Text(
        json!({
            "type": "open",
            "path": file,
            "ticketId": ticket_id,
            "textBase64": "",
            "crdt": "yjs-v1"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    // First attempt hits 503 -> room retries and eventually loads the closed ticket read-only.
    let sync = recv_json_matching(&mut ws, |v| v["type"] == "documentSync").await;
    let _ = recv_json_matching(&mut ws, |v| v["type"] == "documentReady").await;
    assert!(
        snapshot_calls.load(Ordering::Acquire) >= 2,
        "room must retry /snapshot after initial 503 instead of ignoring the error"
    );

    // Decode synced CRDT payload: must contain `base_text` hydrated locally!
    let sync_bytes = BASE64
        .decode(sync["updateBase64"].as_str().unwrap())
        .unwrap();
    let (cdoc, ctext) = eaw_agent::crdt::text_document();
    cdoc.transact_mut()
        .apply_update(eaw_agent::crdt::decode_text_update(&sync_bytes).unwrap())
        .unwrap();
    assert_eq!(ctext.get_string(&cdoc.transact()), base_text);

    // Editing a closed/archived ticket must be rejected locally with an error.
    ws.send(ClientWsMsg::Text(
        json!({
            "type": "edit",
            "path": file,
            "positionByte": 0,
            "deleteBytes": 0,
            "insertBase64": BASE64.encode("# illegal")
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let err = recv_json_matching(&mut ws, |v| v["type"] == "error").await;
    assert!(
        err["message"].as_str().unwrap_or("").contains("недоступна"),
        "unexpected error for closed ticket edit: {err}"
    );
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        binary_received.load(Ordering::Acquire),
        0,
        "closed/archived ticket must NEVER send binary seed or edit updates to server"
    );

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regression #10: Corrupt pending recovery file notifies the already-attached client
/// immediately instead of blocking on `rx.recv().await`.
#[tokio::test]
async fn corrupt_recovery_file_notifies_attached_client_immediately() {
    let tmp = TempDir::new("corrupt-rec");
    let rel = "localisation/russian/corrupt_l_russian.yml";
    let (repo, state, web, file) = init_repo(&tmp, rel, "l_russian:\n k1:0 \"Ok\"\n");

    let app = Router::new()
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({
                    "user": { "id": "u1", "displayName": "Tester", "roles": ["translator"] }
                }))
            }),
        )
        .route(
            "/health",
            get(|| async { Json(json!({ "ok": true, "version": "0.8.9-beta.7" })) }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_url = format!("ws://127.0.0.1:{port}");
    let srv_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let doc_id = format!("main:{rel}");
    let prefix = hex::encode(Sha256::digest(json!([&repo, "main"]).to_string()));
    let native_id = hex::encode(Sha256::digest(
        json!([&server_url, "u1", &doc_id]).to_string(),
    ));
    let native_path = state
        .join("native-pending-document-updates")
        .join(format!("{prefix}-{native_id}.update"));
    fs::create_dir_all(native_path.parent().unwrap()).unwrap();
    fs::write(&native_path, b"\xFF\xFF\xFFcorrupt-crdt-payload").unwrap();

    let (hub, server) = start_agent(server_url, repo, state, web).await;
    let mut ws = connect_review_ws(&server).await;
    let _ = recv_json_matching(&mut ws, |v| v["type"] == "agentHello").await;
    ws.send(ClientWsMsg::Text(
        json!({ "type": "open", "path": file, "textBase64": "", "crdt": "yjs-v1" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();

    let status = recv_json_matching(&mut ws, |v| {
        v["type"] == "documentStatus" && v["status"] == "error"
    })
    .await;
    assert!(
        status["message"]
            .as_str()
            .unwrap_or("")
            .contains("восстановление"),
        "expected recovery read error status, got: {status}"
    );

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regression #12: A >8 MiB (<=12 MiB) no-op `reviewUpdate` full-state replay from `apps/review`
/// is ignored silently for an editor client without emitting a size error or sending binary frames.
#[tokio::test]
async fn large_noop_review_replay_over_8mib_is_ignored_silently() {
    let tmp = TempDir::new("large-noop");
    let rel = "localisation/russian/big_noop_l_russian.yml";
    let clean_text = "l_russian:\n k1:0 \"Ok\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, clean_text);

    // Build a realistic Yjs/yrs CRDT state whose visible text is small (`clean_text`)
    // while accumulated tombstone history pushes the encoded full state to ~10 MiB
    // (>8 MiB server update limit, and >12 MiB in Base64, within 16 MiB local WS limit).
    let (srv_doc, srv_text) = eaw_agent::crdt::text_document();
    let full_bytes = {
        let mut txn = srv_doc.transact_mut();
        srv_text.insert(&mut txn, 0, clean_text);
        let chunk = "a".repeat(256 * 1024);
        for _ in 0..40 {
            // Insert + delete keeps history tombstones in CRDT state while visible text stays clean.
            let len = srv_text.len(&txn);
            srv_text.insert(&mut txn, len, &chunk);
            srv_text.remove_range(&mut txn, len, chunk.len() as u32);
        }
        txn.encode_state_as_update_v1(&StateVector::default())
    };
    let encoded_replay = BASE64.encode(&full_bytes);
    assert!(
        full_bytes.len() > 9 * 1024 * 1024
            && full_bytes.len() <= eaw_core::constants::MAX_MESSAGE_BYTES,
        "test fixture must be ~10 MiB (between 9 MiB and 12 MiB), got {} bytes",
        full_bytes.len()
    );
    assert!(
        encoded_replay.len() > eaw_core::constants::MAX_MESSAGE_BYTES,
        "base64 reviewUpdate message must exceed legacy 12 MiB cap to verify 16 MiB local WS limit, got {} bytes",
        encoded_replay.len()
    );

    let binary_received = Arc::new(AtomicUsize::new(0));
    let bin_ws = Arc::clone(&binary_received);
    let full_ws = full_bytes.clone();

    let app = Router::new()
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({
                    "user": { "id": "u1", "displayName": "Tester", "roles": ["translator"] }
                }))
            }),
        )
        .route(
            "/health",
            get(|| async { Json(json!({ "ok": true, "version": "0.8.9-beta.7" })) }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let full_ws = full_ws.clone();
                let bin_ws = Arc::clone(&bin_ws);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = format!("main:{rel}");
                        let _ = socket.send(ServerWsMsg::Binary(full_ws.into())).await;
                        let _ = socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type": "synced",
                                    "protocol": 21,
                                    "version": "test",
                                    "documentId": doc_id,
                                    "canSeed": false,
                                    "reservations": [],
                                    "commentThreads": [],
                                    "suggestions": [],
                                    "presences": [],
                                    "directory": [],
                                    "identity": { "id": "u1", "displayName": "Tester", "roles": ["translator"] }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        while let Some(Ok(frame)) = socket.next().await {
                            match frame {
                                ServerWsMsg::Binary(bytes) if bytes.len() > 2 => {
                                    bin_ws.fetch_add(1, Ordering::AcqRel);
                                }
                                ServerWsMsg::Text(txt) => {
                                    let val: Value = serde_json::from_str(&txt).unwrap_or_default();
                                    if val["type"] == "personal-projection-get" {
                                        let _ = socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type": "personal-projection",
                                                    "documentId": doc_id,
                                                    "requestId": val["requestId"],
                                                    "subjectAuthorId": "u1",
                                                    "revision": sha256_hex(clean_text),
                                                    "textBase64": BASE64.encode(clean_text)
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await;
                                    }
                                }
                                _ => {}
                            }
                        }
                    })
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (hub, server) = start_agent(format!("ws://127.0.0.1:{port}"), repo, state, web).await;
    let mut ws = connect_review_ws(&server).await;
    let _ = recv_json_matching(&mut ws, |v| v["type"] == "agentHello").await;
    ws.send(ClientWsMsg::Text(
        json!({ "type": "open", "path": file, "textBase64": "", "crdt": "yjs-v1" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let _ = recv_json_matching(&mut ws, |v| v["type"] == "documentReady").await;

    // Send full ~10 MiB (>12 MiB base64) no-op replay from editor client.
    ws.send(ClientWsMsg::Text(
        json!({
            "type": "reviewUpdate",
            "path": file,
            "documentId": format!("main:{rel}"),
            "updateBase64": encoded_replay
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    // Verify the WebSocket stayed open (not closed with 1008/1009), no error arrived,
    // no binary frame was sent for the no-op replay, and a subsequent command succeeds.
    ws.send(ClientWsMsg::Text(
        json!({
            "type": "snapshot",
            "path": file,
            "textBase64": BASE64.encode("l_russian:\n k1:0 \"AfterReplay\"\n")
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let follow_up_sync = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(frame)) = ws.next().await {
            if let ClientWsMsg::Text(txt) = frame
                && let Ok(val) = serde_json::from_str::<Value>(&txt)
            {
                assert_ne!(
                    val["type"], "error",
                    "no-op >8 MiB replay must be ignored silently, got error: {val}"
                );
                if val["type"] == "documentSync" {
                    return val;
                }
            }
        }
        panic!("WebSocket closed unexpectedly after large no-op replay");
    })
    .await
    .expect("expected follow-up documentSync proving WS remained open and responsive");
    let synced_bytes = BASE64
        .decode(follow_up_sync["updateBase64"].as_str().unwrap())
        .unwrap();
    let (check_doc, check_text) = eaw_agent::crdt::text_document();
    check_doc
        .transact_mut()
        .apply_update(eaw_agent::crdt::decode_text_update(&full_bytes).unwrap())
        .unwrap();
    check_doc
        .transact_mut()
        .apply_update(eaw_agent::crdt::decode_text_update(&synced_bytes).unwrap())
        .unwrap();
    assert!(
        check_text
            .get_string(&check_doc.transact())
            .contains("AfterReplay")
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        while binary_received.load(Ordering::Acquire) < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("follow-up edit must reach the server");
    assert_eq!(
        binary_received.load(Ordering::Acquire),
        1,
        "only the follow-up edit (not the no-op replay) should reach the server"
    );

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regression #13: If disk reverts to `baseline` while `receive_disk_merge` is queued on
/// `CheckoutGate`, the room clears `disk_changed`, re-requests `personal-projection-get`,
/// and completes to `documentReady` instead of staying stuck in `awaiting_projection`.
#[tokio::test]
async fn disk_merge_reverted_to_baseline_recovers_to_document_ready() {
    let tmp = TempDir::new("disk-revert");
    let rel = "localisation/russian/revert_l_russian.yml";
    let base_text = "l_russian:\n k1:0 \"Base\"\n";
    let external_text = "l_russian:\n k1:0 \"ExternalTemp\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, base_text);

    // Save a verified merge-base snapshot matching `base_text`, then modify disk to `external_text`.
    let head = git_ok(&repo, &["rev-parse", "HEAD"]);
    let identity = repo.to_string_lossy().to_lowercase();
    let repo_hash = hex::encode(Sha256::digest(identity));
    let ws_hash = hex::encode(Sha256::digest("main"));
    let file_hash = hex::encode(Sha256::digest(rel));
    let snap_path = state
        .join("merge-bases")
        .join(&repo_hash[..20])
        .join(&ws_hash[..16])
        .join(format!("{file_hash}.json"));
    fs::create_dir_all(snap_path.parent().unwrap()).unwrap();
    fs::write(
        &snap_path,
        json!({
            "schema": 1,
            "repository": repo,
            "workspace": "main",
            "head": head,
            "relativePath": rel,
            "savedAt": "2026-01-01T00:00:00Z",
            "textBase64": BASE64.encode(base_text)
        })
        .to_string(),
    )
    .unwrap();
    write_bom_file(&file, external_text);

    let merge_seen = Arc::new(Notify::new());
    let allow_merge_reply = Arc::new(Notify::new());
    let proj_reqs = Arc::new(AtomicUsize::new(0));

    let tx_merge = Arc::clone(&merge_seen);
    let rx_merge = Arc::clone(&allow_merge_reply);
    let proj_counter = Arc::clone(&proj_reqs);

    let app = Router::new()
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({
                    "user": { "id": "u1", "displayName": "Tester", "roles": ["translator"] }
                }))
            }),
        )
        .route(
            "/health",
            get(|| async { Json(json!({ "ok": true, "version": "0.8.9-beta.7" })) }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let tx_merge = Arc::clone(&tx_merge);
                let rx_merge = Arc::clone(&rx_merge);
                let proj_counter = Arc::clone(&proj_counter);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = format!("main:{rel}");
                        let (doc, text) = eaw_agent::crdt::text_document();
                        let init_upd = {
                            let mut txn = doc.transact_mut();
                            text.insert(&mut txn, 0, base_text);
                            txn.encode_state_as_update_v1(&StateVector::default())
                        };
                        let _ = socket.send(ServerWsMsg::Binary(init_upd.into())).await;
                        let _ = socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type": "synced",
                                    "protocol": 21,
                                    "version": "test",
                                    "documentId": doc_id,
                                    "canSeed": false,
                                    "reservations": [],
                                    "commentThreads": [],
                                    "suggestions": [],
                                    "presences": [],
                                    "directory": [],
                                    "identity": { "id": "u1", "displayName": "Tester", "roles": ["translator"] }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        while let Some(Ok(frame)) = socket.next().await {
                            if let ServerWsMsg::Text(txt) = frame {
                                let val: Value = serde_json::from_str(&txt).unwrap_or_default();
                                match val["type"].as_str() {
                                    Some("personal-projection-get") => {
                                        proj_counter.fetch_add(1, Ordering::AcqRel);
                                        let _ = socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type": "personal-projection",
                                                    "documentId": doc_id,
                                                    "requestId": val["requestId"],
                                                    "subjectAuthorId": "u1",
                                                    "revision": sha256_hex(base_text),
                                                    "textBase64": BASE64.encode(base_text)
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await;
                                    }
                                    Some("disk-merge-check") => {
                                        tx_merge.notify_one();
                                        rx_merge.notified().await;
                                        let patch =
                                            encode_merge_text(base_text, external_text).unwrap();
                                        let _ = socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type": "disk-merge-result",
                                                    "requestId": val["requestId"],
                                                    "sharedHash": val["sharedHash"],
                                                    "mergeRevision": "r1",
                                                    "stale": false,
                                                    "conflicts": [],
                                                    "textPatches": {
                                                        "sharedText": patch,
                                                        "personalText": patch
                                                    }
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    })
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (hub, server) = start_agent(format!("ws://127.0.0.1:{port}"), repo, state, web).await;
    let mut ws = connect_review_ws(&server).await;
    let _ = recv_json_matching(&mut ws, |v| v["type"] == "agentHello").await;
    ws.send(ClientWsMsg::Text(
        json!({ "type": "open", "path": file, "textBase64": "", "crdt": "yjs-v1" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(5), merge_seen.notified())
        .await
        .expect("disk-merge-check should be requested");

    // Hold CheckoutGate, let disk-merge-result park at the gate, revert file on disk back
    // to `base_text`, then release the gate.
    let permit = hub.checkout_gate().batch_write().await.unwrap();
    allow_merge_reply.notify_one();
    let _ = recv_json_matching(&mut ws, |v| {
        v["type"] == "externalConflictReset" && v["source"] == "disk"
    })
    .await;
    write_bom_file(&file, base_text);
    drop(permit);

    // Room must re-request projection and emit `documentReady` instead of stranding in awaiting_projection!
    let _ = recv_json_matching(&mut ws, |v| v["type"] == "documentReady").await;
    assert!(
        proj_reqs.load(Ordering::Acquire) >= 2,
        "room must re-request personal projection after disk reverted to baseline"
    );

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regression #17: Transitioning `git-status` from `file-outdated` to `current`
/// re-publishes `reservationSnapshot` with `canUpdate: true`.
#[tokio::test]
async fn git_status_transition_republishes_reservation_can_update() {
    let tmp = TempDir::new("res-can-update");
    let rel = "localisation/russian/res_upd_l_russian.yml";
    let base = "l_russian:\n k1:0 \"Text\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, base);
    let head = git_ok(&repo, &["rev-parse", "HEAD"]);
    let head_ws = head.clone();

    let send_current = Arc::new(Notify::new());
    let rx_current = Arc::clone(&send_current);
    let sent_current = Arc::new(AtomicBool::new(false));
    let sent_flag = Arc::clone(&sent_current);

    let app = Router::new()
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({
                    "user": { "id": "u1", "displayName": "Tester", "roles": ["translator"] }
                }))
            }),
        )
        .route(
            "/health",
            get(|| async { Json(json!({ "ok": true, "version": "0.8.9-beta.7" })) }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let head_ws = head_ws.clone();
                let rx_current = Arc::clone(&rx_current);
                let sent_flag = Arc::clone(&sent_flag);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = format!("main:{rel}");
                        let _ = socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type": "synced",
                                    "protocol": 21,
                                    "version": "test",
                                    "documentId": doc_id,
                                    "canSeed": false,
                                    "reservationUpdates": true,
                                    "reservations": [],
                                    "commentThreads": [],
                                    "suggestions": [],
                                    "presences": [],
                                    "directory": [],
                                    "identity": { "id": "u1", "displayName": "Tester", "roles": ["translator"] },
                                    "git": {
                                        "status": "file-outdated",
                                        "branch": "main",
                                        "localHead": head_ws,
                                        "remoteHead": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                                        "checkedAt": 1700000000000u64
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        rx_current.notified().await;
                        sent_flag.store(true, Ordering::Release);
                        let _ = socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type": "git-status",
                                    "status": "current",
                                    "branch": "main",
                                    "localHead": head_ws,
                                    "remoteHead": head_ws,
                                    "checkedAt": 1700000005000u64
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        while let Some(Ok(frame)) = socket.next().await {
                            if let ServerWsMsg::Text(txt) = frame {
                                let val: Value = serde_json::from_str(&txt).unwrap_or_default();
                                if val["type"] == "personal-projection-get" {
                                    let _ = socket
                                        .send(ServerWsMsg::Text(
                                            json!({
                                                "type": "personal-projection",
                                                "documentId": doc_id,
                                                "requestId": val["requestId"],
                                                "subjectAuthorId": "u1",
                                                "revision": sha256_hex(base),
                                                "textBase64": BASE64.encode(base)
                                            })
                                            .to_string()
                                            .into(),
                                        ))
                                        .await;
                                }
                            }
                        }
                    })
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (hub, server) = start_agent(format!("ws://127.0.0.1:{port}"), repo, state, web).await;
    let mut ws = connect_review_ws(&server).await;
    let _ = recv_json_matching(&mut ws, |v| v["type"] == "agentHello").await;
    ws.send(ClientWsMsg::Text(
        json!({ "type": "open", "path": file, "textBase64": "", "crdt": "yjs-v1" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();

    let first_res = recv_json_matching(&mut ws, |v| v["type"] == "reservationSnapshot").await;
    assert_eq!(first_res["canUpdate"], false);

    send_current.notify_one();
    let updated_res = recv_json_matching(&mut ws, |v| {
        v["type"] == "reservationSnapshot" && v["canUpdate"] == true
    })
    .await;
    assert_eq!(updated_res["canUpdate"], true);
    assert!(sent_current.load(Ordering::Acquire));

    server.close().await;
    hub.close().await;
    srv_task.abort();
}
