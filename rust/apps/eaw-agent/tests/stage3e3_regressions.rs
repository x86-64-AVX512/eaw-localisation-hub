#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::Message as ServerWsMsg;
use axum::extract::{Query, WebSocketUpgrade};
use axum::routing::get;
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use eaw_agent::agent_hub::AgentHub;
use eaw_agent::cli_api::CliApi;
use eaw_agent::codex::assistant::CodexLocalisationAssistant;
use eaw_agent::config::AgentOptions;
use eaw_agent::diff_cache::DiffCache;
use eaw_agent::repo_sync::SyncHubBridge;
use eaw_agent::review_server::{ReviewServerHandle, ReviewServerOptions};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Message as ClientWsMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use yrs::updates::encoder::Encode;
use yrs::{Assoc, IndexedSequence, ReadTxn, StateVector, Text, Transact};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("eaw-3e3-{prefix}-{}", uuid::Uuid::new_v4()));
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

fn rel_pos(
    doc: &yrs::Doc,
    text: &yrs::TextRef,
    source: &str,
    byte_offset: usize,
    assoc: Assoc,
) -> String {
    let utf16 = eaw_core::text::utf8_byte_offset_to_utf16_index(source, byte_offset).unwrap();
    let txn = doc.transact();
    let sticky = text
        .sticky_index(&txn, utf16 as u32, assoc)
        .expect("sticky index");
    BASE64.encode(sticky.encode_v1())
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
    tokio::time::timeout(Duration::from_secs(5), async {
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

/// Regression #7: Clean `file-outdated` does not leave `dirty = true` blocking Git fast-forward,
/// and closed rooms always clear their dirty flag.
#[tokio::test]
async fn file_outdated_does_not_block_git_sync_and_closed_room_clears_dirty() {
    let tmp = TempDir::new("file-outdated");
    let rel = "localisation/russian/outdated_l_russian.yml";
    let (repo, state, web, file) = init_repo(&tmp, rel, "l_russian:\n k1:0 \"Привет\"\n");
    let head = git_ok(&repo, &["rev-parse", "HEAD"]);
    let head_for_srv = head.clone();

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
                let head = head_for_srv.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let _ = socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type": "synced",
                                    "protocol": 21,
                                    "version": "test",
                                    "documentId": format!("main:{rel}"),
                                    "canSeed": false,
                                    "reservations": [],
                                    "commentThreads": [],
                                    "suggestions": [],
                                    "presences": [],
                                    "directory": [],
                                    "identity": { "id": "u1", "displayName": "Tester", "roles": ["translator"] },
                                    "git": {
                                        "status": "file-outdated",
                                        "branch": "main",
                                        "localHead": head,
                                        "remoteHead": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                                        "checkedAt": 1700000000000u64
                                    }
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
        json!({ "type": "open", "path": file, "textBase64": "", "crdt": "yjs-v1" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();

    let _ = recv_json_matching(&mut ws, |v| {
        v["type"] == "documentStatus" && v["status"] == "git-file-outdated"
    })
    .await;
    assert_eq!(
        hub.review_blocker_reason(),
        None,
        "clean file-outdated room must not block Git Sync fast-forward"
    );

    let _ = ws.close(None).await;
    drop(ws);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(hub.review_blocker_reason(), None);

    // Also verify a genuinely dirty room (`checking` / awaiting projection) blocks Git Sync
    // with `Some("syncing")` and clears to `None` when closed.
    server.close().await;
    hub.close().await;
    srv_task.abort();

    let rel2 = "localisation/russian/checking_l_russian.yml";
    let tmp2 = TempDir::new("checking-dirty");
    let (repo2, state2, web2, file2) = init_repo(&tmp2, rel2, "l_russian:\n k1:0 \"Привет\"\n");
    let head2 = git_ok(&repo2, &["rev-parse", "HEAD"]);
    let app2 = Router::new()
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
                let head2 = head2.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let _ = socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type": "synced",
                                    "protocol": 21,
                                    "version": "test",
                                    "documentId": format!("main:{rel2}"),
                                    "canSeed": false,
                                    "reservations": [],
                                    "commentThreads": [],
                                    "suggestions": [],
                                    "presences": [],
                                    "directory": [],
                                    "identity": { "id": "u1", "displayName": "Tester", "roles": ["translator"] },
                                    "git": {
                                        "status": "checking",
                                        "branch": "main",
                                        "localHead": head2,
                                        "remoteHead": "",
                                        "checkedAt": 1700000000000u64
                                    }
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
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port2 = listener2.local_addr().unwrap().port();
    let srv_task2 = tokio::spawn(async move {
        let _ = axum::serve(listener2, app2).await;
    });
    let (hub2, server2) = start_agent(format!("ws://127.0.0.1:{port2}"), repo2, state2, web2).await;
    let mut ws2 = connect_review_ws(&server2).await;
    let _ = recv_json_matching(&mut ws2, |v| v["type"] == "agentHello").await;
    ws2.send(ClientWsMsg::Text(
        json!({ "type": "open", "path": file2, "textBase64": "", "crdt": "yjs-v1" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let _ = recv_json_matching(&mut ws2, |v| {
        v["type"] == "documentStatus" && v["status"] == "git-checking"
    })
    .await;
    assert_eq!(
        hub2.review_blocker_reason(),
        Some("syncing"),
        "git-checking room with awaiting_projection must block Git Sync"
    );
    let _ = ws2.close(None).await;
    drop(ws2);
    server2.close().await;
    hub2.close().await;
    assert_eq!(
        hub2.review_blocker_reason(),
        None,
        "closing a dirty room must clear the blocker"
    );
    srv_task2.abort();
}

/// Regressions #8 & #18: New ticket room (`canSeed=true`) fetches `/snapshot?file=<encoded>`
/// and seeds from `baseCommit` without comparing against a diverged working-tree file.
#[tokio::test]
async fn new_ticket_seeds_from_base_commit_via_single_file_snapshot_query() {
    let tmp = TempDir::new("ticket-seed");
    let rel = "localisation/russian/ticket_l_russian.yml";
    let base_text = "l_russian:\n k1:0 \"BaseCommitA\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, base_text);
    let base_commit = git_ok(&repo, &["rev-parse", "HEAD"]);

    // Advance working tree (and commit B) so working-tree file != ticket baseCommit A!
    write_bom_file(&file, "l_russian:\n k1:0 \"WorkingTreeB\"\n");
    git_ok(&repo, &["add", "."]);
    git_ok(&repo, &["commit", "-m", "Commit B"]);

    let ticket_id = uuid::Uuid::new_v4().to_string();
    let seen_file_query = Arc::new(Mutex::new(Option::<String>::None));
    let seeded_text = Arc::new(Mutex::new(String::new()));

    let q_store = Arc::clone(&seen_file_query);
    let seeded_store = Arc::clone(&seeded_text);
    let ticket_id_http = ticket_id.clone();
    let ticket_id_ws = ticket_id.clone();
    let base_commit_http = base_commit.clone();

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
            &format!("/api/tickets/{ticket_id_http}/snapshot"),
            get(move |Query(params): Query<HashMap<String, String>>| {
                let q_store = Arc::clone(&q_store);
                let base_commit_http = base_commit_http.clone();
                let ticket_id_http = ticket_id_http.clone();
                async move {
                    *q_store.lock().unwrap() = params.get("file").cloned();
                    Json(json!({
                        "ticket": {
                            "id": ticket_id_http,
                            "baseCommit": base_commit_http,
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
                let ticket_id_ws = ticket_id_ws.clone();
                let seeded_store = Arc::clone(&seeded_store);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = format!("ticket-{ticket_id_ws}:{rel}");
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
                        let (doc, text) = eaw_agent::crdt::text_document();
                        while let Some(Ok(frame)) = socket.next().await {
                            match frame {
                                ServerWsMsg::Binary(bytes) if bytes.len() > 2 => {
                                    let upd = eaw_agent::crdt::decode_text_update(&bytes).unwrap();
                                    doc.transact_mut().apply_update(upd).unwrap();
                                    use yrs::GetString;
                                    *seeded_store.lock().unwrap() = text.get_string(&doc.transact());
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

    let ready = recv_json_matching(&mut ws, |v| v["type"] == "documentReady").await;
    assert_eq!(ready["documentId"], format!("ticket-{ticket_id}:{rel}"));
    assert_eq!(
        seen_file_query.lock().unwrap().as_deref(),
        Some(rel),
        "ticket_file must pass ?file=<encoded> to /snapshot"
    );
    assert_eq!(
        *seeded_text.lock().unwrap(),
        base_text,
        "new ticket must seed from baseCommit A, ignoring working tree B"
    );

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regressions #9, #14, and #15:
/// - `synced.directory` and `"directory"` updates emit `reservationTargetSnapshot`.
/// - Text edits recompute relative anchors (`startByte`/`endByte`) of comments, suggestions, and reservations.
/// - Opening a second tab on an already-open document receives the complete `publishClientView()`.
#[tokio::test]
async fn directory_targets_second_tab_full_view_and_anchor_recompute_after_edit() {
    let tmp = TempDir::new("collab-view");
    let rel = "localisation/russian/view_l_russian.yml";
    let initial = "l_russian:\n k1:0 \"Привет Мир\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, initial);

    let send_directory_update = Arc::new(Notify::new());
    let rx_dir_update = Arc::clone(&send_directory_update);

    let (srv_doc, srv_text) = eaw_agent::crdt::text_document();
    let init_update = {
        let mut txn = srv_doc.transact_mut();
        srv_text.insert(&mut txn, 0, initial);
        txn.encode_state_as_update_v1(&StateVector::default())
    };
    let word_start = initial.find("Привет").unwrap();
    let word_end = word_start + "Привет".len();
    let mir_start = initial.find("Мир").unwrap();
    let mir_end = mir_start + "Мир".len();

    let c_start_rel = rel_pos(&srv_doc, &srv_text, initial, word_start, Assoc::After);
    let c_end_rel = rel_pos(&srv_doc, &srv_text, initial, word_end, Assoc::Before);
    let s_start_rel = rel_pos(&srv_doc, &srv_text, initial, mir_start, Assoc::After);
    let s_end_rel = rel_pos(&srv_doc, &srv_text, initial, mir_end, Assoc::Before);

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
                let init_update = init_update.clone();
                let c_start_rel = c_start_rel.clone();
                let c_end_rel = c_end_rel.clone();
                let s_start_rel = s_start_rel.clone();
                let s_end_rel = s_end_rel.clone();
                let rx_dir_update = Arc::clone(&rx_dir_update);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = format!("main:{rel}");
                        let _ = socket.send(ServerWsMsg::Binary(init_update.into())).await;
                        let _ = socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type": "synced",
                                    "protocol": 21,
                                    "version": "test",
                                    "documentId": doc_id,
                                    "canSeed": false,
                                    "discussionUpdates": true,
                                    "reservationUpdates": true,
                                    "historyHeadId": "h1",
                                    "history": [{
                                        "id": "h1",
                                        "author": "Tester",
                                        "color": "#6aa9ff",
                                        "createdAt": "2026-01-01T00:00:00.000Z",
                                        "updatedAt": "2026-01-01T00:00:00.000Z",
                                        "reason": "edit",
                                        "summary": "Initial edit"
                                    }],
                                    "reservations": [{
                                        "id": "res-1",
                                        "assignee": "Tester",
                                        "assigneeId": "u1",
                                        "color": "#6aa9ff",
                                        "comment": "working",
                                        "initialKeys": ["k1"],
                                        "startRelative": c_start_rel,
                                        "endRelative": c_end_rel,
                                        "createdAt": "2026-01-01T00:00:00.000Z",
                                        "updatedAt": "2026-01-01T00:00:00.000Z"
                                    }],
                                    "commentThreads": [{
                                        "id": "c-1",
                                        "status": "open",
                                        "author": "Tester",
                                        "authorId": "u1",
                                        "color": "#6aa9ff",
                                        "startRelative": c_start_rel,
                                        "endRelative": c_end_rel,
                                        "createdAt": "2026-01-01T00:00:00.000Z",
                                        "updatedAt": "2026-01-01T00:00:00.000Z",
                                        "messages": [{
                                            "id": "m-1",
                                            "author": "Tester",
                                            "authorId": "u1",
                                            "color": "#6aa9ff",
                                            "body": "Check phrase",
                                            "createdAt": "2026-01-01T00:00:00.000Z"
                                        }]
                                    }],
                                    "suggestions": [{
                                        "id": "s-1",
                                        "status": "open",
                                        "author": "Tester",
                                        "authorId": "u1",
                                        "color": "#6aa9ff",
                                        "originalText": "Мир",
                                        "replacementText": "Вселенная",
                                        "startRelative": s_start_rel,
                                        "endRelative": s_end_rel,
                                        "createdAt": "2026-01-01T00:00:00.000Z",
                                        "updatedAt": "2026-01-01T00:00:00.000Z",
                                        "messages": []
                                    }],
                                    "presences": [],
                                    "directory": [
                                        { "id": "u1", "displayName": "Tester", "color": "#6aa9ff" },
                                        { "id": "u2", "displayName": "Bob", "color": "#ff8800" }
                                    ],
                                    "identity": { "id": "u1", "displayName": "Tester", "roles": ["translator"] }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        loop {
                            tokio::select! {
                                _ = rx_dir_update.notified() => {
                                    let _ = socket
                                        .send(ServerWsMsg::Text(
                                            json!({
                                                "type": "directory",
                                                "users": [
                                                    { "id": "u1", "displayName": "Tester", "color": "#6aa9ff" },
                                                    { "id": "u2", "displayName": "Bob", "color": "#ff8800" },
                                                    { "id": "u3", "displayName": "Charlie", "color": "#00cc88" }
                                                ]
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
                                                        "revision": sha256_hex(initial),
                                                        "textBase64": BASE64.encode(initial)
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await;
                                        } else if val["type"] == "sync-flush" {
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
    let mut tab1 = connect_review_ws(&server).await;
    let _ = recv_json_matching(&mut tab1, |v| v["type"] == "agentHello").await;
    tab1.send(ClientWsMsg::Text(
        json!({ "type": "open", "path": file, "textBase64": "", "crdt": "yjs-v1" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();

    // Regression #9: initial `synced.directory` emits `reservationTargetSnapshot`.
    let targets1 =
        recv_json_matching(&mut tab1, |v| v["type"] == "reservationTargetSnapshot").await;
    let arr1 = targets1["targets"].as_array().unwrap();
    assert_eq!(arr1.len(), 2);
    assert_eq!(arr1[0]["displayName"], "Tester");
    assert_eq!(arr1[0]["isSelf"], true);
    assert_eq!(arr1[1]["displayName"], "Bob");
    assert_eq!(arr1[1]["isSelf"], false);

    let _ = recv_json_matching(&mut tab1, |v| v["type"] == "documentReady").await;

    // Live `"directory"` message updates `reservationTargetSnapshot` with Charlie.
    send_directory_update.notify_one();
    let targets2 = recv_json_matching(&mut tab1, |v| {
        v["type"] == "reservationTargetSnapshot"
            && v["targets"].as_array().is_some_and(|t| t.len() == 3)
    })
    .await;
    assert_eq!(targets2["targets"][2]["displayName"], "Charlie");

    // Regression #15: insert 10 ASCII bytes before "Привет" -> comment/suggestion/reservation anchors shift by +10!
    let prefix = "# 123456\n ";
    assert_eq!(prefix.len(), 10);
    tab1.send(ClientWsMsg::Text(
        json!({
            "type": "edit",
            "path": file,
            "positionByte": 0,
            "deleteBytes": 0,
            "insertBase64": BASE64.encode(prefix)
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    let shifted_res = recv_json_matching(&mut tab1, |v| {
        v["type"] == "reservationSnapshot"
            && v["reservations"][0]["startByte"].as_u64() == Some((word_start + 10) as u64)
    })
    .await;
    assert_eq!(
        shifted_res["reservations"][0]["endByte"].as_u64(),
        Some((word_end + 10) as u64)
    );
    let shifted_comment = recv_json_matching(&mut tab1, |v| {
        v["type"] == "commentThread" && v["startByte"].as_u64() == Some((word_start + 10) as u64)
    })
    .await;
    assert_eq!(
        shifted_comment["endByte"].as_u64(),
        Some((word_end + 10) as u64)
    );
    let shifted_sugg = recv_json_matching(&mut tab1, |v| {
        v["type"] == "suggestion" && v["startByte"].as_u64() == Some((mir_start + 10) as u64)
    })
    .await;
    assert_eq!(shifted_sugg["status"], "open");

    // Wait for flush/projection to finish before opening tab 2.
    let _ = recv_json_matching(&mut tab1, |v| v["type"] == "documentVariants").await;

    // Regression #14: open a second tab on the SAME already-open document -> receives full view!
    let mut tab2 = connect_review_ws(&server).await;
    let _ = recv_json_matching(&mut tab2, |v| v["type"] == "agentHello").await;
    tab2.send(ClientWsMsg::Text(
        json!({ "type": "open", "path": file, "textBase64": "", "crdt": "yjs-v1" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();

    let mut seen_types = std::collections::HashSet::new();
    let mut tab2_targets_len = 0usize;
    let mut tab2_comment_start = 0u64;
    let mut tab2_history_len = 0usize;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(ClientWsMsg::Text(txt))) = tab2.next().await {
            let val: Value = serde_json::from_str(&txt).unwrap();
            let ty = val["type"].as_str().unwrap_or("").to_owned();
            if ty == "reservationTargetSnapshot" {
                tab2_targets_len = val["targets"].as_array().map_or(0, Vec::len);
            }
            if ty == "commentThread" {
                tab2_comment_start = val["startByte"].as_u64().unwrap_or(0);
            }
            if ty == "history" {
                tab2_history_len = val["entries"].as_array().map_or(0, Vec::len);
            }
            seen_types.insert(ty.clone());
            if ty == "documentReady" {
                break;
            }
        }
    })
    .await
    .expect("tab 2 must receive full client view and documentReady");

    for required in [
        "documentStatus",
        "documentSync",
        "history",
        "reservationSnapshot",
        "commentThread",
        "commentMessage",
        "suggestion",
        "presenceSnapshot",
        "reservationTargetSnapshot",
        "documentVariants",
        "documentReady",
    ] {
        assert!(
            seen_types.contains(required),
            "second tab missing `{required}`; received: {seen_types:?}"
        );
    }
    assert_eq!(tab2_targets_len, 3);
    assert_eq!(tab2_comment_start, (word_start + 10) as u64);
    assert_eq!(tab2_history_len, 1);

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regressions #13 & #26:
/// - Read-only user (`mod-contributor`) with dirty disk still receives `documentReady` without modifying disk.
/// - No-op `reviewUpdate` state replay from read-only user is ignored silently, while a real write is rejected.
#[tokio::test]
async fn readonly_user_with_dirty_disk_gets_ready_and_ignores_noop_replay() {
    let tmp = TempDir::new("ro-dirty");
    let rel = "localisation/russian/ro_l_russian.yml";
    let server_text = "l_russian:\n k1:0 \"Сервер\"\n";
    let dirty_disk = "l_russian:\n k1:0 \"ГрязныйДиск\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, server_text);
    // Dirty local disk with no saved merge-base!
    write_bom_file(&file, dirty_disk);

    let (srv_doc, srv_text) = eaw_agent::crdt::text_document();
    let init_update = {
        let mut txn = srv_doc.transact_mut();
        srv_text.insert(&mut txn, 0, server_text);
        txn.encode_state_as_update_v1(&StateVector::default())
    };
    let replay_b64 = BASE64.encode(&init_update);

    let app = Router::new()
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({
                    "user": { "id": "ro-1", "displayName": "ModContrib", "roles": ["mod-contributor"] }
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
                let init_update = init_update.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = format!("main:{rel}");
                        let _ = socket.send(ServerWsMsg::Binary(init_update.into())).await;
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
                                    "identity": { "id": "ro-1", "displayName": "ModContrib", "roles": ["mod-contributor"] }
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
                                                "subjectAuthorId": "ro-1",
                                                "revision": sha256_hex(server_text),
                                                "textBase64": BASE64.encode(server_text)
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

    // Regression #13: read-only user with dirty disk gets `documentReady` and disk stays untouched.
    let _ = recv_json_matching(&mut ws, |v| v["type"] == "documentReady").await;
    assert!(fs::read_to_string(&file).unwrap().contains("ГрязныйДиск"));

    // Regression #26: send exact-state no-op replay -> must NOT emit an error!
    let doc_id = format!("main:{rel}");
    ws.send(ClientWsMsg::Text(
        json!({
            "type": "reviewUpdate",
            "path": file,
            "documentId": doc_id,
            "updateBase64": replay_b64
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    // Follow with a real mutating update -> MUST emit an error (proving the no-op was skipped first).
    let (mut_doc, mut_text) = eaw_agent::crdt::text_document();
    let real_edit = {
        let mut txn = mut_doc.transact_mut();
        mut_text.insert(&mut txn, 0, "X");
        txn.encode_state_as_update_v1(&StateVector::default())
    };
    let mut_b64 = BASE64.encode(&real_edit);
    // Give the no-op message time to be processed cleanly before sending the real edit.
    let no_err = tokio::time::timeout(Duration::from_millis(200), ws.next()).await;
    assert!(
        no_err.is_err(),
        "no-op replay from read-only user must not produce any error frame"
    );

    ws.send(ClientWsMsg::Text(
        json!({
            "type": "reviewUpdate",
            "path": file,
            "documentId": doc_id,
            "updateBase64": mut_b64
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let err = recv_json_matching(&mut ws, |v| v["type"] == "error").await;
    assert!(err["message"].as_str().unwrap_or("").contains("недоступна"));

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regression #16: Burst of 100 comment threads (300+ outbound messages, well above the old 128 cap)
/// is delivered completely without silent truncation.
#[tokio::test]
async fn high_volume_comment_threads_are_not_silently_truncated() {
    let tmp = TempDir::new("many-threads");
    let rel = "localisation/russian/many_l_russian.yml";
    let body = "l_russian:\n k1:0 \"Текст\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, body);

    let (srv_doc, srv_text) = eaw_agent::crdt::text_document();
    let init_update = {
        let mut txn = srv_doc.transact_mut();
        srv_text.insert(&mut txn, 0, body);
        txn.encode_state_as_update_v1(&StateVector::default())
    };
    let start_rel = rel_pos(&srv_doc, &srv_text, body, 0, Assoc::After);
    let end_rel = rel_pos(&srv_doc, &srv_text, body, 5, Assoc::Before);
    let threads: Vec<Value> = (0..100)
        .map(|i| {
            json!({
                "id": format!("thread-{i}"),
                "status": "open",
                "author": "Tester",
                "authorId": "u1",
                "color": "#6aa9ff",
                "startRelative": start_rel,
                "endRelative": end_rel,
                "createdAt": "2026-01-01T00:00:00.000Z",
                "updatedAt": "2026-01-01T00:00:00.000Z",
                "messages": [
                    {
                        "id": format!("m-{i}-1"),
                        "author": "Tester",
                        "authorId": "u1",
                        "color": "#6aa9ff",
                        "body": format!("First note {i}"),
                        "createdAt": "2026-01-01T00:00:00.000Z"
                    },
                    {
                        "id": format!("m-{i}-2"),
                        "author": "Tester",
                        "authorId": "u1",
                        "color": "#6aa9ff",
                        "body": format!("Second note {i}"),
                        "createdAt": "2026-01-01T00:00:01.000Z"
                    }
                ]
            })
        })
        .collect();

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
                let init_update = init_update.clone();
                let threads = threads.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = format!("main:{rel}");
                        let _ = socket.send(ServerWsMsg::Binary(init_update.into())).await;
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
                                    "commentThreads": threads,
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
                                if val["type"] == "personal-projection-get" {
                                    let _ = socket
                                        .send(ServerWsMsg::Text(
                                            json!({
                                                "type": "personal-projection",
                                                "documentId": doc_id,
                                                "requestId": val["requestId"],
                                                "subjectAuthorId": "u1",
                                                "revision": sha256_hex(body),
                                                "textBase64": BASE64.encode(body)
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

    let mut thread_count = 0usize;
    let mut msg_count = 0usize;
    let mut saw_batch_start = false;
    let mut saw_batch_end = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(ClientWsMsg::Text(txt))) = ws.next().await {
            let val: Value = serde_json::from_str(&txt).unwrap();
            match val["type"].as_str() {
                Some("reviewBatchStart") => saw_batch_start = true,
                Some("reviewBatchEnd") => saw_batch_end = true,
                Some("commentThread") => thread_count += 1,
                Some("commentMessage") => msg_count += 1,
                Some("documentReady") => break,
                _ => {}
            }
        }
    })
    .await
    .expect("all 100 threads and 200 messages must arrive before documentReady");

    assert!(saw_batch_start && saw_batch_end);
    assert_eq!(thread_count, 100, "no comment threads may be truncated");
    assert_eq!(msg_count, 200, "no comment messages may be truncated");

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regressions #17 & #27:
/// - `publish_variants()` runs AFTER `materialise()` updates `self.baseline`, so the user's very
///   first `personalFileSelectionSet` uses a valid `localSelectionRevision` and is accepted.
/// - `personalFileStatus` includes the required non-empty `message` field.
#[tokio::test]
async fn publish_variants_uses_post_materialise_baseline_and_personal_file_status_has_message() {
    let tmp = TempDir::new("variants-baseline");
    let rel = "localisation/russian/var_l_russian.yml";
    let git_text = "l_russian:\n k1:0 \"GitVal\"\n k2:0 \"GitVal2\"\n";
    let shared_text = "l_russian:\n k1:0 \"SharedVal\"\n k2:0 \"SharedVal2\"\n";
    let proj_text = "l_russian:\n k1:0 \"SharedVal\"\n k2:0 \"GitVal2\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, git_text);

    let (srv_doc, srv_text) = eaw_agent::crdt::text_document();
    let init_update = {
        let mut txn = srv_doc.transact_mut();
        srv_text.insert(&mut txn, 0, shared_text);
        txn.encode_state_as_update_v1(&StateVector::default())
    };
    let selection_set_received = Arc::new(AtomicBool::new(false));
    let proj_set_flag = Arc::clone(&selection_set_received);
    let proj_get_count = Arc::new(AtomicUsize::new(0));
    let proj_counter = Arc::clone(&proj_get_count);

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
                let init_update = init_update.clone();
                let proj_set_flag = Arc::clone(&proj_set_flag);
                let proj_counter = Arc::clone(&proj_counter);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = format!("main:{rel}");
                        let _ = socket.send(ServerWsMsg::Binary(init_update.into())).await;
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
                        let mut current_proj = proj_text.to_owned();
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
                                                    "revision": sha256_hex(&current_proj),
                                                    "textBase64": BASE64.encode(&current_proj)
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await;
                                    }
                                    Some("personal-projection-set") => {
                                        proj_set_flag.store(true, Ordering::Release);
                                        if let Some(t) = val["text"].as_str() {
                                            current_proj = t.to_owned();
                                        }
                                    }
                                    Some("sync-flush") => {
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

    // Capture `documentVariants` emitted right after materialisation updates `self.baseline`.
    let variants = recv_json_matching(&mut ws, |v| v["type"] == "documentVariants").await;
    let _ = recv_json_matching(&mut ws, |v| v["type"] == "documentReady").await;

    let expected_rev = sha256_hex(&json!([git_text, shared_text, proj_text]).to_string());
    assert_eq!(
        variants["localSelectionRevision"].as_str(),
        Some(expected_rev.as_str()),
        "localSelectionRevision must match the post-materialise baseline"
    );

    // First `personalFileSelectionSet` with that revision MUST be accepted and sent to server.
    let change_id = variants["localSelections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["key"] == "k2")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    ws.send(ClientWsMsg::Text(
        json!({
            "type": "personalFileSelectionSet",
            "path": file,
            "changeId": change_id,
            "include": 1,
            "revision": expected_rev
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        while !selection_set_received.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("first personalFileSelectionSet must reach the server");

    // Wait for the updated projection to settle before switching materialisation mode.
    let _ = recv_json_matching(&mut ws, |v| v["type"] == "documentVariants").await;

    // Regression #27: `personalFileMaterialize` emits `personalFileStatus` with a non-empty `message`.
    ws.send(ClientWsMsg::Text(
        json!({
            "type": "personalFileMaterialize",
            "path": file,
            "mode": "git"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let status = recv_json_matching(&mut ws, |v| v["type"] == "personalFileStatus").await;
    assert_eq!(status["mode"], "git");
    assert!(
        status["message"]
            .as_str()
            .is_some_and(|m| !m.trim().is_empty()),
        "personalFileStatus must include required non-empty `message` string: {status}"
    );

    server.close().await;
    hub.close().await;
    srv_task.abort();
}
