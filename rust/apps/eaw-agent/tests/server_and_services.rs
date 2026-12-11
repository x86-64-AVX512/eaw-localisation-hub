use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use eaw_agent::agent_hub::AgentHub;
use eaw_agent::cli_api::{
    CliApi, CliAuthorizationGuard, CliError, CliGrantRecord, CliHubAccess, cli_digest, cli_proof,
    parse_cli_token,
};
use eaw_agent::codex::assistant::CodexLocalisationAssistant;
use eaw_agent::codex::executable::discover_codex_executable;
use eaw_agent::codex::usage::review_rate_limits;
use eaw_agent::config::AgentOptions;
use eaw_agent::diff_cache::DiffCache;
use eaw_agent::git::context::current_git_commit;
use eaw_agent::git::run_git_sync;
use eaw_agent::localisation::replace_workflow::{
    ExpectedFileHash, apply_key_replacements_checked, preview_key_replacements,
};
use eaw_agent::repo_sync::{
    RepositorySyncService, StandaloneSyncBridge, SyncHubBridge, repository_snapshot,
    repository_sync_directory,
};
use eaw_agent::review_host::{
    ReviewHostLauncher, bind_review_listener, load_review_endpoint, review_host_session_proof,
    review_owner_proof,
};
use eaw_agent::review_server::{ReviewHubBackend, ReviewServerHandle, ReviewServerOptions};
use eaw_agent::session::{
    REVIEW_SESSION_CLOSED, SessionWatchEvent, is_session_rejected, read_ui_language,
    save_ui_language, server_http_url, watch_agent_session_once,
};
use eaw_core::ai_localisation::ProofreadingProvider as CoreProvider;
use eaw_core::localisation::language::{ReplacementLanguage, ReplacementMode};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("eaw-agent-2b2-{label}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_bom_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    let mut bytes = Vec::with_capacity(3 + content.len());
    bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    bytes.extend_from_slice(content.as_bytes());
    fs::write(path, bytes).expect("write bom file");
}

fn git_ok(repo: &Path, args: &[&str]) -> String {
    let out = run_git_sync(args, repo).expect("run git");
    assert_eq!(
        out.status, 0,
        "git {:?} failed: stdout={} stderr={}",
        args, out.stdout, out.stderr
    );
    out.stdout
}

struct MockHub {
    repo: PathBuf,
    denied: AtomicBool,
    session_rev: AtomicU64,
    roles: Vec<String>,
}

impl CliHubAccess for MockHub {
    fn repository_path(&self) -> PathBuf {
        self.repo.clone()
    }
    fn session_revision(&self) -> u64 {
        self.session_rev.load(Ordering::Relaxed)
    }
    fn signed_in_account_id(&self) -> Option<String> {
        Some("acc-1".into())
    }
    fn review_access_allowed(&self) -> bool {
        !self.denied.load(Ordering::Relaxed)
    }
    fn has_hub_token(&self) -> bool {
        true
    }
    fn require_review_access(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        let denied = self.denied.load(Ordering::Relaxed);
        Box::pin(async move { if denied { Err("denied".into()) } else { Ok(()) } })
    }
    fn execute_cli_command<'a>(
        &'a self,
        grant: &'a CliGrantRecord,
        input: Value,
        auth_guard: CliAuthorizationGuard,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CliError>> + Send + 'a>> {
        Box::pin(async move {
            auth_guard.ensure_authorized()?;
            let cmd = input["command"].as_str().unwrap_or("");
            Ok(json!({ "echo": cmd, "grantId": grant.id }))
        })
    }
}

impl ReviewHubBackend for MockHub {
    fn review_access_denied(&self) -> bool {
        self.denied.load(Ordering::Relaxed)
    }
    fn actor_roles(&self) -> Option<Vec<String>> {
        Some(self.roles.clone())
    }
    fn on_review_client_message(
        &self,
        session_id: Option<&str>,
        message: Value,
        reply_tx: &mpsc::Sender<Value>,
    ) {
        let _ = reply_tx.try_send(json!({
            "type": "ack",
            "session": session_id,
            "receivedType": message["type"],
        }));
    }
}

#[test]
fn session_urls_rejection_rules_ui_language_and_codex_helpers() {
    assert_eq!(
        server_http_url("wss://hub.example.org/ws", "/api/events?after=1")
            .unwrap()
            .as_str(),
        "https://hub.example.org/api/events?after=1"
    );
    assert_eq!(
        server_http_url("ws://127.0.0.1:3210", "/api/tickets")
            .unwrap()
            .as_str(),
        "http://127.0.0.1:3210/api/tickets"
    );
    assert!(server_http_url("http://127.0.0.1:3210", "/api/events").is_err());
    assert!(server_http_url("wss://hub.example.org", "//evil.example/x").is_err());
    assert!(server_http_url("wss://hub.example.org", "/api/events#frag").is_err());

    assert!(is_session_rejected(1008, "Session has expired"));
    assert!(is_session_rejected(1008, "Password changed"));
    assert!(!is_session_rejected(1000, "Session has expired"));
    assert!(!is_session_rejected(1008, "Missing or invalid document id"));

    let tmp = TempDir::new("ui-lang");
    let initial = read_ui_language(tmp.path(), Some("ru-RU"));
    assert_eq!(initial.preference, "auto");
    assert_eq!(initial.language, "ru");
    let saved = save_ui_language(tmp.path(), "en", Some("ru-RU")).unwrap();
    assert_eq!(saved.preference, "en");
    assert_eq!(saved.language, "en");
    assert!(save_ui_language(tmp.path(), "fr", Some("ru-RU")).is_err());

    // Codex executable discovery via npm .cmd shim -> vendor codex.exe.
    let npm_dir = tmp.path().join("npm");
    let vendor_exe = npm_dir
        .join("node_modules/@openai/codex/node_modules/@openai/codex-win32-x64/vendor/x86_64-pc-windows-msvc/codex/codex.exe");
    fs::create_dir_all(vendor_exe.parent().unwrap()).unwrap();
    fs::write(npm_dir.join("codex.cmd"), "@echo off\n").unwrap();
    fs::write(&vendor_exe, b"MZ").unwrap();
    let found = discover_codex_executable(None, &npm_dir.to_string_lossy(), None, true, "x86_64")
        .expect("discover vendor codex.exe");
    assert_eq!(found, vendor_exe);

    // Rate limit normalisation & deduplication.
    let limits = review_rate_limits(&json!({
        "rateLimits": {
            "limitId": "codex-main",
            "planType": "plus",
            "primary": { "usedPercent": 25.0, "windowDurationMins": 300, "resetsAt": 1_700_000_000 }
        },
        "rateLimitsByLimitId": {
            "codex": {
                "limitId": "codex-main",
                "planType": "plus",
                "primary": { "usedPercent": 25.0, "windowDurationMins": 300, "resetsAt": 1_700_000_000 }
            },
            "dup": {
                "limitId": "codex-main",
                "primary": { "usedPercent": 25.0 }
            },
            "spark": {
                "limitId": "spark-1",
                "limitName": "Spark",
                "secondary": { "usedPercent": 110.0, "windowDurationMins": 60 }
            }
        }
    }));
    assert_eq!(limits.plan.as_deref(), Some("plus"));
    assert_eq!(limits.limits.len(), 2);
    assert_eq!(limits.limits[0].name, "");
    assert_eq!(limits.limits[0].remaining_percent, 75.0);
    assert_eq!(limits.limits[0].resets_at, Some(1_700_000_000_000));
    assert_eq!(limits.limits[1].name, "Spark");
    assert_eq!(limits.limits[1].remaining_percent, 0.0);

    // ReviewHostLauncher pending capacity & report.
    let launcher = ReviewHostLauncher::default();
    let (id, mut rx) = launcher.register_launch().unwrap();
    assert!(launcher.report(&id, true));
    assert!(rx.try_recv().unwrap().is_ok());
    assert!(!launcher.report(&id, true));
}

#[tokio::test]
async fn review_server_http_csp_cli_api_and_multiplex_websocket_work_end_to_end() {
    let tmp = TempDir::new("server-e2e");
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    let host_dir = tmp.path().join("review-host");
    let web_root = tmp.path().join("review-web");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&web_root).unwrap();
    fs::write(
        web_root.join("index.html"),
        "<!doctype html><h1>Review</h1>",
    )
    .unwrap();

    git_ok(&repo, &["init", "-b", "main"]);
    git_ok(&repo, &["config", "user.name", "Test User"]);
    git_ok(&repo, &["config", "user.email", "test@example.com"]);
    let ru_file = repo.join("localisation/russian/events_l_russian.yml");
    let en_file = repo.join("localisation/english/events_l_english.yml");
    write_bom_file(&ru_file, "l_russian:\n greet:0 \"Привет\"\n");
    write_bom_file(&en_file, "l_english:\n greet:0 \"Hello\"\n");
    git_ok(&repo, &["add", "."]);
    git_ok(&repo, &["commit", "-m", "Initial"]);
    let commit1 = current_git_commit(&repo).unwrap();

    write_bom_file(&ru_file, "l_russian:\n greet:0 \"Привет, мир\"\n");
    git_ok(&repo, &["add", "."]);
    git_ok(&repo, &["commit", "-m", "Update greeting"]);

    let hub = Arc::new(MockHub {
        repo: repo.clone(),
        denied: AtomicBool::new(false),
        session_rev: AtomicU64::new(1),
        roles: vec!["translator".into()],
    });
    let cli = CliApi::new(hub.clone(), state.clone());
    let diff_cache = Arc::new(DiffCache::new(state.join("diff-cache")));
    let repo_sync = RepositorySyncService::new(
        state.clone(),
        repo.clone(),
        "main".into(),
        Arc::new(StandaloneSyncBridge),
    );
    let assistant = CodexLocalisationAssistant::new(Some(state.join("review-codex")), None, None);

    let server = ReviewServerHandle::start(
        ReviewServerOptions {
            repo: repo.clone(),
            state: state.clone(),
            workspace: "main".into(),
            user: "Tester".into(),
            color: "#6aa9ff".into(),
            web_root,
            review_host_dir: Some(host_dir.clone()),
            review_host_exe: None,
        },
        hub.clone(),
        cli,
        diff_cache,
        Some(repo_sync),
        assistant,
    )
    .await
    .expect("start review server");

    let origin = server.origin.clone();
    let token = server.token.clone();
    let port = server.port;

    // 1. Discovery file & `<port>.session` proof published.
    assert!(server.discovery_path.exists());
    let session_file = host_dir.join(format!("{port}.session"));
    let expected_proof = review_host_session_proof(&token, &origin);
    assert_eq!(
        fs::read_to_string(&session_file).unwrap(),
        format!("{} {expected_proof}\n", std::process::id())
    );

    // 2. Trying to bind the same state dir detects live Agent via owner probe.
    let mut second_ep = load_review_endpoint(&state).unwrap();
    let bind_err = bind_review_listener(&mut second_ep).await.unwrap_err();
    assert_eq!(bind_err.kind(), std::io::ErrorKind::AddrInUse);

    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // 3. Static HTML carries strict CSP (`frame-src 'self'`) & security headers.
    let index_resp = client.get(format!("{origin}/")).send().await.unwrap();
    assert_eq!(index_resp.status(), StatusCode::OK);
    let csp = index_resp
        .headers()
        .get("content-security-policy")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(csp.contains("frame-src 'self'"));
    assert!(csp.contains(&format!("connect-src 'self' ws://127.0.0.1:{port}")));
    assert_eq!(
        index_resp.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );

    // 4. Unauthenticated API -> 401; Owner probe -> 204 + valid HMAC.
    assert_eq!(
        client
            .get(format!("{origin}/api/localisation-files"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let nonce = "0123456789abcdef0123456789abcdef";
    let probe = client
        .head(format!("{origin}/api/review-endpoint-owner?nonce={nonce}"))
        .send()
        .await
        .unwrap();
    assert_eq!(probe.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        probe.headers().get("x-eaw-review-owner").unwrap(),
        &review_owner_proof(&token, nonce)
    );

    // 5. Authenticated local APIs: files, key index (ETag + 304), bootstrap, history diff, audit, diff-cache.
    let auth = format!("Bearer {token}");
    let files_json: Value = client
        .get(format!("{origin}/api/localisation-files"))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(files_json["files"].as_array().unwrap().len(), 2);

    let idx_resp = client
        .get(format!("{origin}/api/localisation-key-index"))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(idx_resp.status(), StatusCode::OK);
    let etag = idx_resp
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let idx_304 = client
        .get(format!("{origin}/api/localisation-key-index"))
        .header("Authorization", &auth)
        .header("If-None-Match", &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(idx_304.status(), StatusCode::NOT_MODIFIED);

    let boot: Value = client
        .get(format!(
            "{origin}/api/bootstrap?path=localisation/russian/events_l_russian.yml"
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let decoded = String::from_utf8(
        BASE64_STANDARD
            .decode(boot["textBase64"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert!(decoded.contains("Привет, мир"));

    let diff_json: Value = client
        .get(format!(
            "{origin}/api/git-history/diff?path=localisation/russian/events_l_russian.yml&from={commit1}&to=HEAD"
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(diff_json["baseBase64"].as_str().is_some());
    assert!(diff_json["headBase64"].as_str().is_some());

    let audit_json: Value = client
        .get(format!(
            "{origin}/api/localisation-audit?path=localisation/russian/events_l_russian.yml"
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(audit_json["rows"].as_array().unwrap().len(), 1);

    let cache_stats: Value = client
        .get(format!("{origin}/api/diff-cache"))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cache_stats["entries"], 2);

    // 6. CLI v1 API: reject browser Origin, enable write mode, mint grant, verify owner proof & commands.
    let browser_cli = client
        .get(format!("{origin}/api/cli/v1/settings"))
        .header("Authorization", &auth)
        .header("Origin", &origin)
        .send()
        .await
        .unwrap();
    assert_eq!(browser_cli.status(), StatusCode::FORBIDDEN);

    let set_write: Value = client
        .put(format!("{origin}/api/cli/v1/settings"))
        .header("Authorization", &auth)
        .json(&json!({ "mode": "write" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(set_write["data"]["mode"], "write");

    let grant_resp: Value = client
        .post(format!("{origin}/api/cli/v1/grants"))
        .header("Authorization", &auth)
        .json(&json!({ "minutes": 15, "label": "e2e-cli" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let cli_token = grant_resp["data"]["token"].as_str().unwrap();
    let parsed_tok = parse_cli_token(cli_token).expect("valid eaw1 token");
    assert_eq!(parsed_tok.port, port);

    let cli_owner = client
        .head(format!(
            "{origin}/api/cli/v1/owner?id={}&nonce={nonce}",
            parsed_tok.id
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(cli_owner.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        cli_owner.headers().get("x-eaw-cli-owner").unwrap(),
        &cli_proof(&cli_digest(&parsed_tok.secret), &parsed_tok.id, nonce)
    );

    let cmd_ok: Value = client
        .post(format!("{origin}/api/cli/v1/command"))
        .header("Authorization", format!("Bearer {cli_token}"))
        .json(&json!({ "command": "preview" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cmd_ok["ok"], true);
    assert_eq!(cmd_ok["data"]["echo"], "preview");

    // Downgrade to read-only -> write command rejected with 403 READ_ONLY.
    client
        .put(format!("{origin}/api/cli/v1/settings"))
        .header("Authorization", &auth)
        .json(&json!({ "mode": "read" }))
        .send()
        .await
        .unwrap();
    let cmd_ro = client
        .post(format!("{origin}/api/cli/v1/command"))
        .header("Authorization", format!("Bearer {cli_token}"))
        .json(&json!({ "command": "preview" }))
        .send()
        .await
        .unwrap();
    assert_eq!(cmd_ro.status(), StatusCode::FORBIDDEN);
    let ro_json: Value = cmd_ro.json().await.unwrap();
    assert_eq!(ro_json["error"]["code"], "READ_ONLY");

    // 7. Key replacements preview + apply via HTTP.
    let preview_resp: Value = client
        .post(format!("{origin}/api/key-replacements/preview"))
        .header("Authorization", &auth)
        .json(&json!({ "input": "greet:0 \"Новое приветствие\"" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(preview_resp["changes"].as_array().unwrap().len(), 1);
    let apply_resp: Value = client
        .post(format!("{origin}/api/key-replacements/apply"))
        .header("Authorization", &auth)
        .json(&json!({
            "input": "greet:0 \"Новое приветствие\"",
            "files": preview_resp["files"]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(apply_resp["changedKeys"], 1);

    // 8. Multiplexed WebSocket `/review-socket?token=...&multiplex=1`.
    let ws_url = format!("ws://127.0.0.1:{port}/review-socket?token={token}&multiplex=1");
    let mut ws_req = ws_url.into_client_request().unwrap();
    ws_req
        .headers_mut()
        .insert("Origin", origin.parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("connect review-socket");

    ws.send(WsMsg::Text(
        json!({ "type": "reviewSession", "sessionId": "tab-1", "operation": "open" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let opened: Value =
        serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
    assert_eq!(opened["type"], "reviewSessionOpened");
    assert_eq!(opened["sessionId"], "tab-1");

    ws.send(WsMsg::Text(
        json!({ "type": "reviewSession", "sessionId": "tab-1", "operation": "select" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    ws.send(WsMsg::Text(
        json!({ "type": "reviewSession", "sessionId": "tab-1", "operation": "sleep" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let denied_sleep: Value =
        serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
    assert_eq!(denied_sleep["type"], "reviewSessionSleepDenied");

    // notify_access_lost closes WS with REVIEW_SESSION_CLOSED (4003).
    server.notify_access_lost();
    let close_msg = ws.next().await.unwrap().unwrap();
    match close_msg {
        WsMsg::Close(Some(frame)) => assert_eq!(u16::from(frame.code), REVIEW_SESSION_CLOSED),
        other => panic!("expected close 4003, got {other:?}"),
    }

    let disc = server.discovery_path.clone();
    server.close().await;
    assert!(!disc.exists());
    assert!(!session_file.exists());
}

#[tokio::test]
async fn external_proofreading_provider_and_automatic_lru_cache_work_with_mock_api() {
    let calls = Arc::new(AtomicU64::new(0));
    let app = Router::new()
        .route(
            "/models",
            get(|| async {
                (
                    StatusCode::OK,
                    axum::Json(json!({ "data": [{ "id": "deepseek-flash" }] })),
                )
            }),
        )
        .route(
            "/chat/completions",
            post(|State(counter): State<Arc<AtomicU64>>| async move {
                counter.fetch_add(1, Ordering::Relaxed);
                let content = json!({
                    "suggestions": [{
                        "key": "k1",
                        "text": "Исправленный текст.",
                        "reason": "Исправлена опечатка"
                    }]
                })
                .to_string();
                (
                    StatusCode::OK,
                    axum::Json(json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": { "content": content }
                        }],
                        "usage": { "prompt_tokens": 20, "completion_tokens": 10 }
                    })),
                )
            }),
        )
        .with_state(Arc::clone(&calls));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let assistant = CodexLocalisationAssistant::new(None, Some(format!("http://{addr}/")), None);
    assert!(
        !assistant
            .external_status(CoreProvider::Deepseek)
            .unwrap()
            .signed_in
    );
    let st = assistant
        .set_provider_key(CoreProvider::Deepseek, Some("sk-test-12345"))
        .await
        .expect("set provider key");
    assert!(st.signed_in);

    let req = json!({
        "mode": "review",
        "language": "russian",
        "automatic": true,
        "entries": [{ "key": "k1", "text": "Исправленый текст." }]
    });
    let first = assistant
        .run(&req, CoreProvider::Deepseek)
        .await
        .expect("first automatic run");
    assert_eq!(first["suggestions"][0]["text"], "Исправленный текст.");
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    // Second automatic call with the same sentence hits LRU cache (0 extra network calls).
    let second = assistant
        .run(&req, CoreProvider::Deepseek)
        .await
        .expect("cached automatic run");
    assert_eq!(second["suggestions"][0]["text"], "Исправленный текст.");
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    // Different sentence inside AI_AUTO_INTERVAL_MS returns retryAfterMs.
    let req2 = json!({
        "mode": "review",
        "language": "russian",
        "automatic": true,
        "entries": [{ "key": "k2", "text": "Другой текст для проверки." }]
    });
    let throttled = assistant
        .run(&req2, CoreProvider::Deepseek)
        .await
        .expect("throttled run");
    assert!(throttled["retryAfterMs"].as_u64().unwrap() > 0);

    server_task.abort();
}

#[tokio::test]
async fn repository_sync_fast_forwards_clean_branch_and_blocks_dirty_worktree() {
    let tmp = TempDir::new("repo-sync");
    let bare = tmp.path().join("upstream.git");
    let work_a = tmp.path().join("work-a");
    let work_b = tmp.path().join("work-b");
    let state = tmp.path().join("state");
    fs::create_dir_all(&bare).unwrap();

    git_ok(&bare, &["init", "--bare", "-b", "main"]);
    git_ok(
        tmp.path(),
        &["clone", bare.to_str().unwrap(), work_a.to_str().unwrap()],
    );
    git_ok(&work_a, &["config", "user.name", "Test"]);
    git_ok(&work_a, &["config", "user.email", "test@example.com"]);
    write_bom_file(
        &work_a.join("localisation/russian/sync_l_russian.yml"),
        "l_russian:\n s1:0 \"Один\"\n",
    );
    git_ok(&work_a, &["add", "."]);
    git_ok(&work_a, &["commit", "-m", "Initial"]);
    git_ok(&work_a, &["push", "-u", "origin", "main"]);

    git_ok(
        tmp.path(),
        &["clone", bare.to_str().unwrap(), work_b.to_str().unwrap()],
    );
    git_ok(&work_b, &["config", "user.name", "Test"]);
    git_ok(&work_b, &["config", "user.email", "test@example.com"]);

    // Push a second commit from work_a to upstream.
    write_bom_file(
        &work_a.join("localisation/russian/sync_l_russian.yml"),
        "l_russian:\n s1:0 \"Два\"\n",
    );
    git_ok(&work_a, &["add", "."]);
    git_ok(&work_a, &["commit", "-m", "Upstream update"]);
    git_ok(&work_a, &["push"]);
    let upstream_head = current_git_commit(&work_a).unwrap();

    // Enable autoPull for work_b.
    let sync_dir = repository_sync_directory(&state, &work_b);
    fs::create_dir_all(&sync_dir).unwrap();
    fs::write(
        sync_dir.join("settings.json"),
        json!({ "autoFetch": true, "autoPull": true, "intervalMinutes": 1 }).to_string(),
    )
    .unwrap();

    let svc = RepositorySyncService::new(
        state.clone(),
        work_b.clone(),
        "main".into(),
        Arc::new(StandaloneSyncBridge),
    );
    svc.tick().await.expect("fast-forward tick");
    let snap = repository_snapshot(&work_b).unwrap();
    assert_eq!(snap.head, upstream_head);
    assert_eq!(svc.review_status().status.stage, "updated");

    // Push a third commit, dirty work_b, and verify tick blocks with `dirty`.
    write_bom_file(
        &work_a.join("localisation/russian/sync_l_russian.yml"),
        "l_russian:\n s1:0 \"Три\"\n",
    );
    git_ok(&work_a, &["add", "."]);
    git_ok(&work_a, &["commit", "-m", "Third commit"]);
    git_ok(&work_a, &["push"]);

    write_bom_file(
        &work_b.join("localisation/russian/sync_l_russian.yml"),
        "l_russian:\n s1:0 \"Локальная правка\"\n",
    );
    // Force immediate re-check via manual request.
    let expected = repository_snapshot(&work_b).unwrap();
    let _req_id = svc.request_update(&expected).expect("request update");
    // Wait briefly for background tick to settle.
    for _ in 0..40 {
        if !svc.review_status().busy && svc.review_status().status.stage == "blocked" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let blocked = svc.review_status();
    assert_eq!(blocked.status.stage, "blocked");
    assert_eq!(blocked.status.reason.as_deref(), Some("dirty"));

    // Disable automation, run another manual tick -> manual blocked result stays visible
    // across a subsequent idle tick (matching JS repository-sync.mjs parity).
    fs::write(
        sync_dir.join("settings.json"),
        json!({ "autoFetch": false, "autoPull": false, "intervalMinutes": 5 }).to_string(),
    )
    .unwrap();
    // First tick after turning automation off clears to `disabled`, then a manual update
    // while automation is off produces `blocked` which survives the next idle tick.
    svc.tick().await.expect("disable tick");
    assert_eq!(svc.review_status().status.stage, "disabled");
    let expected2 = repository_snapshot(&work_b).unwrap();
    let _ = svc.request_update(&expected2).expect("manual while off");
    for _ in 0..40 {
        if !svc.review_status().busy && svc.review_status().status.stage == "blocked" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(svc.review_status().status.stage, "blocked");
    svc.tick().await.expect("idle tick preserves manual result");
    assert_eq!(svc.review_status().status.stage, "blocked");
    assert_eq!(svc.review_status().status.reason.as_deref(), Some("dirty"));
}

struct SlowCliHub {
    repo: PathBuf,
    started_tx: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl CliHubAccess for SlowCliHub {
    fn repository_path(&self) -> PathBuf {
        self.repo.clone()
    }
    fn session_revision(&self) -> u64 {
        1
    }
    fn signed_in_account_id(&self) -> Option<String> {
        Some("acc-1".into())
    }
    fn review_access_allowed(&self) -> bool {
        true
    }
    fn has_hub_token(&self) -> bool {
        true
    }
    fn require_review_access(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
    fn execute_cli_command<'a>(
        &'a self,
        _grant: &'a CliGrantRecord,
        _input: Value,
        auth_guard: CliAuthorizationGuard,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CliError>> + Send + 'a>> {
        Box::pin(async move {
            auth_guard.ensure_authorized()?;
            if let Some(tx) = self.started_tx.lock().await.take() {
                let _ = tx.send(());
            }
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            auth_guard.ensure_authorized()?;
            Ok(json!({ "done": true }))
        })
    }
}

#[tokio::test]
async fn regression_cancel_safety_for_ai_busy_guard_and_cli_in_flight_revocation() {
    // 1. Cancelling an in-flight AI provider request releases BusyGuard immediately.
    let delay_ms = Arc::new(AtomicU64::new(500));
    let app = Router::new()
        .route(
            "/models",
            get(|| async {
                (
                    StatusCode::OK,
                    axum::Json(json!({ "data": [{ "id": "deepseek-flash" }] })),
                )
            }),
        )
        .route(
            "/chat/completions",
            post(|State(ms): State<Arc<AtomicU64>>| async move {
                let wait = ms.load(Ordering::Relaxed);
                if wait > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
                }
                let content = json!({ "suggestions": [] }).to_string();
                (
                    StatusCode::OK,
                    axum::Json(json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": { "content": content }
                        }],
                        "usage": { "prompt_tokens": 5, "completion_tokens": 2 }
                    })),
                )
            }),
        )
        .with_state(Arc::clone(&delay_ms));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let assistant = CodexLocalisationAssistant::new(None, Some(format!("http://{addr}/")), None);
    assistant
        .set_provider_key(CoreProvider::Deepseek, Some("sk-cancel-test"))
        .await
        .expect("set key");

    let req = json!({
        "mode": "review",
        "language": "russian",
        "entries": [{ "key": "k1", "text": "Проверка отмены." }]
    });
    // Cancel the first run mid-flight.
    let cancelled = tokio::time::timeout(
        std::time::Duration::from_millis(40),
        assistant.run(&req, CoreProvider::Deepseek),
    )
    .await;
    assert!(cancelled.is_err());

    // Immediately running a second request must NOT be stuck on `busy == true`.
    delay_ms.store(0, Ordering::Relaxed);
    let second = assistant
        .run(&req, CoreProvider::Deepseek)
        .await
        .expect("second run succeeds immediately after cancellation");
    assert_eq!(second["suggestions"].as_array().unwrap().len(), 0);
    server_task.abort();

    // 2. Downgrading CLI write -> read immediately aborts an in-flight write command.
    let tmp = TempDir::new("cli-cancel");
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let slow_hub = Arc::new(SlowCliHub {
        repo: tmp.path().to_path_buf(),
        started_tx: tokio::sync::Mutex::new(Some(started_tx)),
    });
    let cli = CliApi::new(slow_hub, tmp.path().join("state"));
    cli.change_settings(Some("write")).await.unwrap();
    let minted = cli
        .create_grant(&json!({ "minutes": 15, "label": "abort-test" }), 43210)
        .await
        .unwrap();
    let token = minted["token"].as_str().unwrap().to_owned();

    let cli_exec = cli.clone();
    let exec_task = tokio::spawn(async move {
        cli_exec
            .execute_command(&token, 43210, json!({ "command": "preview" }))
            .await
    });
    started_rx.await.expect("command entered executor");
    // Downgrade mode to `read` while command is sleeping for 30s -> must abort immediately.
    cli.change_settings(Some("read")).await.unwrap();
    let err = tokio::time::timeout(std::time::Duration::from_secs(2), exec_task)
        .await
        .expect("aborted within 2s")
        .unwrap()
        .unwrap_err();
    assert_eq!(err.code, "READ_ONLY");
    assert_eq!(err.status, 403);
}

struct HookTrackingHub {
    repo: PathBuf,
    deactivated: std::sync::Mutex<Vec<String>>,
    allow_sleep: AtomicBool,
    removal_withdrawn: Arc<AtomicBool>,
}

impl CliHubAccess for HookTrackingHub {
    fn repository_path(&self) -> PathBuf {
        self.repo.clone()
    }
    fn session_revision(&self) -> u64 {
        1
    }
    fn signed_in_account_id(&self) -> Option<String> {
        Some("acc-1".into())
    }
    fn review_access_allowed(&self) -> bool {
        true
    }
    fn has_hub_token(&self) -> bool {
        true
    }
    fn require_review_access(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
    fn execute_cli_command<'a>(
        &'a self,
        _grant: &'a CliGrantRecord,
        _input: Value,
        auth_guard: CliAuthorizationGuard,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CliError>> + Send + 'a>> {
        Box::pin(async move {
            auth_guard.ensure_authorized()?;
            Ok(json!({ "ok": true }))
        })
    }
}

impl ReviewHubBackend for HookTrackingHub {
    fn actor_roles(&self) -> Option<Vec<String>> {
        Some(vec!["translator".into()])
    }
    fn on_review_session_deactivate(&self, session_id: &str) {
        self.deactivated.lock().unwrap().push(session_id.to_owned());
    }
    fn prepare_review_session_sleep(
        &self,
        _session_id: &str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        let ok = self.allow_sleep.load(Ordering::Relaxed);
        Box::pin(async move { ok })
    }
    fn expect_ticket_removal(
        &self,
        _ticket_id: &str,
        _remaining_files: Option<&[String]>,
        _reason: &str,
    ) -> Box<dyn FnOnce() + Send> {
        let flag = Arc::clone(&self.removal_withdrawn);
        Box::new(move || flag.store(true, Ordering::Relaxed))
    }
}

#[tokio::test]
async fn regression_sol_review_stage_2b2_fixes() {
    // 1. CLI auth happens BEFORE body read; strict language/mode validation; multiplex hooks; ticket removal rollback.
    let tmp = TempDir::new("sol-2b2");
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    let web_root = tmp.path().join("web");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&web_root).unwrap();
    fs::write(web_root.join("index.html"), "<!doctype html>").unwrap();
    git_ok(&repo, &["init", "-b", "main"]);
    git_ok(&repo, &["config", "user.name", "Test"]);
    git_ok(&repo, &["config", "user.email", "test@example.com"]);
    write_bom_file(
        &repo.join("localisation/russian/a_l_russian.yml"),
        "l_russian:\n k1:0 \"Привет\"\n",
    );
    git_ok(&repo, &["add", "."]);
    git_ok(&repo, &["commit", "-m", "Init"]);

    let hub = Arc::new(HookTrackingHub {
        repo: repo.clone(),
        deactivated: std::sync::Mutex::new(Vec::new()),
        allow_sleep: AtomicBool::new(false),
        removal_withdrawn: Arc::new(AtomicBool::new(false)),
    });
    let cli = CliApi::new(hub.clone(), state.clone());
    cli.change_settings(Some("read")).await.unwrap();
    let diff_cache = Arc::new(DiffCache::new(state.join("diff-cache")));
    let assistant = CodexLocalisationAssistant::new(None, None, None);

    let server = ReviewServerHandle::start(
        ReviewServerOptions {
            repo: repo.clone(),
            state: state.clone(),
            workspace: "main".into(),
            user: "Tester".into(),
            color: "#6aa9ff".into(),
            web_root,
            review_host_dir: None,
            review_host_exe: None,
        },
        hub.clone(),
        cli,
        diff_cache,
        None,
        assistant,
    )
    .await
    .unwrap();

    let origin = server.origin.clone();
    let auth = format!("Bearer {}", server.token);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // Unauthenticated CLI command with malformed body must fail with 401 GRANT_REQUIRED, NOT 400 INVALID_ARGUMENT.
    let bad_cli = client
        .post(format!("{origin}/api/cli/v1/command"))
        .body("not valid json {{{")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_cli.status(), StatusCode::UNAUTHORIZED);
    let bad_cli_json: Value = bad_cli.json().await.unwrap();
    assert_eq!(bad_cli_json["error"]["code"], "GRANT_REQUIRED");

    // Invalid language/mode on key-replacements must be rejected with 400.
    let bad_lang = client
        .post(format!("{origin}/api/key-replacements/preview"))
        .header("Authorization", &auth)
        .json(&json!({ "input": "k1: \"X\"", "language": "englsh" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_lang.status(), StatusCode::BAD_REQUEST);

    let bad_mode = client
        .post(format!("{origin}/api/key-replacements/apply"))
        .header("Authorization", &auth)
        .json(&json!({ "input": "k1: \"X\"", "mode": "bogus" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_mode.status(), StatusCode::BAD_REQUEST);

    // Failed DELETE /api/tickets/:id invokes expected-removal withdraw callback.
    let del_resp = client
        .delete(format!(
            "{origin}/api/tickets/11111111-2222-3333-4444-555555555555"
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::BAD_REQUEST);
    assert!(hub.removal_withdrawn.load(Ordering::Relaxed));

    // Multiplex WS: select deactivates previous tab; sleep honors prepare_review_session_sleep.
    let ws_url = format!(
        "ws://127.0.0.1:{}/review-socket?token={}&multiplex=1",
        server.port, server.token
    );
    let mut req = ws_url.into_client_request().unwrap();
    req.headers_mut().insert("Origin", origin.parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    for sid in ["tab-1", "tab-2"] {
        ws.send(WsMsg::Text(
            json!({ "type": "reviewSession", "sessionId": sid, "operation": "open" })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        let _ = ws.next().await.unwrap().unwrap();
    }
    ws.send(WsMsg::Text(
        json!({ "type": "reviewSession", "sessionId": "tab-1", "operation": "select" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    ws.send(WsMsg::Text(
        json!({ "type": "reviewSession", "sessionId": "tab-2", "operation": "select" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    // Sleep denied when prepare_review_session_sleep returns false.
    ws.send(WsMsg::Text(
        json!({ "type": "reviewSession", "sessionId": "tab-1", "operation": "sleep" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let denied_msg: Value =
        serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(denied_msg["type"], "reviewSessionSleepDenied");
    assert_eq!(hub.deactivated.lock().unwrap().as_slice(), &["tab-1"]);

    // Sleep succeeds once prepare_review_session_sleep returns true.
    hub.allow_sleep.store(true, Ordering::Relaxed);
    ws.send(WsMsg::Text(
        json!({ "type": "reviewSession", "sessionId": "tab-1", "operation": "sleep" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let closed_msg: Value =
        serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(closed_msg["type"], "reviewSessionClosed");
    assert_eq!(closed_msg["reason"], "sleep");
    let _ = ws.close(None).await;
    server.close().await;

    // 2. RepositorySyncService honors expectedCheckout and expiresAtMs from request.json.
    let sync = RepositorySyncService::new(
        state.clone(),
        repo.clone(),
        "main".into(),
        Arc::new(StandaloneSyncBridge),
    );
    let sync_dir = repository_sync_directory(&state, &repo);
    fs::create_dir_all(&sync_dir).unwrap();
    let future_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 60_000;
    fs::write(
        sync_dir.join("request.json"),
        json!({
            "schema": 1,
            "id": "file-req-1",
            "pid": std::process::id(),
            "action": "update",
            "expiresAtMs": future_ms,
            "expectedCheckout": {
                "branch": "main",
                "head": "0000000000000000000000000000000000000000"
            }
        })
        .to_string(),
    )
    .unwrap();
    sync.tick().await.unwrap();
    let st = sync.review_status();
    assert_eq!(st.status.stage, "blocked");
    assert_eq!(st.status.reason.as_deref(), Some("changed"));
    sync.close().await;

    // 3. watch_agent_session_once exits immediately when shutdown is true or sender dropped.
    let (tx, rx) = tokio::sync::watch::channel(true);
    let _ = tx;
    let res = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        watch_agent_session_once("ws://127.0.0.1:9", "tok", rx),
    )
    .await
    .expect("must return immediately");
    assert_eq!(res, SessionWatchEvent::Disconnected);

    let (tx2, rx2) = tokio::sync::watch::channel(false);
    drop(tx2);
    let res2 = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        watch_agent_session_once("ws://127.0.0.1:9", "tok", rx2),
    )
    .await
    .expect("must not spin on dropped sender");
    assert_eq!(res2, SessionWatchEvent::Disconnected);

    // 4. ReviewHostLauncher::open always cleans up pending slot on spawn failure (no 8-slot leak).
    let launcher = ReviewHostLauncher::default();
    let missing_exe = tmp.path().join("does-not-exist-EaWReview.exe");
    for _ in 0..10 {
        let err = launcher
            .open(&missing_exe, "http://127.0.0.1:1234", &[])
            .await
            .unwrap_err();
        assert!(
            !err.contains("Too many pending"),
            "unexpected pending-slot leak: {err}"
        );
    }
}

struct RetainingSlowSleepHub {
    repo: PathBuf,
    retained_senders: std::sync::Mutex<Vec<mpsc::Sender<Value>>>,
    sleep_started: std::sync::Mutex<Option<oneshot::Sender<()>>>,
}

impl CliHubAccess for RetainingSlowSleepHub {
    fn repository_path(&self) -> PathBuf {
        self.repo.clone()
    }
    fn session_revision(&self) -> u64 {
        1
    }
    fn signed_in_account_id(&self) -> Option<String> {
        Some("acc-1".into())
    }
    fn review_access_allowed(&self) -> bool {
        true
    }
    fn has_hub_token(&self) -> bool {
        true
    }
    fn require_review_access(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
    fn execute_cli_command<'a>(
        &'a self,
        _grant: &'a CliGrantRecord,
        _input: Value,
        _auth_guard: CliAuthorizationGuard,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CliError>> + Send + 'a>> {
        Box::pin(async { Ok(json!({ "ok": true })) })
    }
}

impl ReviewHubBackend for RetainingSlowSleepHub {
    fn actor_roles(&self) -> Option<Vec<String>> {
        Some(vec!["translator".into()])
    }
    fn on_review_client_message(
        &self,
        _session_id: Option<&str>,
        message: Value,
        reply_tx: &mpsc::Sender<Value>,
    ) {
        // Deliberately retain a clone of `reply_tx` (simulating a live room subscription).
        self.retained_senders.lock().unwrap().push(reply_tx.clone());
        let _ = reply_tx.try_send(json!({ "type": "ack", "received": message["type"] }));
    }
    fn prepare_review_session_sleep(
        &self,
        _session_id: &str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        let sleep_started = self.sleep_started.lock().unwrap().take();
        Box::pin(async move {
            if let Some(started) = sleep_started {
                let _ = started.send(());
                return std::future::pending().await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
            true
        })
    }
}

#[tokio::test]
async fn regression_sol_rereview_ws_close_and_sleep_cancel() {
    let tmp = TempDir::new("sol-rereview");
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    let web_root = tmp.path().join("web");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&web_root).unwrap();
    fs::write(web_root.join("index.html"), "<!doctype html>").unwrap();

    let hub = Arc::new(RetainingSlowSleepHub {
        repo: repo.clone(),
        retained_senders: std::sync::Mutex::new(Vec::new()),
        sleep_started: std::sync::Mutex::new(None),
    });
    let cli = CliApi::new(hub.clone(), state.clone());
    let diff_cache = Arc::new(DiffCache::new(state.join("diff-cache")));
    let assistant = CodexLocalisationAssistant::new(None, None, None);

    let server = ReviewServerHandle::start(
        ReviewServerOptions {
            repo: repo.clone(),
            state: state.clone(),
            workspace: "main".into(),
            user: "Tester".into(),
            color: "#6aa9ff".into(),
            web_root,
            review_host_dir: None,
            review_host_exe: None,
        },
        hub.clone(),
        cli,
        diff_cache,
        None,
        assistant,
    )
    .await
    .unwrap();

    // 1. Multiplex sleep cancelled by a concurrent `select` frame arriving during sleep preparation.
    let mux_url = format!(
        "ws://127.0.0.1:{}/review-socket?token={}&multiplex=1",
        server.port, server.token
    );
    let mut mux_req = mux_url.into_client_request().unwrap();
    mux_req
        .headers_mut()
        .insert("Origin", server.origin.parse().unwrap());
    let (mut mux_ws, _) = tokio_tungstenite::connect_async(mux_req).await.unwrap();
    for sid in ["tab-1", "tab-2"] {
        mux_ws
            .send(WsMsg::Text(
                json!({ "type": "reviewSession", "sessionId": sid, "operation": "open" })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let _ = mux_ws.next().await.unwrap().unwrap();
    }
    mux_ws
        .send(WsMsg::Text(
            json!({ "type": "reviewSession", "sessionId": "tab-2", "operation": "select" })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    // Request sleep for tab-1 (takes 120ms), then immediately re-select tab-1.
    mux_ws
        .send(WsMsg::Text(
            json!({ "type": "reviewSession", "sessionId": "tab-1", "operation": "sleep" })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    mux_ws
        .send(WsMsg::Text(
            json!({ "type": "reviewSession", "sessionId": "tab-1", "operation": "select" })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    // Re-selecting tab-1 cancels sleep and immediately sends `reviewSessionSleepDenied`.
    let denied_text = tokio::time::timeout(std::time::Duration::from_secs(2), mux_ws.next())
        .await
        .expect("received sleep denied on select cancel")
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    let denied: Value = serde_json::from_str(&denied_text).unwrap();
    assert_eq!(denied["type"], "reviewSessionSleepDenied");
    assert_eq!(denied["sessionId"], "tab-1");
    // Wait past the 120ms sleep delay and verify tab-1 is still open and handles messages.
    tokio::time::sleep(std::time::Duration::from_millis(160)).await;
    mux_ws
        .send(WsMsg::Text(
            json!({
                "type": "reviewSession",
                "sessionId": "tab-1",
                "operation": "message",
                "message": { "type": "undo", "path": "localisation/russian/a_l_russian.yml" }
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let reply_text = tokio::time::timeout(std::time::Duration::from_secs(2), mux_ws.next())
        .await
        .expect("received reply")
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    let reply: Value = serde_json::from_str(&reply_text).unwrap();
    assert_eq!(reply["type"], "reviewSessionMessage");
    assert_eq!(reply["sessionId"], "tab-1");
    assert_eq!(reply["message"]["type"], "ack");
    let _ = mux_ws.close(None).await;

    // 2. Direct WS still receives Close 4003 immediately even when backend retains a reply_tx clone.
    let direct_url = format!(
        "ws://127.0.0.1:{}/review-socket?token={}",
        server.port, server.token
    );
    let mut direct_req = direct_url.into_client_request().unwrap();
    direct_req
        .headers_mut()
        .insert("Origin", server.origin.parse().unwrap());
    let (mut direct_ws, _) = tokio_tungstenite::connect_async(direct_req).await.unwrap();
    direct_ws
        .send(WsMsg::Text(
            json!({ "type": "undo", "path": "localisation/russian/a_l_russian.yml" })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let _ = direct_ws.next().await.unwrap().unwrap();
    assert!(!hub.retained_senders.lock().unwrap().is_empty());

    server.notify_access_lost();
    let close_frame = tokio::time::timeout(std::time::Duration::from_secs(1), direct_ws.next())
        .await
        .expect("received close 4003 promptly despite retained reply_tx")
        .unwrap()
        .unwrap();
    match close_frame {
        WsMsg::Close(Some(frame)) => assert_eq!(u16::from(frame.code), REVIEW_SESSION_CLOSED),
        other => panic!("expected Close 4003, got {other:?}"),
    }

    server.close().await;

    // 3. Batch key replacement aborts & rolls back file 1 when `authorize_commit` fails
    //    at the final `before_rename` check of file 2 (never silently succeeding).
    let batch_repo = tmp.path().join("batch-repo");
    let f1 = batch_repo.join("localisation/russian/a_l_russian.yml");
    let f2 = batch_repo.join("localisation/russian/b_l_russian.yml");
    write_bom_file(&f1, "l_russian:\n k1:0 \"Один\"\n");
    write_bom_file(&f2, "l_russian:\n k2:0 \"Два\"\n");
    let batch_input = "k1:0 \"Один нов\"\nk2:0 \"Два нов\"";
    let preview = preview_key_replacements(
        &batch_repo,
        batch_input,
        ReplacementLanguage::Russian,
        ReplacementMode::Classic,
    )
    .unwrap();
    let expected: Vec<ExpectedFileHash> = preview
        .files
        .iter()
        .map(|f| ExpectedFileHash {
            path: f.path.clone(),
            hash: f.hash.clone(),
        })
        .collect();
    // Authorize calls per file: 1 pre-loop + 1 check_canonical_rel + 1 before_commit.
    // For 2 files: pre-loop (2 calls), file 1 open+commit (calls 3,4), file 2 open (call 5),
    // file 2 final before_commit (call 6) -> reject on call 6!
    let calls = AtomicU64::new(0);
    let err = apply_key_replacements_checked(
        &batch_repo,
        &["translator".into()],
        batch_input,
        &expected,
        ReplacementLanguage::Russian,
        ReplacementMode::Classic,
        |_rel| Ok(()),
        |_rel| {
            let n = calls.fetch_add(1, Ordering::Relaxed) + 1;
            if n >= 6 {
                Err("Role revoked right before final rename".into())
            } else {
                Ok(())
            }
        },
    )
    .unwrap_err();
    assert!(err.contains("Role revoked"));
    assert_eq!(
        fs::read_to_string(&f1).unwrap(),
        "\u{feff}l_russian:\n k1:0 \"Один\"\n"
    );
    assert_eq!(
        fs::read_to_string(&f2).unwrap(),
        "\u{feff}l_russian:\n k2:0 \"Два\"\n"
    );
}

struct PermitTrackingBridge {
    allow_merge: AtomicBool,
    permit_held: Arc<AtomicBool>,
    saw_permit_held_in_callback: AtomicBool,
}

impl SyncHubBridge for PermitTrackingBridge {
    fn try_begin_merge(&self, _expected_epoch: u64) -> Option<Box<dyn std::any::Any + Send>> {
        if !self.allow_merge.load(Ordering::Acquire) {
            return None;
        }
        struct HeldPermit(Arc<AtomicBool>);
        impl Drop for HeldPermit {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        self.permit_held.store(true, Ordering::Release);
        Some(Box::new(HeldPermit(Arc::clone(&self.permit_held))))
    }

    fn on_fast_forward_completed(&self, _new_head: &str) {
        if self.permit_held.load(Ordering::Acquire) {
            self.saw_permit_held_in_callback
                .store(true, Ordering::Release);
        }
    }
}

#[tokio::test]
async fn regression_sol_round4_guards_permits_and_late_cursor_sleep() {
    let tmp = TempDir::new("sol-round4");

    // 1. Concurrent external edit to file 2 during `verify_checkout` (before_recheck)
    //    is caught by handle identity re-verification and rolls back file 1.
    let batch_repo = tmp.path().join("batch-edit-race");
    let f1 = batch_repo.join("localisation/russian/a_l_russian.yml");
    let f2 = batch_repo.join("localisation/russian/b_l_russian.yml");
    write_bom_file(&f1, "l_russian:\n k1:0 \"Один\"\n");
    write_bom_file(&f2, "l_russian:\n k2:0 \"Два\"\n");
    let batch_input = "k1:0 \"Один нов\"\nk2:0 \"Два нов\"";
    let preview = preview_key_replacements(
        &batch_repo,
        batch_input,
        ReplacementLanguage::Russian,
        ReplacementMode::Classic,
    )
    .unwrap();
    let expected: Vec<ExpectedFileHash> = preview
        .files
        .iter()
        .map(|f| ExpectedFileHash {
            path: f.path.clone(),
            hash: f.hash.clone(),
        })
        .collect();
    let verify_calls = AtomicU64::new(0);
    let f2_for_cb = f2.clone();
    let err = apply_key_replacements_checked(
        &batch_repo,
        &["translator".into()],
        batch_input,
        &expected,
        ReplacementLanguage::Russian,
        ReplacementMode::Classic,
        move |rel| {
            // Calls: pre-loop (2), file 1 before_recheck (3), file 2 before_recheck (4).
            let n = verify_calls.fetch_add(1, Ordering::Relaxed) + 1;
            if n == 4 && rel.ends_with("b_l_russian.yml") {
                // Simulate editor saving file 2 while Git HEAD verification runs.
                write_bom_file(&f2_for_cb, "l_russian:\n k2:0 \"Внешняя правка\"\n");
            }
            Ok(())
        },
        |_rel| Ok(()),
    )
    .unwrap_err();
    assert!(
        err.contains("changed during atomic write"),
        "expected identity mismatch error, got: {err}"
    );
    // File 1 must be rolled back to its original content; file 2 keeps external edit.
    assert_eq!(
        fs::read_to_string(&f1).unwrap(),
        "\u{feff}l_russian:\n k1:0 \"Один\"\n"
    );
    assert_eq!(
        fs::read_to_string(&f2).unwrap(),
        "\u{feff}l_russian:\n k2:0 \"Внешняя правка\"\n"
    );

    // 2. SyncHubBridge::try_begin_merge blocks merge when denied, holds permit across
    //    `on_fast_forward_completed` when granted, and `acquire_write_guard` blocks `tick()`.
    let bare = tmp.path().join("bare.git");
    let work_a = tmp.path().join("work-a");
    let work_b = tmp.path().join("work-b");
    let state = tmp.path().join("sync-state");
    fs::create_dir_all(&bare).unwrap();
    git_ok(&bare, &["init", "--bare", "-b", "main"]);
    git_ok(
        tmp.path(),
        &["clone", bare.to_str().unwrap(), work_a.to_str().unwrap()],
    );
    git_ok(&work_a, &["config", "user.name", "Tester"]);
    git_ok(&work_a, &["config", "user.email", "tester@example.com"]);
    write_bom_file(
        &work_a.join("localisation/russian/s_l_russian.yml"),
        "l_russian:\n k:0 \"Раз\"\n",
    );
    git_ok(&work_a, &["add", "."]);
    git_ok(&work_a, &["commit", "-m", "Init"]);
    git_ok(&work_a, &["push", "-u", "origin", "main"]);
    git_ok(
        tmp.path(),
        &["clone", bare.to_str().unwrap(), work_b.to_str().unwrap()],
    );
    git_ok(&work_b, &["config", "user.name", "Tester"]);
    git_ok(&work_b, &["config", "user.email", "tester@example.com"]);
    let base_head = current_git_commit(&work_b).unwrap();

    write_bom_file(
        &work_a.join("localisation/russian/s_l_russian.yml"),
        "l_russian:\n k:0 \"Два\"\n",
    );
    git_ok(&work_a, &["add", "."]);
    git_ok(&work_a, &["commit", "-m", "Upstream"]);
    git_ok(&work_a, &["push"]);
    let upstream_head = current_git_commit(&work_a).unwrap();

    let sync_dir = repository_sync_directory(&state, &work_b);
    fs::create_dir_all(&sync_dir).unwrap();
    fs::write(
        sync_dir.join("settings.json"),
        json!({ "autoFetch": true, "autoPull": true, "intervalMinutes": 1 }).to_string(),
    )
    .unwrap();

    let bridge = Arc::new(PermitTrackingBridge {
        allow_merge: AtomicBool::new(false),
        permit_held: Arc::new(AtomicBool::new(false)),
        saw_permit_held_in_callback: AtomicBool::new(false),
    });
    let svc =
        RepositorySyncService::new(state.clone(), work_b.clone(), "main".into(), bridge.clone());

    // While write guard is held, tick() skips cleanly without modifying HEAD.
    let write_guard = svc.acquire_write_guard().await.unwrap();
    svc.tick().await.unwrap();
    assert_eq!(current_git_commit(&work_b).unwrap(), base_head);
    drop(write_guard);

    // When `try_begin_merge` denies, merge does NOT run and stage becomes `blocked` (`syncing`).
    svc.tick().await.unwrap();
    assert_eq!(current_git_commit(&work_b).unwrap(), base_head);
    assert_eq!(svc.review_status().status.stage, "blocked");
    assert_eq!(
        svc.review_status().status.reason.as_deref(),
        Some("syncing")
    );

    // When `try_begin_merge` grants permit, merge succeeds and permit stays held during callback.
    bridge.allow_merge.store(true, Ordering::Release);
    svc.tick().await.unwrap();
    assert_eq!(current_git_commit(&work_b).unwrap(), upstream_head);
    assert!(bridge.saw_permit_held_in_callback.load(Ordering::Acquire));
    assert!(!bridge.permit_held.load(Ordering::Acquire));

    let write_guard = svc.acquire_write_guard().await.unwrap();
    let mut queued_writer = std::pin::pin!(svc.acquire_write_guard());
    assert!(futures_util::poll!(&mut queued_writer).is_pending());
    svc.stop();
    let refused =
        tokio::time::timeout(std::time::Duration::from_secs(2), svc.acquire_write_guard())
            .await
            .expect("a stopped service refuses new writers without waiting for the lock");
    assert!(refused.is_none());
    drop(write_guard);
    assert!(queued_writer.await.is_none());
    svc.close().await;
    assert!(svc.acquire_write_guard().await.is_none());

    // 3. Late `cursor` message on an inactive tab cancels pending `sleep` and sends
    //    `reviewSessionSleepDenied` without forwarding `cursor` to the backend.
    let ws_repo = tmp.path().join("ws-repo");
    let ws_state = tmp.path().join("ws-state");
    let web_root = tmp.path().join("ws-web");
    fs::create_dir_all(&ws_repo).unwrap();
    fs::create_dir_all(&web_root).unwrap();
    fs::write(web_root.join("index.html"), "<!doctype html>").unwrap();
    let (sleep_started_tx, sleep_started_rx) = oneshot::channel();
    let hub = Arc::new(RetainingSlowSleepHub {
        repo: ws_repo.clone(),
        retained_senders: std::sync::Mutex::new(Vec::new()),
        sleep_started: std::sync::Mutex::new(Some(sleep_started_tx)),
    });
    let server = ReviewServerHandle::start(
        ReviewServerOptions {
            repo: ws_repo.clone(),
            state: ws_state.clone(),
            workspace: "main".into(),
            user: "Tester".into(),
            color: "#6aa9ff".into(),
            web_root,
            review_host_dir: None,
            review_host_exe: None,
        },
        hub.clone(),
        CliApi::new(hub.clone(), ws_state.clone()),
        Arc::new(DiffCache::new(ws_state.join("diff-cache"))),
        None,
        CodexLocalisationAssistant::new(None, None, None),
    )
    .await
    .unwrap();

    let mux_url = format!(
        "ws://127.0.0.1:{}/review-socket?token={}&multiplex=1",
        server.port, server.token
    );
    let mut mux_req = mux_url.into_client_request().unwrap();
    mux_req
        .headers_mut()
        .insert("Origin", server.origin.parse().unwrap());
    let (mut mux_ws, _) = tokio_tungstenite::connect_async(mux_req).await.unwrap();
    for sid in ["tab-1", "tab-2"] {
        mux_ws
            .send(WsMsg::Text(
                json!({ "type": "reviewSession", "sessionId": sid, "operation": "open" })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let _ = mux_ws.next().await.unwrap().unwrap();
    }
    mux_ws
        .send(WsMsg::Text(
            json!({ "type": "reviewSession", "sessionId": "tab-2", "operation": "select" })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    mux_ws
        .send(WsMsg::Text(
            json!({ "type": "reviewSession", "sessionId": "tab-1", "operation": "sleep" })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), sleep_started_rx)
        .await
        .expect("sleep preparation started")
        .expect("sleep preparation signalled readiness");
    // Send a late `cursor` on inactive `tab-1`: must cancel sleep and emit sleepDenied,
    // while NOT forwarding `cursor` to the backend.
    mux_ws
        .send(WsMsg::Text(
            json!({
                "type": "reviewSession",
                "sessionId": "tab-1",
                "operation": "message",
                "message": {
                    "type": "cursor",
                    "path": "localisation/russian/a_l_russian.yml",
                    "positionByte": 0,
                    "anchorByte": 0
                }
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let denied_text = tokio::time::timeout(std::time::Duration::from_secs(2), mux_ws.next())
        .await
        .expect("received sleep denied on late cursor")
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    let denied: Value = serde_json::from_str(&denied_text).unwrap();
    assert_eq!(denied["type"], "reviewSessionSleepDenied");
    assert_eq!(denied["sessionId"], "tab-1");
    assert!(
        hub.retained_senders.lock().unwrap().is_empty(),
        "inactive cursor must not be forwarded to backend"
    );
    let _ = mux_ws.close(None).await;
    server.close().await;
}

#[tokio::test]
async fn live_hub_relays_ehsp_updates_and_preserves_a_conflicting_disk_save() {
    use axum::Json;
    use axum::extract::Query;
    use axum::extract::ws::{Message, WebSocketUpgrade};
    use std::collections::HashMap;
    use std::time::Duration;
    use yrs::{GetString, ReadTxn, Text, Transact};

    const REL: &str = "localisation/russian/test_l_russian.yml";
    const ID: &str = "main:localisation/russian/test_l_russian.yml";
    const INITIAL: &str = "l_russian:\n KEY:0 \"А😀\"\n";
    const EXTERNAL: &str = "l_russian:\n KEY:0 \"Внешняя правка\"\n";

    let tmp = TempDir::new("live-hub");
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    let web = tmp.path().join("review-web");
    let file = repo.join(REL);
    write_bom_file(&file, INITIAL);
    git_ok(&repo, &["init", "-b", "main"]);
    git_ok(&repo, &["config", "user.name", "Tester"]);
    git_ok(&repo, &["config", "user.email", "tester@example.com"]);
    git_ok(&repo, &["add", "."]);
    git_ok(&repo, &["commit", "-m", "Initial"]);
    fs::create_dir_all(&web).unwrap();
    fs::write(web.join("index.html"), "<!doctype html>").unwrap();

    let router = Router::new()
        .route("/health", get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }))
        .route("/api/auth/me", get(|| async {
            Json(json!({"user":{"id":"tester", "displayName":"Tester", "roles":["translator"]}}))
        }))
        .route("/", get(|ws: WebSocketUpgrade, Query(query): Query<HashMap<String, String>>| async move {
            assert_eq!(query.get("document").map(String::as_str), Some(ID));
            let automation = query.get("automation").cloned();
            if automation.as_deref() != Some("1") {
                assert!(query.contains_key("head") && query.contains_key("blob"));
            }
            ws.on_upgrade(move |mut socket| async move {
                let (doc, text) = eaw_agent::crdt::text_document();
                let update = {
                    let mut txn = doc.transact_mut();
                    text.insert(&mut txn, 0, INITIAL);
                    txn.encode_update_v1()
                };
                socket.send(Message::Binary(update.into())).await.unwrap();
                let synced = json!({
                    "type":"synced", "protocol":21, "version":"test", "documentId":ID,
                    "canSeed":false, "reservations":[], "commentThreads":[], "suggestions":[],
                    "presences":[], "directory":[],
                    "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                    "automationReadOnly":automation.as_deref() == Some("1"),
                    "automationWrites":automation.as_deref() == Some("write"),
                });
                socket.send(Message::Text(synced.to_string().into())).await.unwrap();
                while let Some(Ok(frame)) = socket.recv().await {
                    match frame {
                        Message::Binary(bytes) => {
                            let update = eaw_agent::crdt::decode_text_update(&bytes).unwrap();
                            doc.transact_mut().apply_update(update).unwrap();
                        }
                        Message::Text(frame) => {
                            let input: Value = serde_json::from_str(&frame).unwrap();
                            let reply = match input["type"].as_str() {
                                Some("personal-projection-get") => {
                                    let content = text.get_string(&doc.transact());
                                    json!({
                                        "type":"personal-projection", "documentId":ID,
                                        "requestId":input["requestId"], "subjectAuthorId":"tester",
                                        "revision":"projection", "textBase64":BASE64_STANDARD.encode(content),
                                    })
                                }
                                Some("sync-flush") => json!({
                                    "type":"sync-flushed", "requestId":input["requestId"],
                                }),
                                Some("suggestion-create") => {
                                    assert_eq!(automation.as_deref(), Some("write"));
                                    assert_eq!(input["originalText"], "А😀");
                                    assert_eq!(input["replacementText"], "Б😀");
                                    assert_eq!(input["requestId"], input["id"]);
                                    assert!(input["startRelative"].is_string() && input["endRelative"].is_string());
                                    json!({
                                        "type":"discussion-result", "requestId":input["requestId"],
                                        "id":input["id"], "status":"saved",
                                    })
                                }
                                Some("disk-merge-check") => {
                                    let patch = serde_json::from_value(input["textPatches"]["externalText"].clone()).unwrap();
                                    let shared = text.get_string(&doc.transact());
                                    assert_eq!(
                                        eaw_core::merge::wire::decode_merge_text(&shared, &patch).unwrap(),
                                        EXTERNAL,
                                    );
                                    json!({
                                        "type":"disk-merge-result", "requestId":input["requestId"],
                                        "sharedHash":input["sharedHash"], "mergeRevision":"revision",
                                        "stale":false, "conflicts":[{
                                            "conflictId":"conflict", "key":"KEY", "label":"KEY",
                                            "baseLine":INITIAL, "collaborativeLine":shared,
                                            "externalLine":EXTERNAL,
                                        }],
                                    })
                                }
                                _ => continue,
                            };
                            if socket.send(Message::Text(reply.to_string().into())).await.is_err() { break; }
                        }
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
            })
        }));
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", upstream_listener.local_addr().unwrap());
    let upstream_task =
        tokio::spawn(async move { axum::serve(upstream_listener, router).await.unwrap() });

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
    let sync = RepositorySyncService::with_checkout_gate(
        state.clone(),
        repo.clone(),
        "main".into(),
        hub.clone(),
        hub.checkout_gate().clone(),
    );
    let cli = CliApi::new(hub.clone(), state.clone());
    cli.change_settings(Some("write")).await.unwrap();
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
        Some(sync),
        CodexLocalisationAssistant::new(None, None, None),
    )
    .await
    .unwrap();
    let grant = cli
        .create_grant(&json!({"minutes":15,"label":"live test"}), server.port)
        .await
        .unwrap();
    let bearer = grant["token"].as_str().unwrap();
    let preview = cli
        .execute_command(
            bearer,
            server.port,
            json!({
                "command":"preview", "file":REL, "key":"KEY", "text":"Б😀",
            }),
        )
        .await
        .unwrap();
    assert_eq!(preview["diff"], json!({"before":"А😀","after":"Б😀"}));
    let submitted = cli
        .execute_command(
            bearer,
            server.port,
            json!({
                "command":"submit","plan":preview["planId"],
            }),
        )
        .await
        .unwrap();
    assert_eq!(submitted["status"], "saved");
    assert_eq!(submitted["requestId"], preview["planId"]);
    let mut request = format!(
        "ws://127.0.0.1:{}/review-socket?token={}",
        server.port, server.token
    )
    .into_client_request()
    .unwrap();
    request
        .headers_mut()
        .insert("Origin", server.origin.parse().unwrap());
    let (mut client, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    client
        .send(WsMsg::Text(
            json!({
                "type":"open", "path":file, "textBase64":BASE64_STANDARD.encode(INITIAL), "crdt":"yjs-v1",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    let (local, local_text) = eaw_agent::crdt::text_document();
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let frame = client.next().await.unwrap().unwrap();
            let message: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            match message["type"].as_str() {
                Some("documentSync") => {
                    let bytes = BASE64_STANDARD
                        .decode(message["updateBase64"].as_str().unwrap())
                        .unwrap();
                    local
                        .transact_mut()
                        .apply_update(eaw_agent::crdt::decode_text_update(&bytes).unwrap())
                        .unwrap();
                }
                Some("documentReady") => break,
                Some("error") => panic!("{message}"),
                _ => {}
            }
        }
    })
    .await
    .expect("document became ready");
    assert_eq!(local_text.get_string(&local.transact()), INITIAL);
    let update = {
        let mut txn = local.transact_mut();
        let before = txn.state_vector();
        let index = INITIAL.find('😀').unwrap();
        let offset = INITIAL[..index].encode_utf16().count() as u32;
        local_text.insert(&mut txn, offset, "Я");
        txn.encode_diff_v1(&before)
    };
    client.send(WsMsg::Text(json!({
        "type":"reviewUpdate", "path":file, "documentId":ID, "updateBase64":BASE64_STANDARD.encode(update),
    }).to_string().into())).await.unwrap();

    tokio::time::timeout(Duration::from_secs(8), async {
        while !fs::read_to_string(&file).unwrap().contains("АЯ😀") {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("personal projection reached disk");
    write_bom_file(&file, EXTERNAL);
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let frame = client.next().await.unwrap().unwrap();
            let message: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            if message["type"] == "externalConflict" {
                assert_eq!(message["conflictId"], "conflict");
                break;
            }
        }
    })
    .await
    .expect("watcher detected external conflict");
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        format!("\u{feff}{EXTERNAL}")
    );
    hub.close().await;
    server.close().await;
    upstream_task.abort();
}

#[tokio::test]
async fn live_hub_waits_for_a_stable_checkout_before_switching_workspace() {
    let tmp = TempDir::new("workspace-switch");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git_ok(&repo, &["init", "-b", "main"]);
    git_ok(&repo, &["config", "user.name", "Tester"]);
    git_ok(&repo, &["config", "user.email", "tester@example.com"]);
    git_ok(&repo, &["commit", "--allow-empty", "-m", "Initial"]);
    let hub = AgentHub::new(AgentOptions {
        server: "ws://127.0.0.1:3210".into(),
        repo: repo.clone(),
        user: "Tester".into(),
        color: "#6aa9ff".into(),
        token: String::new(),
        workspace: "main".into(),
        workspace_explicit: false,
        state: tmp.path().join("state"),
        use_windows_credentials: false,
        review_host_dir: None,
    })
    .unwrap();
    git_ok(&repo, &["switch", "-c", "next"]);
    hub.refresh_checkout().await;
    assert!(SyncHubBridge::is_workspace_transitioning(&hub));
    assert_eq!(
        SyncHubBridge::active_workspace(&hub).as_deref(),
        Some("main")
    );
    hub.refresh_checkout().await;
    assert!(!SyncHubBridge::is_workspace_transitioning(&hub));
    assert_eq!(
        SyncHubBridge::active_workspace(&hub).as_deref(),
        Some("next")
    );
    hub.close().await;
}

#[tokio::test]
async fn live_hub_handles_legacy_edit_snapshot_activate_and_undo_with_utf8_emoji() {
    use axum::Json;
    use axum::extract::ws::Message;
    use axum::extract::{Query, WebSocketUpgrade};
    use eaw_agent::agent_hub::AgentHub;
    use eaw_agent::config::AgentOptions;
    use std::collections::HashMap;
    use std::time::Duration;
    use yrs::{GetString, Text, Transact};

    const REL: &str = "localisation/russian/legacy_l_russian.yml";
    const ID: &str = "main:localisation/russian/legacy_l_russian.yml";
    const INITIAL: &str = "l_russian:\n KEY:0 \"А😀\"\n";

    let tmp = TempDir::new("legacy-edit");
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    let web = tmp.path().join("web");
    let file = repo.join(REL);
    git_ok(tmp.path(), &["init", "-b", "main", repo.to_str().unwrap()]);
    git_ok(&repo, &["config", "user.name", "Tester"]);
    git_ok(&repo, &["config", "user.email", "tester@example.com"]);
    write_bom_file(&file, INITIAL);
    git_ok(&repo, &["add", "."]);
    git_ok(&repo, &["commit", "-m", "Initial"]);
    fs::create_dir_all(&web).unwrap();
    fs::write(web.join("index.html"), "<!doctype html>").unwrap();

    let saw_presence = Arc::new(AtomicBool::new(false));
    let saw_presence_router = Arc::clone(&saw_presence);
    let router = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"version":"test", "cliAutomation":true})) }),
        )
        .route(
            "/api/auth/me",
            get(|| async {
                Json(json!({"user":{"id":"tester", "displayName":"Tester", "roles":["translator"]}}))
            }),
        )
        .route(
            "/",
            get(move |ws: WebSocketUpgrade, Query(_query): Query<HashMap<String, String>>| {
                let saw_presence = Arc::clone(&saw_presence_router);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        let (doc, text) = eaw_agent::crdt::text_document();
                        let update = {
                            let mut txn = doc.transact_mut();
                            text.insert(&mut txn, 0, INITIAL);
                            txn.encode_update_v1()
                        };
                        socket.send(Message::Binary(update.into())).await.unwrap();
                        let synced = json!({
                            "type":"synced", "protocol":21, "version":"test", "documentId":ID,
                            "canSeed":false, "reservations":[], "commentThreads":[], "suggestions":[],
                            "presences":[], "directory":[],
                            "identity":{"id":"tester","displayName":"Tester","roles":["translator"]},
                        });
                        socket
                            .send(Message::Text(synced.to_string().into()))
                            .await
                            .unwrap();
                        while let Some(Ok(frame)) = socket.recv().await {
                            match frame {
                                Message::Binary(bytes) => {
                                    let upd = eaw_agent::crdt::decode_text_update(&bytes).unwrap();
                                    doc.transact_mut().apply_update(upd).unwrap();
                                }
                                Message::Text(frame) => {
                                    let input: Value = serde_json::from_str(&frame).unwrap();
                                    let reply = match input["type"].as_str() {
                                        Some("personal-projection-get") => {
                                            let content = text.get_string(&doc.transact());
                                            json!({
                                                "type":"personal-projection", "documentId":ID,
                                                "requestId":input["requestId"], "subjectAuthorId":"tester",
                                                "revision":"projection",
                                                "textBase64":BASE64_STANDARD.encode(content),
                                            })
                                        }
                                        Some("sync-flush") => json!({
                                            "type":"sync-flushed", "requestId":input["requestId"],
                                        }),
                                        Some("presence") => {
                                            saw_presence.store(true, Ordering::Release);
                                            continue;
                                        }
                                        _ => continue,
                                    };
                                    if socket
                                        .send(Message::Text(reply.to_string().into()))
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                Message::Close(_) => break,
                                _ => {}
                            }
                        }
                    })
                }
            }),
        );
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("ws://{}", upstream_listener.local_addr().unwrap());
    let upstream_task =
        tokio::spawn(async move { axum::serve(upstream_listener, router).await.unwrap() });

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
        cli,
        Arc::new(DiffCache::new(state.join("diff-cache"))),
        None,
        CodexLocalisationAssistant::new(None, None, None),
    )
    .await
    .unwrap();

    let mut request = format!(
        "ws://127.0.0.1:{}/review-socket?token={}",
        server.port, server.token
    )
    .into_client_request()
    .unwrap();
    request
        .headers_mut()
        .insert("Origin", server.origin.parse().unwrap());
    let (mut client, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    client
        .send(WsMsg::Text(
            json!({
                "type":"open", "path":file, "textBase64":BASE64_STANDARD.encode(INITIAL), "crdt":"yjs-v1",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let frame = client.next().await.unwrap().unwrap();
            let message: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            if message["type"] == "documentReady" {
                break;
            }
        }
    })
    .await
    .expect("document ready");

    // 1. `activate` forwards cursor presence to server.
    let emoji_byte = INITIAL.find('😀').unwrap();
    client
        .send(WsMsg::Text(
            json!({
                "type":"activate", "path":file, "positionByte":emoji_byte, "anchorByte":emoji_byte,
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !saw_presence.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("activate published presence");

    // 2. Invalid mid-UTF-8-codepoint `edit` returns an error cleanly without closing socket.
    client
        .send(WsMsg::Text(
            json!({
                "type":"edit", "path":file,
                "positionByte":emoji_byte + 1, "deleteBytes":0,
                "insertBase64":BASE64_STANDARD.encode("X"),
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let frame = client.next().await.unwrap().unwrap();
            let message: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            if message["type"] == "error" {
                break;
            }
        }
    })
    .await
    .expect("mid-codepoint edit rejected with error");

    // 3. Valid UTF-8 byte-offset `edit` inserts Cyrillic before 😀 and persists to disk.
    client
        .send(WsMsg::Text(
            json!({
                "type":"edit", "path":file,
                "positionByte":emoji_byte, "deleteBytes":0,
                "insertBase64":BASE64_STANDARD.encode("Я"),
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        while !fs::read_to_string(&file).unwrap().contains("АЯ😀") {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("legacy edit persisted to disk");

    // 4. `snapshot` replaces text with minimal single diff and persists to disk.
    const AFTER_SNAPSHOT: &str = "l_russian:\n KEY:0 \"Мир😀!\"\n";
    client
        .send(WsMsg::Text(
            json!({
                "type":"snapshot", "path":file,
                "textBase64":BASE64_STANDARD.encode(AFTER_SNAPSHOT),
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        while !fs::read_to_string(&file).unwrap().contains("Мир😀!") {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("legacy snapshot persisted to disk");

    // 5. `undo` rolls back the snapshot/edit group tracked under client origin.
    client
        .send(WsMsg::Text(
            json!({ "type":"undo", "path":file }).to_string().into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        while fs::read_to_string(&file).unwrap().contains("Мир😀!") {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("undo reverted legacy edit/snapshot");

    hub.close().await;
    server.close().await;
    upstream_task.abort();
}
