//! Safe, non-interactive fast-forward Git repository synchronisation (`repository-sync.mjs`).

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use eaw_core::constants::is_tracked_relative_path;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::checkout_gate::{BatchWrite, CheckoutGate, CheckoutPermit};
use crate::format_utc_iso;
use crate::git::context::current_git_commit;
use crate::git::{GitOutput, run_git_async_non_interactive, run_git_sync_non_interactive};
use crate::tracked_fs::clear_tracked_line_ending_preferences;

const MAX_SYNC_GIT_STDOUT: usize = 4 * 1024 * 1024;
const GIT_FETCH_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositorySyncSettings {
    pub auto_fetch: bool,
    pub auto_pull: bool,
    pub interval_minutes: u64,
    pub sound: bool,
    pub flash: bool,
    pub notification: bool,
}

impl Default for RepositorySyncSettings {
    fn default() -> Self {
        Self {
            auto_fetch: false,
            auto_pull: false,
            interval_minutes: 5,
            sound: true,
            flash: true,
            notification: true,
        }
    }
}

impl RepositorySyncSettings {
    pub fn from_json(value: Option<&serde_json::Value>) -> Self {
        let def = Self::default();
        let Some(obj) = value.and_then(serde_json::Value::as_object) else {
            return def;
        };
        let interval = obj
            .get("intervalMinutes")
            .and_then(serde_json::Value::as_u64)
            .filter(|m| matches!(m, 1 | 5 | 10 | 15 | 30))
            .unwrap_or(def.interval_minutes);
        Self {
            auto_fetch: obj.get("autoFetch").and_then(serde_json::Value::as_bool) == Some(true),
            auto_pull: obj.get("autoPull").and_then(serde_json::Value::as_bool) == Some(true),
            interval_minutes: interval,
            sound: obj
                .get("sound")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(def.sound),
            flash: obj
                .get("flash")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(def.flash),
            notification: obj
                .get("notification")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(def.notification),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositorySnapshot {
    pub branch: String,
    pub head: String,
    #[serde(default)]
    pub upstream: String,
    #[serde(default)]
    pub remote: String,
    #[serde(default)]
    pub remote_ref: String,
}

impl RepositorySnapshot {
    pub fn same_checkout(&self, other: &Self) -> bool {
        self.branch == other.branch
            && self.head == other.head
            && self.upstream == other.upstream
            && self.remote == other.remote
            && self.remote_ref == other.remote_ref
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositorySyncStatus {
    pub schema: u32,
    pub pid: u32,
    pub repository: String,
    pub updated_at: String,
    pub checked_at: String,
    pub stage: String,
    pub message: String,
    pub alert_id: String,
    pub settings: RepositorySyncSettings,
    pub request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ahead: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub behind: Option<u64>,
    pub next_check_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewSyncStatusResponse {
    #[serde(flatten)]
    pub status: RepositorySyncStatus,
    pub checkout: Option<RepositorySnapshot>,
    pub workspace: String,
    pub busy: bool,
}

pub fn repository_sync_directory(state_dir: &Path, repository: &Path) -> PathBuf {
    let resolved = if repository.is_absolute() {
        repository.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(repository)
    };
    let trimmed = resolved
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_owned();
    let identity = if cfg!(windows) {
        trimmed.to_lowercase()
    } else {
        trimmed
    };
    let digest = hex::encode(Sha256::digest(identity.as_bytes()));
    state_dir.join("repository-sync").join(digest)
}

fn read_json_file(target: &Path) -> Option<serde_json::Value> {
    let raw = fs::read_to_string(target).ok()?;
    serde_json::from_str(raw.trim_start_matches('\u{FEFF}')).ok()
}

fn write_json_atomic(target: &Path, value: &serde_json::Value) -> std::io::Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = target.with_file_name(format!(
        "{}.{}.{}.tmp",
        target.file_name().unwrap().to_string_lossy(),
        std::process::id(),
        Uuid::new_v4()
    ));
    struct TmpGuard(Option<PathBuf>);
    impl Drop for TmpGuard {
        fn drop(&mut self) {
            if let Some(p) = &self.0 {
                let _ = fs::remove_file(p);
            }
        }
    }
    let mut guard = TmpGuard(Some(temp.clone()));
    let mut payload = serde_json::to_string(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    payload.push('\n');
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        f.write_all(payload.as_bytes())?;
    }
    fs::rename(&temp, target)?;
    guard.0 = None;
    Ok(())
}

fn run_sync_git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let out = run_git_sync_non_interactive(args, repo, MAX_SYNC_GIT_STDOUT)
        .map_err(|_| "Git не смог проверить состояние репозитория.".to_owned())?;
    if out.status != 0 {
        return Err("Git не смог проверить состояние репозитория.".into());
    }
    Ok(out.stdout.trim().to_owned())
}

pub fn repository_snapshot(repo: &Path) -> Result<RepositorySnapshot, String> {
    let branch = run_sync_git(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    let head = run_sync_git(repo, &["rev-parse", "--verify", "HEAD"])?;
    let ref_arg = format!("refs/heads/{branch}");
    let raw = run_sync_git(
        repo,
        &[
            "for-each-ref",
            "--format=%(upstream)%00%(upstream:remotename)%00%(upstream:remoteref)",
            &ref_arg,
        ],
    )?;
    let mut parts = raw.split('\0');
    Ok(RepositorySnapshot {
        branch,
        head,
        upstream: parts.next().unwrap_or("").to_owned(),
        remote: parts.next().unwrap_or("").to_owned(),
        remote_ref: parts.next().unwrap_or("").to_owned(),
    })
}

pub fn repository_operation_in_progress(repo: &Path) -> Result<bool, String> {
    const SENTINELS: &[&str] = &[
        "index.lock",
        "HEAD.lock",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-merge",
        "rebase-apply",
        "sequencer",
        "BISECT_START",
    ];
    for name in SENTINELS {
        let target = run_sync_git(repo, &["rev-parse", "--git-path", name])?;
        if repo.join(target).exists() {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn repository_worktree_reason(repo: &Path) -> Result<&'static str, String> {
    if repository_operation_in_progress(repo)? {
        return Ok("git-operation");
    }
    let porcelain = run_sync_git(
        repo,
        &[
            "-c",
            "core.quotepath=false",
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
        ],
    )?;
    if !porcelain.is_empty() {
        return Ok("dirty");
    }
    let ls = run_sync_git(repo, &["ls-files", "-v"])?;
    if ls.lines().any(|line| {
        let bytes = line.as_bytes();
        bytes.len() >= 2 && bytes[1] == b' ' && (bytes[0].is_ascii_lowercase() || bytes[0] == b'S')
    }) {
        return Ok("hidden-index");
    }
    Ok("")
}

pub fn has_pending_workspace_recovery(state_dir: &Path, repo: &Path, workspace: &str) -> bool {
    has_pending_workspace_recovery_for_server(state_dir, repo, workspace, None)
}

pub fn has_pending_workspace_recovery_for_server(
    state_dir: &Path,
    repo: &Path,
    workspace: &str,
    server: Option<&str>,
) -> bool {
    if crate::document_recovery::has_pending_update(state_dir, repo, workspace) {
        return true;
    }
    let dir = state_dir.join("pending-document-updates");
    let Ok(entries) = fs::read_dir(&dir) else {
        return false;
    };
    let names: HashSet<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".update"))
        .collect();
    if names.is_empty() {
        return false;
    }
    let Ok(raw) = run_sync_git(repo, &["ls-files", "-z", "--", "localisation"]) else {
        return false;
    };
    let repo_candidates = crate::document_recovery::legacy_repo_candidates(repo);
    let server_candidates: Vec<String> = server
        .map(crate::document_recovery::legacy_server_candidates)
        .unwrap_or_default();
    raw.split('\0').any(|rel| {
        if !is_tracked_relative_path(rel) {
            return false;
        }
        let doc_id = format!("{workspace}:{rel}");
        if !server_candidates.is_empty()
            && repo_candidates.iter().any(|candidate| {
                server_candidates.iter().any(|srv| {
                    names.contains(&crate::document_recovery::legacy_update_filename(
                        candidate, srv, &doc_id,
                    ))
                })
            })
        {
            return true;
        }
        let digest = hex::encode(Sha256::digest(doc_id.as_bytes()));
        names.contains(&format!("{digest}.update"))
    })
}

fn reason_message(reason: &str) -> Option<&'static str> {
    Some(match reason {
        "dirty" => {
            "Есть локальные изменения (в том числе переводы, индекс или новые файлы). Сохраните их коммитом либо разберите вручную в GitHub Desktop."
        }
        "diverged" => {
            "Локальная и удалённая ветки разошлись. Требуется ручное решение в GitHub Desktop; автоматическое слияние отключено."
        }
        "git-operation" => {
            "Git выполняет другую операцию (слияние, rebase, checkout или блокировка индекса). Завершите её в GitHub Desktop."
        }
        "hidden-index" => {
            "В индексе есть assume-unchanged/skip-worktree (в том числе sparse checkout). Автоматическое обновление не может безопасно проверить эти файлы; обновите ветку вручную."
        }
        "checkout-blocked" => {
            "Git отказался обновить рабочие файлы. Возможны блокировка файла, игнорируемый файл на месте нового файла ветки или внешние изменения. Проверьте репозиторий в GitHub Desktop."
        }
        "conflicts" => "В Review есть нерешённые конфликты. Сначала разберите их.",
        "syncing" => {
            "Ожидается подтверждение изменений Review сервером или завершение переключения ветки."
        }
        "saving" => "Review сохраняет локальный файл. Проверка будет повторена.",
        "recovery" => {
            "Есть неподтверждённые буферы восстановления. Откройте соответствующие документы в Review, дождитесь синхронизации и закройте их для подтверждения буферов."
        }
        "changed" => {
            "Ветка, upstream или HEAD изменились во время проверки. Проверка будет повторена."
        }
        "disabled" => {
            "Автоматическая работа с Git выключена. Можно проверить или обновить ветку вручную."
        }
        "no-upstream" => {
            "У текущей ветки нет удалённого upstream. Настройте отслеживание ветки в GitHub Desktop."
        }
        "error" => {
            "Проверка Git не завершилась. Проверьте сеть, доступ к remote и авторизацию GitHub Desktop."
        }
        _ => return None,
    })
}

fn stage_message(stage: &str) -> &'static str {
    match stage {
        "checking" => "Проверяем текущую ветку…",
        "fetching" => "Загружаем сведения о новых коммитах…",
        "updating" => "Безопасно обновляем текущую ветку (fast-forward)…",
        "current" => "Ветка актуальна.",
        "updated" => "Ветка обновлена. Review подключается к новому Git HEAD.",
        "available" => "Есть новые коммиты. Автообновление ветки выключено.",
        _ => "Git: ожидание.",
    }
}

/// Bridge to the live `AgentHub` document state (implemented in Stage 2B-3;
/// default no-op implementation works cleanly for standalone / test runs).
pub trait SyncHubBridge: Send + Sync {
    fn active_workspace(&self) -> Option<String> {
        None
    }

    fn review_blocker_reason(&self) -> Option<&'static str> {
        None
    }
    fn edit_epoch(&self) -> u64 {
        0
    }
    fn is_closing(&self) -> bool {
        false
    }
    fn is_workspace_transitioning(&self) -> bool {
        false
    }
    fn server_url(&self) -> Option<String> {
        None
    }
    /// Acquires an exclusive/coordinated permit right before invoking
    /// `git merge --ff-only`, atomically verifying that shutdown has not started,
    /// `edit_epoch()` still matches `expected_epoch`, and no review blockers exist.
    /// The returned permit is held across both the merge and `on_fast_forward_completed`.
    fn try_begin_merge(&self, expected_epoch: u64) -> Option<Box<dyn std::any::Any + Send>> {
        if self.is_closing()
            || self.edit_epoch() != expected_epoch
            || self.review_blocker_reason().is_some()
        {
            None
        } else {
            Some(Box::new(()))
        }
    }
    fn on_fast_forward_completed(&self, _new_head: &str) {}
}

#[derive(Default)]
pub struct StandaloneSyncBridge;
impl SyncHubBridge for StandaloneSyncBridge {}

#[derive(Debug, Clone)]
struct PendingManual {
    id: String,
    until: Instant,
    checkout: Option<RepositorySnapshot>,
    ready: bool,
}

struct SyncInner {
    status: RepositorySyncStatus,
    settings: RepositorySyncSettings,
    automation_enabled: bool,
    active_block: String,
    alert_id: String,
    last_checked_at: String,
    last_fetch: Option<SystemTime>,
    last_fetch_failed: bool,
    last_checkout_stamp: String,
    last_request_id: String,
    current_request_id: String,
    pending_manual: Option<PendingManual>,
    in_flight: bool,
    stopped: bool,
}

#[derive(Clone)]
pub struct RepositorySyncService {
    repo: PathBuf,
    state_dir: PathBuf,
    directory: PathBuf,
    workspace: String,
    bridge: Arc<dyn SyncHubBridge>,
    inner: Arc<Mutex<SyncInner>>,
    sync_op_lock: Arc<tokio::sync::Mutex<()>>,
    checkout_gate: CheckoutGate,
}

impl RepositorySyncService {
    pub fn new(
        state_dir: PathBuf,
        repo: PathBuf,
        workspace: String,
        bridge: Arc<dyn SyncHubBridge>,
    ) -> Self {
        Self::with_checkout_gate(state_dir, repo, workspace, bridge, CheckoutGate::default())
    }

    pub fn with_checkout_gate(
        state_dir: PathBuf,
        repo: PathBuf,
        workspace: String,
        bridge: Arc<dyn SyncHubBridge>,
        checkout_gate: CheckoutGate,
    ) -> Self {
        let directory = repository_sync_directory(&state_dir, &repo);
        let settings = RepositorySyncSettings::from_json(
            read_json_file(&directory.join("settings.json")).as_ref(),
        );
        let last_request_id = read_json_file(&directory.join("request.json"))
            .and_then(|v| {
                v.get("id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        let initial_status = RepositorySyncStatus {
            schema: 1,
            pid: std::process::id(),
            repository: repo.to_string_lossy().into_owned(),
            updated_at: format_utc_iso(SystemTime::now()),
            checked_at: String::new(),
            stage: "idle".into(),
            message: reason_message("disabled").unwrap().into(),
            alert_id: String::new(),
            settings: settings.clone(),
            request_id: String::new(),
            reason: Some("disabled".into()),
            branch: None,
            head: None,
            upstream: None,
            remote: None,
            remote_ref: None,
            ahead: None,
            behind: None,
            next_check_at: None,
        };
        let _ = write_json_atomic(
            &directory.join("status.json"),
            &serde_json::to_value(&initial_status).unwrap_or_default(),
        );
        Self {
            repo,
            state_dir,
            directory,
            workspace,
            bridge,
            inner: Arc::new(Mutex::new(SyncInner {
                status: initial_status,
                automation_enabled: settings.auto_fetch || settings.auto_pull,
                settings,
                active_block: String::new(),
                alert_id: String::new(),
                last_checked_at: String::new(),
                last_fetch: None,
                last_fetch_failed: false,
                last_checkout_stamp: String::new(),
                last_request_id,
                current_request_id: String::new(),
                pending_manual: None,
                in_flight: false,
                stopped: false,
            })),
            sync_op_lock: Arc::new(tokio::sync::Mutex::new(())),
            checkout_gate,
        }
    }

    pub fn is_stopped(&self) -> bool {
        self.inner.lock().map(|g| g.stopped).unwrap_or(true)
    }

    pub fn stop(&self) {
        self.checkout_gate.begin_shutdown();
        if let Ok(mut g) = self.inner.lock() {
            g.stopped = true;
        }
    }

    /// Marks the service stopped and waits until any in-flight Git operation completes.
    pub async fn close(&self) {
        self.stop();
        let _sync_drained = self.sync_op_lock.lock().await;
        self.checkout_gate.shutdown().await;
    }

    pub fn checkout_gate(&self) -> &CheckoutGate {
        &self.checkout_gate
    }

    fn workspace(&self) -> String {
        self.bridge
            .active_workspace()
            .unwrap_or_else(|| self.workspace.clone())
    }

    /// Acquires the repository operation lock so batch disk writers (such as
    /// `/api/key-replacements/apply`) cannot race with a Git fast-forward merge.
    /// Refuses new writes once shutdown begins.
    pub async fn acquire_write_guard(&self) -> Option<CheckoutPermit<BatchWrite>> {
        if self.is_stopped() || self.bridge.is_closing() {
            return None;
        }
        let guard = self.checkout_gate.batch_write().await?;
        if self.is_stopped() || self.bridge.is_closing() {
            return None;
        }
        Some(guard)
    }

    pub fn review_status(&self) -> ReviewSyncStatusResponse {
        let checkout = repository_snapshot(&self.repo).ok();
        let guard = self.inner.lock().expect("sync inner lock");
        ReviewSyncStatusResponse {
            status: guard.status.clone(),
            checkout,
            workspace: self.workspace(),
            busy: guard.in_flight
                || guard
                    .pending_manual
                    .as_ref()
                    .is_some_and(|p| p.until > Instant::now()),
        }
    }

    /// Atomically reserves a manual update slot, validates confirmed checkout identity,
    /// and queues a serialised fast-forward update.
    pub fn request_update(&self, expected: &RepositorySnapshot) -> Result<String, String> {
        let id = Uuid::new_v4().to_string();
        {
            let mut guard = self.inner.lock().expect("sync inner lock");
            if guard.stopped || self.bridge.is_closing() {
                return Err("Agent останавливается.".into());
            }
            if guard.in_flight
                || guard
                    .pending_manual
                    .as_ref()
                    .is_some_and(|p| p.until > Instant::now())
            {
                return Err("Проверка или обновление уже выполняется.".into());
            }
            guard.pending_manual = Some(PendingManual {
                id: id.clone(),
                until: Instant::now() + Duration::from_secs(30),
                checkout: Some(expected.clone()),
                ready: false,
            });
        }

        struct ReservationGuard<'a> {
            inner: &'a Mutex<SyncInner>,
            id: Option<String>,
        }
        impl Drop for ReservationGuard<'_> {
            fn drop(&mut self) {
                if let Some(ref id) = self.id
                    && let Ok(mut g) = self.inner.lock()
                    && g.pending_manual.as_ref().is_some_and(|p| &p.id == id)
                {
                    g.pending_manual = None;
                }
            }
        }
        let mut reservation = ReservationGuard {
            inner: &self.inner,
            id: Some(id.clone()),
        };

        let current = repository_snapshot(&self.repo)?;
        if !current.same_checkout(expected) || current.branch != self.workspace() {
            return Err(
                "Ветка или HEAD изменились. Повторите обновление и подтвердите текущую ветку."
                    .into(),
            );
        }
        let now_ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        write_json_atomic(
            &self.directory.join("request.json"),
            &serde_json::json!({
                "schema": 1,
                "id": id,
                "pid": std::process::id(),
                "action": "update",
                "expectedCheckout": current,
                "expiresAtMs": now_ms.saturating_add(30_000),
            }),
        )
        .map_err(|e| e.to_string())?;
        {
            let mut guard = self.inner.lock().expect("sync inner lock");
            if guard.stopped || self.bridge.is_closing() {
                return Err("Agent останавливается.".into());
            }
            if !guard.pending_manual.as_ref().is_some_and(|p| p.id == id) {
                return Err("Заявка на обновление была отменена.".into());
            }
            guard.last_request_id = id.clone();
            guard.current_request_id = id.clone();
            guard.pending_manual = Some(PendingManual {
                id: id.clone(),
                until: Instant::now() + Duration::from_secs(30),
                checkout: Some(current.clone()),
                ready: true,
            });
        }
        reservation.id = None;
        self.publish("checking", Some(&current), None, None, None);

        let svc = self.clone();
        tokio::spawn(async move {
            let _ = svc.tick_wait().await;
        });
        Ok(id)
    }

    fn publish(
        &self,
        stage: &str,
        checkout: Option<&RepositorySnapshot>,
        reason: Option<&str>,
        ahead: Option<u64>,
        behind: Option<u64>,
    ) {
        let mut guard = self.inner.lock().expect("sync inner lock");
        if let Some(c) = checkout
            && !guard.active_block.is_empty()
            && guard.active_block != c.branch
        {
            guard.active_block.clear();
            guard.alert_id.clear();
        }
        let actionable = stage == "blocked"
            && behind.unwrap_or(0) > 0
            && matches!(
                reason,
                Some(
                    "dirty"
                        | "diverged"
                        | "git-operation"
                        | "hidden-index"
                        | "checkout-blocked"
                        | "conflicts"
                        | "recovery"
                )
            );
        if actionable && guard.active_block.is_empty() {
            if let Some(c) = checkout {
                guard.active_block = c.branch.clone();
            }
            guard.alert_id = Uuid::new_v4().to_string();
        }
        if matches!(
            stage,
            "current" | "updated" | "disabled" | "available" | "no-upstream"
        ) {
            guard.active_block.clear();
            guard.alert_id.clear();
        }

        let message = reason
            .and_then(reason_message)
            .unwrap_or_else(|| stage_message(stage))
            .to_owned();
        let next_check_at = if (guard.settings.auto_fetch || guard.settings.auto_pull)
            && !matches!(stage, "disabled" | "no-upstream")
            && reason != Some("changed")
        {
            guard.last_fetch.map(|t| {
                format_utc_iso(t + Duration::from_secs(guard.settings.interval_minutes * 60))
            })
        } else {
            None
        };
        let status = RepositorySyncStatus {
            schema: 1,
            pid: std::process::id(),
            repository: self.repo.to_string_lossy().into_owned(),
            updated_at: format_utc_iso(SystemTime::now()),
            checked_at: guard.last_checked_at.clone(),
            stage: stage.to_owned(),
            message,
            alert_id: if actionable {
                guard.alert_id.clone()
            } else {
                String::new()
            },
            settings: guard.settings.clone(),
            request_id: guard.current_request_id.clone(),
            reason: reason.map(str::to_owned),
            branch: checkout.map(|c| c.branch.clone()),
            head: checkout.map(|c| c.head.clone()),
            upstream: checkout.map(|c| c.upstream.clone()),
            remote: checkout.map(|c| c.remote.clone()),
            remote_ref: checkout.map(|c| c.remote_ref.clone()),
            ahead,
            behind,
            next_check_at,
        };
        guard.status = status.clone();
        drop(guard);
        let _ = write_json_atomic(
            &self.directory.join("status.json"),
            &serde_json::to_value(&status).unwrap_or_default(),
        );
    }

    pub async fn tick(&self) -> Result<(), String> {
        let Ok(sync_guard) = Arc::clone(&self.sync_op_lock).try_lock_owned() else {
            return Ok(());
        };
        self.run_owned_tick(sync_guard, false).await
    }

    async fn tick_wait(&self) -> Result<(), String> {
        let sync_guard = Arc::clone(&self.sync_op_lock).lock_owned().await;
        self.run_owned_tick(sync_guard, true).await
    }

    /// Runs the tick inside a service-owned task so cancelling an external caller
    /// cannot release `sync_op_lock` or leave `in_flight` wedged while Git is executing.
    /// Network `git fetch` runs outside `CheckoutGate`; the gate is acquired only when
    /// actually verifying worktree blockers and performing a fast-forward merge.
    async fn run_owned_tick(
        &self,
        sync_guard: tokio::sync::OwnedMutexGuard<()>,
        wait_for_gate: bool,
    ) -> Result<(), String> {
        let svc = self.clone();
        let handle = tokio::spawn(async move {
            let _sync_guard = sync_guard;
            {
                let mut g = svc.inner.lock().expect("sync inner lock");
                if g.stopped || svc.bridge.is_closing() {
                    return Ok(());
                }
                g.in_flight = true;
            }
            struct InFlightGuard {
                inner: Arc<Mutex<SyncInner>>,
                handled_manual_id: Option<String>,
            }
            impl Drop for InFlightGuard {
                fn drop(&mut self) {
                    if let Ok(mut g) = self.inner.lock() {
                        if g.status.stage != "blocked"
                            || !matches!(g.status.reason.as_deref(), Some("syncing" | "saving"))
                        {
                            let should_clear = match (&self.handled_manual_id, &g.pending_manual) {
                                (Some(id), Some(pm)) => {
                                    pm.ready && (pm.id == *id || pm.until <= Instant::now())
                                }
                                (None, Some(pm)) => pm.ready && pm.until <= Instant::now(),
                                _ => false,
                            };
                            if should_clear {
                                g.pending_manual = None;
                            }
                        }
                        g.in_flight = false;
                    }
                }
            }
            let mut guard = InFlightGuard {
                inner: Arc::clone(&svc.inner),
                handled_manual_id: None,
            };
            let outcome = svc
                .run_check(&mut guard.handled_manual_id, wait_for_gate)
                .await;
            if outcome.is_err() {
                svc.publish("error", None, Some("error"), None, None);
            }
            outcome
        });
        handle
            .await
            .map_err(|_| "Repository sync task failed".to_owned())?
    }

    async fn snapshot_async(&self) -> Result<RepositorySnapshot, String> {
        let repo = self.repo.clone();
        tokio::task::spawn_blocking(move || repository_snapshot(&repo))
            .await
            .map_err(|_| "Git snapshot task failed".to_owned())?
    }

    async fn run_check(
        &self,
        handled_manual_id: &mut Option<String>,
        wait_for_gate: bool,
    ) -> Result<(), String> {
        let settings = RepositorySyncSettings::from_json(
            read_json_file(&self.directory.join("settings.json")).as_ref(),
        );
        let (manual_action, expected_manual, manual_deadline, was_automated, prev_stage) = {
            let mut g = self.inner.lock().expect("sync inner lock");
            let was_auto = g.automation_enabled;
            g.settings = settings.clone();
            g.automation_enabled = settings.auto_fetch || settings.auto_pull;
            let now_ms = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let has_unready_reservation = g.pending_manual.as_ref().is_some_and(|p| !p.ready);
            // Read `request.json` INSIDE the `inner` lock (only when no unready
            // reservation is in progress) so a stale snapshot read before `request_update`
            // published a newer `last_request_id` can never overwrite a confirmed request.
            let req_json = if has_unready_reservation {
                None
            } else {
                read_json_file(&self.directory.join("request.json"))
            };
            let fresh = if has_unready_reservation {
                // Never inspect or overwrite an in-progress `request_update` reservation
                // until `request_update` finishes validating checkout & publishing it.
                None
            } else {
                req_json.as_ref().and_then(|v| {
                    let id = v.get("id")?.as_str()?;
                    let pid = v.get("pid")?.as_u64()? as u32;
                    let action = v.get("action")?.as_str()?;
                    if id == g.last_request_id
                        || pid != std::process::id()
                        || !matches!(action, "check" | "update")
                    {
                        return None;
                    }
                    let remaining_ms =
                        match v.get("expiresAtMs").and_then(serde_json::Value::as_u64) {
                            Some(exp_ms) if exp_ms <= now_ms => return None,
                            Some(exp_ms) => exp_ms.saturating_sub(now_ms).min(30_000),
                            None => 30_000,
                        };
                    let expected: Option<RepositorySnapshot> = v
                        .get("expectedCheckout")
                        .and_then(|c| serde_json::from_value(c.clone()).ok());
                    if action == "update" && expected.is_none() {
                        return None;
                    }
                    Some((
                        id.to_owned(),
                        action.to_owned(),
                        expected,
                        Instant::now() + Duration::from_millis(remaining_ms),
                    ))
                })
            };
            if !has_unready_reservation
                && let Some(id) = req_json
                    .as_ref()
                    .and_then(|v| v.get("id").and_then(serde_json::Value::as_str))
            {
                g.last_request_id = id.to_owned();
            }
            if let Some((id, action, expected, deadline)) = fresh {
                g.current_request_id = id.clone();
                if action == "update" {
                    let chosen_expected = expected.or_else(|| {
                        g.pending_manual
                            .as_ref()
                            .filter(|p| p.id == id && p.ready)
                            .and_then(|p| p.checkout.clone())
                    });
                    g.pending_manual = Some(PendingManual {
                        id: id.clone(),
                        until: deadline,
                        checkout: chosen_expected.clone(),
                        ready: true,
                    });
                    *handled_manual_id = Some(id);
                    (
                        Some(action),
                        chosen_expected,
                        Some(deadline),
                        was_auto,
                        g.status.stage.clone(),
                    )
                } else {
                    if g.pending_manual.as_ref().is_some_and(|p| p.ready) {
                        g.pending_manual = None;
                    }
                    (Some(action), None, None, was_auto, g.status.stage.clone())
                }
            } else if let Some(pm) = g
                .pending_manual
                .as_ref()
                .filter(|p| p.ready && p.until > Instant::now())
            {
                *handled_manual_id = Some(pm.id.clone());
                (
                    Some("update".to_owned()),
                    pm.checkout.clone(),
                    Some(pm.until),
                    was_auto,
                    g.status.stage.clone(),
                )
            } else {
                if g.pending_manual
                    .as_ref()
                    .is_some_and(|p| p.ready && p.until <= Instant::now())
                {
                    g.pending_manual = None;
                }
                (None, None, None, was_auto, g.status.stage.clone())
            }
        };

        let automation = settings.auto_fetch || settings.auto_pull;
        if !automation && manual_action.is_none() {
            // Preserve the last manual result when automation was already disabled (JS parity).
            if was_automated
                || matches!(
                    prev_stage.as_str(),
                    "idle" | "disabled" | "checking" | "fetching" | "updating"
                )
            {
                self.publish("disabled", None, Some("disabled"), None, None);
            } else {
                let updated = {
                    let mut g = self.inner.lock().expect("sync inner lock");
                    g.status.updated_at = format_utc_iso(SystemTime::now());
                    g.status.settings = settings;
                    g.status.clone()
                };
                let _ = write_json_atomic(
                    &self.directory.join("status.json"),
                    &serde_json::to_value(&updated).unwrap_or_default(),
                );
            }
            return Ok(());
        }

        let Ok(checkout) = self.snapshot_async().await else {
            self.publish("blocked", None, Some("changed"), None, None);
            return Ok(());
        };
        if let Some(exp) = expected_manual
            && !checkout.same_checkout(&exp)
        {
            self.publish("blocked", Some(&checkout), Some("changed"), None, None);
            return Ok(());
        }
        if checkout.branch != self.workspace() || self.bridge.is_workspace_transitioning() {
            self.publish("blocked", Some(&checkout), Some("changed"), None, None);
            return Ok(());
        }
        if checkout.remote.is_empty()
            || checkout.remote == "."
            || !checkout.remote_ref.starts_with("refs/heads/")
            || !checkout.upstream.starts_with("refs/remotes/")
        {
            self.publish(
                "no-upstream",
                Some(&checkout),
                Some("no-upstream"),
                None,
                None,
            );
            return Ok(());
        }

        let stamp = serde_json::to_string(&checkout).unwrap_or_default();
        let should_fetch = {
            let g = self.inner.lock().expect("sync inner lock");
            manual_action.is_some()
                || stamp != g.last_checkout_stamp
                || g.last_fetch.is_none_or(|t| {
                    t.elapsed().unwrap_or_default().as_secs() >= settings.interval_minutes * 60
                })
        };
        if should_fetch {
            self.publish("fetching", Some(&checkout), None, None, None);
            let refspec = format!("+{}:{}", checkout.remote_ref, checkout.upstream);
            let fetch_res: std::io::Result<GitOutput> = run_git_async_non_interactive(
                &[
                    "-c",
                    "fetch.recurseSubmodules=false",
                    "fetch",
                    "--no-tags",
                    "--no-recurse-submodules",
                    "--",
                    &checkout.remote,
                    &refspec,
                ],
                &self.repo,
                GIT_FETCH_TIMEOUT,
                MAX_SYNC_GIT_STDOUT,
            )
            .await;
            let now = SystemTime::now();
            let mut g = self.inner.lock().expect("sync inner lock");
            if g.stopped || self.bridge.is_closing() {
                return Ok(());
            }
            g.last_fetch = Some(now);
            g.last_checkout_stamp = stamp;
            g.last_checked_at = format_utc_iso(now);
            match fetch_res {
                Ok(out) if out.status == 0 => {
                    g.last_fetch_failed = false;
                }
                _ => {
                    g.last_fetch_failed = true;
                    drop(g);
                    self.publish("error", Some(&checkout), Some("error"), None, None);
                    return Ok(());
                }
            }
        }
        if self
            .inner
            .lock()
            .expect("sync inner lock")
            .last_fetch_failed
        {
            self.publish("error", Some(&checkout), Some("error"), None, None);
            return Ok(());
        }
        if !checkout.same_checkout(&self.snapshot_async().await?) {
            self.publish("blocked", Some(&checkout), Some("changed"), None, None);
            return Ok(());
        }

        let repo_counts = self.repo.clone();
        let upstream_ref = checkout.upstream.clone();
        let head_sha = checkout.head.clone();
        let (target, ahead, behind) =
            tokio::task::spawn_blocking(move || -> Result<(String, u64, u64), String> {
                let target_spec = format!("{upstream_ref}^{{commit}}");
                let target = run_sync_git(&repo_counts, &["rev-parse", "--verify", &target_spec])?;
                let range = format!("{head_sha}...{target}");
                let counts_raw = run_sync_git(
                    &repo_counts,
                    &["rev-list", "--left-right", "--count", &range],
                )?;
                let mut nums = counts_raw
                    .split_whitespace()
                    .filter_map(|s| s.parse::<u64>().ok());
                let ahead = nums.next().unwrap_or(0);
                let behind = nums.next().unwrap_or(0);
                Ok((target, ahead, behind))
            })
            .await
            .map_err(|_| "Git rev-list task failed".to_owned())??;

        if behind == 0 {
            self.publish("current", Some(&checkout), None, Some(ahead), Some(0));
            return Ok(());
        }
        if manual_action.as_deref() == Some("check")
            || (!settings.auto_pull && manual_action.as_deref() != Some("update"))
        {
            self.publish(
                "available",
                Some(&checkout),
                None,
                Some(ahead),
                Some(behind),
            );
            return Ok(());
        }
        if ahead > 0 {
            self.publish(
                "blocked",
                Some(&checkout),
                Some("diverged"),
                Some(ahead),
                Some(behind),
            );
            return Ok(());
        }

        // Acquire the exclusive CheckoutGate only after `git fetch` and rev-list
        // have finished so slow network fetches never block CRDT or batch edits.
        let Some(_checkout_permit) = (if wait_for_gate {
            self.checkout_gate.repository_sync().await
        } else {
            self.checkout_gate.try_repository_sync()
        }) else {
            if self.is_stopped() || self.bridge.is_closing() {
                return Ok(());
            }
            self.publish(
                "blocked",
                Some(&checkout),
                Some("syncing"),
                Some(ahead),
                Some(behind),
            );
            return Ok(());
        };
        if self.is_stopped() || self.bridge.is_closing() {
            return Ok(());
        }

        // Capture `edit_epoch` BEFORE checking blockers so any CRDT edit started
        // while `current_blocker()` runs is caught before merging.
        let epoch = self.bridge.edit_epoch();
        let svc_blocker = self.clone();
        let blocker = tokio::task::spawn_blocking(move || svc_blocker.current_blocker())
            .await
            .map_err(|_| "Worktree check task failed".to_owned())??;
        if !blocker.is_empty() {
            self.publish(
                "blocked",
                Some(&checkout),
                Some(blocker),
                Some(ahead),
                Some(behind),
            );
            return Ok(());
        }

        self.publish("updating", Some(&checkout), None, Some(ahead), Some(behind));

        if self.bridge.edit_epoch() != epoch {
            self.publish(
                "blocked",
                Some(&checkout),
                Some("syncing"),
                Some(ahead),
                Some(behind),
            );
            return Ok(());
        }
        if !checkout.same_checkout(&self.snapshot_async().await?) {
            self.publish(
                "blocked",
                Some(&checkout),
                Some("changed"),
                Some(ahead),
                Some(behind),
            );
            return Ok(());
        }
        // Final pre-merge check: stop if shutdown started, a new edit landed
        // during snapshot_async(), or the manual request deadline expired.
        if self.is_stopped() || self.bridge.is_closing() {
            return Ok(());
        }
        if let Some(deadline) = manual_deadline
            && Instant::now() >= deadline
        {
            self.publish(
                "available",
                Some(&checkout),
                None,
                Some(ahead),
                Some(behind),
            );
            return Ok(());
        }
        if self.bridge.edit_epoch() != epoch {
            self.publish(
                "blocked",
                Some(&checkout),
                Some("syncing"),
                Some(ahead),
                Some(behind),
            );
            return Ok(());
        }

        enum MergeStep {
            Stopped,
            Expired,
            Editing,
            Changed,
            Done(bool, RepositorySnapshot),
        }

        let svc_merge = self.clone();
        let repo_merge = self.repo.clone();
        let disabled_hooks = format!(
            "core.hooksPath={}",
            self.directory.join("disabled-hooks").display()
        );
        let target_merge = target.clone();
        let expected_checkout = checkout.clone();
        let step = tokio::task::spawn_blocking(move || -> Result<MergeStep, String> {
            // Fast bailout before running Git snapshot if already stopped/expired/edited.
            if svc_merge.is_stopped() || svc_merge.bridge.is_closing() {
                return Ok(MergeStep::Stopped);
            }
            if let Some(deadline) = manual_deadline
                && Instant::now() >= deadline
            {
                return Ok(MergeStep::Expired);
            }
            if svc_merge.bridge.edit_epoch() != epoch {
                return Ok(MergeStep::Editing);
            }
            if !expected_checkout.same_checkout(&repository_snapshot(&repo_merge)?) {
                return Ok(MergeStep::Changed);
            }
            // Final check AFTER `repository_snapshot()` and immediately before
            // invoking `git merge --ff-only`, acquiring the bridge merge permit.
            if svc_merge.is_stopped() || svc_merge.bridge.is_closing() {
                return Ok(MergeStep::Stopped);
            }
            if let Some(deadline) = manual_deadline
                && Instant::now() >= deadline
            {
                return Ok(MergeStep::Expired);
            }
            let Some(_merge_permit) = svc_merge.bridge.try_begin_merge(epoch) else {
                return Ok(if svc_merge.is_stopped() || svc_merge.bridge.is_closing() {
                    MergeStep::Stopped
                } else {
                    MergeStep::Editing
                });
            };
            let merge_res = run_git_sync_non_interactive(
                &[
                    "-c",
                    &disabled_hooks,
                    "-c",
                    "submodule.recurse=false",
                    "-c",
                    "merge.autoStash=false",
                    "merge",
                    "--ff-only",
                    "--no-autostash",
                    "--no-overwrite-ignore",
                    "--no-edit",
                    &target_merge,
                ],
                &repo_merge,
                MAX_SYNC_GIT_STDOUT,
            );
            let merge_ok = merge_res.is_ok_and(|o| o.status == 0);
            let after = match repository_snapshot(&repo_merge) {
                Ok(snapshot) => snapshot,
                Err(err) if merge_ok => {
                    let head = current_git_commit(&repo_merge).unwrap_or(target_merge);
                    clear_tracked_line_ending_preferences();
                    svc_merge.bridge.on_fast_forward_completed(&head);
                    return Err(err);
                }
                Err(err) => return Err(err),
            };
            // Notify AgentHub of the new HEAD BEFORE releasing `_merge_permit`
            // so no document open/edit can observe the old HEAD after merge.
            if after.head != expected_checkout.head {
                clear_tracked_line_ending_preferences();
                svc_merge.bridge.on_fast_forward_completed(&after.head);
            }
            drop(_merge_permit);
            Ok(MergeStep::Done(merge_ok, after))
        })
        .await
        .map_err(|_| "Git merge task failed".to_owned())??;

        let (merge_ok, after) = match step {
            MergeStep::Stopped => return Ok(()),
            MergeStep::Expired => {
                self.publish(
                    "available",
                    Some(&checkout),
                    None,
                    Some(ahead),
                    Some(behind),
                );
                return Ok(());
            }
            MergeStep::Editing => {
                self.publish(
                    "blocked",
                    Some(&checkout),
                    Some("syncing"),
                    Some(ahead),
                    Some(behind),
                );
                return Ok(());
            }
            MergeStep::Changed => {
                self.publish(
                    "blocked",
                    Some(&checkout),
                    Some("changed"),
                    Some(ahead),
                    Some(behind),
                );
                return Ok(());
            }
            MergeStep::Done(ok, snap) => (ok, snap),
        };

        let updated = after.head != checkout.head;
        let succeeded = merge_ok && after.head == target && after.branch == checkout.branch;
        if succeeded {
            self.publish("updated", Some(&after), None, Some(ahead), Some(0));
        } else {
            let reason = if updated {
                "changed"
            } else {
                "checkout-blocked"
            };
            self.publish(
                "blocked",
                Some(&after),
                Some(reason),
                Some(ahead),
                Some(behind),
            );
        }
        Ok(())
    }

    fn current_blocker(&self) -> Result<&'static str, String> {
        let wt = repository_worktree_reason(&self.repo)?;
        if !wt.is_empty() {
            return Ok(wt);
        }
        if let Some(reason) = self.bridge.review_blocker_reason() {
            return Ok(reason);
        }
        if has_pending_workspace_recovery_for_server(
            &self.state_dir,
            &self.repo,
            &self.workspace(),
            self.bridge.server_url().as_deref(),
        ) {
            return Ok("recovery");
        }
        Ok("")
    }
}
