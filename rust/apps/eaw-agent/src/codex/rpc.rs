//! Newline-delimited JSON-RPC 2.0 client over `codex app-server --listen stdio://` (`codex-rpc.mjs`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eaw_core::constants::DISPLAY_VERSION;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use super::provider::{GenerationOutput, TokenUsage};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_RPC_LINE_BYTES: usize = 512 * 1024;
const MAX_AGENT_MESSAGE_BYTES: usize = 256 * 1024;

const STRIPPED_CODEX_ENV: &[&str] = &[
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "CODEX_ACCESS_TOKEN",
    "CODEX_THREAD_ID",
    "CODEX_PARENT_THREAD_ID",
];

pub fn codex_failure(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    if lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("usage limit")
        || lower.contains("usage_limit")
        || lower.contains("quota")
    {
        return "Достигнут лимит Codex. Повторите запрос позже.".into();
    }
    if lower.contains("unauthorized")
        || lower.contains("not logged")
        || lower.contains("not_logged")
        || lower.contains("sign in")
        || lower.contains("sign_in")
        || lower.contains("401")
    {
        return "Войдите в Codex CLI через свой аккаунт ChatGPT.".into();
    }
    if lower.contains("model")
        && (lower.contains("not") || lower.contains("unsupported") || lower.contains("unavailable"))
    {
        return "GPT-6 Luna недоступна этому аккаунту.".into();
    }
    "Запрос Codex завершился с ошибкой. Проверьте вход и подключение к сети.".into()
}

type PendingCalls = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

pub struct CodexRpc {
    cwd: PathBuf,
    closed: Arc<AtomicBool>,
    sequence: AtomicU64,
    outbound: mpsc::UnboundedSender<String>,
    pending: PendingCalls,
    notifications: broadcast::Sender<Value>,
    close_tx: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    done_rx: watch::Receiver<Option<Result<(), String>>>,
}

impl CodexRpc {
    pub fn spawn(
        executable: &Path,
        cwd: PathBuf,
        profile_dir: Option<&Path>,
        config: &[(String, Value)],
    ) -> Result<Arc<Self>, String> {
        let mut args = vec![
            "app-server".to_owned(),
            "--listen".to_owned(),
            "stdio://".to_owned(),
        ];
        for (key, value) in config {
            args.push("-c".into());
            args.push(format!("{key}={value}"));
        }

        let mut cmd = tokio::process::Command::new(executable);
        cmd.args(&args)
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for var in STRIPPED_CODEX_ENV {
            cmd.env_remove(var);
        }
        if let Some(profile) = profile_dir {
            cmd.env("CODEX_HOME", profile);
        }
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd.spawn().map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                "Codex CLI не найден. Установите Codex CLI и войдите через ChatGPT.".to_owned()
            } else {
                codex_failure("")
            }
        })?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| codex_failure("stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| codex_failure("stdout unavailable"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| codex_failure("stderr unavailable"))?;

        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();
        let pending: PendingCalls = Arc::new(Mutex::new(HashMap::new()));
        let (notif_tx, _) = broadcast::channel::<Value>(256);
        let closed = Arc::new(AtomicBool::new(false));
        let (close_tx, close_rx) = oneshot::channel::<()>();
        let (done_tx, done_rx) = watch::channel::<Option<Result<(), String>>>(None);

        let rpc = Arc::new(Self {
            cwd: cwd.clone(),
            closed: Arc::clone(&closed),
            sequence: AtomicU64::new(0),
            outbound: outbound_tx.clone(),
            pending: Arc::clone(&pending),
            notifications: notif_tx.clone(),
            close_tx: Arc::new(Mutex::new(Some(close_tx))),
            done_rx,
        });

        // Writer task.
        tokio::spawn(async move {
            while let Some(line) = outbound_rx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                let _ = stdin.flush().await;
            }
        });

        // Drain stderr so child never blocks.
        tokio::spawn(async move {
            let mut stderr = stderr;
            let mut sink = [0u8; 4096];
            while let Ok(n) = stderr.read(&mut sink).await {
                if n == 0 {
                    break;
                }
            }
        });

        // Child lifecycle + temp cwd cleanup after Windows releases handle.
        let cleanup_cwd = cwd;
        let closed_child = Arc::clone(&closed);
        let pending_child = Arc::clone(&pending);
        let notif_child = notif_tx.clone();
        let close_tx_holder = Arc::clone(&rpc.close_tx);
        tokio::spawn(async move {
            let mut cleanup_err: Option<String> = None;
            tokio::select! {
                _ = close_rx => {
                    let _ = child.start_kill();
                    if let Err(e) = child.wait().await {
                        cleanup_err = Some(format!("Failed waiting for Codex exit: {e}"));
                    }
                }
                res = child.wait() => {
                    if let Err(e) = res {
                        cleanup_err = Some(format!("Failed waiting for Codex exit: {e}"));
                    }
                }
            }
            close_and_fail(
                &closed_child,
                &pending_child,
                &notif_child,
                &close_tx_holder,
                &codex_failure(""),
            );
            if cleanup_cwd.parent() == Some(std::env::temp_dir().as_path())
                && cleanup_cwd
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("eaw-codex-localisation-"))
            {
                let mut last_rm_err: Option<std::io::Error> = None;
                for _ in 0..3 {
                    match std::fs::remove_dir_all(&cleanup_cwd) {
                        Ok(()) => {
                            last_rm_err = None;
                            break;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            last_rm_err = None;
                            break;
                        }
                        Err(e) => {
                            last_rm_err = Some(e);
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
                if let Some(e) = last_rm_err
                    && cleanup_err.is_none()
                {
                    cleanup_err = Some(format!("Failed to clean Codex temp directory: {e}"));
                }
            }
            let outcome = match cleanup_err {
                None => Ok(()),
                Some(msg) => Err(msg),
            };
            let _ = done_tx.send(Some(outcome));
        });

        // Reader task (bounded per-line read; kills child on protocol/size error).
        let closed_reader = Arc::clone(&closed);
        let pending_reader = Arc::clone(&pending);
        let notif_reader = notif_tx;
        let outbound_reader = outbound_tx;
        let close_tx_reader = Arc::clone(&rpc.close_tx);
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                let mut total = 0usize;
                let mut eof = false;
                loop {
                    let available = match reader.fill_buf().await {
                        Ok(slice) => slice,
                        Err(_) => {
                            eof = true;
                            break;
                        }
                    };
                    if available.is_empty() {
                        eof = true;
                        break;
                    }
                    if let Some(nl) = available.iter().position(|&b| b == b'\n') {
                        let take = nl + 1;
                        total += take;
                        if total > MAX_RPC_LINE_BYTES {
                            close_and_fail(
                                &closed_reader,
                                &pending_reader,
                                &notif_reader,
                                &close_tx_reader,
                                "Ответ Codex слишком большой.",
                            );
                            return;
                        }
                        buf.extend_from_slice(&available[..nl]);
                        reader.consume(take);
                        break;
                    }
                    let len = available.len();
                    total += len;
                    if total > MAX_RPC_LINE_BYTES {
                        close_and_fail(
                            &closed_reader,
                            &pending_reader,
                            &notif_reader,
                            &close_tx_reader,
                            "Ответ Codex слишком большой.",
                        );
                        return;
                    }
                    buf.extend_from_slice(available);
                    reader.consume(len);
                }
                if eof && buf.is_empty() {
                    close_and_fail(
                        &closed_reader,
                        &pending_reader,
                        &notif_reader,
                        &close_tx_reader,
                        &codex_failure(""),
                    );
                    return;
                }
                if buf.ends_with(b"\r") {
                    buf.pop();
                }
                let Ok(message) = serde_json::from_slice::<Value>(&buf) else {
                    close_and_fail(
                        &closed_reader,
                        &pending_reader,
                        &notif_reader,
                        &close_tx_reader,
                        &codex_failure(""),
                    );
                    return;
                };
                if message.get("method").is_some() && message.get("id").is_some() {
                    let reply = json!({
                        "id": message["id"],
                        "error": { "code": -32601, "message": "Interactive tools are disabled in this client." }
                    });
                    let _ = outbound_reader.send(format!("{reply}\n"));
                } else if let Some(id) = message.get("id").and_then(Value::as_u64) {
                    let handler = pending_reader
                        .lock()
                        .ok()
                        .and_then(|mut map| map.remove(&id));
                    if let Some(tx) = handler {
                        if let Some(err) = message.get("error") {
                            let msg = err.get("message").and_then(Value::as_str).unwrap_or("");
                            let _ = tx.send(Err(codex_failure(msg)));
                        } else {
                            let _ =
                                tx.send(Ok(message.get("result").cloned().unwrap_or(Value::Null)));
                        }
                    }
                } else {
                    let _ = notif_reader.send(message);
                }
            }
        });

        Ok(rpc)
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.notifications.subscribe()
    }

    pub fn send_notification(&self, method: &str, params: Option<Value>) -> Result<(), String> {
        if self.is_closed() {
            return Err(codex_failure(""));
        }
        let msg = match params {
            Some(p) => json!({ "method": method, "params": p }),
            None => json!({ "method": method }),
        };
        self.outbound
            .send(format!("{msg}\n"))
            .map_err(|_| codex_failure(""))
    }

    pub async fn call(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, String> {
        if self.is_closed() {
            return Err(codex_failure(""));
        }
        let id = self.sequence.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self
                .pending
                .lock()
                .map_err(|_| codex_failure("lock poisoned"))?;
            if self.is_closed() {
                return Err(codex_failure(""));
            }
            map.insert(id, tx);
        }
        let msg = match params {
            Some(p) => json!({ "id": id, "method": method, "params": p }),
            None => json!({ "id": id, "method": method }),
        };
        if self.outbound.send(format!("{msg}\n")).is_err() {
            if let Ok(mut map) = self.pending.lock() {
                map.remove(&id);
            }
            return Err(codex_failure(""));
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(codex_failure("")),
            Err(_) => {
                if let Ok(mut map) = self.pending.lock() {
                    map.remove(&id);
                }
                Err("Превышено время ожидания Codex. Повторите запрос.".into())
            }
        }
    }

    pub async fn initialise(&self) -> Result<(), String> {
        self.call(
            "initialize",
            Some(json!({
                "clientInfo": {
                    "name": "eaw_localisation_hub",
                    "title": "EaW Localisation Hub",
                    "version": DISPLAY_VERSION
                }
            })),
            Duration::from_secs(10),
        )
        .await?;
        self.send_notification("initialized", None)
    }

    pub async fn generate(
        &self,
        thread_id: &str,
        input: &str,
        output_schema: &Value,
        model: &str,
    ) -> Result<GenerationOutput, String> {
        if self.is_closed() {
            return Err(codex_failure(""));
        }
        let mut rx = self.subscribe();
        let start_res = self
            .call(
                "turn/start",
                Some(json!({
                    "threadId": thread_id,
                    "input": [{ "type": "text", "text": input }],
                    "model": model,
                    "effort": "low",
                    "outputSchema": output_schema
                })),
                Duration::from_secs(10),
            )
            .await;
        let turn_id = match start_res {
            Ok(val) => val
                .get("turn")
                .and_then(|t| t.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| codex_failure("missing turn id"))?,
            Err(err) => {
                self.close(&err);
                return Err(err);
            }
        };

        let mut text = String::new();
        let mut usage: Option<TokenUsage> = None;
        let mut context_window: Option<u64> = None;

        let collect = async {
            loop {
                let message = match rx.recv().await {
                    Ok(m) => m,
                    Err(_) => return Err(codex_failure("")),
                };
                let method = message.get("method").and_then(Value::as_str).unwrap_or("");
                if method == "local/closed" {
                    let msg = message
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("Запрос Codex завершился с ошибкой.");
                    return Err(msg.to_owned());
                }
                let params = &message["params"];
                if params.get("threadId").and_then(Value::as_str) != Some(thread_id) {
                    continue;
                }
                let event_turn = params
                    .get("turnId")
                    .or_else(|| params.get("turn").and_then(|t| t.get("id")))
                    .and_then(Value::as_str);
                if event_turn != Some(turn_id.as_str()) {
                    continue;
                }
                if method == "item/completed"
                    && params
                        .get("item")
                        .and_then(|i| i.get("type"))
                        .and_then(Value::as_str)
                        == Some("agentMessage")
                {
                    if let Some(t) = params
                        .get("item")
                        .and_then(|i| i.get("text"))
                        .and_then(Value::as_str)
                    {
                        if t.len() > MAX_AGENT_MESSAGE_BYTES {
                            self.close("Ответ Codex слишком большой.");
                            return Err("Ответ Codex слишком большой.".into());
                        }
                        text = t.to_owned();
                    }
                } else if method == "thread/tokenUsage/updated" {
                    if let Some(last) = params.get("tokenUsage").and_then(|u| u.get("last")) {
                        usage = Some(TokenUsage {
                            input_tokens: last
                                .get("inputTokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                            output_tokens: last
                                .get("outputTokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                            cached_input_tokens: last
                                .get("cachedInputTokens")
                                .and_then(Value::as_u64),
                        });
                    }
                    context_window = params
                        .get("tokenUsage")
                        .and_then(|u| u.get("modelContextWindow"))
                        .and_then(Value::as_u64)
                        .filter(|&w| w > 0);
                } else if method == "turn/completed" {
                    let turn = &params["turn"];
                    if turn.get("status").and_then(Value::as_str) == Some("completed")
                        && !text.is_empty()
                    {
                        return Ok(GenerationOutput {
                            text,
                            usage,
                            context_window,
                        });
                    }
                    let err_msg = turn
                        .get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    return Err(codex_failure(err_msg));
                }
            }
        };

        match tokio::time::timeout(Duration::from_secs(60), collect).await {
            Ok(result) => result,
            Err(_) => {
                let msg = "Превышено время ожидания Codex. Повторите запрос.";
                self.close(msg);
                Err(msg.into())
            }
        }
    }

    pub fn close(&self, error_msg: &str) {
        close_and_fail(
            &self.closed,
            &self.pending,
            &self.notifications,
            &self.close_tx,
            error_msg,
        );
    }

    pub fn is_cleaned_up_ok(&self) -> bool {
        matches!(*self.done_rx.borrow(), Some(Ok(())))
    }

    /// Waits for the child process to exit and its temporary working directory to be cleaned up.
    pub async fn wait_closed(&self) -> Result<(), String> {
        let mut rx = self.done_rx.clone();
        match tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(res) = rx.borrow().clone() {
                    return res;
                }
                if rx.changed().await.is_err() {
                    return rx
                        .borrow()
                        .clone()
                        .unwrap_or_else(|| Err("Codex cleanup task terminated early.".into()));
                }
            }
        })
        .await
        {
            Ok(res) => res,
            Err(_) => Err("Timed out waiting for Codex process and temp directory cleanup.".into()),
        }
    }
}

fn close_and_fail(
    closed: &AtomicBool,
    pending: &Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>,
    notifications: &broadcast::Sender<Value>,
    close_tx: &Mutex<Option<oneshot::Sender<()>>>,
    error_msg: &str,
) {
    if !closed.swap(true, Ordering::AcqRel) {
        if let Ok(mut map) = pending.lock() {
            for (_, tx) in map.drain() {
                let _ = tx.send(Err(error_msg.to_owned()));
            }
        }
        let _ = notifications.send(json!({ "method": "local/closed", "error": error_msg }));
    }
    if let Ok(mut guard) = close_tx.lock()
        && let Some(tx) = guard.take()
    {
        let _ = tx.send(());
    }
}
