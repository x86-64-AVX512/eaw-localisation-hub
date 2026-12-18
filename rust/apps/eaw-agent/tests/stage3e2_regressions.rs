#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::Message as ServerWsMsg;
use axum::extract::{Query, WebSocketUpgrade};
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
use eaw_agent::localisation::replace_workflow::{
    apply_key_replacements_checked, preview_key_replacements,
};
use eaw_agent::repo_sync::{
    RepositorySyncService, StandaloneSyncBridge, has_pending_workspace_recovery_for_server,
    repository_sync_directory,
};
use eaw_agent::review_server::{ReviewHubBackend, ReviewServerHandle, ReviewServerOptions};
use eaw_agent::tracked_fs::write_tracked_text_file;
use eaw_core::constants::MAX_CRDT_UPDATE_BYTES;
use eaw_core::localisation::language::{ReplacementLanguage, ReplacementMode};
use eaw_core::merge::wire::encode_merge_text;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::{Notify, oneshot};
use tokio_tungstenite::tungstenite::Message as ClientWsMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use yrs::{ReadTxn, StateVector, Text, Transact};
use zeroize::Zeroizing;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("eaw-3e2-{prefix}-{}", uuid::Uuid::new_v4()));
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

async fn connect_review_ws(
    server: &ReviewServerHandle,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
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

async fn recv_json_matching<F>(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    mut pred: F,
) -> Value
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

/// Regression #1: Live AgentHub reloads changed credentials on `/api/review-access`,
/// revokes previous user's CLI grants, closes old Review WebSockets, and denies access on logout.
#[tokio::test]
async fn live_agent_reloads_credential_on_account_switch_and_logout() {
    let tmp = TempDir::new("cred-reload");
    let rel = "localisation/russian/test_l_russian.yml";
    let (repo, state, web, _file) = init_repo(&tmp, rel, "l_russian:\n k1:0 \"Привет\"\n");

    let app = Router::new()
        .route(
            "/api/auth/me",
            get(|headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                match auth {
                    "Bearer token-A" => (
                        StatusCode::OK,
                        Json(json!({
                            "user": { "id": "user-a", "displayName": "Alice", "roles": ["translator"] }
                        })),
                    ),
                    "Bearer token-B" => (
                        StatusCode::OK,
                        Json(json!({
                            "user": { "id": "user-b", "displayName": "Bob", "roles": ["reviewer"] }
                        })),
                    ),
                    _ => (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({ "code": "invalid_session", "error": "Unauthorized" })),
                    ),
                }
            }),
        )
        .route(
            "/health",
            get(|| async { Json(json!({ "ok": true, "version": "0.8.9-beta.7", "cliAutomation": true })) }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let stored_token = Arc::new(Mutex::new("token-A".to_owned()));
    let reader_token = Arc::clone(&stored_token);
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
            move |_server| Ok(Zeroizing::new(reader_token.lock().unwrap().clone())),
        )
        .unwrap(),
    );
    hub.refresh_account().await.unwrap();
    assert_eq!(hub.actor_roles(), Some(vec!["translator".to_owned()]));

    let cli = CliApi::new(hub.clone(), state.clone());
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

    // Issue a CLI grant and connect a Review WebSocket under Alice (token-A).
    cli.change_settings(Some("write")).await.unwrap();
    let grant = cli
        .create_grant(
            &json!({ "scope": "read", "minutes": 15, "label": "test-read" }),
            server.port,
        )
        .await
        .unwrap();
    let grant_token = grant["token"].as_str().unwrap().to_owned();
    let mut ws = connect_review_ws(&server).await;
    let hello = recv_json_matching(&mut ws, |v| v["type"] == "agentHello").await;
    assert_eq!(hello["userId"], "user-a");

    // Simulate Control Panel logging into Bob (token-B) and notifying `/api/review-access`.
    *stored_token.lock().unwrap() = "token-B".to_owned();
    let rev_before = hub.session_revision();
    let client = reqwest::Client::new();
    let resp = client
        .post(format!(
            "http://127.0.0.1:{}/api/review-access",
            server.port
        ))
        .bearer_auth(&server.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["allowed"], true);

    assert!(hub.session_revision() > rev_before);
    assert_eq!(hub.actor_roles(), Some(vec!["reviewer".to_owned()]));

    // Alice's CLI grant must have been revoked immediately.
    let cli_resp = client
        .post(format!(
            "http://127.0.0.1:{}/api/cli/v1/command",
            server.port
        ))
        .bearer_auth(&grant_token)
        .json(&json!({ "command": "status" }))
        .send()
        .await
        .unwrap();
    assert_eq!(cli_resp.status(), StatusCode::UNAUTHORIZED);

    // Alice's open Review WebSocket must be closed with 4003.
    let closed_4003 = tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(Ok(frame)) = ws.next().await {
            if let ClientWsMsg::Close(Some(cf)) = frame {
                return u16::from(cf.code) == 4003;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(
        closed_4003,
        "old Review WebSocket must close with 4003 on account switch"
    );

    // Now simulate logout (empty token) -> `/api/review-access` denies access.
    *stored_token.lock().unwrap() = String::new();
    let logout_resp: Value = client
        .post(format!(
            "http://127.0.0.1:{}/api/review-access",
            server.port
        ))
        .bearer_auth(&server.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(logout_resp["allowed"], false);
    assert!(hub.review_access_denied());

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regression #2: Legacy JS `pending-document-updates` files (hashed with `[repo, server, docId]`)
/// block Git sync, are recovered by Rust Agent without deleting the source before `sync-flushed`,
/// and are cleaned up once `sync-flushed` confirms delivery.
#[tokio::test]
async fn legacy_js_pending_update_blocks_sync_recovers_and_clears_on_flush() {
    let tmp = TempDir::new("legacy-recovery");
    let rel = "localisation/russian/test_l_russian.yml";
    let base_text = "l_russian:\n k1:0 \"Старый\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, base_text);

    let received_binary = Arc::new(AtomicBool::new(false));
    let allow_flush = Arc::new(Notify::new());
    let flush_requested = Arc::new(Notify::new());

    let rx_bin = Arc::clone(&received_binary);
    let tx_flush_req = Arc::clone(&flush_requested);
    let rx_allow_flush = Arc::clone(&allow_flush);

    let app = Router::new()
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({
                    "user": { "id": "user-1", "displayName": "Tester", "roles": ["translator"] }
                }))
            }),
        )
        .route(
            "/health",
            get(|| async { Json(json!({ "ok": true, "version": "0.8.9-beta.7", "cliAutomation": true })) }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let rx_bin = Arc::clone(&rx_bin);
                let tx_flush_req = Arc::clone(&tx_flush_req);
                let rx_allow_flush = Arc::clone(&rx_allow_flush);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = "main:localisation/russian/test_l_russian.yml";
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
                                    "identity": { "id": "user-1", "displayName": "Tester", "roles": ["translator"] }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        while let Some(Ok(frame)) = socket.next().await {
                            match frame {
                                ServerWsMsg::Binary(bytes) if bytes.len() > 2 => {
                                    rx_bin.store(true, Ordering::Release);
                                }
                                ServerWsMsg::Text(txt) => {
                                    let val: Value = serde_json::from_str(&txt).unwrap_or_default();
                                    if val["type"] == "sync-flush" {
                                        let req_id =
                                            val["requestId"].as_str().unwrap_or("").to_owned();
                                        tx_flush_req.notify_one();
                                        rx_allow_flush.notified().await;
                                        let _ = socket
                                            .send(ServerWsMsg::Text(
                                                json!({ "type": "sync-flushed", "requestId": req_id })
                                                    .to_string()
                                                    .into(),
                                            ))
                                            .await;
                                    } else if val["type"] == "personal-projection-get" {
                                        let req_id =
                                            val["requestId"].as_str().unwrap_or("").to_owned();
                                        let restored = "l_russian:\n k1:0 \"Восстановлено\"\n";
                                        let _ = socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type": "personal-projection",
                                                    "documentId": doc_id,
                                                    "requestId": req_id,
                                                    "subjectAuthorId": "user-1",
                                                    "revision": hex::encode(Sha256::digest(restored.as_bytes())),
                                                    "textBase64": BASE64.encode(restored)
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

    // Write a legacy JS pending update matching `JSON.stringify([path.resolve(repo), server, docId])`.
    let doc_id = format!("main:{rel}");
    let repo_resolved = std::path::absolute(&repo).unwrap();
    let repo_str = repo_resolved.to_string_lossy().replace('/', "\\");
    let legacy_digest = hex::encode(Sha256::digest(
        json!([repo_str, server_url, doc_id]).to_string(),
    ));
    let legacy_path = state
        .join("pending-document-updates")
        .join(format!("{legacy_digest}.update"));
    fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();

    let (doc, text) = eaw_agent::crdt::text_document();
    let update_bytes = {
        let mut txn = doc.transact_mut();
        text.insert(&mut txn, 0, "l_russian:\n k1:0 \"Восстановлено\"\n");
        txn.encode_state_as_update_v1(&StateVector::default())
    };
    fs::write(&legacy_path, &update_bytes).unwrap();

    // Repository sync MUST recognize the legacy JS file as a recovery blocker.
    assert!(has_pending_workspace_recovery_for_server(
        &state,
        &repo,
        "main",
        Some(&server_url)
    ));

    let hub = Arc::new(
        AgentHub::new(AgentOptions {
            server: server_url.clone(),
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
            repo: repo.clone(),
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

    let mut ws = connect_review_ws(&server).await;
    let _ = recv_json_matching(&mut ws, |v| v["type"] == "agentHello").await;
    ws.send(ClientWsMsg::Text(
        json!({ "type": "open", "path": file, "textBase64": "", "crdt": "yjs-v1" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();

    // Wait until Agent replayed the legacy update and requested sync-flush.
    tokio::time::timeout(Duration::from_secs(5), flush_requested.notified())
        .await
        .expect("agent should replay legacy pending update and request sync-flush");
    assert!(received_binary.load(Ordering::Acquire));
    // Legacy file MUST still exist until `sync-flushed` arrives.
    assert!(
        legacy_path.is_file(),
        "legacy pending update must stay on disk until sync-flushed"
    );

    // Confirm flush -> both native and legacy files must be cleared.
    allow_flush.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        while legacy_path.exists() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("legacy pending update should be deleted after sync-flushed");
    assert!(!has_pending_workspace_recovery_for_server(
        &state,
        &repo,
        "main",
        Some(&server_url)
    ));

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regression #3: `git fetch` runs outside `CheckoutGate` so an active document write
/// does not block fetch/status checks, while an actual fast-forward merge still respects the gate.
#[tokio::test]
async fn git_fetch_runs_outside_checkout_gate() {
    let tmp = TempDir::new("fetch-gate");
    let remote = tmp.path().join("remote.git");
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");

    git_ok(
        tmp.path(),
        &["init", "--bare", "-b", "main", remote.to_str().unwrap()],
    );
    git_ok(tmp.path(), &["init", "-b", "main", repo.to_str().unwrap()]);
    git_ok(&repo, &["config", "user.name", "Tester"]);
    git_ok(&repo, &["config", "user.email", "tester@example.com"]);
    write_bom_file(
        &repo.join("localisation/russian/a_l_russian.yml"),
        "l_russian:\n k1:0 \"Один\"\n",
    );
    git_ok(&repo, &["add", "."]);
    git_ok(&repo, &["commit", "-m", "init"]);
    git_ok(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git_ok(&repo, &["push", "-u", "origin", "main"]);

    let sync_dir = repository_sync_directory(&state, &repo);
    fs::create_dir_all(&sync_dir).unwrap();
    fs::write(
        sync_dir.join("settings.json"),
        json!({ "autoFetch": true, "autoPull": true, "intervalMinutes": 1 }).to_string(),
    )
    .unwrap();

    let gate = eaw_agent::checkout_gate::CheckoutGate::default();
    let svc = RepositorySyncService::with_checkout_gate(
        state.clone(),
        repo.clone(),
        "main".into(),
        Arc::new(StandaloneSyncBridge),
        gate.clone(),
    );

    // Hold CheckoutGate as an active document write while running `tick()`.
    let doc_permit = gate.document_write().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), svc.tick())
        .await
        .expect("git fetch tick must not block on CheckoutGate")
        .unwrap();
    let status = svc.review_status().status;
    assert_eq!(
        status.stage, "current",
        "fetch against up-to-date remote must complete while CheckoutGate is held"
    );

    // Push a new commit to the bare remote from a second clone so `behind == 1`.
    let other = tmp.path().join("other");
    git_ok(
        tmp.path(),
        &["clone", remote.to_str().unwrap(), other.to_str().unwrap()],
    );
    git_ok(&other, &["config", "user.name", "Other"]);
    git_ok(&other, &["config", "user.email", "other@example.com"]);
    write_bom_file(
        &other.join("localisation/russian/a_l_russian.yml"),
        "l_russian:\n k1:0 \"Два\"\n",
    );
    git_ok(&other, &["add", "."]);
    git_ok(&other, &["commit", "-m", "remote update"]);
    git_ok(&other, &["push", "origin", "main"]);

    // Force immediate re-fetch via request.json while CheckoutGate is STILL held.
    fs::write(
        sync_dir.join("request.json"),
        json!({
            "schema": 1,
            "id": uuid::Uuid::new_v4().to_string(),
            "pid": std::process::id(),
            "action": "check"
        })
        .to_string(),
    )
    .unwrap();
    svc.tick().await.unwrap();
    assert_eq!(svc.review_status().status.stage, "available");
    assert_eq!(svc.review_status().status.behind, Some(1));

    // Auto-pull tick while CheckoutGate is held must report `blocked/syncing` instead of merging.
    svc.tick().await.unwrap();
    let blocked = svc.review_status().status;
    assert_eq!(blocked.stage, "blocked");
    assert_eq!(blocked.reason.as_deref(), Some("syncing"));

    // Releasing CheckoutGate allows the fast-forward merge to succeed.
    drop(doc_permit);
    svc.tick().await.unwrap();
    assert_eq!(svc.review_status().status.stage, "updated");
    svc.close().await;
}

/// Regression #4: An oversized (> 8 MiB, <= 12 MiB) recovery update is quarantined instead of
/// entering an infinite reconnect loop against the server's 8 MiB binary frame limit.
#[tokio::test]
async fn oversized_pending_recovery_is_quarantined_without_reconnect_loop() {
    let tmp = TempDir::new("oversized-recovery");
    let rel = "localisation/russian/big_l_russian.yml";
    let (repo, state, web, file) = init_repo(&tmp, rel, "l_russian:\n k1:0 \"ok\"\n");

    let ws_connections = Arc::new(AtomicUsize::new(0));
    let binary_received = Arc::new(AtomicUsize::new(0));
    let conn_counter = Arc::clone(&ws_connections);
    let bin_counter = Arc::clone(&binary_received);

    let app = Router::new()
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({
                    "user": { "id": "user-1", "displayName": "Tester", "roles": ["translator"] }
                }))
            }),
        )
        .route(
            "/health",
            get(|| async {
                Json(json!({ "ok": true, "version": "0.8.9-beta.7", "cliAutomation": true }))
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let conn_counter = Arc::clone(&conn_counter);
                let bin_counter = Arc::clone(&bin_counter);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        conn_counter.fetch_add(1, Ordering::AcqRel);
                        let _ = socket
                            .send(ServerWsMsg::Text(
                                json!({
                                    "type": "synced",
                                    "protocol": 21,
                                    "version": "test",
                                    "documentId": "main:localisation/russian/big_l_russian.yml",
                                    "canSeed": false,
                                    "reservations": [],
                                    "commentThreads": [],
                                    "suggestions": [],
                                    "presences": [],
                                    "directory": [],
                                    "identity": { "id": "user-1", "displayName": "Tester", "roles": ["translator"] }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        while let Some(Ok(frame)) = socket.next().await {
                            if let ServerWsMsg::Binary(bytes) = frame
                                && bytes.len() > 2
                            {
                                bin_counter.fetch_add(1, Ordering::AcqRel);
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

    // Build a valid CRDT update of ~8.2 MiB (> MAX_CRDT_UPDATE_BYTES, <= MAX_MESSAGE_BYTES).
    let (doc, text) = eaw_agent::crdt::text_document();
    let oversized_update = {
        let mut txn = doc.transact_mut();
        text.insert(&mut txn, 0, &"A".repeat(MAX_CRDT_UPDATE_BYTES + 2048));
        txn.encode_state_as_update_v1(&StateVector::default())
    };
    let doc_id = format!("main:{rel}");
    let repo_resolved = std::path::absolute(&repo).unwrap();
    let repo_str = repo_resolved.to_string_lossy().replace('/', "\\");
    let legacy_digest = hex::encode(Sha256::digest(
        json!([repo_str, server_url, doc_id]).to_string(),
    ));
    let recovery_dir = state.join("pending-document-updates");
    fs::create_dir_all(&recovery_dir).unwrap();
    let legacy_path = recovery_dir.join(format!("{legacy_digest}.update"));
    fs::write(&legacy_path, &oversized_update).unwrap();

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

    let mut ws = connect_review_ws(&server).await;
    let _ = recv_json_matching(&mut ws, |v| v["type"] == "agentHello").await;
    ws.send(ClientWsMsg::Text(
        json!({ "type": "open", "path": file, "textBase64": "", "crdt": "yjs-v1" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();

    let status_err = recv_json_matching(&mut ws, |v| {
        v["type"] == "documentStatus" && v["status"] == "error"
    })
    .await;
    assert!(
        status_err["message"]
            .as_str()
            .unwrap_or("")
            .contains("8 МиБ")
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        binary_received.load(Ordering::Acquire),
        0,
        "oversized > 8 MiB diff must never be transmitted to server"
    );
    assert_eq!(
        ws_connections.load(Ordering::Acquire),
        1,
        "room must not reconnect in an infinite loop"
    );
    assert!(!legacy_path.exists(), "oversized file must be quarantined");
    let has_bak = fs::read_dir(&recovery_dir)
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().ends_with(".bak"));
    assert!(has_bak, "quarantined backup .bak must exist for recovery");

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regression #5: `receive_disk_merge` re-reads and verifies disk contents AFTER acquiring
/// `CheckoutGate::document_write()` so concurrent file changes during gate wait abort the stale merge.
#[tokio::test]
async fn disk_merge_aborts_stale_apply_when_file_changes_while_waiting_on_checkout_gate() {
    let tmp = TempDir::new("disk-merge-toctou");
    let rel = "localisation/russian/merge_l_russian.yml";
    let base_text = "l_russian:\n k1:0 \"Base\"\n";
    let external_v1 = "l_russian:\n k1:0 \"ExternalV1\"\n";
    let external_v2 = "l_russian:\n k1:0 \"BatchReplaceV2\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, base_text);

    // Pre-save merge base and write an external change on disk before opening so disk-merge-check fires.
    let identity = repo.to_string_lossy();
    let identity = if cfg!(windows) {
        identity.to_lowercase()
    } else {
        identity.into_owned()
    };
    let mb_path = state
        .join("merge-bases")
        .join(&hex::encode(Sha256::digest(identity.as_bytes()))[..20])
        .join(&hex::encode(Sha256::digest(b"main"))[..16])
        .join(format!(
            "{}.json",
            hex::encode(Sha256::digest(rel.as_bytes()))
        ));
    fs::create_dir_all(mb_path.parent().unwrap()).unwrap();
    fs::write(
        &mb_path,
        json!({
            "schema": 1,
            "repository": repo,
            "workspace": "main",
            "relativePath": rel,
            "savedAt": "2026-01-01T00:00:00.000Z",
            "textBase64": BASE64.encode(base_text),
        })
        .to_string(),
    )
    .unwrap();
    write_bom_file(&file, external_v1);

    let merge_req_seen = Arc::new(Notify::new());
    let send_merge_result = Arc::new(Notify::new());
    let projection_set_count = Arc::new(AtomicUsize::new(0));

    let tx_merge_seen = Arc::clone(&merge_req_seen);
    let rx_send_result = Arc::clone(&send_merge_result);
    let proj_counter = Arc::clone(&projection_set_count);

    let app = Router::new()
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({
                    "user": { "id": "user-1", "displayName": "Tester", "roles": ["translator"] }
                }))
            }),
        )
        .route(
            "/health",
            get(|| async {
                Json(json!({ "ok": true, "version": "0.8.9-beta.7", "cliAutomation": true }))
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let tx_merge_seen = Arc::clone(&tx_merge_seen);
                let rx_send_result = Arc::clone(&rx_send_result);
                let proj_counter = Arc::clone(&proj_counter);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let doc_id = "main:localisation/russian/merge_l_russian.yml";
                        let (doc, text) = eaw_agent::crdt::text_document();
                        let init_update = {
                            let mut txn = doc.transact_mut();
                            text.insert(&mut txn, 0, base_text);
                            txn.encode_state_as_update_v1(&StateVector::default())
                        };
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
                                    "identity": { "id": "user-1", "displayName": "Tester", "roles": ["translator"] }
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
                                        let req_id =
                                            val["requestId"].as_str().unwrap_or("").to_owned();
                                        let _ = socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type": "personal-projection",
                                                    "documentId": doc_id,
                                                    "requestId": req_id,
                                                    "subjectAuthorId": "user-1",
                                                    "revision": hex::encode(Sha256::digest(base_text.as_bytes())),
                                                    "textBase64": BASE64.encode(base_text)
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await;
                                    }
                                    Some("disk-merge-check") => {
                                        let req_id =
                                            val["requestId"].as_str().unwrap_or("").to_owned();
                                        let shared_hash =
                                            val["sharedHash"].as_str().unwrap_or("").to_owned();
                                        tx_merge_seen.notify_one();
                                        rx_send_result.notified().await;
                                        let patch_shared =
                                            encode_merge_text(base_text, external_v1).unwrap();
                                        let patch_personal =
                                            encode_merge_text(base_text, external_v1).unwrap();
                                        let _ = socket
                                            .send(ServerWsMsg::Text(
                                                json!({
                                                    "type": "disk-merge-result",
                                                    "requestId": req_id,
                                                    "sharedHash": shared_hash,
                                                    "mergeRevision": "rev-1",
                                                    "stale": false,
                                                    "conflicts": [],
                                                    "textPatches": {
                                                        "sharedText": patch_shared,
                                                        "personalText": patch_personal
                                                    }
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await;
                                    }
                                    Some("personal-projection-set") => {
                                        proj_counter.fetch_add(1, Ordering::AcqRel);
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

    let hub = Arc::new(
        AgentHub::new(AgentOptions {
            server: format!("ws://127.0.0.1:{port}"),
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

    let mut ws = connect_review_ws(&server).await;
    let _ = recv_json_matching(&mut ws, |v| v["type"] == "agentHello").await;
    ws.send(ClientWsMsg::Text(
        json!({ "type": "open", "path": file, "textBase64": "", "crdt": "yjs-v1" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();

    // Wait for `disk-merge-check` to arrive at the server.
    tokio::time::timeout(Duration::from_secs(5), merge_req_seen.notified())
        .await
        .expect("agent should send disk-merge-check");

    // Hold CheckoutGate::batch_write() while `disk-merge-result` is delivered:
    // receive_disk_merge reads external_v1 BEFORE the gate, then parks awaiting document_write().
    let batch_permit = hub.checkout_gate().batch_write().await.unwrap();
    send_merge_result.notify_one();
    // Wait until `receive_disk_merge` sends the first disk `externalConflictReset` (just before awaiting CheckoutGate).
    let _ = recv_json_matching(&mut ws, |v| {
        v["type"] == "externalConflictReset" && v["source"] == "disk"
    })
    .await;
    // Now overwrite the file on disk (as batch replacement would) while still holding CheckoutGate!
    write_bom_file(&file, external_v2);
    drop(batch_permit);

    // Wait for the post-gate stale-detection disk `externalConflictReset`.
    let _ = recv_json_matching(&mut ws, |v| {
        v["type"] == "externalConflictReset" && v["source"] == "disk"
    })
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        projection_set_count.load(Ordering::Acquire),
        0,
        "stale disk merge must NOT commit personal-projection-set after file changed under CheckoutGate"
    );
    let on_disk = fs::read_to_string(&file).unwrap();
    assert!(
        on_disk.contains("BatchReplaceV2"),
        "concurrent disk change must remain intact"
    );

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regression #6: Strict UTF-8 enforcement in `replace_workflow` and `tracked_fs`
/// prevents silently corrupting non-UTF-8 files into U+FFFD replacement characters.
#[test]
fn strict_utf8_rejects_non_utf8_write_targets_without_corruption() {
    let tmp = TempDir::new("strict-utf8");
    let bad_rel = "localisation/russian/bad_l_russian.yml";
    let good_rel = "localisation/russian/good_l_russian.yml";
    let (repo, _state, _web, bad_file) = init_repo(&tmp, bad_rel, "l_russian:\n bad_k:0 \"Old\"\n");
    let good_file = repo.join(good_rel);
    write_bom_file(&good_file, "l_russian:\n good_k:0 \"GoodOld\"\n");

    // Write raw invalid UTF-8 bytes inside a comment in `bad_file`.
    let mut raw_bad = b"\xEF\xBB\xBFl_russian:\n # raw comment ".to_vec();
    raw_bad.extend_from_slice(&[0xC0, 0xFF, 0xFE]);
    raw_bad.extend_from_slice(b"\n bad_k:0 \"Old\"\n");
    fs::write(&bad_file, &raw_bad).unwrap();

    // 1. Preview targeting a key inside the non-UTF-8 file must report an error.
    let bad_preview = preview_key_replacements(
        &repo,
        "bad_k:0 \"New\"",
        ReplacementLanguage::Russian,
        ReplacementMode::Classic,
    )
    .unwrap();
    assert!(
        !bad_preview.errors.is_empty(),
        "preview targeting non-UTF-8 file must block apply"
    );

    // 2. Preview targeting a key in a DIFFERENT valid UTF-8 file must still succeed.
    let good_preview = preview_key_replacements(
        &repo,
        "good_k:0 \"GoodNew\"",
        ReplacementLanguage::Russian,
        ReplacementMode::Classic,
    )
    .unwrap();
    assert!(
        good_preview.errors.is_empty(),
        "unrelated non-UTF-8 file must not break preview for valid UTF-8 files: {:?}",
        good_preview.errors
    );
    assert_eq!(good_preview.files.len(), 1);

    // 3. Direct write via tracked_fs must reject non-UTF-8 file and leave exact bytes untouched.
    let write_res = write_tracked_text_file(
        &repo,
        &bad_file,
        "l_russian:\n bad_k:0 \"New\"\n",
        None,
        || true,
    );
    assert!(
        write_res.is_err(),
        "tracked_fs must reject non-UTF-8 target"
    );
    assert_eq!(fs::read(&bad_file).unwrap(), raw_bad);

    // 4. `apply_key_replacements_checked` must also refuse to apply to non-UTF-8 target.
    let apply_res = apply_key_replacements_checked(
        &repo,
        &["translator".to_owned()],
        "bad_k:0 \"New\"",
        &[],
        ReplacementLanguage::Russian,
        ReplacementMode::Classic,
        |_| Ok(()),
        |_| Ok(()),
    );
    assert!(apply_res.is_err());
    assert_eq!(fs::read(&bad_file).unwrap(), raw_bad);
}

/// Regression #12: Batch key replacement checks `(branch, head)` rather than HEAD SHA alone,
/// rejecting writes after switching to a different branch pointing at the same commit SHA.
#[tokio::test]
async fn batch_replace_rejects_branch_switch_on_same_commit_sha() {
    let tmp = TempDir::new("batch-branch");
    let rel = "localisation/russian/branch_l_russian.yml";
    let (repo, state, web, file) = init_repo(&tmp, rel, "l_russian:\n k1:0 \"Old\"\n");
    // Create second branch on the exact same commit SHA.
    git_ok(&repo, &["branch", "other-branch"]);

    let app = Router::new()
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({
                    "user": { "id": "user-1", "displayName": "Tester", "roles": ["translator"] }
                }))
            }),
        )
        .route(
            "/api/git/head",
            get(|| async { Json(json!({ "disabled": true })) }),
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

    let hub = Arc::new(
        AgentHub::new(AgentOptions {
            server: format!("ws://127.0.0.1:{port}"),
            repo: repo.clone(),
            user: "Tester".into(),
            color: "#6aa9ff".into(),
            token: "tok".into(),
            workspace: "main".into(),
            workspace_explicit: false,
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
            repo: repo.clone(),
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

    let client = reqwest::Client::new();
    let preview_resp: Value = client
        .post(format!(
            "http://127.0.0.1:{}/api/key-replacements/preview",
            server.port
        ))
        .bearer_auth(&server.token)
        .json(&json!({
            "language": "russian",
            "mode": "classic",
            "input": "k1:0 \"Updated\"",
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(preview_resp["errors"].as_array().unwrap().is_empty());

    // Switch Git checkout to `other-branch` (SAME commit SHA as `main`!) AND let AgentHub
    // complete its workspace transition to `other-branch`. The stale preview from `main`
    // MUST STILL be rejected because preview file hashes are bound to `(branch, head)`.
    git_ok(&repo, &["checkout", "other-branch"]);
    assert_eq!(
        git_ok(&repo, &["rev-parse", "HEAD"]),
        git_ok(&repo, &["rev-parse", "main"])
    );
    hub.refresh_checkout().await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    hub.refresh_checkout().await;
    assert_eq!(
        hub.workspace(),
        "other-branch",
        "workspace must actually transition to other-branch before asserting bound preview hash rejection"
    );

    let resp = client
        .post(format!(
            "http://127.0.0.1:{}/api/key-replacements/apply",
            server.port
        ))
        .bearer_auth(&server.token)
        .json(&json!({
            "language": "russian",
            "mode": "classic",
            "input": "k1:0 \"Updated\"",
            "files": preview_resp["files"],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::CONFLICT,
        "batch apply must fail when branch changed even on the same commit SHA and after workspace transition"
    );
    assert!(fs::read_to_string(&file).unwrap().contains("\"Old\""));

    server.close().await;
    hub.close().await;
    srv_task.abort();
}

/// Regressions #19 and #28: CLI accepts keys containing apostrophes (`K'1`), and
/// `CliPlan` rejects `submit` when Git HEAD changes after `preview`.
#[tokio::test]
async fn cli_accepts_apostrophe_keys_and_rejects_stale_plan_after_head_change() {
    let tmp = TempDir::new("cli-pin-key");
    let rel = "localisation/russian/apostrophe_l_russian.yml";
    let content = "l_russian:\n K'1:0 \"Привет\"\n";
    let (repo, state, web, file) = init_repo(&tmp, rel, content);

    let (doc, text) = eaw_agent::crdt::text_document();
    let snapshot_update = {
        let mut txn = doc.transact_mut();
        text.insert(&mut txn, 0, content);
        txn.encode_state_as_update_v1(&StateVector::default())
    };

    let app = Router::new()
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({
                    "user": { "id": "user-1", "displayName": "Tester", "roles": ["translator"] }
                }))
            }),
        )
        .route(
            "/health",
            get(|| async {
                Json(json!({ "ok": true, "version": "0.8.9-beta.7", "cliAutomation": true }))
            }),
        )
        .route(
            "/",
            get(
                move |ws: WebSocketUpgrade,
                      _q: Query<std::collections::HashMap<String, String>>| {
                    let snapshot_update = snapshot_update.clone();
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            let _ = socket
                                .send(ServerWsMsg::Binary(snapshot_update.into()))
                                .await;
                            let _ = socket
                                .send(ServerWsMsg::Text(
                                    json!({
                                        "type": "synced",
                                        "protocol": 21,
                                        "version": "test",
                                        "documentId": "main:localisation/russian/apostrophe_l_russian.yml",
                                        "automationReadOnly": true,
                                        "automationWrites": true,
                                        "canSeed": false,
                                        "identity": { "id": "user-1", "displayName": "Tester", "roles": ["translator"] },
                                        "commentThreads": [],
                                        "suggestions": [],
                                        "reservations": [],
                                        "presences": [],
                                        "directory": [],
                                        "history": []
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await;
                            let (done_tx, done_rx) = oneshot::channel::<()>();
                            let _ = done_tx;
                            let _ = done_rx.await;
                        })
                    }
                },
            ),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let hub = Arc::new(
        AgentHub::new(AgentOptions {
            server: format!("ws://127.0.0.1:{port}"),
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
            repo: repo.clone(),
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

    cli.change_settings(Some("write")).await.unwrap();
    let grant = cli
        .create_grant(
            &json!({ "scope": "propose", "minutes": 15, "label": "test-propose" }),
            server.port,
        )
        .await
        .unwrap();
    let grant_token = grant["token"].as_str().unwrap().to_owned();
    let client = reqwest::Client::new();

    // Regression #28: `search` must accept keys containing an apostrophe (`K'1`).
    let search_resp = client
        .post(format!(
            "http://127.0.0.1:{}/api/cli/v1/command",
            server.port
        ))
        .bearer_auth(&grant_token)
        .json(&json!({ "command": "search", "key": "K'1" }))
        .send()
        .await
        .unwrap();
    assert_eq!(search_resp.status(), StatusCode::OK);
    let search_json: Value = search_resp.json().await.unwrap();
    assert_eq!(search_json["data"]["total"], 1);
    assert_eq!(search_json["data"]["items"][0]["key"], "K'1");

    // Regression #28 + #19: `preview` accepts `K'1` and pins `(workspace, head)` into `CliPlan`.
    let preview_resp = client
        .post(format!(
            "http://127.0.0.1:{}/api/cli/v1/command",
            server.port
        ))
        .bearer_auth(&grant_token)
        .json(&json!({ "command": "preview", "file": rel, "key": "K'1", "text": "Здравствуйте" }))
        .send()
        .await
        .unwrap();
    assert_eq!(preview_resp.status(), StatusCode::OK);
    let preview_json: Value = preview_resp.json().await.unwrap();
    let plan_id = preview_json["data"]["planId"].as_str().unwrap().to_owned();

    // Advance Git HEAD and refresh hub checkout -> `submit` with old plan MUST fail with 409 STALE_REVISION.
    write_bom_file(&file, "l_russian:\n K'1:0 \"Новое\"\n");
    git_ok(&repo, &["add", "."]);
    git_ok(&repo, &["commit", "-m", "advance head"]);
    hub.refresh_checkout().await;

    let submit_resp = client
        .post(format!(
            "http://127.0.0.1:{}/api/cli/v1/command",
            server.port
        ))
        .bearer_auth(&grant_token)
        .json(&json!({ "command": "submit", "plan": plan_id }))
        .send()
        .await
        .unwrap();
    assert_eq!(submit_resp.status(), StatusCode::CONFLICT);
    let submit_json: Value = submit_resp.json().await.unwrap();
    assert_eq!(submit_json["error"]["code"], "STALE_REVISION");

    server.close().await;
    hub.close().await;
    srv_task.abort();
}
