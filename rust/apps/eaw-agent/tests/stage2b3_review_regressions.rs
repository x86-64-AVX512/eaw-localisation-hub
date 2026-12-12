use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::Message as ServerWsMsg;
use axum::extract::{Query, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use eaw_agent::agent_hub::AgentHub;
use eaw_agent::cli_api::CliApi;
use eaw_agent::codex::assistant::CodexLocalisationAssistant;
use eaw_agent::config::AgentOptions;
use eaw_agent::diff_cache::DiffCache;
use eaw_agent::repo_sync::SyncHubBridge;
use eaw_agent::review_server::{ReviewHubBackend, ReviewServerHandle, ReviewServerOptions};
use eaw_core::merge::wire::encode_merge_text;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message as ClientWsMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use yrs::{GetString, ReadTxn, Text, Transact};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("eaw-2b3-{prefix}-{}", uuid::Uuid::new_v4()));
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

fn sha256_hex(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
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

async fn start_agent(
    upstream: String,
    repo: PathBuf,
    state: PathBuf,
    web: PathBuf,
) -> (Arc<AgentHub>, ReviewServerHandle, CliApi) {
    let hub = Arc::new(
        AgentHub::new(AgentOptions {
            server: upstream,
            repo: repo.clone(),
            user: "Tester".into(),
            color: "#6aa9ff".into(),
            token: "test-token".into(),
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
        cli.clone(),
        Arc::new(DiffCache::new(state.join("diff-cache"))),
        None,
        CodexLocalisationAssistant::new(None, None, None),
    )
    .await
    .unwrap();
    (hub, server, cli)
}

type ReviewWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect_review_ws(server: &ReviewServerHandle) -> ReviewWs {
    let mut request = format!(
        "ws://127.0.0.1:{}/review-socket?token={}",
        server.port, server.token
    )
    .into_client_request()
    .unwrap();
    request
        .headers_mut()
        .insert("Origin", server.origin.parse().unwrap());
    let (client, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    client
}

async fn recv_json_until<F>(client: &mut ReviewWs, timeout: Duration, mut predicate: F) -> Value
where
    F: FnMut(&Value) -> bool,
{
    tokio::time::timeout(timeout, async {
        loop {
            let frame = client
                .next()
                .await
                .expect("ws stream ended")
                .expect("ws frame");
            let ClientWsMsg::Text(text) = frame else {
                continue;
            };
            let msg: Value = serde_json::from_str(&text).unwrap();
            if predicate(&msg) {
                return msg;
            }
        }
    })
    .await
    .expect("timed out waiting for review ws message")
}

fn save_merge_base(state: &Path, repo: &Path, workspace: &str, relative: &str, text: &str) {
    let identity = repo.to_string_lossy();
    let identity = if cfg!(windows) {
        identity.to_lowercase()
    } else {
        identity.into_owned()
    };
    let repo_hash = hex::encode(Sha256::digest(identity.as_bytes()));
    let ws_hash = hex::encode(Sha256::digest(workspace.as_bytes()));
    let file_hash = hex::encode(Sha256::digest(relative.as_bytes()));
    let path = state
        .join("merge-bases")
        .join(&repo_hash[..20])
        .join(&ws_hash[..16])
        .join(format!("{file_hash}.json"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let payload = json!({
        "schema": 1,
        "repository": repo,
        "workspace": workspace,
        "relativePath": relative,
        "savedAt": "2026-01-01T00:00:00.000Z",
        "textBase64": BASE64.encode(text),
    });
    fs::write(path, payload.to_string()).unwrap();
}

/// 1. Disk conflicts: preserve choices across k1 -> k2 remaining -> k2 -> done,
/// ignore stale responses, and reset choices when external file changes.
#[tokio::test]
async fn disk_conflicts_preserve_choices_across_chain_ignore_stale_and_reset_on_external_change() {
    const REL: &str = "localisation/russian/conflict_chain_l_russian.yml";
    const ID: &str = "main:localisation/russian/conflict_chain_l_russian.yml";
    const BASE: &str = "l_russian:\n k1:0 \"base1\"\n k2:0 \"base2\"\n";
    const SHARED: &str = "l_russian:\n k1:0 \"shared1\"\n k2:0 \"shared2\"\n";
    const EXT1: &str = "l_russian:\n k1:0 \"ext1\"\n k2:0 \"ext2\"\n";
    const EXT2: &str = "l_russian:\n k1:0 \"ext1_new\"\n k2:0 \"ext2_new\"\n";
    const MERGED: &str = "l_russian:\n k1:0 \"ext1\"\n k2:0 \"shared2\"\n";

    let tmp = TempDir::new("disk-chain");
    let (repo, state, web, file) = init_repo(&tmp, REL, BASE);
    save_merge_base(&state, &repo, "main", REL, BASE);
    write_bom_file(&file, EXT1);

    let seen_resolutions = Arc::new(Mutex::new(Vec::<serde_json::Map<String, Value>>::new()));
    let seen_resolutions_srv = Arc::clone(&seen_resolutions);
    let merge_done = Arc::new(Notify::new());
    let merge_done_srv = Arc::clone(&merge_done);
    let merged_projection = Arc::new(Mutex::new(SHARED.to_owned()));
    let merged_projection_srv = Arc::clone(&merged_projection);

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let seen_resolutions = Arc::clone(&seen_resolutions_srv);
                let merge_done = Arc::clone(&merge_done_srv);
                let merged_projection = Arc::clone(&merged_projection_srv);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let (doc, text) = eaw_agent::crdt::text_document();
                        let init_upd = {
                            let mut txn = doc.transact_mut();
                            text.insert(&mut txn, 0, SHARED);
                            txn.encode_update_v1()
                        };
                        socket
                            .send(ServerWsMsg::Binary(init_upd.into()))
                            .await
                            .unwrap();
                        socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type":"synced","protocol":21,"version":"test","documentId":ID,
                                    "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                    "presences":[],"directory":[],
                                    "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();

                        while let Some(Ok(frame)) = socket.recv().await {
                            match frame {
                                ServerWsMsg::Binary(bytes) => {
                                    let upd = eaw_agent::crdt::decode_text_update(&bytes).unwrap();
                                    doc.transact_mut().apply_update(upd).unwrap();
                                }
                                ServerWsMsg::Text(raw) => {
                                    let msg: Value = serde_json::from_str(&raw).unwrap();
                                    match msg["type"].as_str() {
                                        Some("personal-projection-get") => {
                                            let content = merged_projection.lock().unwrap().clone();
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"personal-projection","documentId":ID,
                                                        "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                        "revision":sha256_hex(&content),
                                                        "textBase64":BASE64.encode(&content),
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        }
                                        Some("disk-merge-check") => {
                                            let res = msg["resolutions"]
                                                .as_object()
                                                .cloned()
                                                .unwrap_or_default();
                                            seen_resolutions.lock().unwrap().push(res.clone());
                                            let has_k1 = res.contains_key("k1");
                                            let has_k2 = res.contains_key("k2");
                                            let current_shared = text.get_string(&doc.transact());
                                            let reply = if !has_k1 && !has_k2 {
                                                // Also send a stale response with mismatched requestId first;
                                                // it must be ignored without mutating state.
                                                socket
                                                    .send(ServerWsMsg::Text(
                                                        json!({
                                                            "type":"disk-merge-result",
                                                            "requestId":"stale-request-id",
                                                            "sharedHash":sha256_hex(&current_shared),
                                                            "stale":true,
                                                            "mergeRevision":"rev-stale",
                                                            "conflicts":[],
                                                        })
                                                        .to_string()
                                                        .into(),
                                                    ))
                                                    .await
                                                    .unwrap();
                                                json!({
                                                    "type":"disk-merge-result",
                                                    "requestId":msg["requestId"],
                                                    "sharedHash":sha256_hex(&current_shared),
                                                    "stale":false,
                                                    "mergeRevision":"rev-1",
                                                    "conflicts":[
                                                        {"key":"k1","label":"k1","conflictId":"cid-k1"},
                                                        {"key":"k2","label":"k2","conflictId":"cid-k2"},
                                                    ],
                                                })
                                            } else if has_k1 && !has_k2 {
                                                json!({
                                                    "type":"disk-merge-result",
                                                    "requestId":msg["requestId"],
                                                    "sharedHash":sha256_hex(&current_shared),
                                                    "stale":false,
                                                    "mergeRevision":"rev-1",
                                                    "conflicts":[
                                                        {"key":"k2","label":"k2","conflictId":"cid-k2"},
                                                    ],
                                                })
                                            } else {
                                                let shared_patch =
                                                    encode_merge_text(&current_shared, MERGED)
                                                        .unwrap();
                                                let personal_patch =
                                                    encode_merge_text(&current_shared, MERGED)
                                                        .unwrap();
                                                json!({
                                                    "type":"disk-merge-result",
                                                    "requestId":msg["requestId"],
                                                    "sharedHash":sha256_hex(&current_shared),
                                                    "stale":false,
                                                    "mergeRevision":"rev-1",
                                                    "conflicts":[],
                                                    "textPatches":{
                                                        "sharedText":shared_patch,
                                                        "personalText":personal_patch,
                                                    },
                                                })
                                            };
                                            socket
                                                .send(ServerWsMsg::Text(reply.to_string().into()))
                                                .await
                                                .unwrap();
                                        }
                                        Some("personal-projection-set") => {
                                            *merged_projection.lock().unwrap() =
                                                msg["text"].as_str().unwrap().to_owned();
                                            merge_done.notify_one();
                                        }
                                        Some("sync-flush") => {
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"sync-flushed",
                                                        "requestId":msg["requestId"],
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        }
                                        _ => {}
                                    }
                                }
                                ServerWsMsg::Close(_) => break,
                                _ => {}
                            }
                        }
                    })
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
    let mut client = connect_review_ws(&server).await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"open","path":file,"textBase64":BASE64.encode(EXT1),"crdt":"yjs-v1",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    // Wait for both initial conflicts (k1 and k2).
    let c1 = recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "externalConflict" && m["key"] == "k1"
    })
    .await;
    assert_eq!(c1["conflictId"], "cid-k1");
    let c2 = recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "externalConflict" && m["key"] == "k2"
    })
    .await;
    assert_eq!(c2["conflictId"], "cid-k2");

    // Resolve k1 -> k2 remains, and choice for k1 must be preserved.
    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"externalConflictResolve","path":file,"source":"disk",
                "key":"k1","conflictId":"cid-k1","choice":"external",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    let remaining = recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "externalConflict" && m["key"] == "k2"
    })
    .await;
    assert_eq!(remaining["conflictId"], "cid-k2");

    // Resolve k2 -> both k1 and k2 must be sent together and merge completes.
    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"externalConflictResolve","path":file,"source":"disk",
                "key":"k2","conflictId":"cid-k2","choice":"collaborative",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), merge_done.notified())
        .await
        .expect("merge completed after resolving k1 then k2");

    {
        let log = seen_resolutions.lock().unwrap();
        assert_eq!(log.len(), 3);
        assert!(log[0].is_empty());
        assert_eq!(log[1].get("k1"), Some(&json!("external")));
        assert_eq!(log[2].get("k1"), Some(&json!("external")));
        assert_eq!(log[2].get("k2"), Some(&json!("collaborative")));
    }

    // Wait for post-merge materialisation & documentReady before testing external reset.
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "documentReady"
    })
    .await;

    // Now write external change EXT1 -> conflicts [k1, k2] appear; resolve k1;
    // then overwrite disk with EXT2 BEFORE resolving k2 -> choices must reset to empty!
    write_bom_file(&file, EXT1);
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "externalConflict" && m["key"] == "k2"
    })
    .await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"externalConflictResolve","path":file,"source":"disk",
                "key":"k1","conflictId":"cid-k1","choice":"external",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "externalConflict" && m["key"] == "k2"
    })
    .await;

    // Modify external file on disk before resolving k2.
    write_bom_file(&file, EXT2);
    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"externalConflictResolve","path":file,"source":"disk",
                "key":"k2","conflictId":"cid-k2","choice":"collaborative",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    // Expect fresh conflicts [k1, k2] because external file changed and cleared prior choices.
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "externalConflict" && m["key"] == "k1"
    })
    .await;
    {
        let log = seen_resolutions.lock().unwrap();
        let last = log.last().unwrap();
        assert!(
            last.is_empty(),
            "expected choices to reset after external file changed, got {last:?}"
        );
    }

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}

/// 2. Flush confirmation:
/// (a) unrelated error before ack -> preserves recovery, reconnects, reconciles cleanly
/// (b) rejected write followed by ack -> preserves recovery, reconnects, resends edit
/// (c) stale ack -> ignored, matching ack clears recovery
/// (d) missing ack -> hits flush deadline, reconnects, reconciles cleanly
#[tokio::test]
async fn flush_confirmation_handles_unrelated_error_rejected_write_stale_ack_and_deadline() {
    #[derive(Clone, Copy)]
    enum Scenario {
        UnrelatedErrorBeforeAck,
        RejectedWriteThenAck,
        StaleAckThenMatchingAck,
        MissingAckDeadline,
    }

    for scenario in [
        Scenario::UnrelatedErrorBeforeAck,
        Scenario::RejectedWriteThenAck,
        Scenario::StaleAckThenMatchingAck,
        Scenario::MissingAckDeadline,
    ] {
        const REL: &str = "localisation/russian/flush_l_russian.yml";
        const ID: &str = "main:localisation/russian/flush_l_russian.yml";
        const INITIAL: &str = "l_russian:\n KEY:0 \"old\"\n";
        const UPDATED: &str = "l_russian:\n KEY:0 \"new\"\n";

        let tmp = TempDir::new("flush-confirm");
        let (repo, state, web, file) = init_repo(&tmp, REL, INITIAL);

        let connections = Arc::new(AtomicUsize::new(0));
        let connections_srv = Arc::clone(&connections);
        let server_doc = Arc::new(Mutex::new({
            let (doc, text) = eaw_agent::crdt::text_document();
            {
                let mut txn = doc.transact_mut();
                text.insert(&mut txn, 0, INITIAL);
            }
            (doc, text)
        }));
        let server_doc_srv = Arc::clone(&server_doc);
        let stale_ack_sent = Arc::new(Notify::new());
        let stale_ack_sent_srv = Arc::clone(&stale_ack_sent);
        let release_matching_ack = Arc::new(Notify::new());
        let release_matching_ack_srv = Arc::clone(&release_matching_ack);
        let cleared_notify = Arc::new(Notify::new());
        let cleared_notify_srv = Arc::clone(&cleared_notify);

        let router = Router::new()
            .route(
                "/health",
                get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
            )
            .route(
                "/api/auth/me",
                get(|| async {
                    Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
                }),
            )
            .route(
                "/",
                get(move |ws: WebSocketUpgrade| {
                    let connections = Arc::clone(&connections_srv);
                    let server_doc = Arc::clone(&server_doc_srv);
                    let stale_ack_sent = Arc::clone(&stale_ack_sent_srv);
                    let release_matching_ack = Arc::clone(&release_matching_ack_srv);
                    let cleared_notify = Arc::clone(&cleared_notify_srv);
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            let conn_no = connections.fetch_add(1, Ordering::AcqRel) + 1;
                            let init_bytes = {
                                let (doc, _) = &*server_doc.lock().unwrap();
                                doc.transact()
                                    .encode_state_as_update_v1(&yrs::StateVector::default())
                            };
                            socket
                                .send(ServerWsMsg::Binary(init_bytes.into()))
                                .await
                                .unwrap();
                            socket
                                .send(ServerWsMsg::Text(
                                    json!({
                                        "type":"synced","protocol":21,"version":"test","documentId":ID,
                                        "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                        "presences":[],"directory":[],
                                        "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .unwrap();

                            while let Some(Ok(frame)) = socket.recv().await {
                                match frame {
                                    ServerWsMsg::Binary(bytes) => {
                                        if matches!(scenario, Scenario::RejectedWriteThenAck)
                                            && conn_no == 1
                                        {
                                            // Reject the binary update on connection 1 without applying it.
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({"type":"error","message":"binary rejected"})
                                                        .to_string()
                                                        .into(),
                                                ))
                                                .await
                                                .unwrap();
                                            continue;
                                        }
                                        let upd =
                                            eaw_agent::crdt::decode_text_update(&bytes).unwrap();
                                        {
                                            let (doc, _) = &*server_doc.lock().unwrap();
                                            doc.transact_mut().apply_update(upd).unwrap();
                                        }
                                        if matches!(scenario, Scenario::UnrelatedErrorBeforeAck)
                                            && conn_no == 1
                                        {
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({"type":"error","message":"unrelated control error"})
                                                        .to_string()
                                                        .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        }
                                    }
                                    ServerWsMsg::Text(raw) => {
                                        let msg: Value = serde_json::from_str(&raw).unwrap();
                                        match msg["type"].as_str() {
                                            Some("personal-projection-get") => {
                                                let content = {
                                                    let (doc, text) = &*server_doc.lock().unwrap();
                                                    text.get_string(&doc.transact())
                                                };
                                                socket
                                                    .send(ServerWsMsg::Text(
                                                        json!({
                                                            "type":"personal-projection","documentId":ID,
                                                            "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                            "revision":sha256_hex(&content),
                                                            "textBase64":BASE64.encode(&content),
                                                        })
                                                        .to_string()
                                                        .into(),
                                                    ))
                                                    .await
                                                    .unwrap();
                                                if content == UPDATED {
                                                    cleared_notify.notify_one();
                                                }
                                            }
                                            Some("sync-flush") => {
                                                let req_id =
                                                    msg["requestId"].as_str().unwrap().to_owned();
                                                match scenario {
                                                    Scenario::MissingAckDeadline if conn_no == 1 => {
                                                        // Drop ack so the flush deadline fires.
                                                    }
                                                    Scenario::StaleAckThenMatchingAck => {
                                                        socket
                                                            .send(ServerWsMsg::Text(
                                                                json!({
                                                                    "type":"sync-flushed",
                                                                    "requestId":"00000000-0000-4000-8000-000000000000",
                                                                })
                                                                .to_string()
                                                                .into(),
                                                            ))
                                                            .await
                                                            .unwrap();
                                                        // Send an ordered fence frame right after the stale ACK
                                                        // on the same WS so the client knows Room processed it.
                                                        socket
                                                            .send(ServerWsMsg::Text(
                                                                json!({
                                                                    "type":"history",
                                                                    "documentId":ID,
                                                                    "entries":[],
                                                                    "headId":"after-stale-ack",
                                                                })
                                                                .to_string()
                                                                .into(),
                                                            ))
                                                            .await
                                                            .unwrap();
                                                        stale_ack_sent.notify_one();
                                                        release_matching_ack.notified().await;
                                                        socket
                                                            .send(ServerWsMsg::Text(
                                                                json!({
                                                                    "type":"sync-flushed",
                                                                    "requestId":req_id,
                                                                })
                                                                .to_string()
                                                                .into(),
                                                            ))
                                                            .await
                                                            .unwrap();
                                                    }
                                                    _ => {
                                                        socket
                                                            .send(ServerWsMsg::Text(
                                                                json!({
                                                                    "type":"sync-flushed",
                                                                    "requestId":req_id,
                                                                })
                                                                .to_string()
                                                                .into(),
                                                            ))
                                                            .await
                                                            .unwrap();
                                                    }
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                    ServerWsMsg::Close(_) => break,
                                    _ => {}
                                }
                            }
                        })
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = format!("ws://{}", listener.local_addr().unwrap());
        let upstream_task =
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (hub, server, _cli) = start_agent(upstream, repo.clone(), state.clone(), web).await;
        if matches!(scenario, Scenario::MissingAckDeadline) {
            hub.set_flush_timeout(Duration::from_millis(120));
        }

        let mut client = connect_review_ws(&server).await;
        client
            .send(ClientWsMsg::Text(
                json!({
                    "type":"open","path":file,"textBase64":BASE64.encode(INITIAL),"crdt":"yjs-v1",
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        recv_json_until(&mut client, Duration::from_secs(5), |m| {
            m["type"] == "documentReady"
        })
        .await;

        client
            .send(ClientWsMsg::Text(
                json!({
                    "type":"snapshot","path":file,"textBase64":BASE64.encode(UPDATED),
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

        if matches!(scenario, Scenario::StaleAckThenMatchingAck) {
            tokio::time::timeout(Duration::from_secs(5), stale_ack_sent.notified())
                .await
                .expect("stale ack sent");
            // Wait for the ordered fence frame sent after the stale ACK on the same WS.
            recv_json_until(&mut client, Duration::from_secs(5), |m| {
                m["type"] == "history" && m["headId"] == "after-stale-ack"
            })
            .await;
            assert!(
                SyncHubBridge::review_blocker_reason(hub.as_ref()).is_some(),
                "stale sync-flushed must NOT clear shared_pending"
            );
            release_matching_ack.notify_one();
        }

        tokio::time::timeout(Duration::from_secs(8), cleared_notify.notified())
            .await
            .expect("edit reconciled and confirmed on server");

        let final_server_text = {
            let (doc, text) = &*server_doc.lock().unwrap();
            text.get_string(&doc.transact())
        };
        assert_eq!(final_server_text, UPDATED);

        if matches!(
            scenario,
            Scenario::UnrelatedErrorBeforeAck
                | Scenario::RejectedWriteThenAck
                | Scenario::MissingAckDeadline
        ) {
            assert!(
                connections.load(Ordering::Acquire) >= 2,
                "expected controlled reconnect to reconcile ambiguous/timed-out flush"
            );
        }

        // Wait until blocker clears (recovery file removed & projection materialised).
        tokio::time::timeout(Duration::from_secs(5), async {
            while SyncHubBridge::review_blocker_reason(hub.as_ref()).is_some() {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("blocker cleared after confirmed flush");

        server.close().await;
        hub.close().await;
        upstream_task.abort();
    }
}

/// 3. First personal projection:
/// (a) clean file + verified baseline, editor -> materialises onto disk, no disk-merge-check
/// (b) clean file + verified baseline, reader -> documentReady without touching disk
/// (c) real external edit with saved base -> preserves disk & sends disk-merge-check (initialUnknown=false)
/// (d) first load without saved base & disk != git -> preserves disk & sends disk-merge-check (initialUnknown=true)
#[tokio::test]
async fn initial_personal_projection_covers_editor_reader_external_edit_and_initial_unknown() {
    #[derive(Clone, Copy)]
    enum Mode {
        CleanEditor,
        CleanReader,
        ExternalEditSavedBase,
        FirstLoadInitialUnknown,
    }

    for mode in [
        Mode::CleanEditor,
        Mode::CleanReader,
        Mode::ExternalEditSavedBase,
        Mode::FirstLoadInitialUnknown,
    ] {
        const REL: &str = "localisation/russian/init_proj_l_russian.yml";
        const ID: &str = "main:localisation/russian/init_proj_l_russian.yml";
        const GIT_TEXT: &str = "l_russian:\n KEY:0 \"git\"\n";
        const SERVER_PROJ: &str = "l_russian:\n KEY:0 \"server_proj\"\n";
        const DISK_EDIT: &str = "l_russian:\n KEY:0 \"local_disk_edit\"\n";

        let tmp = TempDir::new("init-proj");
        let (repo, state, web, file) = init_repo(&tmp, REL, GIT_TEXT);

        match mode {
            Mode::CleanEditor | Mode::CleanReader => {
                save_merge_base(&state, &repo, "main", REL, GIT_TEXT);
            }
            Mode::ExternalEditSavedBase => {
                save_merge_base(&state, &repo, "main", REL, GIT_TEXT);
                write_bom_file(&file, DISK_EDIT);
            }
            Mode::FirstLoadInitialUnknown => {
                write_bom_file(&file, DISK_EDIT);
            }
        }

        let roles = match mode {
            Mode::CleanReader => json!(["mod-contributor"]),
            _ => json!(["translator"]),
        };
        let (merge_tx, mut merge_rx) = mpsc::channel::<Value>(4);
        let merge_tx_srv = merge_tx.clone();
        let roles_auth = roles.clone();
        let roles_ws = roles.clone();

        let router = Router::new()
            .route(
                "/health",
                get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
            )
            .route(
                "/api/auth/me",
                get(move || {
                    let roles = roles_auth.clone();
                    async move {
                        Json(json!({"user":{"id":"tester","displayName":"Tester","roles":roles}}))
                    }
                }),
            )
            .route(
                "/",
                get(move |ws: WebSocketUpgrade| {
                    let merge_tx = merge_tx_srv.clone();
                    let roles = roles_ws.clone();
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            let (doc, text) = eaw_agent::crdt::text_document();
                            let upd = {
                                let mut txn = doc.transact_mut();
                                text.insert(&mut txn, 0, SERVER_PROJ);
                                txn.encode_update_v1()
                            };
                            socket.send(ServerWsMsg::Binary(upd.into())).await.unwrap();
                            socket
                                .send(ServerWsMsg::Text(
                                    json!({
                                        "type":"synced","protocol":21,"version":"test","documentId":ID,
                                        "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                        "presences":[],"directory":[],
                                        "identity":{"id":"tester","displayName":"Tester","roles":roles},
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                            while let Some(Ok(frame)) = socket.recv().await {
                                if let ServerWsMsg::Text(raw) = frame {
                                    let msg: Value = serde_json::from_str(&raw).unwrap();
                                    match msg["type"].as_str() {
                                        Some("personal-projection-get") => {
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"personal-projection","documentId":ID,
                                                        "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                        "revision":sha256_hex(SERVER_PROJ),
                                                        "textBase64":BASE64.encode(SERVER_PROJ),
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        }
                                        Some("disk-merge-check") => {
                                            let _ = merge_tx.send(msg).await;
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
        let upstream = format!("ws://{}", listener.local_addr().unwrap());
        let upstream_task =
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
        let mut client = connect_review_ws(&server).await;

        client
            .send(ClientWsMsg::Text(
                json!({
                    "type":"open","path":file,"textBase64":BASE64.encode(GIT_TEXT),"crdt":"yjs-v1",
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

        match mode {
            Mode::CleanEditor => {
                recv_json_until(&mut client, Duration::from_secs(5), |m| {
                    m["type"] == "documentReady"
                })
                .await;
                assert!(
                    fs::read_to_string(&file).unwrap().contains("server_proj"),
                    "clean editor must materialise server projection onto disk"
                );
                assert!(
                    merge_rx.try_recv().is_err(),
                    "clean editor must NOT trigger disk-merge-check"
                );
            }
            Mode::CleanReader => {
                recv_json_until(&mut client, Duration::from_secs(5), |m| {
                    m["type"] == "documentReady"
                })
                .await;
                assert!(
                    fs::read_to_string(&file).unwrap().contains("\"git\""),
                    "read-only viewer must receive documentReady without writing disk"
                );
                assert!(merge_rx.try_recv().is_err());
            }
            Mode::ExternalEditSavedBase => {
                let req = tokio::time::timeout(Duration::from_secs(5), merge_rx.recv())
                    .await
                    .expect("disk-merge-check sent")
                    .unwrap();
                assert_eq!(req["initialUnknown"], false);
                assert!(
                    fs::read_to_string(&file)
                        .unwrap()
                        .contains("local_disk_edit"),
                    "external disk edit must be preserved"
                );
            }
            Mode::FirstLoadInitialUnknown => {
                let req = tokio::time::timeout(Duration::from_secs(5), merge_rx.recv())
                    .await
                    .expect("disk-merge-check sent")
                    .unwrap();
                assert_eq!(req["initialUnknown"], true);
                assert!(
                    fs::read_to_string(&file)
                        .unwrap()
                        .contains("local_disk_edit"),
                    "external disk edit without saved base must be preserved"
                );
            }
        }

        server.close().await;
        hub.close().await;
        upstream_task.abort();
    }
}

/// 4. Same-SHA branch switch blocks materialise, and canSeed refuses stale saved base
/// when disk was modified externally (even before watcher fires).
#[tokio::test]
async fn same_sha_branch_switch_blocks_materialise_and_can_seed_detects_stale_disk() {
    // Part A: Same-SHA branch switch blocks materialise.
    {
        const REL: &str = "localisation/russian/same_sha_l_russian.yml";
        const ID: &str = "main:localisation/russian/same_sha_l_russian.yml";
        const INITIAL: &str = "l_russian:\n KEY:0 \"initial\"\n";
        const PROJ: &str = "l_russian:\n KEY:0 \"server_changed\"\n";

        let tmp = TempDir::new("same-sha-mat");
        let (repo, state, web, file) = init_repo(&tmp, REL, INITIAL);
        save_merge_base(&state, &repo, "main", REL, INITIAL);

        let proj_arrived = Arc::new(Notify::new());
        let proj_arrived_srv = Arc::clone(&proj_arrived);
        let release_proj = Arc::new(Notify::new());
        let release_proj_srv = Arc::clone(&release_proj);

        let router = Router::new()
            .route(
                "/health",
                get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
            )
            .route(
                "/api/auth/me",
                get(|| async {
                    Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
                }),
            )
            .route(
                "/",
                get(move |ws: WebSocketUpgrade| {
                    let proj_arrived = Arc::clone(&proj_arrived_srv);
                    let release_proj = Arc::clone(&release_proj_srv);
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            let (doc, text) = eaw_agent::crdt::text_document();
                            let upd = {
                                let mut txn = doc.transact_mut();
                                text.insert(&mut txn, 0, PROJ);
                                txn.encode_update_v1()
                            };
                            socket.send(ServerWsMsg::Binary(upd.into())).await.unwrap();
                            socket
                                .send(ServerWsMsg::Text(
                                    json!({
                                        "type":"synced","protocol":21,"version":"test","documentId":ID,
                                        "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                        "presences":[],"directory":[],
                                        "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                            while let Some(Ok(frame)) = socket.recv().await {
                                if let ServerWsMsg::Text(raw) = frame {
                                    let msg: Value = serde_json::from_str(&raw).unwrap();
                                    if msg["type"] == "personal-projection-get" {
                                        proj_arrived.notify_one();
                                        release_proj.notified().await;
                                        socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type":"personal-projection","documentId":ID,
                                                    "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                    "revision":sha256_hex(PROJ),
                                                    "textBase64":BASE64.encode(PROJ),
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await
                                            .unwrap();
                                    }
                                }
                            }
                        })
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = format!("ws://{}", listener.local_addr().unwrap());
        let upstream_task =
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
        let mut client = connect_review_ws(&server).await;

        client
            .send(ClientWsMsg::Text(
                json!({
                    "type":"open","path":file,"textBase64":BASE64.encode(INITIAL),"crdt":"yjs-v1",
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(5), proj_arrived.notified())
            .await
            .expect("projection requested");

        // Switch branch to another branch pointing to the EXACT SAME commit SHA.
        let sha_before = git_ok(&repo, &["rev-parse", "HEAD"]);
        git_ok(&repo, &["switch", "-c", "other-same-sha"]);
        assert_eq!(git_ok(&repo, &["rev-parse", "HEAD"]), sha_before);

        release_proj.notify_one();
        let err = recv_json_until(&mut client, Duration::from_secs(5), |m| {
            m["type"] == "error"
        })
        .await;
        assert!(
            err["message"].as_str().unwrap_or("").contains("checkout")
                || err["message"].as_str().unwrap_or("").contains("Git"),
            "unexpected error: {err}"
        );
        assert!(
            fs::read_to_string(&file).unwrap().contains("\"initial\""),
            "materialise must NOT overwrite disk after same-SHA branch switch"
        );

        server.close().await;
        hub.close().await;
        upstream_task.abort();
    }

    // Part B: canSeed refuses seeding when disk was modified externally right before synced.
    {
        const REL: &str = "localisation/russian/seed_stale_l_russian.yml";
        const ID: &str = "main:localisation/russian/seed_stale_l_russian.yml";
        const SAVED_BASE: &str = "l_russian:\n KEY:0 \"saved_base\"\n";
        const EXTERNAL_NEW: &str = "l_russian:\n KEY:0 \"external_before_watcher\"\n";

        let tmp = TempDir::new("seed-stale");
        let (repo, state, web, file) = init_repo(&tmp, REL, SAVED_BASE);
        save_merge_base(&state, &repo, "main", REL, SAVED_BASE);

        let ws_connected = Arc::new(Notify::new());
        let ws_connected_srv = Arc::clone(&ws_connected);
        let release_synced = Arc::new(Notify::new());
        let release_synced_srv = Arc::clone(&release_synced);
        let saw_binary_seed = Arc::new(AtomicBool::new(false));
        let saw_binary_seed_srv = Arc::clone(&saw_binary_seed);
        let saw_projection_get = Arc::new(Notify::new());
        let saw_projection_get_srv = Arc::clone(&saw_projection_get);

        let router = Router::new()
            .route(
                "/health",
                get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
            )
            .route(
                "/api/auth/me",
                get(|| async {
                    Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
                }),
            )
            .route(
                "/",
                get(move |ws: WebSocketUpgrade| {
                    let ws_connected = Arc::clone(&ws_connected_srv);
                    let release_synced = Arc::clone(&release_synced_srv);
                    let saw_binary_seed = Arc::clone(&saw_binary_seed_srv);
                    let saw_projection_get = Arc::clone(&saw_projection_get_srv);
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            ws_connected.notify_one();
                            release_synced.notified().await;
                            // Empty room with canSeed = true.
                            socket
                                .send(ServerWsMsg::Text(
                                    json!({
                                        "type":"synced","protocol":21,"version":"test","documentId":ID,
                                        "canSeed":true,"reservations":[],"commentThreads":[],"suggestions":[],
                                        "presences":[],"directory":[],
                                        "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                            while let Some(Ok(frame)) = socket.recv().await {
                                match frame {
                                    ServerWsMsg::Binary(_) => {
                                        saw_binary_seed.store(true, Ordering::Release);
                                    }
                                    ServerWsMsg::Text(raw) => {
                                        let msg: Value = serde_json::from_str(&raw).unwrap();
                                        if msg["type"] == "personal-projection-get" {
                                            saw_projection_get.notify_one();
                                        }
                                    }
                                    ServerWsMsg::Close(_) => break,
                                    _ => {}
                                }
                            }
                        })
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = format!("ws://{}", listener.local_addr().unwrap());
        let upstream_task =
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
        let mut client = connect_review_ws(&server).await;

        client
            .send(ClientWsMsg::Text(
                json!({
                    "type":"open","path":file,"textBase64":BASE64.encode(SAVED_BASE),"crdt":"yjs-v1",
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

        // Wait until room has already run reset_disk_baseline (disk == SAVED_BASE) and connected,
        // then modify the disk file BEFORE releasing synced(canSeed=true).
        tokio::time::timeout(Duration::from_secs(5), ws_connected.notified())
            .await
            .expect("room connected");
        write_bom_file(&file, EXTERNAL_NEW);
        release_synced.notify_one();

        // Wait for the post-synced personal-projection-get; if seeding had happened,
        // a binary frame would have been sent BEFORE personal-projection-get.
        tokio::time::timeout(Duration::from_secs(5), saw_projection_get.notified())
            .await
            .expect("projection requested after synced");
        assert!(
            !saw_binary_seed.load(Ordering::Acquire),
            "canSeed must NOT upload stale baseline when disk changed externally"
        );

        server.close().await;
        hub.close().await;
        upstream_task.abort();
    }
}

/// 5. CLI non-ticket write when Git is unavailable returns GIT_UNAVAILABLE with preserved
/// requestId and never sends command; assert_canonical_git_head rejects same-SHA branch switch.
#[tokio::test]
async fn cli_non_ticket_write_git_unavailable_and_canonical_head_same_sha_branch_switch() {
    const REL: &str = "localisation/russian/cli_git_l_russian.yml";
    const INITIAL: &str = "l_russian:\n KEY:0 \"value\"\n";

    let tmp = TempDir::new("cli-git");
    let (repo, state, web, _file) = init_repo(&tmp, REL, INITIAL);
    let head_sha = git_ok(&repo, &["rev-parse", "HEAD"]);

    let ws_hits = Arc::new(AtomicUsize::new(0));
    let ws_hits_srv = Arc::clone(&ws_hits);
    let head_req_entered = Arc::new(Notify::new());
    let head_req_entered_srv = Arc::clone(&head_req_entered);
    let release_head_req = Arc::new(Notify::new());
    let release_head_req_srv = Arc::clone(&release_head_req);
    let head_sha_srv = head_sha.clone();

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        )
        .route(
            "/api/git/head",
            get(move |Query(_q): Query<HashMap<String, String>>| {
                let entered = Arc::clone(&head_req_entered_srv);
                let release = Arc::clone(&release_head_req_srv);
                let sha = head_sha_srv.clone();
                async move {
                    entered.notify_one();
                    release.notified().await;
                    Json(json!({"disabled": false, "commit": sha}))
                }
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let hits = Arc::clone(&ws_hits_srv);
                async move {
                    hits.fetch_add(1, Ordering::AcqRel);
                    ws.on_upgrade(|mut socket| async move {
                        let _ = socket.close().await;
                    })
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, cli) = start_agent(upstream, repo.clone(), state, web).await;

    // Part A: During /api/git/head, switch branch at the exact same SHA -> rejected!
    let check_hub = Arc::clone(&hub);
    let check_task = tokio::spawn(async move { check_hub.assert_canonical_git_head().await });
    tokio::time::timeout(Duration::from_secs(5), head_req_entered.notified())
        .await
        .expect("/api/git/head entered");
    git_ok(&repo, &["switch", "-c", "same-sha-branch"]);
    assert_eq!(git_ok(&repo, &["rev-parse", "HEAD"]), head_sha);
    release_head_req.notify_one();
    let err = check_task
        .await
        .unwrap()
        .expect_err("same-SHA branch switch mid-/api/git/head must fail");
    assert!(
        err.contains("ветка") || err.contains("HEAD"),
        "unexpected error: {err}"
    );
    git_ok(&repo, &["switch", "main"]);

    // Part B: Non-ticket CLI write when local Git is unavailable -> GIT_UNAVAILABLE + requestId,
    // and ZERO upstream WebSocket requests sent.
    let _ = cli.change_settings(Some("write")).await.unwrap();
    let grant = cli
        .create_grant(
            &json!({"scope": "propose", "minutes": 15, "label": "git-unavail"}),
            server.port,
        )
        .await
        .unwrap();
    let bearer = grant["token"].as_str().unwrap().to_owned();

    // Break local Git metadata so current_git_commit / blob fails.
    fs::remove_dir_all(repo.join(".git")).unwrap();

    let req_id = uuid::Uuid::new_v4().to_string();
    let http = reqwest::Client::new();
    let resp = http
        .post(format!(
            "http://127.0.0.1:{}/api/cli/v1/command",
            server.port
        ))
        .header("Authorization", format!("Bearer {bearer}"))
        .json(&json!({
            "command": "comment",
            "file": REL,
            "key": "KEY",
            "revision": "0".repeat(64),
            "text": "hello",
            "requestId": req_id,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["ok"], false);
    assert_eq!(body["error"]["code"], "GIT_UNAVAILABLE");
    assert_eq!(body["error"]["requestId"], req_id);
    assert_eq!(
        ws_hits.load(Ordering::Acquire),
        0,
        "command must NOT be sent to server when Git is unavailable"
    );

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}

/// 6. Shutdown barrier test:
/// Hold CheckoutPermit -> begin shutdown -> WS receives Close(4003) WHILE permit is still held,
/// new permits & HTTP are rejected, and full shutdown completes ONLY after permit is released.
#[tokio::test]
async fn shutdown_sends_4003_while_checkout_permit_held_and_finishes_after_release() {
    const REL: &str = "localisation/russian/shutdown_l_russian.yml";
    const INITIAL: &str = "l_russian:\n KEY:0 \"value\"\n";

    let tmp = TempDir::new("shutdown-barrier");
    let (repo, state, web, _file) = init_repo(&tmp, REL, INITIAL);

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, mut server, _cli) = start_agent(upstream, repo, state, web).await;
    let port = server.port;
    let mut client = connect_review_ws(&server).await;

    // Acquire and hold a CheckoutPermit before triggering shutdown.
    let permit = hub
        .checkout_gate()
        .document_write()
        .await
        .expect("acquired checkout permit");

    let (done_tx, mut done_rx) = oneshot::channel::<()>();
    let shutdown_hub = Arc::clone(&hub);
    let shutdown_task = tokio::spawn(async move {
        server.begin_shutdown();
        shutdown_hub.begin_shutdown();
        server.close().await;
        shutdown_hub.close().await;
        let _ = done_tx.send(());
    });

    // While CheckoutPermit is STILL held, WebSocket MUST receive Close(4003).
    let close_code = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match client.next().await {
                Some(Ok(ClientWsMsg::Close(Some(frame)))) => return u16::from(frame.code),
                Some(Ok(_)) => continue,
                other => panic!("expected Close(4003), got {other:?}"),
            }
        }
    })
    .await
    .expect("received Close(4003) while permit still held");
    assert_eq!(close_code, 4003);

    // New CheckoutGate permits must be rejected during shutdown.
    assert!(hub.checkout_gate().document_write().await.is_none());

    // New HTTP connections must be refused or rejected.
    let http = reqwest::Client::builder()
        .timeout(Duration::from_millis(500))
        .build()
        .unwrap();
    let new_conn = http
        .get(format!("http://127.0.0.1:{port}/api/auth/me"))
        .send()
        .await;
    assert!(
        new_conn.is_err() || !new_conn.unwrap().status().is_success(),
        "server must not accept fresh requests after begin_shutdown"
    );

    // Full shutdown must STILL be waiting on the active checkout permit.
    assert!(
        done_rx.try_recv().is_err(),
        "full shutdown completed before active checkout permit was released"
    );

    // Release the permit -> full shutdown completes cleanly.
    drop(permit);
    tokio::time::timeout(Duration::from_secs(5), done_rx)
        .await
        .expect("shutdown finished after permit release")
        .unwrap();
    shutdown_task.await.unwrap();
    upstream_task.abort();
}

/// 7. Two-tab reviewUpdate error isolation: bad update from tab 1 returns error only to tab 1
/// without dropping the room socket or breaking tab 2.
#[tokio::test]
async fn review_update_isolates_validation_errors_to_sender_tab_without_breaking_second_tab() {
    const REL: &str = "localisation/russian/two_tabs_l_russian.yml";
    const ID: &str = "main:localisation/russian/two_tabs_l_russian.yml";
    const INITIAL: &str = "l_russian:\n KEY:0 \"A\"\n";

    let tmp = TempDir::new("two-tabs");
    let (repo, state, web, file) = init_repo(&tmp, REL, INITIAL);

    let ws_connections = Arc::new(AtomicUsize::new(0));
    let ws_connections_srv = Arc::clone(&ws_connections);
    let edit_applied = Arc::new(Notify::new());
    let edit_applied_srv = Arc::clone(&edit_applied);

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let ws_connections = Arc::clone(&ws_connections_srv);
                let edit_applied = Arc::clone(&edit_applied_srv);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        ws_connections.fetch_add(1, Ordering::AcqRel);
                        let (doc, text) = eaw_agent::crdt::text_document();
                        let init_upd = {
                            let mut txn = doc.transact_mut();
                            text.insert(&mut txn, 0, INITIAL);
                            txn.encode_update_v1()
                        };
                        socket
                            .send(ServerWsMsg::Binary(init_upd.into()))
                            .await
                            .unwrap();
                        socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type":"synced","protocol":21,"version":"test","documentId":ID,
                                    "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                    "presences":[],"directory":[],
                                    "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        while let Some(Ok(frame)) = socket.recv().await {
                            match frame {
                                ServerWsMsg::Binary(bytes) => {
                                    let upd = eaw_agent::crdt::decode_text_update(&bytes).unwrap();
                                    doc.transact_mut().apply_update(upd).unwrap();
                                    if text.get_string(&doc.transact()).contains("AB") {
                                        edit_applied.notify_one();
                                    }
                                }
                                ServerWsMsg::Text(raw) => {
                                    let msg: Value = serde_json::from_str(&raw).unwrap();
                                    match msg["type"].as_str() {
                                        Some("personal-projection-get") => {
                                            let content = text.get_string(&doc.transact());
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"personal-projection","documentId":ID,
                                                        "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                        "revision":sha256_hex(&content),
                                                        "textBase64":BASE64.encode(&content),
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        }
                                        Some("sync-flush") => {
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"sync-flushed","requestId":msg["requestId"],
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        }
                                        _ => {}
                                    }
                                }
                                ServerWsMsg::Close(_) => break,
                                _ => {}
                            }
                        }
                    })
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
    let mut tab1 = connect_review_ws(&server).await;
    let mut tab2 = connect_review_ws(&server).await;

    for tab in [&mut tab1, &mut tab2] {
        tab.send(ClientWsMsg::Text(
            json!({
                "type":"open","path":file,"textBase64":BASE64.encode(INITIAL),"crdt":"yjs-v1",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    }

    let (tab2_doc, tab2_text) = eaw_agent::crdt::text_document();
    recv_json_until(&mut tab1, Duration::from_secs(5), |m| {
        m["type"] == "documentReady"
    })
    .await;
    recv_json_until(&mut tab2, Duration::from_secs(5), |m| {
        if m["type"] == "documentSync" {
            let bytes = BASE64.decode(m["updateBase64"].as_str().unwrap()).unwrap();
            tab2_doc
                .transact_mut()
                .apply_update(eaw_agent::crdt::decode_text_update(&bytes).unwrap())
                .unwrap();
        }
        m["type"] == "documentReady"
    })
    .await;

    // Tab 1 sends a reviewUpdate with malformed CRDT bytes (root "other").
    let bad_doc = yrs::Doc::new();
    let other_root = bad_doc.get_or_insert_text("other");
    let bad_bytes = {
        let mut txn = bad_doc.transact_mut();
        other_root.insert(&mut txn, 0, "evil");
        txn.encode_update_v1()
    };
    tab1.send(ClientWsMsg::Text(
        json!({
            "type":"reviewUpdate","path":file,"documentId":ID,
            "updateBase64":BASE64.encode(&bad_bytes),
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    // Tab 1 receives the isolated error.
    let err1 = recv_json_until(&mut tab1, Duration::from_secs(5), |m| m["type"] == "error").await;
    assert_eq!(err1["type"], "error");

    // Tab 2 sends a valid reviewUpdate -> succeeds on the SAME room connection with zero errors!
    let valid_update = {
        let mut txn = tab2_doc.transact_mut();
        let before = txn.state_vector();
        let pos = INITIAL.find('A').unwrap() as u32 + 1;
        tab2_text.insert(&mut txn, pos, "B");
        txn.encode_diff_v1(&before)
    };
    tab2.send(ClientWsMsg::Text(
        json!({
            "type":"reviewUpdate","path":file,"documentId":ID,
            "updateBase64":BASE64.encode(&valid_update),
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(5), edit_applied.notified())
        .await
        .expect("tab2 valid reviewUpdate reached server");

    // Tab 1 also receives the documentSync from tab 2's valid edit, proving the room never dropped!
    recv_json_until(&mut tab1, Duration::from_secs(5), |m| {
        m["type"] == "documentSync"
    })
    .await;
    assert_eq!(
        ws_connections.load(Ordering::Acquire),
        1,
        "room WebSocket must NOT drop or reconnect on tab1 validation error"
    );

    // Ensure tab2 did not receive any error message.
    assert!(
        tokio::time::timeout(Duration::from_millis(150), async {
            while let Some(Ok(ClientWsMsg::Text(raw))) = tab2.next().await {
                let msg: Value = serde_json::from_str(&raw).unwrap();
                if msg["type"] == "error" {
                    panic!("tab2 received tab1's validation error: {msg}");
                }
            }
        })
        .await
        .is_err()
    );

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}

/// 8. Ticket apply refreshes open regular rooms (coalescing when a projection request is already
/// in flight) and does NOT refresh when apply fails. Also verifies rebase role parity for
/// mod-contributor on English files vs apply requiring a translation role.
#[tokio::test]
async fn ticket_apply_refreshes_open_regular_rooms_with_coalescing_and_skips_on_error() {
    const REL: &str = "localisation/russian/ticket_refresh_l_russian.yml";
    const ID: &str = "main:localisation/russian/ticket_refresh_l_russian.yml";
    const INITIAL: &str = "l_russian:\n KEY:0 \"before\"\n";
    const APPLIED: &str = "l_russian:\n KEY:0 \"after_ticket\"\n";
    const TICKET_ID: &str = "11111111-1111-4111-8111-111111111111";

    let tmp = TempDir::new("ticket-refresh");
    let (repo, state, web, file) = init_repo(&tmp, REL, INITIAL);
    let base_commit = git_ok(&repo, &["rev-parse", "HEAD"]);

    let proj_count = Arc::new(AtomicUsize::new(0));
    let proj_count_srv = Arc::clone(&proj_count);
    let proj2_started = Arc::new(Notify::new());
    let proj2_started_srv = Arc::clone(&proj2_started);
    let release_proj2 = Arc::new(Notify::new());
    let release_proj2_srv = Arc::clone(&release_proj2);
    let proj3_arrived = Arc::new(Notify::new());
    let proj3_arrived_srv = Arc::clone(&proj3_arrived);
    let fail_apply = Arc::new(AtomicBool::new(false));
    let fail_apply_srv = Arc::clone(&fail_apply);
    let trigger_binary = Arc::new(Notify::new());
    let trigger_binary_srv = Arc::clone(&trigger_binary);
    let base_commit_srv = base_commit.clone();

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        )
        .route(
            "/api/tickets/{id}/snapshot",
            get(move || {
                let commit = base_commit_srv.clone();
                async move {
                    Json(json!({
                        "ticket": {
                            "id": TICKET_ID,
                            "baseBranch": "main",
                            "baseCommit": commit,
                            "files": [REL],
                        },
                        "files": [{
                            "path": REL,
                            "ticketInitialised": true,
                            "mainInitialised": true,
                            "ticketHash": sha256_hex(APPLIED),
                            "mainHash": sha256_hex(INITIAL),
                            "ticketTextBase64": BASE64.encode(APPLIED),
                            "mainTextBase64": BASE64.encode(INITIAL),
                        }],
                    }))
                }
            }),
        )
        .route(
            "/api/tickets/{id}/apply",
            post(move || {
                let fail_apply = Arc::clone(&fail_apply_srv);
                async move {
                    if fail_apply.load(Ordering::Acquire) {
                        (
                            StatusCode::CONFLICT,
                            Json(json!({"error":"ticket_revision_changed","message":"changed"})),
                        )
                    } else {
                        (
                            StatusCode::OK,
                            Json(json!({"ticket":{"id":TICKET_ID,"status":"applied"}})),
                        )
                    }
                }
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let proj_count = Arc::clone(&proj_count_srv);
                let proj2_started = Arc::clone(&proj2_started_srv);
                let release_proj2 = Arc::clone(&release_proj2_srv);
                let proj3_arrived = Arc::clone(&proj3_arrived_srv);
                let trigger_binary = Arc::clone(&trigger_binary_srv);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let (doc, text) = eaw_agent::crdt::text_document();
                        let init_upd = {
                            let mut txn = doc.transact_mut();
                            text.insert(&mut txn, 0, INITIAL);
                            txn.encode_update_v1()
                        };
                        socket
                            .send(ServerWsMsg::Binary(init_upd.into()))
                            .await
                            .unwrap();
                        socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type":"synced","protocol":21,"version":"test","documentId":ID,
                                    "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                    "presences":[],"directory":[],
                                    "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();

                        loop {
                            tokio::select! {
                                _ = trigger_binary.notified() => {
                                    // Trigger a harmless binary update so the room starts projection #2.
                                    let upd = {
                                        let mut txn = doc.transact_mut();
                                        let before = txn.state_vector();
                                        text.insert(&mut txn, 0, "");
                                        txn.encode_diff_v1(&before)
                                    };
                                    let _ = socket.send(ServerWsMsg::Binary(upd.into())).await;
                                }
                                frame = socket.recv() => {
                                    let Some(Ok(frame)) = frame else { break; };
                                    if let ServerWsMsg::Text(raw) = frame {
                                        let msg: Value = serde_json::from_str(&raw).unwrap();
                                        if msg["type"] == "personal-projection-get" {
                                            let n = proj_count.fetch_add(1, Ordering::AcqRel) + 1;
                                            if n == 2 {
                                                // Hold projection #2 in flight while ticket apply runs!
                                                proj2_started.notify_one();
                                                release_proj2.notified().await;
                                            }
                                            let body = if n >= 3 { APPLIED } else { INITIAL };
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"personal-projection","documentId":ID,
                                                        "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                        "revision":sha256_hex(body),
                                                        "textBase64":BASE64.encode(body),
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                            if n == 3 {
                                                proj3_arrived.notify_one();
                                            }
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
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
    let mut client = connect_review_ws(&server).await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"open","path":file,"textBase64":BASE64.encode(INITIAL),"crdt":"yjs-v1",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "documentReady"
    })
    .await;
    assert_eq!(proj_count.load(Ordering::Acquire), 1);

    // Put projection #2 in flight and hold it at the barrier.
    trigger_binary.notify_one();
    tokio::time::timeout(Duration::from_secs(5), proj2_started.notified())
        .await
        .expect("projection #2 in flight");

    // Apply ticket via Review HTTP API while projection #2 is in flight.
    let http = reqwest::Client::new();
    let apply_resp = http
        .post(format!(
            "http://127.0.0.1:{}/api/tickets/{TICKET_ID}/apply",
            server.port
        ))
        .header("Origin", &server.origin)
        .header("Authorization", format!("Bearer {}", server.token))
        .send()
        .await
        .unwrap();
    assert_eq!(apply_resp.status(), StatusCode::OK);

    // Release projection #2 -> coalesced projection #3 MUST automatically follow!
    release_proj2.notify_one();
    tokio::time::timeout(Duration::from_secs(5), proj3_arrived.notified())
        .await
        .expect("coalesced fresh personal-projection-get sent after ticket apply");
    assert_eq!(proj_count.load(Ordering::Acquire), 3);

    // Failed apply must NOT increment projection_refresh_generation or trigger a new projection.
    let gen_before_fail = hub.projection_refresh_generation(REL).unwrap();
    fail_apply.store(true, Ordering::Release);
    let fail_resp = http
        .post(format!(
            "http://127.0.0.1:{}/api/tickets/{TICKET_ID}/apply",
            server.port
        ))
        .header("Origin", &server.origin)
        .header("Authorization", format!("Bearer {}", server.token))
        .send()
        .await
        .unwrap();
    assert!(!fail_resp.status().is_success());
    assert_eq!(
        hub.projection_refresh_generation(REL),
        Some(gen_before_fail),
        "failed ticket apply must NOT signal projection refresh"
    );
    // Synchronise with the room event loop via an ordered documentVariantsRequest round-trip.
    client
        .send(ClientWsMsg::Text(
            json!({"type":"documentVariantsRequest","path":file})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "documentVariants"
    })
    .await;
    assert_eq!(
        proj_count.load(Ordering::Acquire),
        3,
        "failed ticket apply must NOT refresh projections"
    );

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}

/// 9. Ticket rebase role parity & CRLF parity:
/// mod-contributor can rebase an English ticket (matching server ticket-service.mjs) while
/// apply requires a translation role; CRLF local file merges cleanly against LF base without
/// false conflicts.
#[tokio::test]
async fn ticket_rebase_allows_mod_contributor_on_english_and_crlf_merges_cleanly() {
    const EN_REL: &str = "localisation/english/mod_ticket_l_english.yml";
    const TICKET_ID: &str = "22222222-2222-4222-8222-222222222222";
    const LF_BASE: &str = "l_english:\n K1:0 \"one\"\n K2:0 \"two\"\n";
    const CRLF_LOCAL: &str = "l_english:\r\n K1:0 \"one\"\r\n K2:0 \"two_local\"\r\n";
    const LF_PROPOSED: &str = "l_english:\n K1:0 \"one_ticket\"\n K2:0 \"two\"\n";

    // Verify CRLF local + LF base merges cleanly without false conflicts (JS/Rust parity).
    let no_choices = indexmap::IndexMap::new();
    let merged = eaw_core::merge::merge_localisation_three_way(
        LF_BASE,
        LF_PROPOSED,
        CRLF_LOCAL,
        &no_choices,
    );
    assert!(
        merged.conflicts.is_empty(),
        "CRLF local vs LF base must not create false conflicts: {:?}",
        merged.conflicts
    );
    assert!(merged.text.contains("one_ticket"));
    assert!(merged.text.contains("two_local"));

    let tmp = TempDir::new("ticket-roles");
    let (repo, state, web, _file) = init_repo(&tmp, EN_REL, LF_BASE);
    let base_commit = git_ok(&repo, &["rev-parse", "HEAD"]);
    let base_commit_srv = base_commit.clone();

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"modder","displayName":"Modder","roles":["mod-contributor"]}}))
            }),
        )
        .route(
            "/api/tickets/{id}/snapshot",
            get(move || {
                let commit = base_commit_srv.clone();
                async move {
                    Json(json!({
                        "ticket": {
                            "id": TICKET_ID,
                            "baseBranch": "main",
                            "baseCommit": commit,
                            "files": [EN_REL],
                        },
                        "files": [{
                            "path": EN_REL,
                            "ticketInitialised": true,
                            "mainInitialised": true,
                            "ticketHash": sha256_hex(LF_PROPOSED),
                            "mainHash": sha256_hex(LF_BASE),
                            "ticketTextBase64": BASE64.encode(LF_PROPOSED),
                            "mainTextBase64": BASE64.encode(LF_BASE),
                        }],
                    }))
                }
            }),
        )
        .route(
            "/api/tickets/{id}/rebase",
            post(|| async { Json(json!({"ticket":{"id":TICKET_ID,"status":"open"}})) }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, _cli) = start_agent(upstream, repo, state, web).await;
    let http = reqwest::Client::new();

    // mod-contributor cannot apply tickets (translation role required).
    let apply_resp = http
        .post(format!(
            "http://127.0.0.1:{}/api/tickets/{TICKET_ID}/apply",
            server.port
        ))
        .header("Origin", &server.origin)
        .header("Authorization", format!("Bearer {}", server.token))
        .send()
        .await
        .unwrap();
    assert!(!apply_resp.status().is_success());

    // mod-contributor CAN rebase an English ticket.
    let rebase_resp = http
        .post(format!(
            "http://127.0.0.1:{}/api/tickets/{TICKET_ID}/rebase",
            server.port
        ))
        .header("Origin", &server.origin)
        .header("Authorization", format!("Bearer {}", server.token))
        .send()
        .await
        .unwrap();
    assert_eq!(rebase_resp.status(), StatusCode::OK);

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}

/// 10. HIGH #1: fastOpen=1 sends `synced` with `git.status = "checking"`, then `git-status = "current"`.
/// Pending CRDT recovery (shared_pending) MUST resume when git-status becomes writable.
#[tokio::test]
async fn fast_open_checking_to_current_resumes_pending_recovery() {
    const REL: &str = "localisation/russian/fast_open_l_russian.yml";
    const ID: &str = "main:localisation/russian/fast_open_l_russian.yml";
    const INITIAL: &str = "l_russian:\n KEY:0 \"v1\"\n";
    const UPDATED: &str = "l_russian:\n KEY:0 \"v2\"\n";

    let tmp = TempDir::new("fast-open-resume");
    let (repo, state, web, file) = init_repo(&tmp, REL, INITIAL);
    let head_sha = git_ok(&repo, &["rev-parse", "HEAD"]);
    let head_sha_srv = head_sha.clone();

    let connections = Arc::new(AtomicUsize::new(0));
    let connections_srv = Arc::clone(&connections);
    let server_doc = Arc::new(Mutex::new({
        let (doc, text) = eaw_agent::crdt::text_document();
        {
            let mut txn = doc.transact_mut();
            text.insert(&mut txn, 0, INITIAL);
        }
        (doc, text)
    }));
    let server_doc_srv = Arc::clone(&server_doc);
    let checking_sent = Arc::new(Notify::new());
    let checking_sent_srv = Arc::clone(&checking_sent);
    let release_current = Arc::new(Notify::new());
    let release_current_srv = Arc::clone(&release_current);
    let resumed_and_flushed = Arc::new(Notify::new());
    let resumed_and_flushed_srv = Arc::clone(&resumed_and_flushed);

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let connections = Arc::clone(&connections_srv);
                let server_doc = Arc::clone(&server_doc_srv);
                let checking_sent = Arc::clone(&checking_sent_srv);
                let release_current = Arc::clone(&release_current_srv);
                let resumed_and_flushed = Arc::clone(&resumed_and_flushed_srv);
                let head_sha = head_sha_srv.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let conn_no = connections.fetch_add(1, Ordering::AcqRel) + 1;
                        let init_bytes = {
                            let (doc, _) = &*server_doc.lock().unwrap();
                            doc.transact()
                                .encode_state_as_update_v1(&yrs::StateVector::default())
                        };
                        socket
                            .send(ServerWsMsg::Binary(init_bytes.into()))
                            .await
                            .unwrap();
                        let git_status = if conn_no == 2 { "checking" } else { "current" };
                        socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type":"synced","protocol":21,"version":"test","documentId":ID,
                                    "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                    "presences":[],"directory":[],
                                    "git":{"status":git_status,"branch":"main","remoteHead":head_sha,"checkedAt":1},
                                    "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        if conn_no == 2 {
                            checking_sent.notify_one();
                            release_current.notified().await;
                            socket
                                .send(ServerWsMsg::Text(
                                    json!({
                                        "type":"git-status","status":"current","branch":"main","remoteHead":head_sha,
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                        }
                        while let Some(Ok(frame)) = socket.recv().await {
                            match frame {
                                ServerWsMsg::Binary(bytes) => {
                                    if conn_no == 1 {
                                        // Drop connection before applying edit so room reconnects with shared_pending=true.
                                        break;
                                    }
                                    let upd = eaw_agent::crdt::decode_text_update(&bytes).unwrap();
                                    let (doc, _) = &*server_doc.lock().unwrap();
                                    doc.transact_mut().apply_update(upd).unwrap();
                                }
                                ServerWsMsg::Text(raw) => {
                                    let msg: Value = serde_json::from_str(&raw).unwrap();
                                    match msg["type"].as_str() {
                                        Some("personal-projection-get") => {
                                            let content = {
                                                let (doc, text) = &*server_doc.lock().unwrap();
                                                text.get_string(&doc.transact())
                                            };
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"personal-projection","documentId":ID,
                                                        "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                        "revision":sha256_hex(&content),
                                                        "textBase64":BASE64.encode(&content),
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        }
                                        Some("sync-flush") => {
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"sync-flushed","requestId":msg["requestId"],
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                            if conn_no == 2 {
                                                resumed_and_flushed.notify_one();
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                ServerWsMsg::Close(_) => break,
                                _ => {}
                            }
                        }
                    })
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
    let mut client = connect_review_ws(&server).await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"open","path":file,"textBase64":BASE64.encode(INITIAL),"crdt":"yjs-v1",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "documentReady"
    })
    .await;

    // Trigger edit on connection #1; server drops socket before applying it.
    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"snapshot","path":file,"textBase64":BASE64.encode(UPDATED),
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    // Connection #2 starts in git.status = "checking", then transitions to "current".
    tokio::time::timeout(Duration::from_secs(5), checking_sent.notified())
        .await
        .expect("reconnected with checking status");
    release_current.notify_one();

    tokio::time::timeout(Duration::from_secs(5), resumed_and_flushed.notified())
        .await
        .expect("pending recovery resumed after git-status: current");

    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "documentReady"
    })
    .await;
    let server_text = {
        let (doc, text) = &*server_doc.lock().unwrap();
        text.get_string(&doc.transact())
    };
    assert_eq!(server_text, UPDATED);
    assert!(fs::read_to_string(&file).unwrap().contains("\"v2\""));

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}

/// 11. HIGH #2: Unconfirmed `personal-projection-set` survives disconnect and is re-sent
/// after reconnect when context is still current (and never overwrites accepted external text).
#[tokio::test]
async fn pending_personal_projection_set_reapplies_after_reconnect() {
    const REL: &str = "localisation/russian/pending_proj_l_russian.yml";
    const ID: &str = "main:localisation/russian/pending_proj_l_russian.yml";
    const GIT: &str = "l_russian:\n K1:0 \"git1\"\n K2:0 \"git2\"\n";
    const SHARED: &str = "l_russian:\n K1:0 \"shared1\"\n K2:0 \"shared2\"\n";

    let tmp = TempDir::new("pending-proj-reconnect");
    let (repo, state, web, file) = init_repo(&tmp, REL, GIT);
    save_merge_base(&state, &repo, "main", REL, GIT);

    let connections = Arc::new(AtomicUsize::new(0));
    let connections_srv = Arc::clone(&connections);
    let shared_upd = Arc::new({
        let (doc, text) = eaw_agent::crdt::text_document();
        let mut txn = doc.transact_mut();
        text.insert(&mut txn, 0, SHARED);
        txn.encode_update_v1()
    });
    let shared_upd_srv = Arc::clone(&shared_upd);
    let personal_state = Arc::new(Mutex::new(GIT.to_owned()));
    let personal_state_srv = Arc::clone(&personal_state);
    let set_attempts = Arc::new(AtomicUsize::new(0));
    let set_attempts_srv = Arc::clone(&set_attempts);

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let connections = Arc::clone(&connections_srv);
                let shared_upd = Arc::clone(&shared_upd_srv);
                let personal_state = Arc::clone(&personal_state_srv);
                let set_attempts = Arc::clone(&set_attempts_srv);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let conn_no = connections.fetch_add(1, Ordering::AcqRel) + 1;
                        socket
                            .send(ServerWsMsg::Binary((*shared_upd).clone().into()))
                            .await
                            .unwrap();
                        socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type":"synced","protocol":21,"version":"test","documentId":ID,
                                    "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                    "presences":[],"directory":[],
                                    "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();

                        while let Some(Ok(frame)) = socket.recv().await {
                            if let ServerWsMsg::Text(raw) = frame {
                                let msg: Value = serde_json::from_str(&raw).unwrap();
                                match msg["type"].as_str() {
                                    Some("personal-projection-get") => {
                                        let content = personal_state.lock().unwrap().clone();
                                        socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type":"personal-projection","documentId":ID,
                                                    "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                    "revision":sha256_hex(&content),
                                                    "textBase64":BASE64.encode(&content),
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await
                                            .unwrap();
                                    }
                                    Some("personal-projection-set") => {
                                        let attempt = set_attempts.fetch_add(1, Ordering::AcqRel) + 1;
                                        if conn_no == 1 && attempt == 1 {
                                            // Drop socket BEFORE persisting personal-projection-set!
                                            break;
                                        }
                                        *personal_state.lock().unwrap() =
                                            msg["text"].as_str().unwrap().to_owned();
                                    }
                                    Some("sync-flush") => {
                                        socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type":"sync-flushed","requestId":msg["requestId"],
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await
                                            .unwrap();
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
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
    let mut client = connect_review_ws(&server).await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"open","path":file,"textBase64":BASE64.encode(GIT),"crdt":"yjs-v1",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    let mut selection_rev = String::new();
    let mut change_id = String::new();
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        if m["type"] == "documentVariants" {
            selection_rev = m["localSelectionRevision"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            if let Some(first) = m["localSelections"].as_array().and_then(|arr| arr.first()) {
                change_id = first["id"].as_str().unwrap_or("").to_owned();
            }
        }
        m["type"] == "documentReady"
    })
    .await;
    assert!(!selection_rev.is_empty());
    assert!(!change_id.is_empty());

    // Include K1 via personalFileSelectionSet; server drops connection #1 before applying it.
    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"personalFileSelectionSet","path":file,
                "revision":selection_rev,"changeId":change_id,"include":1,
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    // Room must reconnect, see server still has GIT, re-send personal-projection-set,
    // materialise the updated selection onto disk, and become ready again!
    recv_json_until(&mut client, Duration::from_secs(8), |m| {
        m["type"] == "documentReady"
    })
    .await;

    assert!(
        set_attempts.load(Ordering::Acquire) >= 2,
        "expected personal-projection-set to be re-sent after reconnect"
    );
    assert!(
        fs::read_to_string(&file).unwrap().contains("shared1"),
        "expected re-applied personal projection to be materialised onto disk"
    );

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}

/// 12. MEDIUM #4: Missing response to personal-projection-get hits deadline, retries,
/// and reaches documentReady.
#[tokio::test]
async fn projection_request_timeout_retries_and_reaches_document_ready() {
    const REL: &str = "localisation/russian/proj_timeout_l_russian.yml";
    const ID: &str = "main:localisation/russian/proj_timeout_l_russian.yml";
    const INITIAL: &str = "l_russian:\n KEY:0 \"ok\"\n";

    let tmp = TempDir::new("proj-timeout");
    let (repo, state, web, file) = init_repo(&tmp, REL, INITIAL);

    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_srv = Arc::clone(&attempts);

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let attempts = Arc::clone(&attempts_srv);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let (doc, text) = eaw_agent::crdt::text_document();
                        let upd = {
                            let mut txn = doc.transact_mut();
                            text.insert(&mut txn, 0, INITIAL);
                            txn.encode_update_v1()
                        };
                        socket.send(ServerWsMsg::Binary(upd.into())).await.unwrap();
                        socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type":"synced","protocol":21,"version":"test","documentId":ID,
                                    "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                    "presences":[],"directory":[],
                                    "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        while let Some(Ok(frame)) = socket.recv().await {
                            if let ServerWsMsg::Text(raw) = frame {
                                let msg: Value = serde_json::from_str(&raw).unwrap();
                                if msg["type"] == "personal-projection-get" {
                                    let n = attempts.fetch_add(1, Ordering::AcqRel) + 1;
                                    if n == 1 {
                                        // Drop 1st projection response and send generic error instead.
                                        socket
                                            .send(ServerWsMsg::Text(
                                                json!({"type":"error","message":"transient"})
                                                    .to_string()
                                                    .into(),
                                            ))
                                            .await
                                            .unwrap();
                                        continue;
                                    }
                                    socket
                                        .send(ServerWsMsg::Text(
                                            json!({
                                                "type":"personal-projection","documentId":ID,
                                                "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                "revision":sha256_hex(INITIAL),
                                                "textBase64":BASE64.encode(INITIAL),
                                            })
                                            .to_string()
                                            .into(),
                                        ))
                                        .await
                                        .unwrap();
                                }
                            }
                        }
                    })
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
    hub.set_projection_timeout(Duration::from_millis(80));
    let mut client = connect_review_ws(&server).await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"open","path":file,"textBase64":BASE64.encode(INITIAL),"crdt":"yjs-v1",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "documentReady"
    })
    .await;
    assert_eq!(attempts.load(Ordering::Acquire), 2);

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}

/// 13. MEDIUM #5: Timed-out disk-merge-check after user resolved k1 automatically retries
/// with a fresh requestId while preserving accumulated choices.
#[tokio::test]
async fn disk_merge_timeout_retries_with_preserved_choices() {
    const REL: &str = "localisation/russian/merge_timeout_l_russian.yml";
    const ID: &str = "main:localisation/russian/merge_timeout_l_russian.yml";
    const BASE: &str = "l_russian:\n k1:0 \"b1\"\n k2:0 \"b2\"\n";
    const SHARED: &str = "l_russian:\n k1:0 \"s1\"\n k2:0 \"s2\"\n";
    const EXT: &str = "l_russian:\n k1:0 \"e1\"\n k2:0 \"e2\"\n";

    let tmp = TempDir::new("merge-timeout");
    let (repo, state, web, file) = init_repo(&tmp, REL, BASE);
    save_merge_base(&state, &repo, "main", REL, BASE);
    write_bom_file(&file, EXT);

    let post_choice_req_ids = Arc::new(Mutex::new(Vec::<String>::new()));
    let post_choice_req_ids_srv = Arc::clone(&post_choice_req_ids);

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let post_choice_req_ids = Arc::clone(&post_choice_req_ids_srv);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let (doc, text) = eaw_agent::crdt::text_document();
                        let upd = {
                            let mut txn = doc.transact_mut();
                            text.insert(&mut txn, 0, SHARED);
                            txn.encode_update_v1()
                        };
                        socket.send(ServerWsMsg::Binary(upd.into())).await.unwrap();
                        socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type":"synced","protocol":21,"version":"test","documentId":ID,
                                    "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                    "presences":[],"directory":[],
                                    "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        while let Some(Ok(frame)) = socket.recv().await {
                            if let ServerWsMsg::Text(raw) = frame {
                                let msg: Value = serde_json::from_str(&raw).unwrap();
                                match msg["type"].as_str() {
                                    Some("personal-projection-get") => {
                                        socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type":"personal-projection","documentId":ID,
                                                    "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                    "revision":sha256_hex(SHARED),
                                                    "textBase64":BASE64.encode(SHARED),
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await
                                            .unwrap();
                                    }
                                    Some("disk-merge-check") => {
                                        let res = msg["resolutions"]
                                            .as_object()
                                            .cloned()
                                            .unwrap_or_default();
                                        let req_id =
                                            msg["requestId"].as_str().unwrap().to_owned();
                                        if !res.contains_key("k1") {
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"disk-merge-result",
                                                        "requestId":req_id,
                                                        "sharedHash":sha256_hex(SHARED),
                                                        "stale":false,
                                                        "mergeRevision":"rev-t",
                                                        "conflicts":[
                                                            {"key":"k1","label":"k1","conflictId":"cid-1"},
                                                            {"key":"k2","label":"k2","conflictId":"cid-2"},
                                                        ],
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        } else {
                                            assert_eq!(res.get("k1"), Some(&json!("external")));
                                            let count = {
                                                let mut ids = post_choice_req_ids.lock().unwrap();
                                                ids.push(req_id.clone());
                                                ids.len()
                                            };
                                            if count == 1 {
                                                // Drop 1st response so disk_merge deadline triggers retry!
                                                continue;
                                            }
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"disk-merge-result",
                                                        "requestId":req_id,
                                                        "sharedHash":sha256_hex(SHARED),
                                                        "stale":false,
                                                        "mergeRevision":"rev-t",
                                                        "conflicts":[
                                                            {"key":"k2","label":"k2","conflictId":"cid-2"},
                                                        ],
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        }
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
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
    hub.set_disk_merge_timeout(Duration::from_millis(80));
    let mut client = connect_review_ws(&server).await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"open","path":file,"textBase64":BASE64.encode(EXT),"crdt":"yjs-v1",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "externalConflict" && m["key"] == "k2"
    })
    .await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"externalConflictResolve","path":file,"source":"disk",
                "key":"k1","conflictId":"cid-1","choice":"external",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    // Retry must succeed automatically after the 80ms timeout and deliver remaining k2.
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "externalConflict" && m["key"] == "k2"
    })
    .await;
    {
        let ids = post_choice_req_ids.lock().unwrap();
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1], "retry must use a fresh requestId");
    }

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}

/// 14. MEDIUM #6: CLI non-ticket write verifies live repository_snapshot under CheckoutGate
/// and rejects if branch switched at the exact same SHA before refresh_checkout ran.
#[tokio::test]
async fn cli_non_ticket_write_rejects_same_sha_branch_switch_under_checkout_gate() {
    const REL: &str = "localisation/russian/cli_same_sha_l_russian.yml";
    const ID: &str = "main:localisation/russian/cli_same_sha_l_russian.yml";
    const INITIAL: &str = "l_russian:\n KEY:0 \"value\"\n";

    let tmp = TempDir::new("cli-same-sha");
    let (repo, state, web, _file) = init_repo(&tmp, REL, INITIAL);
    let head_sha = git_ok(&repo, &["rev-parse", "HEAD"]);

    let ws_connected = Arc::new(Notify::new());
    let ws_connected_srv = Arc::clone(&ws_connected);
    let release_synced = Arc::new(Notify::new());
    let release_synced_srv = Arc::clone(&release_synced);
    let saw_comment_write = Arc::new(AtomicBool::new(false));
    let saw_comment_write_srv = Arc::clone(&saw_comment_write);
    let head_sha_cli = head_sha.clone();

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let ws_connected = Arc::clone(&ws_connected_srv);
                let release_synced = Arc::clone(&release_synced_srv);
                let saw_comment_write = Arc::clone(&saw_comment_write_srv);
                let head_sha = head_sha_cli.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let (doc, text) = eaw_agent::crdt::text_document();
                        let upd = {
                            let mut txn = doc.transact_mut();
                            text.insert(&mut txn, 0, INITIAL);
                            txn.encode_update_v1()
                        };
                        ws_connected.notify_one();
                        release_synced.notified().await;
                        socket.send(ServerWsMsg::Binary(upd.into())).await.unwrap();
                        socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type":"synced","protocol":21,"version":"test","documentId":ID,
                                    "canSeed":false,"automationWrites":true,"discussionUpdates":true,
                                    "reservations":[],"commentThreads":[],"suggestions":[],
                                    "presences":[],"directory":[],
                                    "git":{"status":"current","branch":"main","remoteHead":head_sha,"checkedAt":1},
                                    "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        while let Some(Ok(frame)) = socket.recv().await {
                            if let ServerWsMsg::Text(raw) = frame {
                                let msg: Value = serde_json::from_str(&raw).unwrap();
                                if msg["type"] == "comment-create" {
                                    saw_comment_write.store(true, Ordering::Release);
                                }
                            }
                        }
                    })
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, cli) = start_agent(upstream, repo.clone(), state, web).await;
    let _ = cli.change_settings(Some("write")).await.unwrap();
    let grant = cli
        .create_grant(
            &json!({"scope":"propose","minutes":15,"label":"same-sha-cli"}),
            server.port,
        )
        .await
        .unwrap();
    let bearer = grant["token"].as_str().unwrap().to_owned();
    let port = server.port;
    let req_id = uuid::Uuid::new_v4().to_string();
    let rev = sha256_hex(INITIAL);

    let req_task = tokio::spawn(async move {
        reqwest::Client::new()
            .post(format!("http://127.0.0.1:{port}/api/cli/v1/command"))
            .header("Authorization", format!("Bearer {bearer}"))
            .json(&json!({
                "command": "comment",
                "file": REL,
                "key": "KEY",
                "revision": rev,
                "text": "hello",
                "requestId": req_id,
            }))
            .send()
            .await
            .unwrap()
    });

    tokio::time::timeout(Duration::from_secs(5), ws_connected.notified())
        .await
        .expect("CLI WS connected");

    // Switch Git branch at the EXACT SAME SHA while hub's cached workspace is still "main".
    git_ok(&repo, &["switch", "-c", "other-same-sha-cli"]);
    assert_eq!(git_ok(&repo, &["rev-parse", "HEAD"]), head_sha);
    release_synced.notify_one();

    let resp = req_task.await.unwrap();
    let status = resp.status();
    let body: Value = resp.json().await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "unexpected response: {body}");
    assert_eq!(body["error"]["code"], "WORKSPACE_BUSY");
    assert!(
        !saw_comment_write.load(Ordering::Acquire),
        "CLI must NOT send comment-create after same-SHA branch switch"
    );

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}

/// 15. MEDIUM #7: Transient file-lock materialise error schedules a retry without falsely
/// setting disk_changed, and reaches documentReady once the lock clears.
#[cfg(windows)]
#[tokio::test]
async fn transient_materialise_lock_retries_and_reaches_document_ready() {
    use std::os::windows::fs::OpenOptionsExt;

    const REL: &str = "localisation/russian/mat_retry_l_russian.yml";
    const ID: &str = "main:localisation/russian/mat_retry_l_russian.yml";
    const INITIAL: &str = "l_russian:\n KEY:0 \"before\"\n";
    const PROJ: &str = "l_russian:\n KEY:0 \"after_retry\"\n";

    let tmp = TempDir::new("mat-retry");
    let (repo, state, web, file) = init_repo(&tmp, REL, INITIAL);
    save_merge_base(&state, &repo, "main", REL, INITIAL);

    let proj_requested = Arc::new(Notify::new());
    let proj_requested_srv = Arc::clone(&proj_requested);
    let release_proj = Arc::new(Notify::new());
    let release_proj_srv = Arc::clone(&release_proj);

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let proj_requested = Arc::clone(&proj_requested_srv);
                let release_proj = Arc::clone(&release_proj_srv);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let (doc, text) = eaw_agent::crdt::text_document();
                        let upd = {
                            let mut txn = doc.transact_mut();
                            text.insert(&mut txn, 0, PROJ);
                            txn.encode_update_v1()
                        };
                        socket.send(ServerWsMsg::Binary(upd.into())).await.unwrap();
                        socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type":"synced","protocol":21,"version":"test","documentId":ID,
                                    "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                    "presences":[],"directory":[],
                                    "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        while let Some(Ok(frame)) = socket.recv().await {
                            if let ServerWsMsg::Text(raw) = frame {
                                let msg: Value = serde_json::from_str(&raw).unwrap();
                                if msg["type"] == "personal-projection-get" {
                                    proj_requested.notify_one();
                                    release_proj.notified().await;
                                    socket
                                        .send(ServerWsMsg::Text(
                                            json!({
                                                "type":"personal-projection","documentId":ID,
                                                "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                "revision":sha256_hex(PROJ),
                                                "textBase64":BASE64.encode(PROJ),
                                            })
                                            .to_string()
                                            .into(),
                                        ))
                                        .await
                                        .unwrap();
                                }
                            }
                        }
                    })
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
    hub.set_materialise_retry_delay(Duration::from_millis(60));
    let mut client = connect_review_ws(&server).await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"open","path":file,"textBase64":BASE64.encode(INITIAL),"crdt":"yjs-v1",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), proj_requested.notified())
        .await
        .expect("projection requested");

    // Lock the file with share_mode(FILE_SHARE_READ = 1) so reading works, while
    // open_verified_tracked_file(..., write=true) / rename fails transiently!
    let lock_handle = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&file)
        .unwrap();
    release_proj.notify_one();

    // First materialise attempt fails and sends an error notice.
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "error"
    })
    .await;

    // Release the lock -> scheduled retry succeeds and delivers documentReady!
    drop(lock_handle);
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "documentReady"
    })
    .await;
    assert!(
        fs::read_to_string(&file).unwrap().contains("after_retry"),
        "retry materialise must write projection onto disk"
    );

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}

/// 16. MEDIUM #8: When projection_rerun is set while a projection request is in flight,
/// stale projection response is NOT materialised; fresh projection is requested and applied instead.
#[tokio::test]
async fn projection_rerun_defers_stale_projection_until_fresh_response() {
    const REL: &str = "localisation/russian/defer_stale_l_russian.yml";
    const ID: &str = "main:localisation/russian/defer_stale_l_russian.yml";
    const INITIAL: &str = "l_russian:\n KEY:0 \"init\"\n";
    const STALE_V1: &str = "l_russian:\n KEY:0 \"stale_v1\"\n";
    const FRESH_V2: &str = "l_russian:\n KEY:0 \"fresh_v2\"\n";

    let tmp = TempDir::new("defer-stale-proj");
    let (repo, state, web, file) = init_repo(&tmp, REL, INITIAL);
    save_merge_base(&state, &repo, "main", REL, INITIAL);

    let proj1_in_flight = Arc::new(Notify::new());
    let proj1_in_flight_srv = Arc::clone(&proj1_in_flight);
    let release_proj1 = Arc::new(Notify::new());
    let release_proj1_srv = Arc::clone(&release_proj1);
    let proj2_seen = Arc::new(Notify::new());
    let proj2_seen_srv = Arc::clone(&proj2_seen);
    let release_proj2 = Arc::new(Notify::new());
    let release_proj2_srv = Arc::clone(&release_proj2);
    let count = Arc::new(AtomicUsize::new(0));
    let count_srv = Arc::clone(&count);

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let proj1_in_flight = Arc::clone(&proj1_in_flight_srv);
                let release_proj1 = Arc::clone(&release_proj1_srv);
                let proj2_seen = Arc::clone(&proj2_seen_srv);
                let release_proj2 = Arc::clone(&release_proj2_srv);
                let count = Arc::clone(&count_srv);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let (doc, text) = eaw_agent::crdt::text_document();
                        let upd = {
                            let mut txn = doc.transact_mut();
                            text.insert(&mut txn, 0, INITIAL);
                            txn.encode_update_v1()
                        };
                        socket.send(ServerWsMsg::Binary(upd.into())).await.unwrap();
                        socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type":"synced","protocol":21,"version":"test","documentId":ID,
                                    "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                    "presences":[],"directory":[],
                                    "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();

                        while let Some(Ok(frame)) = socket.recv().await {
                            if let ServerWsMsg::Text(raw) = frame {
                                let msg: Value = serde_json::from_str(&raw).unwrap();
                                if msg["type"] == "personal-projection-get" {
                                    let n = count.fetch_add(1, Ordering::AcqRel) + 1;
                                    if n == 1 {
                                        proj1_in_flight.notify_one();
                                        release_proj1.notified().await;
                                        // Send a REAL non-empty CRDT update changing INITIAL -> FRESH_V2
                                        // right BEFORE the stale projection response so the room sets
                                        // projection_rerun = true and updates its CRDT state before reading proj #1!
                                        let delta = {
                                            let mut txn = doc.transact_mut();
                                            let before = txn.state_vector();
                                            let len = INITIAL.encode_utf16().count() as u32;
                                            text.remove_range(&mut txn, 0, len);
                                            text.insert(&mut txn, 0, FRESH_V2);
                                            txn.encode_diff_v1(&before)
                                        };
                                        socket
                                            .send(ServerWsMsg::Binary(delta.into()))
                                            .await
                                            .unwrap();
                                        socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type":"personal-projection","documentId":ID,
                                                    "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                    "revision":sha256_hex(STALE_V1),
                                                    "textBase64":BASE64.encode(STALE_V1),
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await
                                            .unwrap();
                                    } else {
                                        proj2_seen.notify_one();
                                        release_proj2.notified().await;
                                        socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type":"personal-projection","documentId":ID,
                                                    "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                    "revision":sha256_hex(FRESH_V2),
                                                    "textBase64":BASE64.encode(FRESH_V2),
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await
                                            .unwrap();
                                    }
                                }
                            }
                        }
                    })
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
    let mut client = connect_review_ws(&server).await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"open","path":file,"textBase64":BASE64.encode(INITIAL),"crdt":"yjs-v1",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), proj1_in_flight.notified())
        .await
        .expect("proj #1 in flight");
    release_proj1.notify_one();

    // Room must defer applying STALE_V1 and immediately request proj #2!
    tokio::time::timeout(Duration::from_secs(5), proj2_seen.notified())
        .await
        .expect("proj #2 requested immediately on rerun");

    // While proj #2 is held at the barrier, disk MUST still contain INITIAL (NOT STALE_V1)!
    assert!(
        fs::read_to_string(&file).unwrap().contains("\"init\""),
        "stale projection must NOT be materialised before projection_rerun completes"
    );

    release_proj2.notify_one();
    let (local_doc, local_text) = eaw_agent::crdt::text_document();
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        if m["type"] == "documentSync" {
            let bytes = BASE64.decode(m["updateBase64"].as_str().unwrap()).unwrap();
            local_doc
                .transact_mut()
                .apply_update(eaw_agent::crdt::decode_text_update(&bytes).unwrap())
                .unwrap();
        }
        m["type"] == "documentReady"
    })
    .await;
    assert_eq!(
        local_text.get_string(&local_doc.transact()),
        FRESH_V2,
        "CRDT state must reflect the real non-empty binary update"
    );
    assert!(
        fs::read_to_string(&file).unwrap().contains("fresh_v2"),
        "fresh projection must be materialised onto disk"
    );

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}

/// 17. HIGH #1 (Round 2): If socket closes immediately after receiving the binary CRDT update
/// from receive_disk_merge (before personal-projection-set is processed), PendingProjection
/// was already recorded and recovers the chosen personal projection after reconnect.
#[tokio::test]
async fn disk_merge_preserves_pending_projection_when_socket_closes_after_binary_update() {
    const REL: &str = "localisation/russian/merge_drop_after_bin_l_russian.yml";
    const ID: &str = "main:localisation/russian/merge_drop_after_bin_l_russian.yml";
    const BASE: &str = "l_russian:\n KEY:0 \"base\"\n";
    const SHARED: &str = "l_russian:\n KEY:0 \"shared\"\n";
    const EXT: &str = "l_russian:\n KEY:0 \"external\"\n";
    const MERGED_SHARED: &str = "l_russian:\n KEY:0 \"merged_shared\"\n";
    const MERGED_PERSONAL: &str = "l_russian:\n KEY:0 \"merged_personal\"\n";

    let tmp = TempDir::new("merge-drop-bin");
    let (repo, state, web, file) = init_repo(&tmp, REL, BASE);
    save_merge_base(&state, &repo, "main", REL, BASE);
    write_bom_file(&file, EXT);

    let connections = Arc::new(AtomicUsize::new(0));
    let connections_srv = Arc::clone(&connections);
    let server_doc = Arc::new(Mutex::new({
        let (doc, text) = eaw_agent::crdt::text_document();
        {
            let mut txn = doc.transact_mut();
            text.insert(&mut txn, 0, SHARED);
        }
        (doc, text)
    }));
    let server_doc_srv = Arc::clone(&server_doc);
    let personal_state = Arc::new(Mutex::new(SHARED.to_owned()));
    let personal_state_srv = Arc::clone(&personal_state);
    let reconnected_set_seen = Arc::new(Notify::new());
    let reconnected_set_seen_srv = Arc::clone(&reconnected_set_seen);

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let connections = Arc::clone(&connections_srv);
                let server_doc = Arc::clone(&server_doc_srv);
                let personal_state = Arc::clone(&personal_state_srv);
                let reconnected_set_seen = Arc::clone(&reconnected_set_seen_srv);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let conn_no = connections.fetch_add(1, Ordering::AcqRel) + 1;
                        let init_bytes = {
                            let (doc, _) = &*server_doc.lock().unwrap();
                            doc.transact()
                                .encode_state_as_update_v1(&yrs::StateVector::default())
                        };
                        socket
                            .send(ServerWsMsg::Binary(init_bytes.into()))
                            .await
                            .unwrap();
                        socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type":"synced","protocol":21,"version":"test","documentId":ID,
                                    "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                    "presences":[],"directory":[],
                                    "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();

                        while let Some(Ok(frame)) = socket.recv().await {
                            match frame {
                                ServerWsMsg::Binary(bytes) => {
                                    let upd = eaw_agent::crdt::decode_text_update(&bytes).unwrap();
                                    {
                                        let (doc, _) = &*server_doc.lock().unwrap();
                                        doc.transact_mut().apply_update(upd).unwrap();
                                    }
                                    if conn_no == 1 {
                                        // Drop socket IMMEDIATELY after binary CRDT update, BEFORE
                                        // personal-projection-set is processed!
                                        break;
                                    }
                                }
                                ServerWsMsg::Text(raw) => {
                                    let msg: Value = serde_json::from_str(&raw).unwrap();
                                    match msg["type"].as_str() {
                                        Some("personal-projection-get") => {
                                            let content = personal_state.lock().unwrap().clone();
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"personal-projection","documentId":ID,
                                                        "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                        "revision":sha256_hex(&content),
                                                        "textBase64":BASE64.encode(&content),
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        }
                                        Some("disk-merge-check") => {
                                            let current_shared = {
                                                let (doc, text) = &*server_doc.lock().unwrap();
                                                text.get_string(&doc.transact())
                                            };
                                            let shared_patch =
                                                encode_merge_text(&current_shared, MERGED_SHARED)
                                                    .unwrap();
                                            let personal_patch =
                                                encode_merge_text(&current_shared, MERGED_PERSONAL)
                                                    .unwrap();
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"disk-merge-result",
                                                        "requestId":msg["requestId"],
                                                        "sharedHash":sha256_hex(&current_shared),
                                                        "stale":false,
                                                        "mergeRevision":"rev-drop",
                                                        "conflicts":[],
                                                        "textPatches":{
                                                            "sharedText":shared_patch,
                                                            "personalText":personal_patch,
                                                        },
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        }
                                        Some("personal-projection-set") => {
                                            let next = msg["text"].as_str().unwrap().to_owned();
                                            *personal_state.lock().unwrap() = next.clone();
                                            if conn_no >= 2 && next == MERGED_PERSONAL {
                                                reconnected_set_seen.notify_one();
                                            }
                                        }
                                        Some("sync-flush") => {
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"sync-flushed",
                                                        "requestId":msg["requestId"],
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        }
                                        _ => {}
                                    }
                                }
                                ServerWsMsg::Close(_) => break,
                                _ => {}
                            }
                        }
                    })
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
    let mut client = connect_review_ws(&server).await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"open","path":file,"textBase64":BASE64.encode(EXT),"crdt":"yjs-v1",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(8), reconnected_set_seen.notified())
        .await
        .expect("personal-projection-set recovered on reconnect after drop post-binary");

    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "documentReady"
    })
    .await;
    assert!(
        fs::read_to_string(&file)
            .unwrap()
            .contains("merged_personal"),
        "recovered personal merge result must be materialised onto disk"
    );

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}

/// 18. HIGH #2 (Round 2): If another session of the same user changes personal projection
/// from A -> C while our A -> B request disconnected, reconnect MUST NOT overwrite C with B.
#[tokio::test]
async fn pending_projection_does_not_overwrite_newer_concurrent_session_choice() {
    const REL: &str = "localisation/russian/concurrent_proj_l_russian.yml";
    const ID: &str = "main:localisation/russian/concurrent_proj_l_russian.yml";
    const PROJ_A: &str = "l_russian:\n K1:0 \"a1\"\n K2:0 \"a2\"\n";
    const SHARED: &str = "l_russian:\n K1:0 \"b1\"\n K2:0 \"c2\"\n";
    const PROJ_C: &str = "l_russian:\n K1:0 \"a1\"\n K2:0 \"c2\"\n";

    let tmp = TempDir::new("concurrent-proj");
    let (repo, state, web, file) = init_repo(&tmp, REL, PROJ_A);
    save_merge_base(&state, &repo, "main", REL, PROJ_A);

    let shared_upd = Arc::new({
        let (doc, text) = eaw_agent::crdt::text_document();
        let mut txn = doc.transact_mut();
        text.insert(&mut txn, 0, SHARED);
        txn.encode_update_v1()
    });
    let shared_upd_srv = Arc::clone(&shared_upd);
    let connections = Arc::new(AtomicUsize::new(0));
    let connections_srv = Arc::clone(&connections);
    let personal_state = Arc::new(Mutex::new(PROJ_A.to_owned()));
    let personal_state_srv = Arc::clone(&personal_state);
    let conn2_set_called = Arc::new(AtomicBool::new(false));
    let conn2_set_called_srv = Arc::clone(&conn2_set_called);

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let shared_upd = Arc::clone(&shared_upd_srv);
                let connections = Arc::clone(&connections_srv);
                let personal_state = Arc::clone(&personal_state_srv);
                let conn2_set_called = Arc::clone(&conn2_set_called_srv);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let conn_no = connections.fetch_add(1, Ordering::AcqRel) + 1;
                        socket
                            .send(ServerWsMsg::Binary((*shared_upd).clone().into()))
                            .await
                            .unwrap();
                        socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type":"synced","protocol":21,"version":"test","documentId":ID,
                                    "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                    "presences":[],"directory":[],
                                    "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        while let Some(Ok(frame)) = socket.recv().await {
                            if let ServerWsMsg::Text(raw) = frame {
                                let msg: Value = serde_json::from_str(&raw).unwrap();
                                match msg["type"].as_str() {
                                    Some("personal-projection-get") => {
                                        let content = personal_state.lock().unwrap().clone();
                                        socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type":"personal-projection","documentId":ID,
                                                    "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                    "revision":sha256_hex(&content),
                                                    "textBase64":BASE64.encode(&content),
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await
                                            .unwrap();
                                    }
                                    Some("personal-projection-set") => {
                                        if conn_no == 1 {
                                            // Drop connection #1 before applying B, AND simulate
                                            // another session setting personal projection to C!
                                            *personal_state.lock().unwrap() = PROJ_C.to_owned();
                                            break;
                                        }
                                        conn2_set_called.store(true, Ordering::Release);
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
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
    let mut client = connect_review_ws(&server).await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"open","path":file,"textBase64":BASE64.encode(PROJ_A),"crdt":"yjs-v1",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    let mut selection_rev = String::new();
    let mut k1_change_id = String::new();
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        if m["type"] == "documentVariants" {
            selection_rev = m["localSelectionRevision"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            if let Some(first) = m["localSelections"]
                .as_array()
                .and_then(|arr| arr.iter().find(|item| item["key"] == "K1"))
            {
                k1_change_id = first["id"].as_str().unwrap_or("").to_owned();
            }
        }
        m["type"] == "documentReady"
    })
    .await;
    assert!(!k1_change_id.is_empty());

    // User selects K1 -> B while connection #1 drops and another session sets C.
    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"personalFileSelectionSet","path":file,
                "revision":selection_rev,"changeId":k1_change_id,"include":1,
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    recv_json_until(&mut client, Duration::from_secs(8), |m| {
        m["type"] == "documentReady"
    })
    .await;

    assert!(
        !conn2_set_called.load(Ordering::Acquire),
        "reconnect must NOT overwrite concurrent session's C with stale pending B"
    );
    let disk_after = fs::read_to_string(&file).unwrap();
    assert!(disk_after.contains("a1") && disk_after.contains("c2"));

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}

/// 19. MEDIUM #3 (Round 2): Ticket room recovering with shared_pending emits documentReady
/// right after sync-flushed without waiting for any further updates.
#[tokio::test]
async fn ticket_room_recovery_emits_document_ready_after_sync_flushed() {
    const REL: &str = "localisation/russian/ticket_rec_l_russian.yml";
    const TICKET_ID: &str = "33333333-3333-4333-8333-333333333333";
    const ID: &str =
        "ticket-33333333-3333-4333-8333-333333333333:localisation/russian/ticket_rec_l_russian.yml";
    const INITIAL: &str = "l_russian:\n KEY:0 \"ticket_v1\"\n";
    const UPDATED: &str = "l_russian:\n KEY:0 \"ticket_v2\"\n";

    let tmp = TempDir::new("ticket-recovery");
    let (repo, state, web, file) = init_repo(&tmp, REL, INITIAL);
    let base_commit = git_ok(&repo, &["rev-parse", "HEAD"]);
    let base_commit_srv = base_commit.clone();

    let connections = Arc::new(AtomicUsize::new(0));
    let connections_srv = Arc::clone(&connections);
    let server_doc = Arc::new(Mutex::new({
        let (doc, text) = eaw_agent::crdt::text_document();
        {
            let mut txn = doc.transact_mut();
            text.insert(&mut txn, 0, INITIAL);
        }
        (doc, text)
    }));
    let server_doc_srv = Arc::clone(&server_doc);

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        )
        .route(
            "/api/tickets/{id}/snapshot",
            get(move || {
                let commit = base_commit_srv.clone();
                async move {
                    Json(json!({
                        "ticket": {
                            "id": TICKET_ID,
                            "baseBranch": "main",
                            "baseCommit": commit,
                            "files": [REL],
                        },
                        "files": [{
                            "path": REL,
                            "ticketInitialised": true,
                            "mainInitialised": true,
                            "ticketHash": sha256_hex(INITIAL),
                            "mainHash": sha256_hex(INITIAL),
                            "ticketTextBase64": BASE64.encode(INITIAL),
                            "mainTextBase64": BASE64.encode(INITIAL),
                        }],
                    }))
                }
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let connections = Arc::clone(&connections_srv);
                let server_doc = Arc::clone(&server_doc_srv);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let conn_no = connections.fetch_add(1, Ordering::AcqRel) + 1;
                        let init_bytes = {
                            let (doc, _) = &*server_doc.lock().unwrap();
                            doc.transact()
                                .encode_state_as_update_v1(&yrs::StateVector::default())
                        };
                        socket
                            .send(ServerWsMsg::Binary(init_bytes.into()))
                            .await
                            .unwrap();
                        socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type":"synced","protocol":21,"version":"test","documentId":ID,
                                    "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                    "presences":[],"directory":[],
                                    "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        while let Some(Ok(frame)) = socket.recv().await {
                            match frame {
                                ServerWsMsg::Binary(bytes) => {
                                    if conn_no == 1 {
                                        break;
                                    }
                                    let upd = eaw_agent::crdt::decode_text_update(&bytes).unwrap();
                                    let (doc, _) = &*server_doc.lock().unwrap();
                                    doc.transact_mut().apply_update(upd).unwrap();
                                }
                                ServerWsMsg::Text(raw) => {
                                    let msg: Value = serde_json::from_str(&raw).unwrap();
                                    if msg["type"] == "sync-flush" {
                                        socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type":"sync-flushed",
                                                    "requestId":msg["requestId"],
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await
                                            .unwrap();
                                    }
                                }
                                ServerWsMsg::Close(_) => break,
                                _ => {}
                            }
                        }
                    })
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
    let mut client = connect_review_ws(&server).await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"open","path":file,"ticketId":TICKET_ID,
                "textBase64":BASE64.encode(INITIAL),"crdt":"yjs-v1",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "documentReady"
    })
    .await;

    // Edit ticket -> connection #1 drops -> connection #2 recovers + sync-flushed -> documentReady!
    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"snapshot","path":file,"textBase64":BASE64.encode(UPDATED),
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    recv_json_until(&mut client, Duration::from_secs(8), |m| {
        m["type"] == "documentReady"
    })
    .await;
    assert_eq!(connections.load(Ordering::Acquire), 2);
    let server_text = {
        let (doc, text) = &*server_doc.lock().unwrap();
        text.get_string(&doc.transact())
    };
    assert_eq!(server_text, UPDATED);

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}

/// 20. MEDIUM #4 & #7 (Round 2):
/// (a) Even after all fast materialise retries are exhausted, slow backoff keeps retrying
///     and delivers documentReady once the file lock clears.
/// (b) If a newer projection request starts while an older PendingMaterialise is waiting,
///     the stale PendingMaterialise is superseded and never writes stale text.
#[cfg(windows)]
#[tokio::test]
async fn materialise_recovers_after_fast_retries_exhausted_and_cancels_stale_retry_on_newer_projection()
 {
    use std::os::windows::fs::OpenOptionsExt;

    // Part A: File locked past all 5 fast retries, then unlocked -> slow backoff succeeds!
    {
        const REL: &str = "localisation/russian/mat_backoff_l_russian.yml";
        const ID: &str = "main:localisation/russian/mat_backoff_l_russian.yml";
        const INITIAL: &str = "l_russian:\n KEY:0 \"before\"\n";
        const PROJ: &str = "l_russian:\n KEY:0 \"after_backoff\"\n";

        let tmp = TempDir::new("mat-backoff");
        let (repo, state, web, file) = init_repo(&tmp, REL, INITIAL);
        save_merge_base(&state, &repo, "main", REL, INITIAL);

        let proj_req = Arc::new(Notify::new());
        let proj_req_srv = Arc::clone(&proj_req);
        let release_proj = Arc::new(Notify::new());
        let release_proj_srv = Arc::clone(&release_proj);

        let router = Router::new()
            .route(
                "/health",
                get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
            )
            .route(
                "/api/auth/me",
                get(|| async {
                    Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
                }),
            )
            .route(
                "/",
                get(move |ws: WebSocketUpgrade| {
                    let proj_req = Arc::clone(&proj_req_srv);
                    let release_proj = Arc::clone(&release_proj_srv);
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            let (doc, text) = eaw_agent::crdt::text_document();
                            let upd = {
                                let mut txn = doc.transact_mut();
                                text.insert(&mut txn, 0, PROJ);
                                txn.encode_update_v1()
                            };
                            socket.send(ServerWsMsg::Binary(upd.into())).await.unwrap();
                            socket
                                .send(ServerWsMsg::Text(
                                    json!({
                                        "type":"synced","protocol":21,"version":"test","documentId":ID,
                                        "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                        "presences":[],"directory":[],
                                        "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                            while let Some(Ok(frame)) = socket.recv().await {
                                if let ServerWsMsg::Text(raw) = frame {
                                    let msg: Value = serde_json::from_str(&raw).unwrap();
                                    if msg["type"] == "personal-projection-get" {
                                        proj_req.notify_one();
                                        release_proj.notified().await;
                                        socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type":"personal-projection","documentId":ID,
                                                    "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                    "revision":sha256_hex(PROJ),
                                                    "textBase64":BASE64.encode(PROJ),
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await
                                            .unwrap();
                                    }
                                }
                            }
                        })
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = format!("ws://{}", listener.local_addr().unwrap());
        let upstream_task =
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
        hub.set_materialise_retry_delay(Duration::from_millis(25));
        let mut client = connect_review_ws(&server).await;

        client
            .send(ClientWsMsg::Text(
                json!({
                    "type":"open","path":file,"textBase64":BASE64.encode(INITIAL),"crdt":"yjs-v1",
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), proj_req.notified())
            .await
            .expect("projection requested");

        let lock_handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&file)
            .unwrap();
        release_proj.notify_one();

        // Wait for BOTH error #1 (attempt 0) AND error #2 (attempt 4 = MAX_MATERIALISE_RETRIES - 1),
        // proving all fast retries were exhausted while the file stayed locked!
        recv_json_until(&mut client, Duration::from_secs(5), |m| {
            m["type"] == "error"
        })
        .await;
        recv_json_until(&mut client, Duration::from_secs(5), |m| {
            m["type"] == "error"
        })
        .await;

        // Now unlock -> slow backoff retry must still recover and emit documentReady!
        drop(lock_handle);
        recv_json_until(&mut client, Duration::from_secs(5), |m| {
            m["type"] == "documentReady"
        })
        .await;
        assert!(fs::read_to_string(&file).unwrap().contains("after_backoff"));

        server.close().await;
        hub.close().await;
        upstream_task.abort();
    }

    // Part B: PendingMaterialise(A) is superseded when a newer projection B is requested.
    {
        const REL: &str = "localisation/russian/mat_supersede_l_russian.yml";
        const ID: &str = "main:localisation/russian/mat_supersede_l_russian.yml";
        const INITIAL: &str = "l_russian:\n KEY:0 \"init\"\n";
        const PROJ_A: &str = "l_russian:\n KEY:0 \"stale_A\"\n";
        const PROJ_B: &str = "l_russian:\n KEY:0 \"fresh_B\"\n";

        let tmp = TempDir::new("mat-supersede");
        let (repo, state, web, file) = init_repo(&tmp, REL, INITIAL);
        save_merge_base(&state, &repo, "main", REL, INITIAL);

        let proj1_req = Arc::new(Notify::new());
        let proj1_req_srv = Arc::clone(&proj1_req);
        let release_proj1 = Arc::new(Notify::new());
        let release_proj1_srv = Arc::clone(&release_proj1);
        let trigger_update_b = Arc::new(Notify::new());
        let trigger_update_b_srv = Arc::clone(&trigger_update_b);
        let proj2_in_flight = Arc::new(Notify::new());
        let proj2_in_flight_srv = Arc::clone(&proj2_in_flight);
        let release_proj2 = Arc::new(Notify::new());
        let release_proj2_srv = Arc::clone(&release_proj2);
        let count = Arc::new(AtomicUsize::new(0));
        let count_srv = Arc::clone(&count);

        let router = Router::new()
            .route(
                "/health",
                get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
            )
            .route(
                "/api/auth/me",
                get(|| async {
                    Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
                }),
            )
            .route(
                "/",
                get(move |ws: WebSocketUpgrade| {
                    let proj1_req = Arc::clone(&proj1_req_srv);
                    let release_proj1 = Arc::clone(&release_proj1_srv);
                    let trigger_update_b = Arc::clone(&trigger_update_b_srv);
                    let proj2_in_flight = Arc::clone(&proj2_in_flight_srv);
                    let release_proj2 = Arc::clone(&release_proj2_srv);
                    let count = Arc::clone(&count_srv);
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            let (doc, text) = eaw_agent::crdt::text_document();
                            let upd = {
                                let mut txn = doc.transact_mut();
                                text.insert(&mut txn, 0, INITIAL);
                                txn.encode_update_v1()
                            };
                            socket.send(ServerWsMsg::Binary(upd.into())).await.unwrap();
                            socket
                                .send(ServerWsMsg::Text(
                                    json!({
                                        "type":"synced","protocol":21,"version":"test","documentId":ID,
                                        "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                        "presences":[],"directory":[],
                                        "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                            loop {
                                tokio::select! {
                                    _ = trigger_update_b.notified() => {
                                        let delta = {
                                            let mut txn = doc.transact_mut();
                                            let before = txn.state_vector();
                                            let len = INITIAL.encode_utf16().count() as u32;
                                            text.remove_range(&mut txn, 0, len);
                                            text.insert(&mut txn, 0, PROJ_B);
                                            txn.encode_diff_v1(&before)
                                        };
                                        let _ = socket.send(ServerWsMsg::Binary(delta.into())).await;
                                    }
                                    frame = socket.recv() => {
                                        let Some(Ok(ServerWsMsg::Text(raw))) = frame else { break; };
                                        let msg: Value = serde_json::from_str(&raw).unwrap();
                                        if msg["type"] == "personal-projection-get" {
                                            let n = count.fetch_add(1, Ordering::AcqRel) + 1;
                                            if n == 1 {
                                                proj1_req.notify_one();
                                                release_proj1.notified().await;
                                                socket.send(ServerWsMsg::Text(json!({
                                                    "type":"personal-projection","documentId":ID,
                                                    "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                    "revision":sha256_hex(PROJ_A),
                                                    "textBase64":BASE64.encode(PROJ_A),
                                                }).to_string().into())).await.unwrap();
                                            } else {
                                                proj2_in_flight.notify_one();
                                                release_proj2.notified().await;
                                                socket.send(ServerWsMsg::Text(json!({
                                                    "type":"personal-projection","documentId":ID,
                                                    "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                    "revision":sha256_hex(PROJ_B),
                                                    "textBase64":BASE64.encode(PROJ_B),
                                                }).to_string().into())).await.unwrap();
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
        let upstream = format!("ws://{}", listener.local_addr().unwrap());
        let upstream_task =
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
        hub.set_materialise_retry_delay(Duration::from_millis(80));
        let mut client = connect_review_ws(&server).await;

        client
            .send(ClientWsMsg::Text(
                json!({
                    "type":"open","path":file,"textBase64":BASE64.encode(INITIAL),"crdt":"yjs-v1",
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), proj1_req.notified())
            .await
            .expect("proj1 requested");

        // Lock file so PROJ_A fails materialise and schedules PendingMaterialise(A).
        let lock_handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&file)
            .unwrap();
        release_proj1.notify_one();
        recv_json_until(&mut client, Duration::from_secs(5), |m| {
            m["type"] == "error"
        })
        .await;

        // Immediately trigger newer binary update B so room requests PROJ_B, then unlock file!
        trigger_update_b.notify_one();
        tokio::time::timeout(Duration::from_secs(5), proj2_in_flight.notified())
            .await
            .expect("proj2 in flight");
        drop(lock_handle);

        // Wait past the old 80ms retry timer while PROJ_B is still held -> stale PROJ_A MUST NOT be written!
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            fs::read_to_string(&file).unwrap().contains("\"init\""),
            "stale PendingMaterialise(A) must NOT overwrite disk while PROJ_B is in flight"
        );

        release_proj2.notify_one();
        recv_json_until(&mut client, Duration::from_secs(5), |m| {
            m["type"] == "documentReady"
        })
        .await;
        assert!(fs::read_to_string(&file).unwrap().contains("fresh_B"));

        server.close().await;
        hub.close().await;
        upstream_task.abort();
    }
}

/// 21. MEDIUM #5 (Round 2): Transient disk.read() error on disk-merge-check timeout
/// arms an independent retry timer and resumes with preserved choices once readable.
#[cfg(windows)]
#[tokio::test]
async fn disk_merge_timeout_with_transient_read_error_keeps_retrying() {
    use std::os::windows::fs::OpenOptionsExt;

    const REL: &str = "localisation/russian/merge_read_err_l_russian.yml";
    const ID: &str = "main:localisation/russian/merge_read_err_l_russian.yml";
    const BASE: &str = "l_russian:\n k1:0 \"b1\"\n k2:0 \"b2\"\n";
    const SHARED: &str = "l_russian:\n k1:0 \"s1\"\n k2:0 \"s2\"\n";
    const EXT: &str = "l_russian:\n k1:0 \"e1\"\n k2:0 \"e2\"\n";

    let tmp = TempDir::new("merge-read-err");
    let (repo, state, web, file) = init_repo(&tmp, REL, BASE);
    save_merge_base(&state, &repo, "main", REL, BASE);
    write_bom_file(&file, EXT);

    let first_choice_seen = Arc::new(Notify::new());
    let first_choice_seen_srv = Arc::clone(&first_choice_seen);
    let post_choice_count = Arc::new(AtomicUsize::new(0));
    let post_choice_count_srv = Arc::clone(&post_choice_count);

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let first_choice_seen = Arc::clone(&first_choice_seen_srv);
                let post_choice_count = Arc::clone(&post_choice_count_srv);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let (doc, text) = eaw_agent::crdt::text_document();
                        let upd = {
                            let mut txn = doc.transact_mut();
                            text.insert(&mut txn, 0, SHARED);
                            txn.encode_update_v1()
                        };
                        socket.send(ServerWsMsg::Binary(upd.into())).await.unwrap();
                        socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type":"synced","protocol":21,"version":"test","documentId":ID,
                                    "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                    "presences":[],"directory":[],
                                    "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        while let Some(Ok(frame)) = socket.recv().await {
                            if let ServerWsMsg::Text(raw) = frame {
                                let msg: Value = serde_json::from_str(&raw).unwrap();
                                match msg["type"].as_str() {
                                    Some("personal-projection-get") => {
                                        socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type":"personal-projection","documentId":ID,
                                                    "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                    "revision":sha256_hex(SHARED),
                                                    "textBase64":BASE64.encode(SHARED),
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await
                                            .unwrap();
                                    }
                                    Some("disk-merge-check") => {
                                        let res = msg["resolutions"]
                                            .as_object()
                                            .cloned()
                                            .unwrap_or_default();
                                        let req_id =
                                            msg["requestId"].as_str().unwrap().to_owned();
                                        if !res.contains_key("k1") {
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"disk-merge-result",
                                                        "requestId":req_id,
                                                        "sharedHash":sha256_hex(SHARED),
                                                        "stale":false,
                                                        "mergeRevision":"rev-r",
                                                        "conflicts":[
                                                            {"key":"k1","label":"k1","conflictId":"cid-1"},
                                                            {"key":"k2","label":"k2","conflictId":"cid-2"},
                                                        ],
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        } else {
                                            let n =
                                                post_choice_count.fetch_add(1, Ordering::AcqRel)
                                                    + 1;
                                            if n == 1 {
                                                first_choice_seen.notify_one();
                                                continue;
                                            }
                                            assert_eq!(res.get("k1"), Some(&json!("external")));
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"disk-merge-result",
                                                        "requestId":req_id,
                                                        "sharedHash":sha256_hex(SHARED),
                                                        "stale":false,
                                                        "mergeRevision":"rev-r",
                                                        "conflicts":[
                                                            {"key":"k2","label":"k2","conflictId":"cid-2"},
                                                        ],
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        }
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
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
    hub.set_disk_merge_timeout(Duration::from_millis(80));
    let mut client = connect_review_ws(&server).await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"open","path":file,"textBase64":BASE64.encode(EXT),"crdt":"yjs-v1",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "externalConflict" && m["key"] == "k2"
    })
    .await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"externalConflictResolve","path":file,"source":"disk",
                "key":"k1","conflictId":"cid-1","choice":"external",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), first_choice_seen.notified())
        .await
        .expect("post-choice disk-merge-check received");

    // Lock file exclusively (share_mode = 0) so disk.read() fails on the first timeout retry!
    let exclusive_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&file)
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    drop(exclusive_lock);

    // Independent retry timer must fire after unlock, re-send k1 choice, and deliver remaining k2!
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "externalConflict" && m["key"] == "k2"
    })
    .await;
    assert_eq!(post_choice_count.load(Ordering::Acquire), 2);

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}

/// 22. MEDIUM #6 (Round 2): Transient Git error during recovery triggers controlled reconnect
/// instead of silently leaving shared_pending stuck with no timer.
#[tokio::test]
async fn transient_git_error_during_recovery_reconnects_and_completes() {
    const REL: &str = "localisation/russian/git_err_rec_l_russian.yml";
    const ID: &str = "main:localisation/russian/git_err_rec_l_russian.yml";
    const INITIAL: &str = "l_russian:\n KEY:0 \"g1\"\n";
    const UPDATED: &str = "l_russian:\n KEY:0 \"g2\"\n";

    let tmp = TempDir::new("git-err-rec");
    let (repo, state, web, file) = init_repo(&tmp, REL, INITIAL);
    let head_sha = git_ok(&repo, &["rev-parse", "HEAD"]);
    let head_sha_srv = head_sha.clone();

    let connections = Arc::new(AtomicUsize::new(0));
    let connections_srv = Arc::clone(&connections);
    let server_doc = Arc::new(Mutex::new({
        let (doc, text) = eaw_agent::crdt::text_document();
        {
            let mut txn = doc.transact_mut();
            text.insert(&mut txn, 0, INITIAL);
        }
        (doc, text)
    }));
    let server_doc_srv = Arc::clone(&server_doc);
    let conn2_checking = Arc::new(Notify::new());
    let conn2_checking_srv = Arc::clone(&conn2_checking);
    let release_conn2_current = Arc::new(Notify::new());
    let release_conn2_current_srv = Arc::clone(&release_conn2_current);
    let conn3_connected = Arc::new(Notify::new());
    let conn3_connected_srv = Arc::clone(&conn3_connected);
    let release_conn3_synced = Arc::new(Notify::new());
    let release_conn3_synced_srv = Arc::clone(&release_conn3_synced);

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let connections = Arc::clone(&connections_srv);
                let server_doc = Arc::clone(&server_doc_srv);
                let conn2_checking = Arc::clone(&conn2_checking_srv);
                let release_conn2_current = Arc::clone(&release_conn2_current_srv);
                let conn3_connected = Arc::clone(&conn3_connected_srv);
                let release_conn3_synced = Arc::clone(&release_conn3_synced_srv);
                let head_sha = head_sha_srv.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let conn_no = connections.fetch_add(1, Ordering::AcqRel) + 1;
                        if conn_no == 3 {
                            conn3_connected.notify_one();
                            release_conn3_synced.notified().await;
                        }
                        let init_bytes = {
                            let (doc, _) = &*server_doc.lock().unwrap();
                            doc.transact()
                                .encode_state_as_update_v1(&yrs::StateVector::default())
                        };
                        socket
                            .send(ServerWsMsg::Binary(init_bytes.into()))
                            .await
                            .unwrap();
                        let status = if conn_no == 2 { "checking" } else { "current" };
                        socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type":"synced","protocol":21,"version":"test","documentId":ID,
                                    "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                    "presences":[],"directory":[],
                                    "git":{"status":status,"branch":"main","remoteHead":head_sha,"checkedAt":1},
                                    "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        if conn_no == 2 {
                            conn2_checking.notify_one();
                            release_conn2_current.notified().await;
                            socket
                                .send(ServerWsMsg::Text(
                                    json!({
                                        "type":"git-status","status":"current","branch":"main","remoteHead":head_sha,
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                        }
                        while let Some(Ok(frame)) = socket.recv().await {
                            match frame {
                                ServerWsMsg::Binary(bytes) => {
                                    if conn_no == 1 {
                                        break;
                                    }
                                    let upd = eaw_agent::crdt::decode_text_update(&bytes).unwrap();
                                    let (doc, _) = &*server_doc.lock().unwrap();
                                    doc.transact_mut().apply_update(upd).unwrap();
                                }
                                ServerWsMsg::Text(raw) => {
                                    let msg: Value = serde_json::from_str(&raw).unwrap();
                                    match msg["type"].as_str() {
                                        Some("personal-projection-get") => {
                                            let content = {
                                                let (doc, text) = &*server_doc.lock().unwrap();
                                                text.get_string(&doc.transact())
                                            };
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"personal-projection","documentId":ID,
                                                        "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                        "revision":sha256_hex(&content),
                                                        "textBase64":BASE64.encode(&content),
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        }
                                        Some("sync-flush") => {
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"sync-flushed",
                                                        "requestId":msg["requestId"],
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        }
                                        _ => {}
                                    }
                                }
                                ServerWsMsg::Close(_) => break,
                                _ => {}
                            }
                        }
                    })
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
    let mut client = connect_review_ws(&server).await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"open","path":file,"textBase64":BASE64.encode(INITIAL),"crdt":"yjs-v1",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "documentReady"
    })
    .await;

    // Trigger edit -> conn #1 drops -> conn #2 enters checking.
    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"snapshot","path":file,"textBase64":BASE64.encode(UPDATED),
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), conn2_checking.notified())
        .await
        .expect("conn #2 checking");

    // Break .git/HEAD temporarily so repository_snapshot() returns Err on conn #2!
    let git_head = repo.join(".git").join("HEAD");
    let git_head_bak = repo.join(".git").join("HEAD.bak");
    fs::rename(&git_head, &git_head_bak).unwrap();
    release_conn2_current.notify_one();

    // Room must reconnect automatically (conn #3) instead of hanging!
    tokio::time::timeout(Duration::from_secs(5), conn3_connected.notified())
        .await
        .expect("transient Git error triggered reconnect to conn #3");
    fs::rename(&git_head_bak, &git_head).unwrap();
    release_conn3_synced.notify_one();

    recv_json_until(&mut client, Duration::from_secs(8), |m| {
        m["type"] == "documentReady"
    })
    .await;
    assert!(fs::read_to_string(&file).unwrap().contains("\"g2\""));

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}

/// 23. LOW #8 (Round 2): Continuous stream of reruns hits MAX_PROJECTION_DEFERRALS (5)
/// and still materialises the 6th response instead of starving indefinitely.
#[tokio::test]
async fn projection_rerun_cap_prevents_starvation_under_continuous_updates() {
    const REL: &str = "localisation/russian/defer_cap_l_russian.yml";
    const ID: &str = "main:localisation/russian/defer_cap_l_russian.yml";
    const INITIAL: &str = "l_russian:\n KEY:0 \"v0\"\n";

    let tmp = TempDir::new("defer-cap");
    let (repo, state, web, file) = init_repo(&tmp, REL, INITIAL);
    save_merge_base(&state, &repo, "main", REL, INITIAL);

    let requests = Arc::new(AtomicUsize::new(0));
    let requests_srv = Arc::clone(&requests);
    let release_seventh = Arc::new(Notify::new());
    let release_seventh_srv = Arc::clone(&release_seventh);

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let requests = Arc::clone(&requests_srv);
                let release_seventh = Arc::clone(&release_seventh_srv);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let (doc, text) = eaw_agent::crdt::text_document();
                        let upd = {
                            let mut txn = doc.transact_mut();
                            text.insert(&mut txn, 0, INITIAL);
                            txn.encode_update_v1()
                        };
                        socket.send(ServerWsMsg::Binary(upd.into())).await.unwrap();
                        socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type":"synced","protocol":21,"version":"test","documentId":ID,
                                    "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                    "presences":[],"directory":[],
                                    "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        while let Some(Ok(frame)) = socket.recv().await {
                            if let ServerWsMsg::Text(raw) = frame {
                                let msg: Value = serde_json::from_str(&raw).unwrap();
                                if msg["type"] == "personal-projection-get" {
                                    let n = requests.fetch_add(1, Ordering::AcqRel) + 1;
                                    if n >= 7 {
                                        // Hold the 7th response at a barrier until the test
                                        // confirms v6 was materialised strictly via the deferral cap!
                                        release_seventh.notified().await;
                                    }
                                    let next_text = format!("l_russian:\n KEY:0 \"v{n}\"\n");
                                    if n <= 6 {
                                        // Send a real non-empty binary update right before each of the
                                        // first 6 responses so projection_rerun is set on every single one.
                                        let delta = {
                                            let mut txn = doc.transact_mut();
                                            let before = txn.state_vector();
                                            let cur_len =
                                                text.get_string(&txn).encode_utf16().count() as u32;
                                            text.remove_range(&mut txn, 0, cur_len);
                                            text.insert(&mut txn, 0, &next_text);
                                            txn.encode_diff_v1(&before)
                                        };
                                        socket
                                            .send(ServerWsMsg::Binary(delta.into()))
                                            .await
                                            .unwrap();
                                    }
                                    socket
                                        .send(ServerWsMsg::Text(
                                            json!({
                                                "type":"personal-projection","documentId":ID,
                                                "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                "revision":sha256_hex(&next_text),
                                                "textBase64":BASE64.encode(&next_text),
                                            })
                                            .to_string()
                                            .into(),
                                        ))
                                        .await
                                        .unwrap();
                                }
                            }
                        }
                    })
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
    let mut client = connect_review_ws(&server).await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"open","path":file,"textBase64":BASE64.encode(INITIAL),"crdt":"yjs-v1",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    // After 5 deferrals, the 6th response MUST be applied and emit documentReady WHILE
    // the 7th response is still blocked at the barrier!
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "documentReady"
    })
    .await;
    let content = fs::read_to_string(&file).unwrap();
    assert!(
        content.contains("\"v6\""),
        "6th response must be materialised strictly via MAX_PROJECTION_DEFERRALS=5 before 7th arrives, got {content:?}"
    );
    release_seventh.notify_one();

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}

/// 24. HIGH #1 (Round 3): Transient disk-read failure during reconnect verification
/// preserves PendingProjection instead of dropping the user's choice.
#[cfg(windows)]
#[tokio::test]
async fn pending_projection_survives_transient_disk_read_lock_on_reconnect() {
    use std::os::windows::fs::OpenOptionsExt;

    const REL: &str = "localisation/russian/proj_read_lock_l_russian.yml";
    const ID: &str = "main:localisation/russian/proj_read_lock_l_russian.yml";
    const GIT: &str = "l_russian:\n K1:0 \"git1\"\n K2:0 \"git2\"\n";
    const SHARED: &str = "l_russian:\n K1:0 \"shared1\"\n K2:0 \"shared2\"\n";

    let tmp = TempDir::new("proj-read-lock");
    let (repo, state, web, file) = init_repo(&tmp, REL, GIT);
    save_merge_base(&state, &repo, "main", REL, GIT);

    let shared_upd = Arc::new({
        let (doc, text) = eaw_agent::crdt::text_document();
        let mut txn = doc.transact_mut();
        text.insert(&mut txn, 0, SHARED);
        txn.encode_update_v1()
    });
    let shared_upd_srv = Arc::clone(&shared_upd);
    let connections = Arc::new(AtomicUsize::new(0));
    let connections_srv = Arc::clone(&connections);
    let personal_state = Arc::new(Mutex::new(GIT.to_owned()));
    let personal_state_srv = Arc::clone(&personal_state);
    let conn2_proj_req = Arc::new(Notify::new());
    let conn2_proj_req_srv = Arc::clone(&conn2_proj_req);
    let release_conn2_proj = Arc::new(Notify::new());
    let release_conn2_proj_srv = Arc::clone(&release_conn2_proj);
    let conn3_connected = Arc::new(Notify::new());
    let conn3_connected_srv = Arc::clone(&conn3_connected);
    let release_conn3 = Arc::new(Notify::new());
    let release_conn3_srv = Arc::clone(&release_conn3);

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let shared_upd = Arc::clone(&shared_upd_srv);
                let connections = Arc::clone(&connections_srv);
                let personal_state = Arc::clone(&personal_state_srv);
                let conn2_proj_req = Arc::clone(&conn2_proj_req_srv);
                let release_conn2_proj = Arc::clone(&release_conn2_proj_srv);
                let conn3_connected = Arc::clone(&conn3_connected_srv);
                let release_conn3 = Arc::clone(&release_conn3_srv);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let conn_no = connections.fetch_add(1, Ordering::AcqRel) + 1;
                        if conn_no == 3 {
                            conn3_connected.notify_one();
                            release_conn3.notified().await;
                        }
                        socket
                            .send(ServerWsMsg::Binary((*shared_upd).clone().into()))
                            .await
                            .unwrap();
                        socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type":"synced","protocol":21,"version":"test","documentId":ID,
                                    "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                    "presences":[],"directory":[],
                                    "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        while let Some(Ok(frame)) = socket.recv().await {
                            if let ServerWsMsg::Text(raw) = frame {
                                let msg: Value = serde_json::from_str(&raw).unwrap();
                                match msg["type"].as_str() {
                                    Some("personal-projection-get") => {
                                        if conn_no == 2 {
                                            conn2_proj_req.notify_one();
                                            release_conn2_proj.notified().await;
                                        }
                                        let content = personal_state.lock().unwrap().clone();
                                        socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type":"personal-projection","documentId":ID,
                                                    "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                    "revision":sha256_hex(&content),
                                                    "textBase64":BASE64.encode(&content),
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await
                                            .unwrap();
                                    }
                                    Some("personal-projection-set") => {
                                        if conn_no == 1 {
                                            break;
                                        }
                                        *personal_state.lock().unwrap() =
                                            msg["text"].as_str().unwrap().to_owned();
                                    }
                                    Some("sync-flush") => {
                                        socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type":"sync-flushed","requestId":msg["requestId"],
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await
                                            .unwrap();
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
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
    let mut client = connect_review_ws(&server).await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"open","path":file,"textBase64":BASE64.encode(GIT),"crdt":"yjs-v1",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    let mut selection_rev = String::new();
    let mut k1_id = String::new();
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        if m["type"] == "documentVariants" {
            selection_rev = m["localSelectionRevision"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            if let Some(first) = m["localSelections"]
                .as_array()
                .and_then(|arr| arr.iter().find(|item| item["key"] == "K1"))
            {
                k1_id = first["id"].as_str().unwrap_or("").to_owned();
            }
        }
        m["type"] == "documentReady"
    })
    .await;

    // Trigger personalFileSelectionSet -> conn #1 drops -> conn #2 requests projection.
    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"personalFileSelectionSet","path":file,
                "revision":selection_rev,"changeId":k1_id,"include":1,
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), conn2_proj_req.notified())
        .await
        .expect("conn #2 projection requested");

    // Hold exclusive share_mode(0) lock so disk.read() fails during conn #2 verification!
    let exclusive_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&file)
        .unwrap();
    release_conn2_proj.notify_one();

    // Room must preserve PendingProjection and reconnect as conn #3!
    tokio::time::timeout(Duration::from_secs(5), conn3_connected.notified())
        .await
        .expect("conn #3 reconnected after transient disk read error");
    drop(exclusive_lock);
    release_conn3.notify_one();

    recv_json_until(&mut client, Duration::from_secs(8), |m| {
        m["type"] == "documentReady"
    })
    .await;
    assert!(
        fs::read_to_string(&file).unwrap().contains("shared1"),
        "PendingProjection must survive transient disk-read lock and apply on conn #3"
    );

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}

/// 25. MEDIUM #2 (Round 3): A watcher event arriving while the target file is transiently
/// unreadable (share_mode = 0) MUST NOT cancel PendingMaterialise.
#[cfg(windows)]
#[tokio::test]
async fn watcher_transient_read_error_does_not_cancel_pending_materialise() {
    use std::os::windows::fs::OpenOptionsExt;

    const REL: &str = "localisation/russian/watch_lock_mat_l_russian.yml";
    const ID: &str = "main:localisation/russian/watch_lock_mat_l_russian.yml";
    const INITIAL: &str = "l_russian:\n KEY:0 \"before\"\n";
    const PROJ: &str = "l_russian:\n KEY:0 \"after_watch\"\n";

    let tmp = TempDir::new("watch-lock-mat");
    let (repo, state, web, file) = init_repo(&tmp, REL, INITIAL);
    save_merge_base(&state, &repo, "main", REL, INITIAL);

    let proj_req = Arc::new(Notify::new());
    let proj_req_srv = Arc::clone(&proj_req);
    let release_proj = Arc::new(Notify::new());
    let release_proj_srv = Arc::clone(&release_proj);

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let proj_req = Arc::clone(&proj_req_srv);
                let release_proj = Arc::clone(&release_proj_srv);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let (doc, text) = eaw_agent::crdt::text_document();
                        let upd = {
                            let mut txn = doc.transact_mut();
                            text.insert(&mut txn, 0, PROJ);
                            txn.encode_update_v1()
                        };
                        socket.send(ServerWsMsg::Binary(upd.into())).await.unwrap();
                        socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type":"synced","protocol":21,"version":"test","documentId":ID,
                                    "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                    "presences":[],"directory":[],
                                    "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        while let Some(Ok(frame)) = socket.recv().await {
                            if let ServerWsMsg::Text(raw) = frame {
                                let msg: Value = serde_json::from_str(&raw).unwrap();
                                if msg["type"] == "personal-projection-get" {
                                    proj_req.notify_one();
                                    release_proj.notified().await;
                                    socket
                                        .send(ServerWsMsg::Text(
                                            json!({
                                                "type":"personal-projection","documentId":ID,
                                                "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                "revision":sha256_hex(PROJ),
                                                "textBase64":BASE64.encode(PROJ),
                                            })
                                            .to_string()
                                            .into(),
                                        ))
                                        .await
                                        .unwrap();
                                }
                            }
                        }
                    })
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
    hub.set_materialise_retry_delay(Duration::from_millis(60));
    let mut client = connect_review_ws(&server).await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"open","path":file,"textBase64":BASE64.encode(INITIAL),"crdt":"yjs-v1",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), proj_req.notified())
        .await
        .expect("projection requested");

    // Lock with share_mode(1) so initial materialise fails and creates PendingMaterialise.
    let read_lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&file)
        .unwrap();
    release_proj.notify_one();
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "error"
    })
    .await;

    // Upgrade to exclusive share_mode(0) and touch a sibling file in the watched directory
    // so notify fires check_disk() while disk.read() returns Err!
    drop(read_lock);
    let exclusive_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&file)
        .unwrap();
    let sibling = file.parent().unwrap().join("sibling_trigger.tmp");
    fs::write(&sibling, "ping").unwrap();
    let _ = fs::remove_file(&sibling);
    // Let debounce (100ms) fire check_disk() while exclusive_lock is still held.
    tokio::time::sleep(Duration::from_millis(160)).await;
    drop(exclusive_lock);

    // PendingMaterialise must still be alive, retry, write PROJ, and emit documentReady!
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "documentReady"
    })
    .await;
    assert!(fs::read_to_string(&file).unwrap().contains("after_watch"));

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}

/// 26. MEDIUM #3 (Round 3): Brief external branch flip between AgentHub ticks during recovery
/// triggers reconnect instead of leaving shared_pending idle without a flush.
#[tokio::test]
async fn brief_external_branch_flip_during_recovery_reconnects_and_finishes() {
    const REL: &str = "localisation/russian/brief_flip_l_russian.yml";
    const ID: &str = "main:localisation/russian/brief_flip_l_russian.yml";
    const INITIAL: &str = "l_russian:\n KEY:0 \"f1\"\n";
    const UPDATED: &str = "l_russian:\n KEY:0 \"f2\"\n";

    let tmp = TempDir::new("brief-flip");
    let (repo, state, web, file) = init_repo(&tmp, REL, INITIAL);
    let head_sha = git_ok(&repo, &["rev-parse", "HEAD"]);
    let head_sha_srv = head_sha.clone();

    let connections = Arc::new(AtomicUsize::new(0));
    let connections_srv = Arc::clone(&connections);
    let server_doc = Arc::new(Mutex::new({
        let (doc, text) = eaw_agent::crdt::text_document();
        {
            let mut txn = doc.transact_mut();
            text.insert(&mut txn, 0, INITIAL);
        }
        (doc, text)
    }));
    let server_doc_srv = Arc::clone(&server_doc);
    let conn2_checking = Arc::new(Notify::new());
    let conn2_checking_srv = Arc::clone(&conn2_checking);
    let release_conn2_current = Arc::new(Notify::new());
    let release_conn2_current_srv = Arc::clone(&release_conn2_current);
    let conn3_connected = Arc::new(Notify::new());
    let conn3_connected_srv = Arc::clone(&conn3_connected);
    let release_conn3 = Arc::new(Notify::new());
    let release_conn3_srv = Arc::clone(&release_conn3);

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let connections = Arc::clone(&connections_srv);
                let server_doc = Arc::clone(&server_doc_srv);
                let conn2_checking = Arc::clone(&conn2_checking_srv);
                let release_conn2_current = Arc::clone(&release_conn2_current_srv);
                let conn3_connected = Arc::clone(&conn3_connected_srv);
                let release_conn3 = Arc::clone(&release_conn3_srv);
                let head_sha = head_sha_srv.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let conn_no = connections.fetch_add(1, Ordering::AcqRel) + 1;
                        if conn_no == 3 {
                            conn3_connected.notify_one();
                            release_conn3.notified().await;
                        }
                        let init_bytes = {
                            let (doc, _) = &*server_doc.lock().unwrap();
                            doc.transact()
                                .encode_state_as_update_v1(&yrs::StateVector::default())
                        };
                        socket
                            .send(ServerWsMsg::Binary(init_bytes.into()))
                            .await
                            .unwrap();
                        let status = if conn_no == 2 { "checking" } else { "current" };
                        socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type":"synced","protocol":21,"version":"test","documentId":ID,
                                    "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                    "presences":[],"directory":[],
                                    "git":{"status":status,"branch":"main","remoteHead":head_sha,"checkedAt":1},
                                    "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        if conn_no == 2 {
                            conn2_checking.notify_one();
                            release_conn2_current.notified().await;
                            socket
                                .send(ServerWsMsg::Text(
                                    json!({
                                        "type":"git-status","status":"current","branch":"main","remoteHead":head_sha,
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                        }
                        while let Some(Ok(frame)) = socket.recv().await {
                            match frame {
                                ServerWsMsg::Binary(bytes) => {
                                    if conn_no == 1 {
                                        break;
                                    }
                                    let upd = eaw_agent::crdt::decode_text_update(&bytes).unwrap();
                                    let (doc, _) = &*server_doc.lock().unwrap();
                                    doc.transact_mut().apply_update(upd).unwrap();
                                }
                                ServerWsMsg::Text(raw) => {
                                    let msg: Value = serde_json::from_str(&raw).unwrap();
                                    match msg["type"].as_str() {
                                        Some("personal-projection-get") => {
                                            let content = {
                                                let (doc, text) = &*server_doc.lock().unwrap();
                                                text.get_string(&doc.transact())
                                            };
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"personal-projection","documentId":ID,
                                                        "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                        "revision":sha256_hex(&content),
                                                        "textBase64":BASE64.encode(&content),
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        }
                                        Some("sync-flush") => {
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"sync-flushed",
                                                        "requestId":msg["requestId"],
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        }
                                        _ => {}
                                    }
                                }
                                ServerWsMsg::Close(_) => break,
                                _ => {}
                            }
                        }
                    })
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
    let mut client = connect_review_ws(&server).await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"open","path":file,"textBase64":BASE64.encode(INITIAL),"crdt":"yjs-v1",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "documentReady"
    })
    .await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"snapshot","path":file,"textBase64":BASE64.encode(UPDATED),
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), conn2_checking.notified())
        .await
        .expect("conn #2 checking");

    // Flip to a temporary branch at the same SHA (without AgentHub noticing) during conn #2.
    git_ok(&repo, &["switch", "-c", "temp-flip"]);
    release_conn2_current.notify_one();

    // CheckoutMatch::Changed must reconnect to conn #3 instead of leaving shared_pending stuck!
    tokio::time::timeout(Duration::from_secs(5), conn3_connected.notified())
        .await
        .expect("brief external branch flip triggered reconnect to conn #3");
    git_ok(&repo, &["switch", "main"]);
    release_conn3.notify_one();

    recv_json_until(&mut client, Duration::from_secs(8), |m| {
        m["type"] == "documentReady"
    })
    .await;
    assert!(fs::read_to_string(&file).unwrap().contains("\"f2\""));

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}

/// 27. MEDIUM #4 (Round 3): In git_mode == true with personal != git_base, PendingProjection
/// uses actual server self.personal (not git_base) for expected_personal during reconnect recovery.
#[tokio::test]
async fn git_mode_disk_merge_uses_server_personal_for_expected_personal() {
    const REL: &str = "localisation/russian/git_mode_exp_l_russian.yml";
    const ID: &str = "main:localisation/russian/git_mode_exp_l_russian.yml";
    const GIT_BASE: &str = "l_russian:\n KEY:0 \"git_base\"\n";
    const SERVER_PERSONAL: &str = "l_russian:\n KEY:0 \"server_personal_diff\"\n";
    const EXT: &str = "l_russian:\n KEY:0 \"external_in_git_mode\"\n";
    const MERGED_PERSONAL: &str = "l_russian:\n KEY:0 \"merged_from_git_mode\"\n";

    let tmp = TempDir::new("git-mode-expected");
    let (repo, state, web, file) = init_repo(&tmp, REL, GIT_BASE);
    save_merge_base(&state, &repo, "main", REL, GIT_BASE);

    let connections = Arc::new(AtomicUsize::new(0));
    let connections_srv = Arc::clone(&connections);
    let server_doc = Arc::new(Mutex::new({
        let (doc, text) = eaw_agent::crdt::text_document();
        {
            let mut txn = doc.transact_mut();
            text.insert(&mut txn, 0, SERVER_PERSONAL);
        }
        (doc, text)
    }));
    let server_doc_srv = Arc::clone(&server_doc);
    let personal_state = Arc::new(Mutex::new(SERVER_PERSONAL.to_owned()));
    let personal_state_srv = Arc::clone(&personal_state);
    let reconnected_set_seen = Arc::new(Notify::new());
    let reconnected_set_seen_srv = Arc::clone(&reconnected_set_seen);

    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester","displayName":"Tester","roles":["translator"]}}))
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let connections = Arc::clone(&connections_srv);
                let server_doc = Arc::clone(&server_doc_srv);
                let personal_state = Arc::clone(&personal_state_srv);
                let reconnected_set_seen = Arc::clone(&reconnected_set_seen_srv);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let conn_no = connections.fetch_add(1, Ordering::AcqRel) + 1;
                        let init_bytes = {
                            let (doc, _) = &*server_doc.lock().unwrap();
                            doc.transact()
                                .encode_state_as_update_v1(&yrs::StateVector::default())
                        };
                        socket
                            .send(ServerWsMsg::Binary(init_bytes.into()))
                            .await
                            .unwrap();
                        socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type":"synced","protocol":21,"version":"test","documentId":ID,
                                    "canSeed":false,"reservations":[],"commentThreads":[],"suggestions":[],
                                    "presences":[],"directory":[],
                                    "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        while let Some(Ok(frame)) = socket.recv().await {
                            match frame {
                                ServerWsMsg::Binary(bytes) => {
                                    let upd = eaw_agent::crdt::decode_text_update(&bytes).unwrap();
                                    {
                                        let (doc, _) = &*server_doc.lock().unwrap();
                                        doc.transact_mut().apply_update(upd).unwrap();
                                    }
                                    if conn_no == 1 {
                                        break;
                                    }
                                }
                                ServerWsMsg::Text(raw) => {
                                    let msg: Value = serde_json::from_str(&raw).unwrap();
                                    match msg["type"].as_str() {
                                        Some("personal-projection-get") => {
                                            let content = personal_state.lock().unwrap().clone();
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"personal-projection","documentId":ID,
                                                        "requestId":msg["requestId"],"subjectAuthorId":"tester",
                                                        "revision":sha256_hex(&content),
                                                        "textBase64":BASE64.encode(&content),
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        }
                                        Some("disk-merge-check") => {
                                            let current_shared = {
                                                let (doc, text) = &*server_doc.lock().unwrap();
                                                text.get_string(&doc.transact())
                                            };
                                            let shared_patch =
                                                encode_merge_text(&current_shared, MERGED_PERSONAL)
                                                    .unwrap();
                                            let personal_patch =
                                                encode_merge_text(&current_shared, MERGED_PERSONAL)
                                                    .unwrap();
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"disk-merge-result",
                                                        "requestId":msg["requestId"],
                                                        "sharedHash":sha256_hex(&current_shared),
                                                        "stale":false,
                                                        "mergeRevision":"rev-gm",
                                                        "conflicts":[],
                                                        "textPatches":{
                                                            "sharedText":shared_patch,
                                                            "personalText":personal_patch,
                                                        },
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        }
                                        Some("personal-projection-set") => {
                                            let next = msg["text"].as_str().unwrap().to_owned();
                                            *personal_state.lock().unwrap() = next.clone();
                                            if conn_no >= 2 && next == MERGED_PERSONAL {
                                                reconnected_set_seen.notify_one();
                                            }
                                        }
                                        Some("sync-flush") => {
                                            socket
                                                .send(ServerWsMsg::Text(
                                                    json!({
                                                        "type":"sync-flushed",
                                                        "requestId":msg["requestId"],
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await
                                                .unwrap();
                                        }
                                        _ => {}
                                    }
                                }
                                ServerWsMsg::Close(_) => break,
                                _ => {}
                            }
                        }
                    })
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", listener.local_addr().unwrap());
    let upstream_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (hub, server, _cli) = start_agent(upstream, repo.clone(), state, web).await;
    let mut client = connect_review_ws(&server).await;

    client
        .send(ClientWsMsg::Text(
            json!({
                "type":"open","path":file,"textBase64":BASE64.encode(GIT_BASE),"crdt":"yjs-v1",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "documentReady"
    })
    .await;

    // Switch room to git_mode == true (disk reverts to GIT_BASE while self.personal stays SERVER_PERSONAL).
    client
        .send(ClientWsMsg::Text(
            json!({"type":"personalFileMaterialize","path":file,"mode":"git"})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    recv_json_until(&mut client, Duration::from_secs(5), |m| {
        m["type"] == "personalFileStatus" && m["mode"] == "git"
    })
    .await;

    // Modify disk externally while in git_mode -> merge triggers -> server drops right after binary update
    // -> on reconnect server returns SERVER_PERSONAL -> MUST match expected_personal and resend MERGED_PERSONAL!
    write_bom_file(&file, EXT);

    tokio::time::timeout(Duration::from_secs(8), reconnected_set_seen.notified())
        .await
        .expect("git_mode reconnect must match server self.personal and resend MERGED_PERSONAL");

    server.close().await;
    hub.close().await;
    upstream_task.abort();
}
