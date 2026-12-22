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
                                    "discussionUpdates": true,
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
                                    "discussionUpdates": true,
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
                                    "discussionUpdates": true,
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
                                    "discussionUpdates": true,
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
                                    "discussionUpdates": true,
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
                                    } else if val["type"] == "history-get" {
                                        let _ = socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type": "history-version",
                                                    "documentId": doc_id,
                                                    "id": val["id"],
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
    // Read-only `historyRequest` from the desynced tab MUST still be allowed (3E-9 #6).
    ws.send(ClientWsMsg::Text(
        json!({
            "type": "historyRequest",
            "path": file,
            "id": "hist-1"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let hist = recv_json_matching(&mut ws, |v| v["type"] == "historyVersion").await;
    assert_eq!(hist["id"], "hist-1");
    // Discussion command with `requestId` from desynced tab MUST reply with `discussionResult`
    // carrying the same `requestId` instead of letting Review time out after 15s (3E-9 #7).
    ws.send(ClientWsMsg::Text(
        json!({
            "type": "commentCreate",
            "path": file,
            "startByte": 0,
            "endByte": 5,
            "bodyBase64": BASE64.encode("test comment"),
            "requestId": "req-desync-1"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let disc_err = recv_json_matching(&mut ws, |v| v["type"] == "discussionResult").await;
    assert_eq!(disc_err["requestId"], "req-desync-1");
    assert_eq!(disc_err["status"], "error");
    assert_eq!(
        disc_err["id"], "",
        "discussionResult.id must be a string (never null) for apps/review parseAgentMessage"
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

    let connections = Arc::new(AtomicUsize::new(0));
    let conn_ws = Arc::clone(&connections);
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
                let conn_ws = Arc::clone(&conn_ws);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        conn_ws.fetch_add(1, Ordering::AcqRel);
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
                                    "discussionUpdates": true,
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

    // Inspect EVERY frame from `open` across all 3 retry attempts until terminal failure,
    // proving zero premature `documentReady` frames and bounded retries (3E-8 #13, 3E-9 #9).
    let mut saw_retry_warning = 0usize;
    let mut saw_terminal = false;
    tokio::time::timeout(Duration::from_secs(8), async {
        while let Some(Ok(frame)) = ws.next().await {
            if let ClientWsMsg::Text(txt) = frame
                && let Ok(val) = serde_json::from_str::<Value>(&txt)
            {
                assert_ne!(
                    val["type"], "documentReady",
                    "ambiguous unseeded ticket emitted premature documentReady: {val}"
                );
                if val["type"] == "error" {
                    let msg = val["message"].as_str().unwrap_or("");
                    if msg.contains("Инициализация тикета ещё не завершена")
                    {
                        saw_retry_warning += 1;
                    } else if msg.contains("Инициализация тикета не завершилась на сервере")
                    {
                        saw_terminal = true;
                        break;
                    }
                }
            }
        }
    })
    .await
    .expect("timed out waiting for terminal seed_ambiguous error after 3 attempts");
    assert_eq!(
        saw_retry_warning, 2,
        "expected 2 retry warnings before terminal 3rd attempt"
    );
    assert!(
        saw_terminal,
        "expected terminal error after 3 failed attempts"
    );
    assert_eq!(
        connections.load(Ordering::Acquire),
        3,
        "room must stop retrying after exactly 3 seed_ambiguous attempts"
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
                                    "discussionUpdates": true,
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

/// Regression 3E-9 #1 + #9: If a peer already seeded and then intentionally emptied a ticket
/// (so `server_image` is non-empty while visible text is `""`), a reconnecting client with a
/// previously pinned `pending_seed_text` MUST cancel its seed and NOT resurrect the old text.
#[tokio::test]
async fn pending_seed_does_not_overwrite_intentionally_emptied_ticket() {
    let tmp = TempDir::new("seed-emptied");
    let rel = "localisation/russian/emptied_l_russian.yml";
    let base_text = "l_russian:\n k1:0 \"OriginalText\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, base_text);
    let base_commit = git_ok(&repo, &["rev-parse", "HEAD"]);
    let ticket_id = uuid::Uuid::new_v4().to_string();
    let tid_http = ticket_id.clone();
    let tid_ws = ticket_id.clone();
    let commit_http = base_commit.clone();

    let emptied_snapshot = {
        let (pdoc, ptext) = eaw_agent::crdt::text_document();
        let len = base_text.encode_utf16().count() as u32;
        {
            let mut txn = pdoc.transact_mut();
            ptext.insert(&mut txn, 0, base_text);
        }
        {
            let mut txn = pdoc.transact_mut();
            ptext.remove_range(&mut txn, 0, len);
        }
        let txn = pdoc.transact();
        assert_eq!(ptext.get_string(&txn), "");
        txn.encode_state_as_update_v1(&StateVector::default())
    };
    let emptied_ws = emptied_snapshot.clone();
    let connections = Arc::new(AtomicUsize::new(0));
    let conn_ws = Arc::clone(&connections);
    let binary_sent_by_client = Arc::new(AtomicUsize::new(0));
    let bin_ws = Arc::clone(&binary_sent_by_client);
    let state_ws = state.clone();
    let server_url_slot: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let server_url_ws = Arc::clone(&server_url_slot);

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
                            "ticketInitialised": false,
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
                let conn_ws = Arc::clone(&conn_ws);
                let bin_ws = Arc::clone(&bin_ws);
                let emptied_ws = emptied_ws.clone();
                let state_ws = state_ws.clone();
                let server_url_ws = Arc::clone(&server_url_ws);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let attempt = conn_ws.fetch_add(1, Ordering::AcqRel);
                        let doc_id = format!("ticket-{tid_ws}:{rel}");
                        let srv_url = server_url_ws.lock().unwrap().clone();
                        let canon_id = hex::encode(Sha256::digest(
                            json!([&srv_url, "u1", &doc_id]).to_string(),
                        ));
                        let blocker_path = state_ws
                            .join("native-pending-document-updates")
                            .join(format!("ticket-{canon_id}.update"));
                        if attempt == 0 {
                            // Block `persist_pending()` with a directory at the exact target path
                            // (after `load()` already finished) so attempt 0 hits `PersistError::Io`
                            // with `pending_seed_text` pinned in Room + AgentHub and reconnects.
                            let _ = fs::create_dir_all(&blocker_path);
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
                                if let ServerWsMsg::Binary(b) = frame
                                    && b.len() > 2
                                {
                                    bin_ws.fetch_add(1, Ordering::AcqRel);
                                }
                            }
                            return;
                        }
                        let _ = fs::remove_dir_all(&blocker_path);
                        let _ = socket.send(ServerWsMsg::Binary(emptied_ws.into())).await;
                        let _ = socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type": "synced",
                                    "protocol": 21,
                                    "version": "test",
                                    "documentId": doc_id,
                                    "canSeed": false,
                                    "discussionUpdates": true,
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
                            if let ServerWsMsg::Binary(b) = frame
                                && b.len() > 2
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
    let server_url = format!("ws://127.0.0.1:{port}");
    *server_url_slot.lock().unwrap() = server_url.clone();
    let srv_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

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

    let mut latest_text = String::from("UNSET");
    let mut saw_ready = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame_res) = ws.next().await {
            let frame = frame_res.expect("unexpected WebSocket error on emptied ticket");
            if let ClientWsMsg::Text(txt) = frame
                && let Ok(val) = serde_json::from_str::<Value>(&txt)
            {
                if val["type"] == "documentSync"
                    && let Some(b64) = val["updateBase64"].as_str()
                    && let Ok(bytes) = BASE64.decode(b64)
                    && let Ok(upd) = eaw_agent::crdt::decode_text_update(&bytes)
                {
                    let (d, t) = eaw_agent::crdt::text_document();
                    d.transact_mut().apply_update(upd).unwrap();
                    latest_text = t.get_string(&d.transact());
                } else if val["type"] == "documentReady" {
                    saw_ready = true;
                    break;
                }
            }
        }
    })
    .await
    .expect("timed out waiting for documentReady on emptied ticket");
    assert!(
        saw_ready,
        "WebSocket ended before documentReady arrived on emptied ticket"
    );
    assert!(connections.load(Ordering::Acquire) >= 2);
    assert_eq!(
        binary_sent_by_client.load(Ordering::Acquire),
        0,
        "client must NOT re-seed over an intentionally emptied ticket with non-empty server_image"
    );
    assert_eq!(latest_text, "", "visible text must remain empty");

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regression 3E-9 #4: A read-only `mod-contributor` opening an uninitialised draft ticket
/// (`ticketInitialised: false`, `canSeed: false`, empty `server_image`) MUST immediately see
/// the `baseCommit` snapshot and `documentReady`, and transition cleanly without duplication
/// when an editor later seeds the room live.
#[tokio::test]
async fn readonly_contributor_opens_uninitialised_draft_ticket_and_receives_live_seed() {
    let tmp = TempDir::new("reader-unseeded-ticket");
    let rel = "localisation/russian/reader_draft_l_russian.yml";
    let base_text = "l_russian:\n k1:0 \"BaseFromGit\"\n";
    let live_seed_text = "l_russian:\n k1:0 \"LiveSeededByEditor\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, base_text);
    let base_commit = git_ok(&repo, &["rev-parse", "HEAD"]);
    let ticket_id = uuid::Uuid::new_v4().to_string();
    let tid_http = ticket_id.clone();
    let tid_ws = ticket_id.clone();
    let commit_http = base_commit.clone();

    let connections = Arc::new(AtomicUsize::new(0));
    let conn_ws = Arc::clone(&connections);
    let (trigger_seed_tx, trigger_seed_rx) = tokio::sync::oneshot::channel::<()>();
    let trigger_rx_slot = Arc::new(tokio::sync::Mutex::new(Some(trigger_seed_rx)));
    let live_seed_bytes = {
        let (d, t) = eaw_agent::crdt::text_document();
        let mut txn = d.transact_mut();
        t.insert(&mut txn, 0, live_seed_text);
        txn.encode_state_as_update_v1(&StateVector::default())
    };

    let app = Router::new()
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({
                    "user": { "id": "u-ro", "displayName": "Reader", "roles": ["mod-contributor"] }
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
                            "ticketInitialised": false,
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
                let conn_ws = Arc::clone(&conn_ws);
                let trigger_rx_slot = Arc::clone(&trigger_rx_slot);
                let live_seed_bytes = live_seed_bytes.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        conn_ws.fetch_add(1, Ordering::AcqRel);
                        let doc_id = format!("ticket-{tid_ws}:{rel}");
                        let _ = socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type": "synced",
                                    "protocol": 21,
                                    "version": "test",
                                    "documentId": doc_id,
                                    "canSeed": false,
                                    "discussionUpdates": true,
                                    "reservations": [],
                                    "commentThreads": [],
                                    "suggestions": [],
                                    "presences": [],
                                    "directory": [],
                                    "identity": { "id": "u-ro", "displayName": "Reader", "roles": ["mod-contributor"] }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        let mut trigger_rx = trigger_rx_slot.lock().await.take();
                        let live_seed = Some(live_seed_bytes);
                        let mut live_seed = live_seed;
                        loop {
                            tokio::select! {
                                _ = async {
                                    if let Some(rx) = trigger_rx.as_mut() {
                                        let _ = rx.await;
                                    } else {
                                        std::future::pending::<()>().await;
                                    }
                                } => {
                                    trigger_rx = None;
                                    if let Some(bytes) = live_seed.take() {
                                        let _ = socket
                                            .send(ServerWsMsg::Binary(bytes.into()))
                                            .await;
                                    }
                                }
                                frame = socket.next() => {
                                    let Some(Ok(frame)) = frame else { break; };
                                    if let ServerWsMsg::Text(txt) = frame
                                        && let Ok(val) = serde_json::from_str::<Value>(&txt)
                                        && val["type"] == "history-get"
                                    {
                                        let id = val["id"].as_str().unwrap_or("").to_owned();
                                        let _ = socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type": "history-version",
                                                    "documentId": doc_id,
                                                    "id": id,
                                                    "textBase64": BASE64.encode("ok")
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await;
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

    let (mut client_doc, mut client_text) = eaw_agent::crdt::text_document();
    let mut saw_initial_ready = false;
    let mut saw_initial_comment_reset = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = ws.next().await {
            let frame = frame.expect("ws frame before initial documentReady");
            if let ClientWsMsg::Text(txt) = frame
                && let Ok(val) = serde_json::from_str::<Value>(&txt)
            {
                assert_ne!(val["type"], "error", "reader should not get error: {val}");
                if val["type"] == "commentReset" {
                    assert_eq!(
                        val["canUpdate"], false,
                        "unseeded ticket preview must disable comment creation: {val}"
                    );
                    saw_initial_comment_reset = true;
                } else if val["type"] == "documentSync" {
                    if val["reset"] == true {
                        let pair = eaw_agent::crdt::text_document();
                        client_doc = pair.0;
                        client_text = pair.1;
                    }
                    let bytes = BASE64
                        .decode(val["updateBase64"].as_str().unwrap())
                        .unwrap();
                    let upd = eaw_agent::crdt::decode_text_update(&bytes).unwrap();
                    client_doc.transact_mut().apply_update(upd).unwrap();
                } else if val["type"] == "documentReady" {
                    saw_initial_ready = true;
                }
                if saw_initial_ready && saw_initial_comment_reset {
                    break;
                }
            }
        }
    })
    .await
    .expect("reader must reach documentReady + commentReset(canUpdate=false) on first attempt");
    assert!(
        saw_initial_comment_reset,
        "must receive initial commentReset with canUpdate=false"
    );
    assert_eq!(connections.load(Ordering::Acquire), 1);
    assert_eq!(client_text.get_string(&client_doc.transact()), base_text);

    // Simulate real Review automatic `replay()` + `activate` after `documentReady` (R2b #5 / R5 #6,#11):
    // sending back the synthetic baseline preview MUST be silently ignored with zero errors,
    // verified via a deterministic `historyRequest` -> `historyVersion` FIFO barrier.
    let replay_bytes = client_doc
        .transact()
        .encode_state_as_update_v1(&StateVector::default());
    let doc_id = format!("ticket-{ticket_id}:{rel}");
    let send_preview_replay_and_barrier = |ws_tx_msgs: Vec<Value>| ws_tx_msgs;
    for msg in send_preview_replay_and_barrier(vec![
        json!({
            "type": "reviewUpdate",
            "path": file,
            "documentId": doc_id,
            "updateBase64": BASE64.encode(&replay_bytes)
        }),
        json!({
            "type": "activate",
            "path": file,
            "positionByte": 10,
            "anchorByte": 10
        }),
        json!({
            "type": "historyRequest",
            "path": file,
            "id": "barrier-before-seed"
        }),
    ]) {
        ws.send(ClientWsMsg::Text(msg.to_string().into()))
            .await
            .unwrap();
    }
    let mut saw_before_barrier = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = ws.next().await {
            let frame = frame.expect("ws frame before barrier-before-seed");
            if let ClientWsMsg::Text(txt) = frame
                && let Ok(val) = serde_json::from_str::<Value>(&txt)
            {
                assert_ne!(val["type"], "error", "synthetic replay caused error: {val}");
                assert_ne!(
                    val["type"], "notice",
                    "synthetic activate caused notice: {val}"
                );
                assert!(
                    !(val["type"] == "documentStatus" && val["status"] == "crdt-desynced"),
                    "synthetic replay caused crdt-desynced: {val}"
                );
                if val["type"] == "historyVersion" && val["id"] == "barrier-before-seed" {
                    saw_before_barrier = true;
                    break;
                }
            }
        }
    })
    .await
    .expect("barrier-before-seed reached");
    assert!(
        saw_before_barrier,
        "WebSocket closed before barrier-before-seed was received"
    );

    // R7 #5: anchored comment creation against synthetic preview must be rejected cleanly.
    ws.send(ClientWsMsg::Text(
        json!({
            "type": "commentCreate",
            "path": file,
            "requestId": "req-unseeded-comment",
            "startByte": 12,
            "endByte": 16,
            "bodyBase64": BASE64.encode("Too early")
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let comment_res = recv_json_matching(&mut ws, |v| {
        v["type"] == "discussionResult" && v["requestId"] == "req-unseeded-comment"
    })
    .await;
    assert_eq!(comment_res["status"], "error");
    assert!(
        comment_res["message"]
            .as_str()
            .unwrap_or("")
            .contains("ещё не инициализирован"),
        "expected unseeded preview rejection, got: {comment_res}"
    );

    let _ = trigger_seed_tx.send(());
    let mut live_sync = None;
    let mut saw_post_seed_can_update = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = ws.next().await {
            let frame = frame.expect("ws frame waiting for live seed");
            if let ClientWsMsg::Text(txt) = frame
                && let Ok(val) = serde_json::from_str::<Value>(&txt)
            {
                if val["type"] == "documentSync" {
                    live_sync = Some(val);
                } else if val["type"] == "commentReset" && val["canUpdate"] == true {
                    saw_post_seed_can_update = true;
                }
                if live_sync.is_some() && saw_post_seed_can_update {
                    break;
                }
            }
        }
    })
    .await
    .expect("received live documentSync and commentReset(canUpdate=true)");
    let live_sync = live_sync.expect("live documentSync");
    assert_eq!(
        live_sync["reset"], true,
        "transition from baseline preview to live CRDT must set reset=true"
    );
    let pair = eaw_agent::crdt::text_document();
    client_doc = pair.0;
    client_text = pair.1;
    let bytes = BASE64
        .decode(live_sync["updateBase64"].as_str().unwrap())
        .unwrap();
    client_doc
        .transact_mut()
        .apply_update(eaw_agent::crdt::decode_text_update(&bytes).unwrap())
        .unwrap();
    assert_eq!(
        client_text.get_string(&client_doc.transact()),
        live_seed_text
    );

    // Reversed ordering (R5 #6): a late in-flight synthetic `replay()` arriving AFTER the
    // live seed MUST STILL be silently absorbed with zero error or crdt-desynced.
    for msg in [
        json!({
            "type": "reviewUpdate",
            "path": file,
            "documentId": doc_id,
            "updateBase64": BASE64.encode(&replay_bytes)
        }),
        json!({
            "type": "historyRequest",
            "path": file,
            "id": "barrier-after-seed"
        }),
    ] {
        ws.send(ClientWsMsg::Text(msg.to_string().into()))
            .await
            .unwrap();
    }
    let mut saw_after_barrier = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = ws.next().await {
            let frame = frame.expect("ws frame before barrier-after-seed");
            if let ClientWsMsg::Text(txt) = frame
                && let Ok(val) = serde_json::from_str::<Value>(&txt)
            {
                assert_ne!(
                    val["type"], "error",
                    "late synthetic replay caused error: {val}"
                );
                assert!(
                    !(val["type"] == "documentStatus" && val["status"] == "crdt-desynced"),
                    "late synthetic replay caused crdt-desynced: {val}"
                );
                if val["type"] == "historyVersion" && val["id"] == "barrier-after-seed" {
                    saw_after_barrier = true;
                    break;
                }
            }
        }
    })
    .await
    .expect("barrier-after-seed reached");
    assert!(
        saw_after_barrier,
        "WebSocket closed before barrier-after-seed was received"
    );

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regression 3E-9 #3: `reject_session()` MUST bump `session_revision` even when `identity`
/// is already `None` (e.g. during async recovery migration in `refresh_account()`), so a
/// revoked session can never be republished.
#[tokio::test]
async fn reject_session_bumps_revision_even_when_identity_is_none() {
    let tmp = TempDir::new("reject-none-rev");
    let rel = "localisation/russian/rev_l_russian.yml";
    let (repo, state, _web, _file) = init_repo(&tmp, rel, "l_russian:\n k1:0 \"Ok\"\n");
    let hub = Arc::new(
        AgentHub::new(AgentOptions {
            server: "ws://127.0.0.1:1".into(),
            repo,
            user: "Tester".into(),
            color: "#6aa9ff".into(),
            token: "tok-a".into(),
            workspace: "main".into(),
            workspace_explicit: true,
            state,
            use_windows_credentials: false,
            review_host_dir: None,
        })
        .unwrap(),
    );
    let rev0 = eaw_agent::review_server::ReviewHubBackend::session_revision(hub.as_ref());
    hub.reject_session();
    let rev1 = eaw_agent::review_server::ReviewHubBackend::session_revision(hub.as_ref());
    assert_ne!(
        rev0, rev1,
        "reject_session must advance session_revision even when identity is already None"
    );
    hub.close().await;
}

/// Regression R2b #3: `watch_session()` MUST revoke the active session by token even if
/// a role refresh bumped `session_revision` while keeping the same bearer token.
#[tokio::test]
async fn watch_session_revokes_same_token_after_role_change_bumps_revision() {
    let tmp = TempDir::new("watch-session-role-bump");
    let rel = "localisation/russian/ws_rev_l_russian.yml";
    let (repo, state, _web, _file) = init_repo(&tmp, rel, "l_russian:\n k1:0 \"Ok\"\n");

    let roles_version = Arc::new(AtomicUsize::new(0));
    let roles_http = Arc::clone(&roles_version);
    let (revoke_tx, revoke_rx) = tokio::sync::oneshot::channel::<()>();
    let revoke_slot = Arc::new(tokio::sync::Mutex::new(Some(revoke_rx)));
    let (connected_tx, connected_rx) = tokio::sync::oneshot::channel::<()>();
    let connected_slot = Arc::new(tokio::sync::Mutex::new(Some(connected_tx)));

    let app = Router::new()
        .route(
            "/api/auth/me",
            get(move || {
                let v = roles_http.load(Ordering::Acquire);
                async move {
                    let roles = if v == 0 {
                        json!(["translator"])
                    } else {
                        json!(["translator", "reviewer"])
                    };
                    Json(json!({
                        "user": { "id": "u1", "displayName": "Alice", "roles": roles }
                    }))
                }
            }),
        )
        .route(
            "/health",
            get(|| async { Json(json!({ "ok": true, "version": "0.8.9-beta.7" })) }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let revoke_slot = Arc::clone(&revoke_slot);
                let connected_slot = Arc::clone(&connected_slot);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        if let Some(tx) = connected_slot.lock().await.take() {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = revoke_slot.lock().await.take() {
                            let _ = rx.await;
                        }
                        let _ = socket
                            .send(ServerWsMsg::Close(Some(axum::extract::ws::CloseFrame {
                                code: 1008,
                                reason: "Session revoked".into(),
                            })))
                            .await;
                    })
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let hub = Arc::new(
        AgentHub::new(AgentOptions {
            server: format!("ws://127.0.0.1:{port}"),
            repo,
            user: "Alice".into(),
            color: "#6aa9ff".into(),
            token: "tok-same".into(),
            workspace: "main".into(),
            workspace_explicit: true,
            state,
            use_windows_credentials: false,
            review_host_dir: None,
        })
        .unwrap(),
    );
    hub.refresh_account().await.unwrap();
    let rev_before = eaw_agent::review_server::ReviewHubBackend::session_revision(hub.as_ref());

    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let hub_watch = Arc::clone(&hub);
    let watch_task = tokio::spawn(async move { hub_watch.watch_session(shutdown_rx).await });
    tokio::time::timeout(Duration::from_secs(5), connected_rx)
        .await
        .expect("watch_session connected")
        .unwrap();

    // Role change bumps `session_revision` while keeping the EXACT same token `tok-same`.
    roles_version.store(1, Ordering::Release);
    hub.refresh_account().await.unwrap();
    let rev_after_roles =
        eaw_agent::review_server::ReviewHubBackend::session_revision(hub.as_ref());
    assert_ne!(rev_before, rev_after_roles);
    assert!(!eaw_agent::review_server::ReviewHubBackend::review_access_denied(hub.as_ref()));

    // Now the session WS revokes `tok-same` -> MUST still revoke the hub session!
    let _ = revoke_tx.send(());
    let event = tokio::time::timeout(Duration::from_secs(5), watch_task)
        .await
        .expect("watch_session finished")
        .unwrap();
    assert!(
        matches!(
            event,
            eaw_agent::session::SessionWatchEvent::Rejected { ref token, .. } if token == "tok-same"
        ),
        "expected Rejected for tok-same, got {event:?}"
    );
    assert!(
        eaw_agent::review_server::ReviewHubBackend::review_access_denied(hub.as_ref()),
        "watch_session must revoke the active session by token even after a role-change revision bump"
    );

    hub.close().await;
    srv_task.abort();
}

/// Regression R5 #1: `personalFileSelectionSet` MUST demote `Ready` Review tabs (`syncing`)
/// while awaiting `sync-flushed` + fresh personal projection, and MUST re-emit `documentReady`
/// once projection settles so Review triggers `replay()` and never silently loses in-flight edits.
#[tokio::test]
async fn personal_file_selection_pauses_ready_tab_and_re_emits_document_ready() {
    let tmp = TempDir::new("selection-pauses-ready");
    let rel = "localisation/russian/sel_pause_l_russian.yml";
    let git_text = "l_russian:\n k1:0 \"Base1\"\n k2:0 \"Base2\"\n";
    let shared_text = "l_russian:\n k1:0 \"Shared1\"\n k2:0 \"Base2\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, git_text);

    let (seed_doc, seed_t) = eaw_agent::crdt::text_document();
    let shared_bytes = {
        let mut txn = seed_doc.transact_mut();
        seed_t.insert(&mut txn, 0, shared_text);
        txn.encode_state_as_update_v1(&StateVector::default())
    };
    let (release_flush_tx, release_flush_rx) = tokio::sync::oneshot::channel::<()>();
    let release_slot = Arc::new(tokio::sync::Mutex::new(Some(release_flush_rx)));
    let (got_set_tx, got_set_rx) = tokio::sync::oneshot::channel::<()>();
    let got_set_slot = Arc::new(tokio::sync::Mutex::new(Some(got_set_tx)));
    let (replayed_tx, replayed_rx) = tokio::sync::oneshot::channel::<String>();
    let replayed_slot = Arc::new(tokio::sync::Mutex::new(Some(replayed_tx)));

    let app = Router::new()
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({
                    "user": { "id": "u1", "displayName": "Editor", "roles": ["translator"] }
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
                let shared_bytes = shared_bytes.clone();
                let release_slot = Arc::clone(&release_slot);
                let got_set_slot = Arc::clone(&got_set_slot);
                let replayed_slot = Arc::clone(&replayed_slot);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = format!("main:{rel}");
                        let mut personal_text = git_text.to_owned();
                        let (srv_doc, srv_text) = eaw_agent::crdt::text_document();
                        srv_doc
                            .transact_mut()
                            .apply_update(eaw_agent::crdt::decode_text_update(&shared_bytes).unwrap())
                            .unwrap();
                        let _ = socket
                            .send(ServerWsMsg::Binary(shared_bytes.into()))
                            .await;
                        let _ = socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type": "synced",
                                    "protocol": 21,
                                    "version": "test",
                                    "documentId": doc_id,
                                    "canSeed": false,
                                    "discussionUpdates": true,
                                    "reservations": [],
                                    "commentThreads": [],
                                    "suggestions": [],
                                    "presences": [],
                                    "directory": [],
                                    "identity": { "id": "u1", "displayName": "Editor", "roles": ["translator"] }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        while let Some(Ok(frame)) = socket.next().await {
                            if let ServerWsMsg::Binary(bin) = frame {
                                if let Ok(upd) = eaw_agent::crdt::decode_text_update(&bin) {
                                    let _ = srv_doc.transact_mut().apply_update(upd);
                                    let current = srv_text.get_string(&srv_doc.transact());
                                    if current.contains("XY")
                                        && let Some(tx) = replayed_slot.lock().await.take()
                                    {
                                        let _ = tx.send(current);
                                    }
                                }
                                continue;
                            }
                            if let ServerWsMsg::Text(txt) = frame
                                && let Ok(val) = serde_json::from_str::<Value>(&txt)
                            {
                                match val["type"].as_str() {
                                    Some("personal-projection-get") => {
                                        let req_id = val["requestId"].as_str().unwrap_or("");
                                        let _ = socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type": "personal-projection",
                                                    "documentId": doc_id,
                                                    "requestId": req_id,
                                                    "subjectAuthorId": "u1",
                                                    "textBase64": BASE64.encode(&personal_text),
                                                    "contributors": [],
                                                    "conflicts": [],
                                                    "gitConflicts": []
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await;
                                    }
                                    Some("personal-projection-set") => {
                                        if let Some(t) = val["text"].as_str() {
                                            personal_text = t.to_owned();
                                        }
                                        if let Some(tx) = got_set_slot.lock().await.take() {
                                            let _ = tx.send(());
                                        }
                                    }
                                    Some("sync-flush") => {
                                        if let Some(rx) = release_slot.lock().await.take() {
                                            let _ = rx.await;
                                        }
                                        let req_id = val["requestId"].as_str().unwrap_or("");
                                        let _ = socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type": "sync-flushed",
                                                    "requestId": req_id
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
        json!({
            "type": "open",
            "path": file,
            "textBase64": BASE64.encode(git_text),
            "crdt": "yjs-v1"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let mut variants_rev = String::new();
    let mut change_id = String::new();
    let (client_doc, client_text) = eaw_agent::crdt::text_document();
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut saw_ready = false;
        while let Some(Ok(frame)) = ws.next().await {
            if let ClientWsMsg::Text(txt) = frame
                && let Ok(val) = serde_json::from_str::<Value>(&txt)
            {
                if val["type"] == "documentSync" {
                    let bytes = BASE64
                        .decode(val["updateBase64"].as_str().unwrap())
                        .unwrap();
                    client_doc
                        .transact_mut()
                        .apply_update(eaw_agent::crdt::decode_text_update(&bytes).unwrap())
                        .unwrap();
                } else if val["type"] == "documentVariants" {
                    variants_rev = val["localSelectionRevision"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned();
                    change_id = val["localSelections"][0]["id"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned();
                } else if val["type"] == "documentReady" {
                    saw_ready = true;
                }
                if saw_ready && !variants_rev.is_empty() && !change_id.is_empty() {
                    break;
                }
            }
        }
    })
    .await
    .expect("initial documentReady + documentVariants");

    // Toggle k1 selection while flush is held by the mock server.
    ws.send(ClientWsMsg::Text(
        json!({
            "type": "personalFileSelectionSet",
            "path": file,
            "changeId": change_id,
            "include": 1,
            "revision": variants_rev
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), got_set_rx)
        .await
        .expect("server received personal-projection-set")
        .unwrap();

    // Agent MUST have sent `documentStatus: syncing` to pause Review editing.
    let paused = recv_json_matching(&mut ws, |v| {
        v["type"] == "documentStatus" && v["status"] == "syncing"
    })
    .await;
    assert_eq!(paused["status"], "syncing");

    // R7 #1: simulate TWO causally dependent keystrokes (`X` then `Y`) sent in-flight
    // while paused in `AwaitingProjection`. Neither may mark the tab `crdt-desynced`.
    let sv0 = client_doc.transact().state_vector();
    let (u1, u2) = {
        let mut txn = client_doc.transact_mut();
        client_text.insert(&mut txn, 12, "X");
        let u1 = txn.encode_state_as_update_v1(&sv0);
        let sv1 = txn.state_vector();
        client_text.insert(&mut txn, 13, "Y");
        let u2 = txn.encode_state_as_update_v1(&sv1);
        (u1, u2)
    };
    let doc_id = format!("main:{rel}");
    for upd in [&u1, &u2] {
        ws.send(ClientWsMsg::Text(
            json!({
                "type": "reviewUpdate",
                "path": file,
                "documentId": doc_id,
                "updateBase64": BASE64.encode(upd)
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    }
    let mut rejected = 0usize;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = ws.next().await {
            let frame = frame.expect("ws frame for paused edits");
            if let ClientWsMsg::Text(txt) = frame
                && let Ok(val) = serde_json::from_str::<Value>(&txt)
            {
                assert!(
                    !(val["type"] == "documentStatus" && val["status"] == "crdt-desynced"),
                    "dependent edits during pause must NOT mark tab desynced: {val}"
                );
                if val["type"] == "error" {
                    rejected += 1;
                    if rejected == 2 {
                        break;
                    }
                }
            }
        }
    })
    .await
    .expect("two plain rejection errors during pause");

    // Release flush -> server returns updated personal projection -> agent materialises file
    // and MUST emit a fresh `documentReady` so Review triggers `replay()`.
    let _ = release_flush_tx.send(());
    let resumed = recv_json_matching(&mut ws, |v| v["type"] == "documentReady").await;
    assert_eq!(resumed["documentId"], doc_id);

    // Even a third stale dependent edit arriving AFTER `documentReady` (before `replay()`)
    // MUST NOT desync the tab; the subsequent full `replay()` must deliver `XY` cleanly!
    let full_replay = client_doc
        .transact()
        .encode_state_as_update_v1(&StateVector::default());
    ws.send(ClientWsMsg::Text(
        json!({
            "type": "reviewUpdate",
            "path": file,
            "documentId": doc_id,
            "updateBase64": BASE64.encode(&u2)
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let stale_err = recv_json_matching(&mut ws, |v| {
        assert!(
            !(v["type"] == "documentStatus" && v["status"] == "crdt-desynced"),
            "stale in-flight dependent edit before replay must NOT mark tab desynced: {v}"
        );
        v["type"] == "error"
    })
    .await;
    assert!(stale_err["message"].as_str().is_some());

    ws.send(ClientWsMsg::Text(
        json!({
            "type": "reviewUpdate",
            "path": file,
            "documentId": doc_id,
            "updateBase64": BASE64.encode(&full_replay)
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let delivered = tokio::time::timeout(Duration::from_secs(5), replayed_rx)
        .await
        .expect("server must receive full replay containing both dependent edits")
        .unwrap();
    assert!(
        delivered.contains("XY"),
        "replayed text must include both edits: {delivered}"
    );

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regression R5 #2: in a regular room without canonical Git (`git: null`), if an earlier
/// client claimed `seedClaimed=true` and crashed leaving the server CRDT empty (`canSeed=false`),
/// a second agent with a clean non-empty working file MUST NOT fetch/materialise an empty
/// projection over the file; after 3 retries it must fail terminally leaving the file intact.
#[tokio::test]
async fn empty_non_git_regular_room_with_can_seed_false_does_not_wipe_clean_file() {
    let tmp = TempDir::new("non-git-empty-seed");
    let rel = "localisation/russian/nongit_seed_l_russian.yml";
    let clean_text = "l_russian:\n k_precious:0 \"Do not wipe me\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, clean_text);

    let connections = Arc::new(AtomicUsize::new(0));
    let conn_ws = Arc::clone(&connections);
    let projection_requests = Arc::new(AtomicUsize::new(0));
    let proj_ws = Arc::clone(&projection_requests);

    let app = Router::new()
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({
                    "user": { "id": "u1", "displayName": "Editor", "roles": ["translator"] }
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
                let proj_ws = Arc::clone(&proj_ws);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        conn_ws.fetch_add(1, Ordering::AcqRel);
                        let doc_id = format!("main:{rel}");
                        let _ = socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type": "synced",
                                    "protocol": 21,
                                    "version": "test",
                                    "documentId": doc_id,
                                    "canSeed": false,
                                    "discussionUpdates": true,
                                    "reservations": [],
                                    "commentThreads": [],
                                    "suggestions": [],
                                    "presences": [],
                                    "directory": [],
                                    "git": null,
                                    "identity": { "id": "u1", "displayName": "Editor", "roles": ["translator"] }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        while let Some(Ok(frame)) = socket.next().await {
                            if let ServerWsMsg::Text(txt) = frame
                                && let Ok(val) = serde_json::from_str::<Value>(&txt)
                                && val["type"] == "personal-projection-get"
                            {
                                proj_ws.fetch_add(1, Ordering::AcqRel);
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
            "textBase64": BASE64.encode(clean_text),
            "crdt": "yjs-v1"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    let terminal = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(Ok(frame)) = ws.next().await {
            if let ClientWsMsg::Text(txt) = frame
                && let Ok(val) = serde_json::from_str::<Value>(&txt)
            {
                assert_ne!(
                    val["type"], "documentReady",
                    "empty unseeded regular room must never emit documentReady: {val}"
                );
                if val["type"] == "documentStatus" && val["status"] == "error" {
                    return val;
                }
            }
        }
        panic!("ws closed before terminal error");
    })
    .await
    .expect("terminal error after 3 ambiguous seed attempts");
    assert!(
        terminal["message"]
            .as_str()
            .unwrap_or("")
            .contains("Инициализация документа на сервере не завершилась"),
        "unexpected terminal message: {terminal}"
    );
    assert_eq!(connections.load(Ordering::Acquire), 3);
    assert_eq!(
        projection_requests.load(Ordering::Acquire),
        0,
        "must not fetch empty personal projection while seed is ambiguous"
    );
    assert_eq!(
        fs::read_to_string(&file)
            .unwrap()
            .trim_start_matches('\u{feff}'),
        clean_text,
        "working file on disk must remain untouched"
    );

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regression R5 #5: when the server anonymises a deleted user (`assigneeId: null`,
/// `createdById: null`, `authorId: null`), the agent MUST normalise those fields to `""`
/// (and omit `null` optional fields) so `apps/review/src/agent-message.ts` accepts
/// `reservationSnapshot` and `commentMessage`/`suggestionMessage`.
#[tokio::test]
async fn anonymised_user_null_ids_are_normalised_for_review_schema() {
    let tmp = TempDir::new("anonymised-null-ids");
    let rel = "localisation/russian/anon_l_russian.yml";
    let text = "l_russian:\n k1:0 \"Hello\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, text);

    let (seed_doc, seed_t) = eaw_agent::crdt::text_document();
    let (seed_bytes, start_rel, end_rel) = {
        let mut txn = seed_doc.transact_mut();
        seed_t.insert(&mut txn, 0, text);
        let bytes = txn.encode_state_as_update_v1(&StateVector::default());
        drop(txn);
        let txn = seed_doc.transact();
        use yrs::IndexedSequence;
        use yrs::updates::encoder::Encode;
        let s = BASE64.encode(
            seed_t
                .sticky_index(&txn, 0, yrs::Assoc::Before)
                .unwrap()
                .encode_v1(),
        );
        let e = BASE64.encode(
            seed_t
                .sticky_index(&txn, 10, yrs::Assoc::After)
                .unwrap()
                .encode_v1(),
        );
        (bytes, s, e)
    };

    let app = Router::new()
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({
                    "user": { "id": "u1", "displayName": "Editor", "roles": ["translator"] }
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
                let seed_bytes = seed_bytes.clone();
                let start_rel = start_rel.clone();
                let end_rel = end_rel.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = format!("main:{rel}");
                        let _ = socket.send(ServerWsMsg::Binary(seed_bytes.into())).await;
                        let _ = socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type": "synced",
                                    "protocol": 21,
                                    "version": "test",
                                    "documentId": doc_id,
                                    "canSeed": false,
                                    "reservations": [{
                                        "id": "res-1",
                                        "assignee": "Deleted user",
                                        "assigneeId": null,
                                        "createdBy": "Deleted user",
                                        "createdById": null,
                                        "color": "#8a8a8a",
                                        "startRelative": start_rel,
                                        "endRelative": end_rel,
                                        "initialKeys": ["k1"]
                                    }],
                                    "commentThreads": [{
                                        "id": "th-1",
                                        "author": "Deleted user",
                                        "authorId": null,
                                        "color": "#8a8a8a",
                                        "status": "open",
                                        "startRelative": start_rel,
                                        "endRelative": end_rel,
                                        "messages": [{
                                            "id": "m-1",
                                            "author": "Deleted user",
                                            "authorId": null,
                                            "color": "#8a8a8a",
                                            "body": "Old comment"
                                        }]
                                    }],
                                    "suggestions": [],
                                    "presences": [],
                                    "directory": [],
                                    "identity": { "id": "u1", "displayName": "Editor", "roles": ["translator"] }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        while let Some(Ok(frame)) = socket.next().await {
                            if let ServerWsMsg::Text(txt) = frame
                                && let Ok(val) = serde_json::from_str::<Value>(&txt)
                                && val["type"] == "personal-projection-get"
                            {
                                let req_id = val["requestId"].as_str().unwrap_or("");
                                let _ = socket
                                    .send(ServerWsMsg::Text(
                                        json!({
                                            "type": "personal-projection",
                                            "documentId": doc_id,
                                            "requestId": req_id,
                                            "subjectAuthorId": "u1",
                                            "textBase64": BASE64.encode(text),
                                            "contributors": [],
                                            "conflicts": [],
                                            "gitConflicts": []
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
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
            "textBase64": BASE64.encode(text),
            "crdt": "yjs-v1"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    let mut got_res = None;
    let mut got_comment_msg = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(frame)) = ws.next().await {
            if let ClientWsMsg::Text(txt) = frame
                && let Ok(val) = serde_json::from_str::<Value>(&txt)
            {
                if val["type"] == "reservationSnapshot" {
                    got_res = Some(val);
                } else if val["type"] == "commentMessage" {
                    got_comment_msg = Some(val);
                }
                if got_res.is_some() && got_comment_msg.is_some() {
                    break;
                }
            }
        }
    })
    .await
    .expect("received reservationSnapshot and commentMessage");

    let res_snap = got_res.unwrap();
    assert_eq!(
        res_snap["reservations"][0]["assigneeId"], "",
        "anonymised reservation assigneeId must be string \"\", not null: {res_snap}"
    );
    assert_eq!(
        res_snap["reservations"][0]["createdById"], "",
        "anonymised reservation createdById must be string \"\", not null: {res_snap}"
    );
    let comment_msg = got_comment_msg.unwrap();
    assert_eq!(
        comment_msg["authorId"], "",
        "anonymised commentMessage authorId must be string \"\", not null: {comment_msg}"
    );

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regression R7 #2: a transient Windows sharing violation while reading the working file
/// inside `reset_disk_baseline()` MUST NOT mark `disk_diverged = true` and bypass the
/// non-Git empty-room seed guard (which would otherwise overwrite the file with `""`).
#[tokio::test]
async fn r7_non_git_transient_disk_lock_does_not_bypass_empty_seed_guard() {
    use std::os::windows::fs::OpenOptionsExt;

    let tmp = TempDir::new("non-git-transient-lock");
    let rel = "localisation/russian/nongit_lock_l_russian.yml";
    let clean_text = "l_russian:\n k_precious:0 \"Locked during first read\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, clean_text);

    // Hold an exclusive Windows file lock so `reg.disk.read()` fails during `reset_disk_baseline()`.
    let exclusive_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&file)
        .expect("open file with exclusive lock");

    let projection_requests = Arc::new(AtomicUsize::new(0));
    let proj_ws = Arc::clone(&projection_requests);

    let app = Router::new()
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({
                    "user": { "id": "u1", "displayName": "Editor", "roles": ["translator"] }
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
                let proj_ws = Arc::clone(&proj_ws);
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
                                    "discussionUpdates": true,
                                    "reservations": [],
                                    "commentThreads": [],
                                    "suggestions": [],
                                    "presences": [],
                                    "directory": [],
                                    "git": null,
                                    "identity": { "id": "u1", "displayName": "Editor", "roles": ["translator"] }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        while let Some(Ok(frame)) = socket.next().await {
                            if let ServerWsMsg::Text(txt) = frame
                                && let Ok(val) = serde_json::from_str::<Value>(&txt)
                                && val["type"] == "personal-projection-get"
                            {
                                proj_ws.fetch_add(1, Ordering::AcqRel);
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
            "textBase64": BASE64.encode(clean_text),
            "crdt": "yjs-v1"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    let terminal = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(frame) = ws.next().await {
            let frame = frame.expect("ws frame while waiting for terminal error");
            if let ClientWsMsg::Text(txt) = frame
                && let Ok(val) = serde_json::from_str::<Value>(&txt)
            {
                assert_ne!(
                    val["type"], "documentReady",
                    "locked non-Git empty room must never emit documentReady: {val}"
                );
                if val["type"] == "documentStatus" && val["status"] == "error" {
                    return val;
                }
            }
        }
        panic!("ws closed before terminal error");
    })
    .await
    .expect("terminal error after 3 ambiguous seed attempts");
    assert!(
        terminal["message"]
            .as_str()
            .unwrap_or("")
            .contains("Инициализация документа на сервере не завершилась"),
        "unexpected terminal message: {terminal}"
    );
    assert_eq!(
        projection_requests.load(Ordering::Acquire),
        0,
        "must not fetch empty personal-projection when disk read transiently failed"
    );

    drop(exclusive_lock);
    assert_eq!(
        fs::read_to_string(&file)
            .unwrap()
            .trim_start_matches('\u{feff}'),
        clean_text,
        "working file on disk must remain untouched"
    );

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regression R7 #4: when `sync-flushed` encounters `ClearOutcome::ChangedOnDisk` with an
/// externally overwritten recovery file exceeding the 8 MiB server CRDT diff limit, the agent
/// MUST validate and quarantine it BEFORE mutating `self.doc` or publishing a `documentUpdate`.
#[tokio::test]
async fn r7_sync_flushed_oversized_external_recovery_is_quarantined_without_publishing() {
    let tmp = TempDir::new("sync-flushed-oversized");
    let rel = "localisation/russian/sf_oversized_l_russian.yml";
    let base_text = "l_russian:\n k1:0 \"Base\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, base_text);

    let (seed_doc, seed_t) = eaw_agent::crdt::text_document();
    let seed_bytes = {
        let mut txn = seed_doc.transact_mut();
        seed_t.insert(&mut txn, 0, base_text);
        txn.encode_state_as_update_v1(&StateVector::default())
    };
    let (got_flush_tx, got_flush_rx) = tokio::sync::oneshot::channel::<()>();
    let got_flush_slot = Arc::new(tokio::sync::Mutex::new(Some(got_flush_tx)));
    let (release_flush_tx, release_flush_rx) = tokio::sync::oneshot::channel::<()>();
    let release_flush_slot = Arc::new(tokio::sync::Mutex::new(Some(release_flush_rx)));

    let app = Router::new()
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({
                    "user": { "id": "u1", "displayName": "Editor", "roles": ["translator"] }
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
                let seed_bytes = seed_bytes.clone();
                let got_flush_slot = Arc::clone(&got_flush_slot);
                let release_flush_slot = Arc::clone(&release_flush_slot);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = format!("main:{rel}");
                        let _ = socket.send(ServerWsMsg::Binary(seed_bytes.into())).await;
                        let _ = socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type": "synced",
                                    "protocol": 21,
                                    "version": "test",
                                    "documentId": doc_id,
                                    "canSeed": false,
                                    "discussionUpdates": true,
                                    "reservations": [],
                                    "commentThreads": [],
                                    "suggestions": [],
                                    "presences": [],
                                    "directory": [],
                                    "identity": { "id": "u1", "displayName": "Editor", "roles": ["translator"] }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        while let Some(Ok(frame)) = socket.next().await {
                            if let ServerWsMsg::Text(txt) = frame
                                && let Ok(val) = serde_json::from_str::<Value>(&txt)
                            {
                                match val["type"].as_str() {
                                    Some("personal-projection-get") => {
                                        let req_id = val["requestId"].as_str().unwrap_or("");
                                        let _ = socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type": "personal-projection",
                                                    "documentId": doc_id,
                                                    "requestId": req_id,
                                                    "subjectAuthorId": "u1",
                                                    "textBase64": BASE64.encode(base_text),
                                                    "contributors": [],
                                                    "conflicts": [],
                                                    "gitConflicts": []
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await;
                                    }
                                    Some("sync-flush") => {
                                        if let Some(tx) = got_flush_slot.lock().await.take() {
                                            let _ = tx.send(());
                                        }
                                        if let Some(rx) = release_flush_slot.lock().await.take() {
                                            let _ = rx.await;
                                        }
                                        let req_id = val["requestId"].as_str().unwrap_or("");
                                        let _ = socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type": "sync-flushed",
                                                    "requestId": req_id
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

    let (hub, server) =
        start_agent(format!("ws://127.0.0.1:{port}"), repo, state.clone(), web).await;
    let mut ws = connect_review_ws(&server).await;
    let _ = recv_json_matching(&mut ws, |v| v["type"] == "agentHello").await;
    ws.send(ClientWsMsg::Text(
        json!({
            "type": "open",
            "path": file,
            "textBase64": BASE64.encode(base_text),
            "crdt": "yjs-v1"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    let (client_doc, client_text) = eaw_agent::crdt::text_document();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = ws.next().await {
            let frame = frame.expect("ws frame before ready");
            if let ClientWsMsg::Text(txt) = frame
                && let Ok(val) = serde_json::from_str::<Value>(&txt)
            {
                if val["type"] == "documentSync" {
                    let bytes = BASE64
                        .decode(val["updateBase64"].as_str().unwrap())
                        .unwrap();
                    client_doc
                        .transact_mut()
                        .apply_update(eaw_agent::crdt::decode_text_update(&bytes).unwrap())
                        .unwrap();
                } else if val["type"] == "documentReady" {
                    break;
                }
            }
        }
    })
    .await
    .expect("initial documentReady");

    // Make a small valid edit so the agent writes native recovery and sends `sync-flush`.
    let sv0 = client_doc.transact().state_vector();
    let small_edit = {
        let mut txn = client_doc.transact_mut();
        client_text.insert(&mut txn, 12, "Z");
        txn.encode_state_as_update_v1(&sv0)
    };
    let doc_id = format!("main:{rel}");
    ws.send(ClientWsMsg::Text(
        json!({
            "type": "reviewUpdate",
            "path": file,
            "documentId": doc_id,
            "updateBase64": BASE64.encode(&small_edit)
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), got_flush_rx)
        .await
        .expect("server received sync-flush")
        .unwrap();

    // Overwrite the native recovery `.update` on disk with an oversized (8.5 MiB) CRDT payload
    // while `sync-flush` is still in flight so `clear_confirmed` returns `ChangedOnDisk`.
    let recovery_dir = state.join("native-pending-document-updates");
    let recovery_file = fs::read_dir(&recovery_dir)
        .expect("read recovery dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|ext| ext == "update"))
        .expect("native recovery .update file must exist while sync-flush is pending");
    let oversized_update = {
        let (big_doc, big_text) = eaw_agent::crdt::text_document();
        let big_payload = "A".repeat(8 * 1024 * 1024 + 512 * 1024);
        let mut txn = big_doc.transact_mut();
        big_text.insert(&mut txn, 0, &big_payload);
        txn.encode_state_as_update_v1(&StateVector::default())
    };
    fs::write(&recovery_file, &oversized_update).expect("overwrite recovery with oversized update");

    // Release `sync-flush` -> agent MUST quarantine without publishing `documentUpdate`.
    let _ = release_flush_tx.send(());
    let terminal = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(frame) = ws.next().await {
            let frame = frame.expect("ws frame after sync-flushed");
            if let ClientWsMsg::Text(txt) = frame
                && let Ok(val) = serde_json::from_str::<Value>(&txt)
            {
                assert_ne!(
                    val["type"], "documentUpdate",
                    "oversized external recovery must NOT be published to Review tabs"
                );
                if val["type"] == "documentStatus" && val["status"] == "error" {
                    return val;
                }
            }
        }
        panic!("ws closed before terminal quarantine status");
    })
    .await
    .expect("terminal quarantine error");
    assert!(
        terminal["message"]
            .as_str()
            .unwrap_or("")
            .contains("превышает"),
        "expected oversized quarantine message, got: {terminal}"
    );
    let has_quarantine_bak = fs::read_dir(&recovery_dir)
        .expect("read recovery dir after quarantine")
        .filter_map(|e| e.ok())
        .any(|e| e.file_name().to_string_lossy().contains(".oversized-"));
    assert!(
        has_quarantine_bak,
        "oversized recovery file must be moved to .oversized-*.bak"
    );

    server.close().await;
    hub.close().await;
    srv_task.abort();
}
