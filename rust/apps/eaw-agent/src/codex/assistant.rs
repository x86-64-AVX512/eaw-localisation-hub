//! Localisation AI proofreading assistant orchestrating Codex CLI and DeepSeek/Kimi providers
//! (`codex-localisation.mjs`, `codex-review-account.mjs`).

use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use eaw_core::ai_localisation::{
    AI_AUTO_INTERVAL_MS, AiRequest, LOCALISATION_AI_MODEL, ProofreadingLanguage,
    ProofreadingProvider as CoreProvider, ai_output_schema, ai_request, ai_suggestions,
};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use url::Url;
use uuid::Uuid;

use super::AI_LOCALISATION_INSTRUCTIONS;
use super::executable::codex_executable;
use super::provider::{ProofreadingProvider, ProviderStatus, TokenUsage};
use super::rpc::CodexRpc;
use super::usage::{ReviewRateLimits, review_rate_limits};

const MAX_CACHED_SENTENCES: usize = 1024;
const CONTEXT_TARGET_TOKENS: u64 = 24_000;
const LOGIN_ERROR: &str = "Не удалось войти в Codex. Попробуйте ещё раз.";

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexAccountStatus {
    pub model: String,
    pub signed_in: bool,
    pub email: String,
    pub login_pending: bool,
    pub login_failed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextStatus {
    pub used_tokens: u64,
    pub rollover_tokens: u64,
    pub model_window_tokens: Option<u64>,
    pub idle_reset_at: Option<u64>,
    pub active: bool,
    pub estimated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexUsageStatus {
    pub context: ContextStatus,
    pub rate_limits: Option<ReviewRateLimits>,
    pub signed_in: bool,
    pub live: bool,
}

#[derive(Debug, Clone)]
struct CachedCorrection {
    text: String,
    reason: String,
}

struct Conversation {
    worker: Arc<CodexRpc>,
    thread_id: String,
    tokens: u64,
    limit: u64,
    context_window: Option<u64>,
    estimated: bool,
}

struct BusyGuard(Arc<AtomicBool>);

impl BusyGuard {
    fn try_acquire(flag: &Arc<AtomicBool>) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(Arc::clone(flag)))
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct AssistantState {
    worker: Option<Arc<CodexRpc>>,
    starting_worker: Option<Arc<CodexRpc>>,
    closing_workers: Vec<Arc<CodexRpc>>,
    thread_config: Value,
    conversation: Option<Conversation>,
    last_rate_limits: Option<ReviewRateLimits>,
    signed_in: bool,
    login_pending_id: Option<String>,
    login_watcher: Option<tokio::task::JoinHandle<()>>,
    login_failed: bool,
    last_generation: Option<Instant>,
    automatic_results: IndexMap<String, Option<CachedCorrection>>,
    closed: bool,
}

fn base_codex_config() -> Vec<(String, Value)> {
    vec![
        ("model_provider".into(), json!("openai")),
        ("notify".into(), json!([])),
        ("developer_instructions".into(), json!("")),
        ("model_reasoning_effort".into(), json!("low")),
        ("project_doc_max_bytes".into(), json!(0)),
        ("skills.include_instructions".into(), json!(false)),
        ("features.shell_tool".into(), json!(false)),
        ("features.shell_snapshot".into(), json!(false)),
        ("features.plugins".into(), json!(false)),
        ("features.apps".into(), json!(false)),
        ("features.hooks".into(), json!(false)),
        ("features.multi_agent".into(), json!(false)),
        ("features.view_image".into(), json!(false)),
        ("features.code_mode_host".into(), json!(false)),
        ("features.browser_use".into(), json!(false)),
        ("features.computer_use".into(), json!(false)),
        ("features.image_generation".into(), json!(false)),
        ("features.sleep_tool".into(), json!(false)),
        ("features.workspace_dependencies".into(), json!(false)),
        ("features.skip_host_skill_discovery".into(), json!(true)),
        ("personality".into(), json!("none")),
        ("web_search".into(), json!("disabled")),
    ]
}

/// Validates and opens a ChatGPT OAuth URL in the user's system browser.
pub fn open_codex_login_in_browser(raw_url: &str) -> Result<(), String> {
    let parsed = Url::parse(raw_url).map_err(|_| LOGIN_ERROR.to_owned())?;
    let origin = parsed.origin().ascii_serialization();
    if !matches!(
        origin.as_str(),
        "https://auth.openai.com" | "https://chatgpt.com"
    ) || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(LOGIN_ERROR.into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", parsed.as_str()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|_| LOGIN_ERROR.to_owned())?;
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("xdg-open")
            .arg(parsed.as_str())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| LOGIN_ERROR.to_owned())?;
    }
    Ok(())
}

#[derive(Clone)]
pub struct CodexLocalisationAssistant {
    profile_dir: Option<PathBuf>,
    deepseek: ProofreadingProvider,
    kimi: ProofreadingProvider,
    busy: Arc<AtomicBool>,
    start_lock: Arc<Mutex<()>>,
    spawn_lock: Arc<Mutex<()>>,
    state: Arc<Mutex<AssistantState>>,
}

fn provider_name(p: CoreProvider) -> &'static str {
    match p {
        CoreProvider::Codex => "codex",
        CoreProvider::Deepseek => "deepseek",
        CoreProvider::Kimi => "kimi",
    }
}

fn lang_name(l: ProofreadingLanguage) -> &'static str {
    match l {
        ProofreadingLanguage::Russian => "russian",
        ProofreadingLanguage::English => "english",
    }
}

impl CodexLocalisationAssistant {
    pub fn new(
        profile_dir: Option<PathBuf>,
        deepseek_url: Option<String>,
        kimi_url: Option<String>,
    ) -> Self {
        Self {
            profile_dir,
            deepseek: ProofreadingProvider::new(CoreProvider::Deepseek, deepseek_url),
            kimi: ProofreadingProvider::new(CoreProvider::Kimi, kimi_url),
            busy: Arc::new(AtomicBool::new(false)),
            start_lock: Arc::new(Mutex::new(())),
            spawn_lock: Arc::new(Mutex::new(())),
            state: Arc::new(Mutex::new(AssistantState {
                worker: None,
                starting_worker: None,
                closing_workers: Vec::new(),
                thread_config: Value::Object(Default::default()),
                conversation: None,
                last_rate_limits: None,
                signed_in: false,
                login_pending_id: None,
                login_watcher: None,
                login_failed: false,
                last_generation: None,
                automatic_results: IndexMap::new(),
                closed: false,
            })),
        }
    }

    fn provider(&self, id: CoreProvider) -> Option<&ProofreadingProvider> {
        match id {
            CoreProvider::Deepseek => Some(&self.deepseek),
            CoreProvider::Kimi => Some(&self.kimi),
            CoreProvider::Codex => None,
        }
    }

    pub fn external_status(&self, provider: CoreProvider) -> Result<ProviderStatus, String> {
        self.provider(provider)
            .map(ProofreadingProvider::status)
            .ok_or_else(|| "Неизвестный провайдер ИИ.".to_owned())
    }

    pub async fn set_provider_key(
        &self,
        provider: CoreProvider,
        key: Option<&str>,
    ) -> Result<ProviderStatus, String> {
        let Some(ext) = self.provider(provider) else {
            return Err("Неизвестный провайдер ИИ.".into());
        };
        if self.state.lock().await.closed {
            return Err("Запрос ИИ отменён.".into());
        }
        let Some(_busy_guard) = BusyGuard::try_acquire(&self.busy) else {
            return Err("Дождитесь завершения текущего запроса ИИ.".into());
        };
        let outcome = ext.set_key(key).await;
        if outcome.is_ok() {
            let mut g = self.state.lock().await;
            let prefix = format!("{}\0", provider_name(provider));
            g.automatic_results.retain(|k, _| !k.starts_with(&prefix));
        }
        outcome
    }

    async fn start_worker(&self) -> Result<Arc<CodexRpc>, String> {
        let _start_guard = self.start_lock.lock().await;
        {
            let g = self.state.lock().await;
            if g.closed {
                return Err("Запрос ИИ отменён.".into());
            }
            if let Some(w) = &g.worker
                && !w.is_closed()
            {
                return Ok(Arc::clone(w));
            }
        }

        let exe = codex_executable()?;
        if let Some(profile) = &self.profile_dir {
            fs::create_dir_all(profile).map_err(|e| e.to_string())?;
        }
        let cwd = std::env::temp_dir().join(format!("eaw-codex-localisation-{}", Uuid::new_v4()));
        fs::create_dir_all(&cwd).map_err(|e| e.to_string())?;
        struct CwdGuard(Option<PathBuf>);
        impl Drop for CwdGuard {
            fn drop(&mut self) {
                if let Some(p) = &self.0 {
                    let _ = fs::remove_dir_all(p);
                }
            }
        }
        let mut cwd_guard = CwdGuard(Some(cwd.clone()));

        let mut cfg = base_codex_config();
        if self.profile_dir.is_some() {
            cfg.push(("cli_auth_credentials_store".into(), json!("file")));
        }

        let worker = {
            // Serialize spawn + registration with `close()` so shutdown can never
            // miss a freshly spawned child process between `spawn()` and registration.
            let _spawn_guard = self.spawn_lock.lock().await;
            let mut g = self.state.lock().await;
            if g.closed {
                return Err("Запрос ИИ отменён.".into());
            }
            let worker = CodexRpc::spawn(&exe, cwd, self.profile_dir.as_deref(), &cfg)?;
            // Once spawned, CodexRpc's child lifecycle task owns temp cwd cleanup.
            cwd_guard.0 = None;
            g.starting_worker = Some(Arc::clone(&worker));
            worker
        };

        // Guard is created immediately (before the next `.await`) so cancelling
        // startup closes the worker and records it in `closing_workers` for `close()`.
        struct WorkerInitGuard {
            worker: Option<Arc<CodexRpc>>,
            state: Arc<Mutex<AssistantState>>,
        }
        impl Drop for WorkerInitGuard {
            fn drop(&mut self) {
                if let Some(w) = self.worker.take() {
                    w.close("Запрос ИИ отменён.");
                    if let Ok(mut g) = self.state.try_lock() {
                        if g.starting_worker
                            .as_ref()
                            .is_some_and(|s| Arc::ptr_eq(s, &w))
                        {
                            g.starting_worker = None;
                        }
                        g.closing_workers.push(w);
                    }
                }
            }
        }
        let mut init_guard = WorkerInitGuard {
            worker: Some(Arc::clone(&worker)),
            state: Arc::clone(&self.state),
        };

        worker.initialise().await?;
        let settings = worker
            .call(
                "config/read",
                Some(json!({ "includeLayers": false })),
                Duration::from_secs(10),
            )
            .await?;
        let mut mcp_disable = serde_json::Map::new();
        if let Some(servers) = settings
            .get("config")
            .and_then(|c| c.get("mcp_servers"))
            .and_then(Value::as_object)
        {
            for name in servers.keys() {
                mcp_disable.insert(name.clone(), json!({ "enabled": false }));
            }
        }
        let mut thread_cfg = serde_json::Map::new();
        for (k, v) in base_codex_config() {
            thread_cfg.insert(k, v);
        }
        thread_cfg.insert("mcp_servers".into(), Value::Object(mcp_disable));

        let mut g = self.state.lock().await;
        if g.starting_worker
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(s, &worker))
        {
            g.starting_worker = None;
        }
        if g.closed {
            return Err("Запрос ИИ отменён.".into());
        }
        init_guard.worker = None;
        g.worker = Some(Arc::clone(&worker));
        g.thread_config = Value::Object(thread_cfg);
        Ok(worker)
    }

    pub async fn status(&self) -> Result<CodexAccountStatus, String> {
        let worker = self.start_worker().await?;
        let raw = worker
            .call(
                "account/read",
                Some(json!({ "refreshToken": false })),
                Duration::from_secs(5),
            )
            .await?;
        let account = raw.get("account");
        let signed_in =
            account.and_then(|a| a.get("type")).and_then(Value::as_str) == Some("chatgpt");
        let email = if signed_in {
            account
                .and_then(|a| a.get("email"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        } else {
            String::new()
        };
        let mut g = self.state.lock().await;
        g.signed_in = signed_in;
        if !signed_in {
            g.last_rate_limits = None;
        }
        Ok(CodexAccountStatus {
            model: LOCALISATION_AI_MODEL.to_owned(),
            signed_in,
            email,
            login_pending: g.login_pending_id.is_some(),
            login_failed: g.login_failed && !signed_in,
        })
    }

    pub async fn usage(&self) -> CodexUsageStatus {
        let busy = self.busy.load(Ordering::Acquire);
        let (worker_opt, signed_in, pending) = {
            let g = self.state.lock().await;
            (g.worker.clone(), g.signed_in, g.login_pending_id.is_some())
        };
        if let Some(worker) = worker_opt
            && !worker.is_closed()
            && signed_in
            && !busy
            && !pending
            && let Ok(raw) = worker
                .call("account/rateLimits/read", None, Duration::from_secs(5))
                .await
        {
            let parsed = review_rate_limits(&raw);
            let mut g = self.state.lock().await;
            g.last_rate_limits = Some(parsed);
        }

        let g = self.state.lock().await;
        let live = g.worker.as_ref().is_some_and(|w| !w.is_closed());
        let conv = g.conversation.as_ref().filter(|c| !c.worker.is_closed());
        CodexUsageStatus {
            context: ContextStatus {
                used_tokens: conv.map_or(0, |c| c.tokens),
                rollover_tokens: conv.map_or(CONTEXT_TARGET_TOKENS, |c| c.limit),
                model_window_tokens: conv.and_then(|c| c.context_window),
                idle_reset_at: None,
                active: conv.is_some(),
                estimated: conv.is_some_and(|c| c.estimated),
            },
            rate_limits: g.last_rate_limits.clone(),
            signed_in: g.signed_in,
            live,
        }
    }

    pub async fn change_account(&self, action: &str) -> Result<CodexAccountStatus, String> {
        if self.profile_dir.is_none() {
            return Err("Отдельный профиль Codex для Review недоступен.".into());
        }
        let Some(_busy_guard) = BusyGuard::try_acquire(&self.busy) else {
            return Err("Дождитесь завершения текущего запроса ИИ.".into());
        };
        match action {
            "login" => self.login_codex().await,
            "cancel-login" => self.cancel_codex_login().await,
            "logout" => self.logout_codex().await,
            _ => Err("Неизвестная команда аккаунта Codex.".into()),
        }
    }

    async fn login_codex(&self) -> Result<CodexAccountStatus, String> {
        let current = self.status().await?;
        if current.signed_in || current.login_pending {
            return Ok(current);
        }
        let worker = self.start_worker().await?;
        // Subscribe BEFORE `account/login/start` so fast completion notifications are never missed.
        let mut rx = worker.subscribe();
        let res = worker
            .call(
                "account/login/start",
                Some(json!({ "type": "chatgpt" })),
                Duration::from_secs(10),
            )
            .await
            .map_err(|_| LOGIN_ERROR.to_owned())?;
        let login_id = res
            .get("loginId")
            .and_then(Value::as_str)
            .ok_or_else(|| LOGIN_ERROR.to_owned())?
            .to_owned();
        let auth_url = res
            .get("authUrl")
            .and_then(Value::as_str)
            .ok_or_else(|| LOGIN_ERROR.to_owned())?;
        {
            let mut g = self.state.lock().await;
            g.login_pending_id = Some(login_id.clone());
            g.login_failed = false;
        }
        if let Err(err) = open_codex_login_in_browser(auth_url) {
            let mut g = self.state.lock().await;
            g.login_pending_id = None;
            g.login_failed = true;
            worker.close(&err);
            return Err(err);
        }

        // Watch completion notification asynchronously with 5-minute timeout.
        let state = Arc::clone(&self.state);
        let worker_for_watch = Arc::clone(&worker);
        let watcher = tokio::spawn(async move {
            let watched = tokio::time::timeout(Duration::from_secs(5 * 60), async {
                loop {
                    let msg = match rx.recv().await {
                        Ok(msg) => msg,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            if let Ok(raw) = worker_for_watch
                                .call(
                                    "account/read",
                                    Some(json!({ "refreshToken": false })),
                                    Duration::from_secs(5),
                                )
                                .await
                            {
                                let email = raw
                                    .get("account")
                                    .and_then(|a| a.get("email"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .trim();
                                if !email.is_empty() {
                                    let mut g = state.lock().await;
                                    let same_worker = g
                                        .worker
                                        .as_ref()
                                        .is_some_and(|w| Arc::ptr_eq(w, &worker_for_watch));
                                    if same_worker
                                        && g.login_pending_id.as_deref() == Some(login_id.as_str())
                                    {
                                        g.login_pending_id = None;
                                        g.login_failed = false;
                                    }
                                    break;
                                }
                            }
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            let mut g = state.lock().await;
                            let same_worker = g
                                .worker
                                .as_ref()
                                .is_some_and(|w| Arc::ptr_eq(w, &worker_for_watch));
                            if same_worker
                                && g.login_pending_id.as_deref() == Some(login_id.as_str())
                            {
                                g.login_pending_id = None;
                                g.login_failed = true;
                            }
                            break;
                        }
                    };
                    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                    if method == "local/closed" {
                        let mut g = state.lock().await;
                        let same_worker = g
                            .worker
                            .as_ref()
                            .is_some_and(|w| Arc::ptr_eq(w, &worker_for_watch));
                        if same_worker && g.login_pending_id.as_deref() == Some(login_id.as_str()) {
                            g.login_pending_id = None;
                            g.login_failed = true;
                        }
                        break;
                    }
                    if method == "account/login/completed"
                        && msg["params"].get("loginId").and_then(Value::as_str)
                            == Some(login_id.as_str())
                    {
                        let ok = msg["params"]
                            .get("success")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let mut g = state.lock().await;
                        let same_worker = g
                            .worker
                            .as_ref()
                            .is_some_and(|w| Arc::ptr_eq(w, &worker_for_watch));
                        if same_worker && g.login_pending_id.as_deref() == Some(login_id.as_str()) {
                            g.login_pending_id = None;
                            g.login_failed = !ok;
                        }
                        break;
                    }
                }
            })
            .await;
            if watched.is_err() {
                let should_close = {
                    let mut g = state.lock().await;
                    let same_worker = g
                        .worker
                        .as_ref()
                        .is_some_and(|w| Arc::ptr_eq(w, &worker_for_watch));
                    if same_worker && g.login_pending_id.as_deref() == Some(login_id.as_str()) {
                        g.login_pending_id = None;
                        g.login_failed = true;
                        true
                    } else {
                        false
                    }
                };
                if should_close {
                    worker_for_watch.close("Превышено время ожидания входа в Codex.");
                }
            }
        });
        {
            let mut g = self.state.lock().await;
            if let Some(prev) = g.login_watcher.replace(watcher) {
                prev.abort();
            }
        }

        self.status().await
    }

    async fn cancel_codex_login(&self) -> Result<CodexAccountStatus, String> {
        let (login_id, prev_watcher) = {
            let mut g = self.state.lock().await;
            (g.login_pending_id.take(), g.login_watcher.take())
        };
        if let Some(w) = prev_watcher {
            w.abort();
        }
        if let Some(id) = login_id {
            let worker = self.start_worker().await?;
            let _ = worker
                .call(
                    "account/login/cancel",
                    Some(json!({ "loginId": id })),
                    Duration::from_secs(5),
                )
                .await;
        }
        self.status().await
    }

    async fn logout_codex(&self) -> Result<CodexAccountStatus, String> {
        let _ = self.cancel_codex_login().await;
        if let Ok(worker) = self.start_worker().await {
            let _ = worker
                .call("account/logout", None, Duration::from_secs(5))
                .await;
            worker.close("logout");
        }
        let mut g = self.state.lock().await;
        g.signed_in = false;
        g.login_failed = false;
        g.last_rate_limits = None;
        g.conversation = None;
        g.last_generation = None;
        g.automatic_results.retain(|k, _| !k.starts_with("codex\0"));
        Ok(CodexAccountStatus {
            model: LOCALISATION_AI_MODEL.to_owned(),
            signed_in: false,
            email: String::new(),
            login_pending: false,
            login_failed: false,
        })
    }

    pub async fn run(&self, raw_body: &Value, provider: CoreProvider) -> Result<Value, String> {
        let request: AiRequest = ai_request(raw_body)?;
        let is_automatic = request.automatic == Some(true);
        let started = Instant::now();
        let cache_key = |text: &str| {
            format!(
                "{}\0{}\0{text}",
                provider_name(provider),
                lang_name(request.language)
            )
        };

        let mut suggestions_by_text: IndexMap<String, Option<CachedCorrection>> = IndexMap::new();
        let mut to_check = Vec::new();
        let mut to_check_seen = IndexMap::new();

        {
            let mut g = self.state.lock().await;
            if g.closed {
                return Err("Запрос ИИ отменён.".into());
            }
            if provider == CoreProvider::Codex && g.login_pending_id.is_some() {
                return Err("Дождитесь завершения входа в Codex.".into());
            }
            if is_automatic {
                for entry in &request.entries {
                    let key = cache_key(&entry.text);
                    if let Some(cached) = g.automatic_results.shift_remove(&key) {
                        g.automatic_results.insert(key, cached.clone());
                        suggestions_by_text.insert(entry.text.clone(), cached);
                    } else if !to_check_seen.contains_key(&entry.text) {
                        to_check_seen.insert(entry.text.clone(), ());
                        to_check.push(entry.clone());
                    }
                }
                if to_check.is_empty() {
                    let out = collect_automatic_suggestions(&request, &suggestions_by_text);
                    return Ok(format_run_output(provider, out, 0, None));
                }
                if self.busy.load(Ordering::Acquire) {
                    return Ok(json!({ "retryAfterMs": AI_AUTO_INTERVAL_MS }));
                }
                if let Some(last) = g.last_generation {
                    let elapsed = last.elapsed().as_millis() as u64;
                    if elapsed < AI_AUTO_INTERVAL_MS {
                        return Ok(json!({ "retryAfterMs": AI_AUTO_INTERVAL_MS - elapsed }));
                    }
                }
            }
        }
        let Some(_busy_guard) = BusyGuard::try_acquire(&self.busy) else {
            return if is_automatic {
                Ok(json!({ "retryAfterMs": AI_AUTO_INTERVAL_MS }))
            } else {
                Err("Дождитесь завершения текущего запроса ИИ.".into())
            };
        };

        let entries = if is_automatic {
            to_check
        } else {
            request.entries.clone()
        };
        let prompt_req = AiRequest {
            mode: request.mode.clone(),
            language: request.language,
            automatic: request.automatic,
            entries: entries.clone(),
        };
        let input_json = serde_json::to_string(&json!({
            "mode": prompt_req.mode,
            "language": prompt_req.language,
            "entries": prompt_req.entries,
        }))
        .map_err(|e| e.to_string())?;

        let gen_output = if let Some(ext) = self.provider(provider) {
            {
                self.state.lock().await.last_generation = Some(Instant::now());
            }
            ext.generate(&input_json).await?
        } else {
            self.generate_codex(&input_json).await?
        };

        let parsed_json: Value = serde_json::from_str(&gen_output.text).map_err(|_| {
            if provider == CoreProvider::Codex {
                "Codex вернул некорректный ответ. Повторите запрос.".to_owned()
            } else {
                "Провайдер ИИ вернул некорректный ответ.".to_owned()
            }
        })?;

        let validated = ai_suggestions(&parsed_json, &prompt_req)?;
        let duration_ms = started.elapsed().as_millis() as u64;

        let mut g = self.state.lock().await;
        if !is_automatic {
            return Ok(format_run_output(
                provider,
                validated
                    .into_iter()
                    .map(|s| json!({ "key": s.key, "text": s.text, "reason": s.reason }))
                    .collect(),
                duration_ms,
                gen_output.usage.as_ref(),
            ));
        }

        let by_key: IndexMap<String, CachedCorrection> = validated
            .into_iter()
            .map(|s| {
                (
                    s.key,
                    CachedCorrection {
                        text: s.text,
                        reason: s.reason,
                    },
                )
            })
            .collect();
        for entry in &entries {
            let corr = by_key.get(&entry.key).cloned();
            suggestions_by_text.insert(entry.text.clone(), corr.clone());
            if g.automatic_results.len() >= MAX_CACHED_SENTENCES {
                g.automatic_results.shift_remove_index(0);
            }
            g.automatic_results.insert(cache_key(&entry.text), corr);
        }
        let out = collect_automatic_suggestions(&request, &suggestions_by_text);
        Ok(format_run_output(
            provider,
            out,
            duration_ms,
            gen_output.usage.as_ref(),
        ))
    }

    async fn generate_codex(
        &self,
        input: &str,
    ) -> Result<super::provider::GenerationOutput, String> {
        let st = self.status().await?;
        if !st.signed_in {
            return Err("Войдите в Codex в окне «Орфография и грамматика (тест)».".into());
        }
        let worker = self.start_worker().await?;
        let need_new_thread = {
            let g = self.state.lock().await;
            match &g.conversation {
                Some(c) => {
                    !Arc::ptr_eq(&c.worker, &worker)
                        || c.tokens + (input.len() as u64).div_ceil(2) >= c.limit
                }
                None => true,
            }
        };
        let thread_id = if need_new_thread {
            let cfg = { self.state.lock().await.thread_config.clone() };
            let started = worker
                .call(
                    "thread/start",
                    Some(json!({
                        "model": LOCALISATION_AI_MODEL,
                        "modelProvider": "openai",
                        "cwd": worker.cwd().to_string_lossy(),
                        "ephemeral": true,
                        "sandbox": "read-only",
                        "approvalPolicy": "never",
                        "baseInstructions": AI_LOCALISATION_INSTRUCTIONS,
                        "developerInstructions": "",
                        "config": cfg,
                    })),
                    Duration::from_secs(10),
                )
                .await?;
            let id = started["thread"]["id"]
                .as_str()
                .ok_or_else(|| "Codex не создал тред.".to_owned())?
                .to_owned();
            let mut g = self.state.lock().await;
            g.conversation = Some(Conversation {
                worker: Arc::clone(&worker),
                thread_id: id.clone(),
                tokens: 0,
                limit: CONTEXT_TARGET_TOKENS,
                context_window: None,
                estimated: false,
            });
            id
        } else {
            self.state
                .lock()
                .await
                .conversation
                .as_ref()
                .unwrap()
                .thread_id
                .clone()
        };

        {
            self.state.lock().await.last_generation = Some(Instant::now());
        }
        // Abort worker if caller cancels an active turn mid-flight (matching JS signal abort).
        struct TurnCancelGuard(Option<Arc<CodexRpc>>);
        impl Drop for TurnCancelGuard {
            fn drop(&mut self) {
                if let Some(w) = self.0.take() {
                    w.close("Запрос ИИ отменён.");
                }
            }
        }
        let mut turn_guard = TurnCancelGuard(Some(Arc::clone(&worker)));
        let schema = ai_output_schema();
        let output = worker
            .generate(&thread_id, input, &schema, LOCALISATION_AI_MODEL)
            .await?;
        turn_guard.0 = None;

        let mut g = self.state.lock().await;
        if let Some(conv) = g.conversation.as_mut() {
            if let Some(u) = &output.usage {
                conv.tokens = u.input_tokens + u.output_tokens;
                conv.estimated = false;
            } else {
                conv.tokens += ((input.len() + output.text.len()) as u64).div_ceil(2);
                conv.estimated = true;
            }
            if let Some(cw) = output.context_window {
                conv.context_window = Some(cw);
                conv.limit = CONTEXT_TARGET_TOKENS.min((cw * 4) / 5);
            }
        }
        Ok(output)
    }

    pub async fn close(&self) -> Result<(), String> {
        // Hold `spawn_lock` while marking `closed` and draining worker handles so
        // no concurrent `CodexRpc::spawn` can register after `close()` snapshots state.
        let (workers, watcher) = {
            let _spawn_guard = self.spawn_lock.lock().await;
            let mut g = self.state.lock().await;
            g.closed = true;
            g.conversation = None;
            g.login_pending_id = None;
            let mut workers = std::mem::take(&mut g.closing_workers);
            if let Some(w) = g.worker.take() {
                workers.push(w);
            }
            if let Some(w) = g.starting_worker.take() {
                workers.push(w);
            }
            (workers, g.login_watcher.take())
        };
        if let Some(w) = watcher {
            w.abort();
        }
        let mut errors = Vec::new();
        for w in workers {
            w.close("Запрос ИИ отменён.");
            if let Err(err) = w.wait_closed().await {
                errors.push(err);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

fn collect_automatic_suggestions(
    request: &AiRequest,
    by_text: &IndexMap<String, Option<CachedCorrection>>,
) -> Vec<Value> {
    request
        .entries
        .iter()
        .filter_map(|e| {
            by_text.get(&e.text).and_then(|opt| opt.as_ref()).map(|c| {
                json!({
                    "key": e.key,
                    "text": c.text,
                    "reason": c.reason,
                })
            })
        })
        .collect()
}

fn format_run_output(
    provider: CoreProvider,
    suggestions: Vec<Value>,
    duration_ms: u64,
    usage: Option<&TokenUsage>,
) -> Value {
    let mut usage_obj = serde_json::Map::new();
    usage_obj.insert(
        "inputTokens".into(),
        json!(usage.map_or(0, |u| u.input_tokens)),
    );
    usage_obj.insert(
        "outputTokens".into(),
        json!(usage.map_or(0, |u| u.output_tokens)),
    );
    if let Some(cached) = usage.and_then(|u| u.cached_input_tokens) {
        usage_obj.insert("cachedInputTokens".into(), json!(cached));
    }
    json!({
        "model": provider.model_id(),
        "suggestions": suggestions,
        "durationMs": if usage.is_some() { duration_ms } else { 0 },
        "usage": Value::Object(usage_obj),
    })
}
