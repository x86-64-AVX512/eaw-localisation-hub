#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::WebSocketUpgrade;
use axum::extract::ws::Message as ServerWsMsg;
use axum::routing::get;
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use eaw_agent::agent_hub::AgentHub;
use eaw_agent::cli_api::CliApi;
use eaw_agent::codex::assistant::CodexLocalisationAssistant;
use eaw_agent::config::AgentOptions;
use eaw_agent::diff_cache::DiffCache;
use eaw_agent::repo_sync::{SyncHubBridge, has_pending_workspace_recovery_for_server};
use eaw_agent::review_server::{ReviewServerHandle, ReviewServerOptions};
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
        let dir = std::env::temp_dir().join(format!("eaw-3e5-{prefix}-{}", uuid::Uuid::new_v4()));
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

/// Regression #1: Real server `draft` ticket returns `"archivedAt": ""` (empty string, not null).
/// The agent MUST treat it as writable, seed it from `baseCommit`, and accept edits.
#[tokio::test]
async fn draft_ticket_with_empty_string_archived_at_is_writable_and_seeds() {
    let tmp = TempDir::new("draft-ticket");
    let rel = "localisation/russian/draft_l_russian.yml";
    let base_text = "l_russian:\n k1:0 \"DraftBase\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, base_text);
    let base_commit = git_ok(&repo, &["rev-parse", "HEAD"]);
    let ticket_id = uuid::Uuid::new_v4().to_string();

    let server_text = Arc::new(Mutex::new(String::new()));
    let srv_store = Arc::clone(&server_text);
    let tid_http = ticket_id.clone();
    let tid_ws = ticket_id.clone();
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
            &format!("/api/tickets/{tid_http}/snapshot"),
            get(move || {
                let tid_http = tid_http.clone();
                let commit_http = commit_http.clone();
                async move {
                    Json(json!({
                        "ticket": {
                            "id": tid_http,
                            "status": "draft",
                            "archivedAt": "",
                            "baseCommit": commit_http,
                            "files": [rel]
                        },
                        "files": [{
                            "path": rel,
                            "ticketInitialised": false
                        }]
                    }))
                }
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let tid_ws = tid_ws.clone();
                let srv_store = Arc::clone(&srv_store);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = format!("ticket-{tid_ws}:{rel}");
                        let (sdoc, stext) = eaw_agent::crdt::text_document();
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
                            match frame {
                                ServerWsMsg::Binary(bytes) if bytes.len() > 2 => {
                                    let upd = eaw_agent::crdt::decode_text_update(&bytes).unwrap();
                                    sdoc.transact_mut().apply_update(upd).unwrap();
                                    *srv_store.lock().unwrap() =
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

    let _ = recv_json_matching(&mut ws, |v| v["type"] == "documentReady").await;
    assert_eq!(
        *server_text.lock().unwrap(),
        base_text,
        "draft ticket with archivedAt=\"\" must seed baseCommit to server"
    );

    // Edit the draft ticket and verify it reaches the server.
    let edited = "l_russian:\n k1:0 \"DraftEdited\"\n";
    ws.send(ClientWsMsg::Text(
        json!({
            "type": "snapshot",
            "path": file,
            "textBase64": BASE64.encode(edited)
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while *server_text.lock().unwrap() != edited {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("draft ticket edit must be accepted and sent to server");

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regression #7: Receiving `git-status: conflict` in an already-initialized clean room
/// (`awaiting_projection == false`) must still block Git Sync.
#[tokio::test]
async fn git_status_conflict_on_initialized_room_blocks_git_sync() {
    let tmp = TempDir::new("conflict-block");
    let rel = "localisation/russian/conf_l_russian.yml";
    let base = "l_russian:\n k1:0 \"Clean\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, base);
    let head = git_ok(&repo, &["rev-parse", "HEAD"]);
    let head_ws = head.clone();

    let send_conflict = Arc::new(Notify::new());
    let rx_conflict = Arc::clone(&send_conflict);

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
                let rx_conflict = Arc::clone(&rx_conflict);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = format!("main:{rel}");
                        let (doc, text) = eaw_agent::crdt::text_document();
                        let init = {
                            let mut txn = doc.transact_mut();
                            text.insert(&mut txn, 0, base);
                            txn.encode_state_as_update_v1(&StateVector::default())
                        };
                        let _ = socket.send(ServerWsMsg::Binary(init.into())).await;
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
                                    "identity": { "id": "u1", "displayName": "Tester", "roles": ["translator"] },
                                    "git": {
                                        "status": "current",
                                        "branch": "main",
                                        "localHead": head_ws,
                                        "remoteHead": head_ws,
                                        "checkedAt": 1700000000000u64
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        loop {
                            tokio::select! {
                                _ = rx_conflict.notified() => {
                                    let _ = socket
                                        .send(ServerWsMsg::Text(
                                            json!({
                                                "type": "git-status",
                                                "status": "conflict",
                                                "branch": "main",
                                                "localHead": head_ws,
                                                "remoteHead": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                                                "checkedAt": 1700000005000u64,
                                                "conflicts": []
                                            })
                                            .to_string()
                                            .into(),
                                        ))
                                        .await;
                                }
                                frame = socket.next() => {
                                    let Some(Ok(frame)) = frame else { break; };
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
    assert_eq!(hub.review_blocker_reason(), None);

    send_conflict.notify_one();
    let _ = recv_json_matching(&mut ws, |v| {
        v["type"] == "documentStatus" && v["status"] == "git-conflict"
    })
    .await;
    assert_eq!(
        hub.review_blocker_reason(),
        Some("syncing"),
        "git-status: conflict must block Git Sync even on an initialized clean room"
    );

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regressions #8 & #13:
/// - Legacy JS `merge-bases/*.json` without `head` does NOT falsely mark a clean checkout dirty.
/// - `personal-projection-get` sends `sharedRevision`/`gitBaseRevision` and resolves `sameAs: "shared"`
///   and incremental `baseSource` + `patch` responses without needing `textBase64`.
#[tokio::test]
async fn legacy_merge_base_without_head_and_projection_delta_same_as_work() {
    let tmp = TempDir::new("legacy-base-delta");
    let rel = "localisation/russian/delta_l_russian.yml";
    let current_head_text = "l_russian:\n k1:0 \"CommitB\"\n";
    let stale_js_base = "l_russian:\n k1:0 \"CommitA\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, current_head_text);

    // Write a legacy JS merge-base JSON (no `head` field!) from older CommitA while disk matches CommitB.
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
            "relativePath": rel,
            "savedAt": "2026-01-01T00:00:00Z",
            "textBase64": BASE64.encode(stale_js_base)
        })
        .to_string(),
    )
    .unwrap();

    let saw_shared_revision = Arc::new(AtomicBool::new(false));
    let saw_git_revision = Arc::new(AtomicBool::new(false));
    let disk_merge_requested = Arc::new(AtomicBool::new(false));
    let shared_flag = Arc::clone(&saw_shared_revision);
    let git_flag = Arc::clone(&saw_git_revision);
    let merge_flag = Arc::clone(&disk_merge_requested);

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
                let shared_flag = Arc::clone(&shared_flag);
                let git_flag = Arc::clone(&git_flag);
                let merge_flag = Arc::clone(&merge_flag);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = format!("main:{rel}");
                        let (doc, text) = eaw_agent::crdt::text_document();
                        let init = {
                            let mut txn = doc.transact_mut();
                            text.insert(&mut txn, 0, current_head_text);
                            txn.encode_state_as_update_v1(&StateVector::default())
                        };
                        let _ = socket.send(ServerWsMsg::Binary(init.into())).await;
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
                                if val["type"] == "disk-merge-check" {
                                    merge_flag.store(true, Ordering::Release);
                                } else if val["type"] == "personal-projection-get" {
                                    let expected_rev = sha256_hex(current_head_text);
                                    if val["sharedRevision"].as_str() == Some(expected_rev.as_str())
                                    {
                                        shared_flag.store(true, Ordering::Release);
                                    }
                                    if val["gitBaseRevision"].as_str()
                                        == Some(expected_rev.as_str())
                                    {
                                        git_flag.store(true, Ordering::Release);
                                    }
                                    // Reply with `sameAs: "shared"` and NO `textBase64`!
                                    let _ = socket
                                        .send(ServerWsMsg::Text(
                                            json!({
                                                "type": "personal-projection",
                                                "documentId": doc_id,
                                                "requestId": val["requestId"],
                                                "subjectAuthorId": "u1",
                                                "revision": expected_rev,
                                                "sameAs": "shared",
                                                "baseRevision": expected_rev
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

    let _ = recv_json_matching(&mut ws, |v| v["type"] == "documentReady").await;
    assert!(saw_shared_revision.load(Ordering::Acquire));
    assert!(saw_git_revision.load(Ordering::Acquire));
    assert!(
        !disk_merge_requested.load(Ordering::Acquire),
        "legacy merge-base without head must NOT trigger disk-merge on a clean checkout"
    );

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regressions #6 & #11:
/// - Ticket pending recovery uses a dedicated `ticket-` prefix and does NOT block workspace Git Sync.
/// - When a ticket becomes closed while a pending recovery exists, the recovery is preserved in
///   `.readonly-ticket-*.bak` and the ticket still opens to `documentReady` read-only.
#[tokio::test]
async fn closed_ticket_pending_recovery_quarantines_and_does_not_block_git_sync() {
    let tmp = TempDir::new("closed-tkt-rec");
    let rel = "localisation/russian/closed_rec_l_russian.yml";
    let base_text = "l_russian:\n k1:0 \"Base\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, base_text);
    let base_commit = git_ok(&repo, &["rev-parse", "HEAD"]);
    let ticket_id = uuid::Uuid::new_v4().to_string();
    let tid_http = ticket_id.clone();
    let tid_ws = ticket_id.clone();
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
            &format!("/api/tickets/{tid_http}/snapshot"),
            get(move || {
                let tid_http = tid_http.clone();
                let commit_http = commit_http.clone();
                async move {
                    Json(json!({
                        "ticket": {
                            "id": tid_http,
                            "status": "closed",
                            "archivedAt": "2026-01-01T00:00:00Z",
                            "baseCommit": commit_http,
                            "files": [rel]
                        },
                        "files": [{
                            "path": rel,
                            "ticketInitialised": false
                        }]
                    }))
                }
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let tid_ws = tid_ws.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = format!("ticket-{tid_ws}:{rel}");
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
                        while let Some(Ok(_)) = socket.next().await {}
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

    // Place a pending native ticket recovery file under the dedicated `ticket-` prefix.
    let doc_id = format!("ticket-{ticket_id}:{rel}");
    let canon_id = hex::encode(Sha256::digest(
        json!([&server_url, "u1", &doc_id]).to_string(),
    ));
    let rec_dir = state.join("native-pending-document-updates");
    fs::create_dir_all(&rec_dir).unwrap();
    let ticket_rec = rec_dir.join(format!("ticket-{canon_id}.update"));
    let (pdoc, ptext) = eaw_agent::crdt::text_document();
    let pending_bytes = {
        let mut txn = pdoc.transact_mut();
        ptext.insert(&mut txn, 0, "l_russian:\n k1:0 \"UnconfirmedTicketEdit\"\n");
        txn.encode_state_as_update_v1(&StateVector::default())
    };
    fs::write(&ticket_rec, &pending_bytes).unwrap();

    // Ticket recovery MUST NOT block main workspace Git Sync!
    assert!(!has_pending_workspace_recovery_for_server(
        &state,
        &repo,
        "main",
        Some(&server_url)
    ));

    let (hub, server) = start_agent(server_url, repo, state, web).await;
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

    let notice = recv_json_matching(&mut ws, |v| v["type"] == "notice").await;
    assert!(
        notice["message"]
            .as_str()
            .unwrap_or("")
            .contains("readonly-ticket"),
        "expected quarantine notice with backup path, got: {notice}"
    );
    let sync_msg = recv_json_matching(&mut ws, |v| v["type"] == "documentSync").await;
    assert_eq!(
        sync_msg["reset"], true,
        "authoritative closed-ticket rebuild must signal reset=true to discard stale Review Y.Doc"
    );
    let sync_bytes = BASE64
        .decode(sync_msg["updateBase64"].as_str().unwrap())
        .unwrap();
    let (verify_doc, verify_text) = eaw_agent::crdt::text_document();
    verify_doc
        .transact_mut()
        .apply_update(eaw_agent::crdt::decode_text_update(&sync_bytes).unwrap())
        .unwrap();
    let rendered = verify_text.get_string(&verify_doc.transact());
    assert_eq!(
        rendered, base_text,
        "closed ticket documentSync must contain ONLY confirmed base text, never quarantined recovery"
    );
    assert!(
        !rendered.contains("UnconfirmedTicketEdit"),
        "unconfirmed recovery edit must be dropped from live Doc after readonly-ticket quarantine"
    );
    let _ = recv_json_matching(&mut ws, |v| v["type"] == "documentReady").await;
    assert!(!ticket_rec.exists());
    let has_bak = fs::read_dir(&rec_dir)
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().contains("readonly-ticket-"));
    assert!(has_bak, "pending ticket update must be preserved as .bak");

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regression #6: Reverting disk back to `baseline` BEFORE `disk-merge-result` arrives
/// (handled via `check_disk()`) must clear `disk_changed`, request `personal-projection-get`,
/// and reach `documentReady`.
#[tokio::test]
async fn check_disk_revert_to_baseline_before_merge_result_reaches_document_ready() {
    let tmp = TempDir::new("check-disk-revert");
    let rel = "localisation/russian/cd_rev_l_russian.yml";
    let base_text = "l_russian:\n k1:0 \"Base\"\n";
    let external_text = "l_russian:\n k1:0 \"DirtyExternal\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, base_text);

    // Save verified merge-base for current HEAD, then dirty the file on disk.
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
    let tx_merge = Arc::clone(&merge_seen);
    let proj_reqs = Arc::new(AtomicUsize::new(0));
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
                let proj_counter = Arc::clone(&proj_counter);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = format!("main:{rel}");
                        let (doc, text) = eaw_agent::crdt::text_document();
                        let init = {
                            let mut txn = doc.transact_mut();
                            text.insert(&mut txn, 0, base_text);
                            txn.encode_state_as_update_v1(&StateVector::default())
                        };
                        let _ = socket.send(ServerWsMsg::Binary(init.into())).await;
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
                                if val["type"] == "disk-merge-check" {
                                    // Deliberately hold off replying so the user reverts disk first!
                                    tx_merge.notify_one();
                                } else if val["type"] == "personal-projection-get" {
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
        .expect("disk-merge-check should be sent");

    // Revert the file back to `base_text` BEFORE any `disk-merge-result` arrives!
    write_bom_file(&file, base_text);

    // Watcher -> `check_disk()` -> `handle_disk_reverted_to_baseline()` -> `request_projection()` -> `documentReady`!
    let _ = recv_json_matching(&mut ws, |v| v["type"] == "documentReady").await;
    assert!(proj_reqs.load(Ordering::Acquire) >= 2);

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regression 3E-6 #3: Rejecting an oversized (>8 MiB) `reviewUpdate` locks the tab in
/// `crdt-desynced` and rejects subsequent dependent CRDT edits from that tab instead of
/// forwarding unintegrated updates to the server.
#[tokio::test]
async fn rejected_oversized_review_update_desyncs_tab_and_blocks_dependent_edits() {
    let tmp = TempDir::new("crdt-desync");
    let rel = "localisation/russian/desync_l_russian.yml";
    let base = "l_russian:\n k1:0 \"Base\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, base);

    let (srv_doc, srv_text) = eaw_agent::crdt::text_document();
    let init_bytes = {
        let mut txn = srv_doc.transact_mut();
        srv_text.insert(&mut txn, 0, base);
        txn.encode_state_as_update_v1(&StateVector::default())
    };
    let init_ws = init_bytes.clone();
    let binary_received = Arc::new(AtomicUsize::new(0));
    let bin_ws = Arc::clone(&binary_received);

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
                let init_ws = init_ws.clone();
                let bin_ws = Arc::clone(&bin_ws);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = format!("main:{rel}");
                        let _ = socket.send(ServerWsMsg::Binary(init_ws.into())).await;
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
                                                    "revision": sha256_hex(base),
                                                    "textBase64": BASE64.encode(base)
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

    // Simulate Review's local Y.Doc inserting >8 MiB (8.2 MiB), then typing a small follow-up edit.
    let (tab_doc, tab_text) = eaw_agent::crdt::text_document();
    tab_doc
        .transact_mut()
        .apply_update(eaw_agent::crdt::decode_text_update(&init_bytes).unwrap())
        .unwrap();
    let huge_update = {
        let mut txn = tab_doc.transact_mut();
        let huge = "X".repeat(8 * 1024 * 1024 + 200 * 1024);
        tab_text.insert(&mut txn, 0, &huge);
        txn.encode_update_v1()
    };
    let dependent_update = {
        let mut txn = tab_doc.transact_mut();
        tab_text.insert(&mut txn, 10, "small_followup");
        txn.encode_update_v1()
    };

    ws.send(ClientWsMsg::Text(
        json!({
            "type": "reviewUpdate",
            "path": file,
            "documentId": format!("main:{rel}"),
            "updateBase64": BASE64.encode(&huge_update)
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let status = recv_json_matching(&mut ws, |v| {
        v["type"] == "documentStatus" && v["status"] == "crdt-desynced"
    })
    .await;
    assert!(status["message"].as_str().unwrap_or("").contains("8 МиБ"));
    let _ = recv_json_matching(&mut ws, |v| v["type"] == "error").await;

    // Follow-up dependent edit from the same tab MUST be rejected and NOT sent to server.
    ws.send(ClientWsMsg::Text(
        json!({
            "type": "reviewUpdate",
            "path": file,
            "documentId": format!("main:{rel}"),
            "updateBase64": BASE64.encode(&dependent_update)
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let err2 = recv_json_matching(&mut ws, |v| v["type"] == "error").await;
    assert!(
        err2["message"]
            .as_str()
            .unwrap_or("")
            .contains("рассинхронизирована"),
        "expected desync error on dependent edit, got: {err2}"
    );
    // Follow-up `snapshot` command from the desynced tab MUST ALSO be rejected (#1).
    ws.send(ClientWsMsg::Text(
        json!({
            "type": "snapshot",
            "path": file,
            "textBase64": BASE64.encode("l_russian:\n k1:0 \"ShouldNotWrite\"\n")
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let err3 = recv_json_matching(&mut ws, |v| v["type"] == "error").await;
    assert!(
        err3["message"]
            .as_str()
            .unwrap_or("")
            .contains("недоступна"),
        "desynced tab must not execute snapshot writes, got: {err3}"
    );
    // Follow-up control commands like `historyRestore` from the desynced tab MUST ALSO be rejected (3E-8 #4).
    ws.send(ClientWsMsg::Text(
        json!({
            "type": "historyRestore",
            "path": file,
            "id": "rev-1",
            "headId": "head-1"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let err4 = recv_json_matching(&mut ws, |v| v["type"] == "error").await;
    assert!(
        err4["message"]
            .as_str()
            .unwrap_or("")
            .contains("рассинхронизирована"),
        "desynced tab must not execute historyRestore, got: {err4}"
    );
    assert_eq!(binary_received.load(Ordering::Acquire), 0);

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regression 3E-7 #12: Real HTTP delayed-body `POST /api/cli/v1/grants` where account
/// switches from Alice to Bob between receiving HTTP headers and finishing the body
/// MUST fail with `409 ACCOUNT_CHANGED` and create zero grants.
#[tokio::test]
async fn cli_grant_http_request_rejects_account_switch_during_delayed_body() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let tmp = TempDir::new("cli-grant-http-rev");
    let rel = "localisation/russian/cli_http_rev_l_russian.yml";
    let (repo, state, web, _file) = init_repo(&tmp, rel, "l_russian:\n k1:0 \"Ok\"\n");

    let active_token = Arc::new(Mutex::new("token-A".to_owned()));
    let app = Router::new()
        .route(
            "/api/auth/me",
            get(|headers: axum::http::HeaderMap| async move {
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
            "/health",
            get(|| async {
                Json(json!({ "ok": true, "version": "0.8.9-beta.7", "cliAutomation": true }))
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let tok_reader_state = Arc::clone(&active_token);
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
            move |_srv| {
                Ok(zeroize::Zeroizing::new(
                    tok_reader_state.lock().unwrap().clone(),
                ))
            },
        )
        .unwrap(),
    );
    hub.refresh_account().await.unwrap();
    let cli = CliApi::new(hub.clone(), state.clone());
    cli.change_settings(Some("write")).await.unwrap();
    let server = ReviewServerHandle::start(
        ReviewServerOptions {
            repo,
            state: state.clone(),
            workspace: "main".into(),
            user: "Alice".into(),
            color: "#6aa9ff".into(),
            web_root: web,
            review_host_dir: None,
            review_host_exe: None,
        },
        hub.clone(),
        cli.clone(),
        Arc::new(DiffCache::new(state.join("diff-cache"))),
        None,
        CodexLocalisationAssistant::new(None, None, None),
    )
    .await
    .unwrap();

    // Open a raw TCP connection with `Expect: 100-continue` so hyper/axum sends
    // `HTTP/1.1 100 Continue` ONLY after entering `handle_cli_route`, pinning Alice's
    // session revision, and beginning to poll the JSON body.
    let body = r#"{"minutes":15,"label":"DelayedGrant"}"#;
    let mut stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{}", server.port))
        .await
        .unwrap();
    let headers_part = format!(
        "POST /api/cli/v1/grants HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n",
        server.port,
        server.token,
        body.len()
    );
    stream.write_all(headers_part.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let mut interim = Vec::new();
    let mut chunk = [0u8; 256];
    tokio::time::timeout(Duration::from_secs(5), async {
        while !interim.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0, "connection closed before 100 Continue");
            interim.extend_from_slice(&chunk[..n]);
        }
    })
    .await
    .expect("timed out waiting for HTTP/1.1 100 Continue barrier");
    let interim_str = String::from_utf8_lossy(&interim);
    assert!(
        interim_str.starts_with("HTTP/1.1 100 Continue\r\n"),
        "expected deterministic 100 Continue barrier, got:\n{interim_str}"
    );

    // Switch account to Bob BEFORE sending the JSON body.
    *active_token.lock().unwrap() = "token-B".to_owned();
    hub.reload_review_credential().await.unwrap();

    // Now finish transmitting the body and read the final response with a timeout.
    stream.write_all(body.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let mut raw_resp = String::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_string(&mut raw_resp))
        .await
        .expect("timed out reading final 409 response")
        .unwrap();
    assert!(
        raw_resp.starts_with("HTTP/1.1 409 "),
        "delayed-body grant request across account switch must fail with 409, got:\n{raw_resp}"
    );
    assert!(
        raw_resp.contains("ACCOUNT_CHANGED"),
        "expected ACCOUNT_CHANGED error code, got:\n{raw_resp}"
    );
    assert!(
        cli.list_grants()["grants"].as_array().unwrap().is_empty(),
        "no grant may be minted for Bob from Alice's in-flight request"
    );

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regression 3E-7 #2: If a writable ticket connects with `canSeed=false`, an empty
/// server CRDT state (`server_image` empty), and a non-empty `baseCommit` snapshot
/// (previous client failed after server set `seedClaimed=true`), the room MUST NOT
/// publish `documentReady` on an empty document.
#[tokio::test]
async fn ambiguous_unseeded_ticket_blocks_document_ready_until_seeded() {
    let tmp = TempDir::new("ambig-seed");
    let rel = "localisation/russian/ambig_l_russian.yml";
    let base_text = "l_russian:\n k1:0 \"RealBase\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, base_text);
    let base_commit = git_ok(&repo, &["rev-parse", "HEAD"]);
    let ticket_id = uuid::Uuid::new_v4().to_string();
    let tid_http = ticket_id.clone();
    let tid_ws = ticket_id.clone();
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
            &format!("/api/tickets/{tid_http}/snapshot"),
            get(move || {
                let tid_http = tid_http.clone();
                let commit_http = commit_http.clone();
                async move {
                    Json(json!({
                        "ticket": {
                            "id": tid_http,
                            "status": "draft",
                            "archivedAt": "",
                            "baseCommit": commit_http,
                            "files": [rel]
                        },
                        "files": [{
                            "path": rel,
                            "ticketInitialised": true,
                            "ticketTextBase64": ""
                        }]
                    }))
                }
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let tid_ws = tid_ws.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = format!("ticket-{tid_ws}:{rel}");
                        // No binary snapshot sent (`server_image` is empty) AND `canSeed: false`!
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
                        while let Some(Ok(_)) = socket.next().await {}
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

    // Inspect EVERY frame from `open` onwards so no premature `documentReady` before
    // `error` can ever be silently skipped (3E-8 #13).
    let mut saw_error = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(frame)) = ws.next().await {
            if let ClientWsMsg::Text(txt) = frame
                && let Ok(val) = serde_json::from_str::<Value>(&txt)
            {
                assert_ne!(
                    val["type"], "documentReady",
                    "ambiguous unseeded ticket emitted premature documentReady before error: {val}"
                );
                if val["type"] == "error" {
                    assert!(
                        val["message"]
                            .as_str()
                            .unwrap_or("")
                            .contains("Инициализация тикета ещё не завершена"),
                        "expected unfinished-seed warning instead of ready on empty doc, got: {val}"
                    );
                    saw_error = true;
                    break;
                }
            }
        }
    })
    .await
    .expect("timed out waiting for unfinished-seed error");
    assert!(saw_error, "expected unfinished-seed error frame");
    let got_ready = tokio::time::timeout(Duration::from_millis(350), async {
        while let Some(Ok(frame)) = ws.next().await {
            if let ClientWsMsg::Text(txt) = frame
                && let Ok(val) = serde_json::from_str::<Value>(&txt)
                && val["type"] == "documentReady"
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(
        !got_ready,
        "ambiguous unseeded ticket must NOT emit documentReady on an empty document"
    );

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regression 3E-6 #7: Server `1008` rate-limit close (`"Protocol resource limit exceeded"`
/// after `"Document update rate exceeded the server limit"`) must NOT quarantine pending
/// recovery; the room preserves recovery, reconnects, and delivers it cleanly.
#[tokio::test]
async fn rate_limit_1008_close_preserves_recovery_and_delivers_on_retry() {
    let tmp = TempDir::new("rate-limit-1008");
    let rel = "localisation/russian/rl_l_russian.yml";
    let base = "l_russian:\n k1:0 \"Base\"\n";
    let pending_text = "l_russian:\n k1:0 \"RecoveredAfterRateLimit\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, base);

    let connections = Arc::new(AtomicUsize::new(0));
    let conn_ws = Arc::clone(&connections);
    let delivered = Arc::new(Mutex::new(String::new()));
    let delivered_ws = Arc::clone(&delivered);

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
                let conn_ws = Arc::clone(&conn_ws);
                let delivered_ws = Arc::clone(&delivered_ws);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let attempt = conn_ws.fetch_add(1, Ordering::AcqRel);
                        let doc_id = format!("main:{rel}");
                        let (sdoc, stext) = eaw_agent::crdt::text_document();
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
                                    if attempt == 0 {
                                        // Simulate server rate-limit error + Close(1008).
                                        let _ = socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type": "error",
                                                    "message": "Document update rate exceeded the server limit"
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await;
                                        let _ = socket
                                            .send(ServerWsMsg::Close(Some(
                                                axum::extract::ws::CloseFrame {
                                                    code: 1008,
                                                    reason: "Protocol resource limit exceeded"
                                                        .into(),
                                                },
                                            )))
                                            .await;
                                        return;
                                    }
                                    let upd = eaw_agent::crdt::decode_text_update(&bytes).unwrap();
                                    sdoc.transact_mut().apply_update(upd).unwrap();
                                    *delivered_ws.lock().unwrap() =
                                        stext.get_string(&sdoc.transact());
                                }
                                ServerWsMsg::Text(txt) => {
                                    let val: Value = serde_json::from_str(&txt).unwrap_or_default();
                                    if val["type"] == "sync-flush" && attempt > 0 {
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
                                        let _ = socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type": "personal-projection",
                                                    "documentId": doc_id,
                                                    "requestId": val["requestId"],
                                                    "subjectAuthorId": "u1",
                                                    "revision": sha256_hex(pending_text),
                                                    "textBase64": BASE64.encode(pending_text)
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

    // Write a pending native workspace recovery file.
    let prefix = hex::encode(Sha256::digest(json!([&repo, "main"]).to_string()));
    let doc_id = format!("main:{rel}");
    let canon_id = hex::encode(Sha256::digest(
        json!([&server_url, "u1", &doc_id]).to_string(),
    ));
    let rec_dir = state.join("native-pending-document-updates");
    fs::create_dir_all(&rec_dir).unwrap();
    let rec_path = rec_dir.join(format!("ws-{prefix}-{canon_id}.update"));
    let (pdoc, ptext) = eaw_agent::crdt::text_document();
    let pending_bytes = {
        let mut txn = pdoc.transact_mut();
        ptext.insert(&mut txn, 0, pending_text);
        txn.encode_state_as_update_v1(&StateVector::default())
    };
    fs::write(&rec_path, &pending_bytes).unwrap();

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

    // Must recover after the transient 1008 rate-limit close and deliver pending_text cleanly.
    let _ = recv_json_matching(&mut ws, |v| v["type"] == "documentReady").await;
    assert_eq!(*delivered.lock().unwrap(), pending_text);
    assert!(connections.load(Ordering::Acquire) >= 2);
    let quarantined = fs::read_dir(&rec_dir)
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().contains("oversized-"));
    assert!(
        !quarantined,
        "transient rate-limit 1008 close must NEVER quarantine valid recovery"
    );

    server.close().await;
    hub.close().await;
    srv_task.abort();
}
