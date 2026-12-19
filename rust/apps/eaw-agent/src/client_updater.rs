//! GitHub release selection, bounded download and explicit Inno Setup handoff.
use crate::desktop_commands::{
    self, AGENT_START_GATE_MUTEX, CREATE_NO_WINDOW, RegisteredAgent, Result, UPDATE_STOPPING_EVENT,
};
use eaw_win::desktop::{self, MutexGuard, NamedEvent, Process};
use reqwest::{Client, StatusCode, redirect::Policy};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};
use uuid::Uuid;

const API: &str =
    "https://api.github.com/repos/x86-64-AVX512/eaw-localisation-hub/releases?per_page=100";
const PREFIX: &str = "https://github.com/x86-64-AVX512/eaw-localisation-hub/releases/download/";
const IDLE: Duration = Duration::from_secs(30);

#[derive(Deserialize)]
struct Release {
    draft: bool,
    tag_name: String,
    assets: Vec<Asset>,
}
#[derive(Deserialize)]
struct Asset {
    name: String,
    state: String,
    browser_download_url: String,
    size: u64,
    digest: Option<String>,
}
struct Selection<'a> {
    version: String,
    installer: &'a Asset,
    checksum: &'a Asset,
}

fn parse_release_version(raw: &str) -> Option<[u32; 4]> {
    let trimmed = raw.strip_suffix("-rs").unwrap_or(raw);
    let (base, rev) = trimmed
        .split_once("-beta.")
        .or_else(|| trimmed.split_once('F'))?;
    let parts = base
        .split('.')
        .chain([rev])
        .map(|segment| {
            if segment.bytes().all(|byte| byte.is_ascii_digit()) {
                segment.parse().ok()
            } else {
                None
            }
        })
        .collect::<Option<Vec<_>>>()?;
    parts.try_into().ok()
}

fn select_newer_release<'a>(
    installed: &str,
    releases: &'a [Release],
) -> Result<Option<Selection<'a>>> {
    let mut highest = parse_release_version(installed).ok_or("Invalid installed version")?;
    let mut best = None;
    for release in releases.iter().filter(|release| !release.draft) {
        let tag = release
            .tag_name
            .strip_prefix("v.")
            .or_else(|| release.tag_name.strip_prefix('v'))
            .unwrap_or(&release.tag_name);
        let Some(parts) = parse_release_version(tag) else {
            continue;
        };
        if parts <= highest {
            continue;
        }
        let canonical = tag.replace('F', "-beta.");
        let legacy = tag
            .strip_suffix("-rs")
            .unwrap_or(tag)
            .replace("-beta.", "F");
        for candidate_version in [canonical, legacy] {
            let installer_name = format!("EaW-Localisation-Hub-Setup-{candidate_version}.exe");
            let find_uploaded = |asset_name: &str| {
                release
                    .assets
                    .iter()
                    .find(|asset| asset.name == asset_name && asset.state == "uploaded")
            };
            if let (Some(installer), Some(checksum)) = (
                find_uploaded(&installer_name),
                find_uploaded(&format!("{installer_name}.sha256")),
            ) {
                for asset in [installer, checksum] {
                    if asset.browser_download_url
                        != format!("{PREFIX}{}/{}", release.tag_name, asset.name)
                    {
                        return Err("Unexpected GitHub release URL".into());
                    }
                }
                if installer.size == 0 || !(1..=1024).contains(&checksum.size) {
                    return Err("Invalid asset size".into());
                }
                highest = parts;
                best = Some(Selection {
                    version: candidate_version,
                    installer,
                    checksum,
                });
                break;
            }
        }
    }
    Ok(best)
}

fn build_http_client(api_only: bool) -> Result<Client> {
    Ok(Client::builder()
        .user_agent("EaWLocalisationHub-Updater")
        .https_only(true)
        .min_tls_version(reqwest::tls::Version::TLS_1_2)
        .redirect(if api_only {
            Policy::none()
        } else {
            Policy::limited(8)
        })
        .connect_timeout(Duration::from_secs(15))
        .build()?)
}

async fn fetch_github_releases() -> Result<Vec<Release>> {
    let mut response = build_http_client(true)?
        .get(API)
        .timeout(Duration::from_secs(20))
        .send()
        .await?;
    if response.status() != StatusCode::OK {
        return Err(format!("GitHub API: {}", response.status()).into());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > 16 * 1024 * 1024 {
            return Err("Release list too large".into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&body)?)
}

async fn download_asset(
    http: &Client,
    asset: &Asset,
    target_path: &Path,
    idle_timeout: Duration,
    mut on_progress: impl FnMut(u64) -> Result<()>,
) -> Result<String> {
    let mut response = tokio::time::timeout(
        idle_timeout,
        http.get(&asset.browser_download_url)
            .timeout(Duration::from_secs(600))
            .send(),
    )
    .await??;
    if response.status() != StatusCode::OK
        || response
            .content_length()
            .is_some_and(|expected_len| expected_len != asset.size)
    {
        return Err("Unexpected response status or size".into());
    }
    let mut file = fs::File::create_new(target_path)?;
    let mut hasher = Sha256::new();
    let mut received = 0;
    let mut last_report = None::<Instant>;
    while let Some(chunk) = tokio::time::timeout(idle_timeout, response.chunk()).await?? {
        received += chunk.len() as u64;
        if received > asset.size {
            return Err("Oversized asset".into());
        }
        file.write_all(&chunk)?;
        hasher.update(&chunk);
        if last_report.is_none_or(|ts| ts.elapsed() >= Duration::from_millis(250))
            || received == asset.size
        {
            on_progress(received)?;
            last_report = Some(Instant::now());
        }
    }
    if received != asset.size {
        return Err("Incomplete asset".into());
    }
    file.sync_all()?;
    let actual_digest = hex::encode(hasher.finalize());
    if asset
        .digest
        .as_ref()
        .is_some_and(|expected| !expected.eq_ignore_ascii_case(&format!("sha256:{actual_digest}")))
    {
        return Err("GitHub digest mismatch".into());
    }
    Ok(actual_digest)
}

fn verify_installer_checksum(
    selection: &Selection,
    actual_hash: &str,
    checksum_text: &str,
) -> Result<()> {
    let (expected_hash, filename) = checksum_text
        .trim()
        .split_once([' ', '\t'])
        .ok_or("Invalid checksum")?;
    if filename.trim_start_matches([' ', '\t']) != selection.installer.name
        || !expected_hash.eq_ignore_ascii_case(actual_hash)
    {
        return Err("Installer checksum or name mismatch".into());
    }
    Ok(())
}

struct Status<'a> {
    state: &'a Path,
    install: bool,
    json: bool,
    operation_id: Option<Uuid>,
}
impl Status<'_> {
    fn build_record(
        &self,
        stage: &str,
        message: &str,
        version: &str,
        bytes_received: u64,
        bytes_total: u64,
    ) -> serde_json::Value {
        let percent = if bytes_total > 0 {
            Some((100 * u128::from(bytes_received)) / u128::from(bytes_total))
        } else if matches!(stage, "complete" | "restart-required") {
            Some(100)
        } else {
            None
        };
        serde_json::json!({
            "OperationId": self.operation_id.map(|id| id.to_string()),
            "Stage": stage,
            "Message": message,
            "Version": version,
            "InstallRequested": self.install,
            "ProgressPercent": percent,
            "BytesReceived": bytes_received,
            "BytesTotal": bytes_total,
            "UpdatedAt": crate::format_utc_iso(SystemTime::now()),
        })
    }
    fn write_atomic(target: &Path, record: &serde_json::Value) -> Result<()> {
        let parent = target.parent().ok_or("Missing status directory")?;
        let tmp = parent.join(format!("update-status.{}.tmp", Uuid::new_v4()));
        if let Err(err) = fs::write(&tmp, record.to_string()).and_then(|_| fs::rename(&tmp, target))
        {
            let _ = fs::remove_file(tmp);
            return Err(err.into());
        }
        Ok(())
    }
    fn report(
        &self,
        stage: &str,
        message: &str,
        version: &str,
        bytes_received: u64,
        bytes_total: u64,
    ) -> Result<()> {
        let record = self.build_record(stage, message, version, bytes_received, bytes_total);
        if self.install {
            Self::write_atomic(&self.state.join("update-status.json"), &record)?;
        }
        if self.json {
            let _ = writeln!(std::io::stdout(), "{record}");
        } else if stage != "downloading" {
            let _ = writeln!(std::io::stdout(), "{stage} {version} {message}");
        }
        Ok(())
    }
    /// Publish an initialization failure for this operation without overwriting
    /// `update-status.json` owned by another active update.
    fn report_isolated_error(&self, message: &str, version: &str) {
        let record = self.build_record("error", message, version, 0, 0);
        if self.install
            && let Some(id) = self.operation_id
            && fs::create_dir_all(self.state).is_ok()
        {
            let _ = Self::write_atomic(&self.state.join(format!("update-op-{id}.json")), &record);
        }
        if self.json {
            let _ = writeln!(std::io::stdout(), "{record}");
        }
    }
}

fn read_installed_version(install_root: &Path) -> Result<String> {
    if !install_root.join("eaw-agent.exe").is_file()
        || !install_root.join("review/EaWReview.exe").is_file()
    {
        return Err("Expected an installed client, not a source checkout".into());
    }
    let installed_version = fs::read_to_string(install_root.join("VERSION"))?
        .trim_start_matches('\u{feff}')
        .trim()
        .to_owned();
    parse_release_version(&installed_version).ok_or("Invalid VERSION")?;
    let metadata_path = install_root.join("client-metadata.json");
    if metadata_path.exists()
        && serde_json::from_slice::<serde_json::Value>(&fs::read(metadata_path)?)?["version"]
            != installed_version
    {
        return Err("Inconsistent client metadata".into());
    }
    Ok(installed_version)
}

fn close_or_terminate_process(process: &Process, grace_timeout_ms: u32) -> Result<()> {
    if process.wait(0)? {
        return Ok(());
    }
    process.close_windows()?;
    if !process.wait(grace_timeout_ms)? {
        process.terminate()?;
        if !process.wait(5000)? {
            return Err("Process still running".into());
        }
    }
    Ok(())
}

async fn stop_installation_processes(
    install_root: &Path,
    state_dir: &Path,
    owner: Option<&Process>,
    stopped_any: &mut bool,
) -> Result<()> {
    let installed_agent = install_root.join("eaw-agent.exe");
    // Close the tray FIRST (while UPDATE_STOPPING_EVENT is already signaled so the
    // tray cannot launch a new Agent and must account for any starting_child).
    eaw_win::tray::close_for_update(&installed_agent)?;
    for review in desktop::processes_at(&install_root.join("review").join("EaWReview.exe"))? {
        if owner.is_none() {
            *stopped_any = true;
        }
        close_or_terminate_process(&review, 3000)?;
    }
    match desktop_commands::inspect_registered_agent(
        state_dir,
        &installed_agent,
        Some(&install_root.join("node.exe")),
    )
    .await?
    {
        RegisteredAgent::None => {}
        RegisteredAgent::LegacyNode { pid, process } => {
            if owner.is_none() {
                *stopped_any = true;
            }
            desktop_commands::terminate_verified_legacy_node(pid, &process)?;
        }
        RegisteredAgent::Native { pid, process } => {
            if owner.is_none() {
                *stopped_any = true;
            }
            // The connection can close while the Agent is already draining.
            // Keep the original process handle and re-confirm the listener
            // before retrying. Never interrupt a pending checkout write.
            if desktop_commands::shutdown(state_dir, pid).await.is_err()
                && !process.wait(1000)?
                && let Err(error) = desktop_commands::shutdown(state_dir, pid).await
                && !process.wait(9000)?
            {
                return Err(format!("Agent did not stop after retry: {error}").into());
            }
            if !process.wait(10000)? {
                return Err("Agent still draining writes. Retry after shutdown.".into());
            }
        }
        RegisteredAgent::OtherInstallation => {
            return Err("Another installation owns the Agent".into());
        }
    }
    // Close the confirmed owner (which in Stage 3C may itself be an `eaw-agent.exe`
    // control-panel process) BEFORE the final check for remaining installation binaries.
    *stopped_any = true;
    if let Some(owner_process) = owner {
        close_or_terminate_process(owner_process, 5000)?;
    }
    // Confirm no unregistered `eaw-agent.exe` from this installation remains running
    // before launching Setup.
    if !desktop::processes_at(&installed_agent)?.is_empty() {
        return Err("Desktop Agent is still running in this installation".into());
    }
    Ok(())
}

struct TempWorkDir(PathBuf);
impl Drop for TempWorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn download_and_verify_installer(
    status: &Status<'_>,
    selected: &Selection<'_>,
    work_dir: &Path,
) -> Result<(PathBuf, fs::File)> {
    let installer_asset = selected.installer;
    let installer_path = work_dir.join(&installer_asset.name);
    let http = build_http_client(false)?;
    status.report(
        "downloading",
        "Downloading installer",
        &selected.version,
        0,
        installer_asset.size,
    )?;
    let downloaded_hash = download_asset(
        &http,
        installer_asset,
        &installer_path,
        IDLE,
        |bytes_received| {
            status.report(
                "downloading",
                "Downloading installer",
                &selected.version,
                bytes_received,
                installer_asset.size,
            )
        },
    )
    .await?;
    status.report("verifying", "Verifying SHA-256", &selected.version, 0, 0)?;
    let checksum_path = work_dir.join(&selected.checksum.name);
    tokio::time::timeout(
        IDLE,
        download_asset(&http, selected.checksum, &checksum_path, IDLE, |_| Ok(())),
    )
    .await??;
    verify_installer_checksum(
        selected,
        &downloaded_hash,
        &fs::read_to_string(checksum_path)?,
    )?;
    // Hold a read-only sharing handle until Setup exits. Verify the bytes
    // actually on disk, including the final size, before stopping anything.
    use std::os::windows::fs::OpenOptionsExt;
    let mut image_handle = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&installer_path)?;
    let mut stored_hasher = Sha256::new();
    if std::io::copy(&mut image_handle, &mut stored_hasher)? != installer_asset.size
        || hex::encode(stored_hasher.finalize()) != downloaded_hash
    {
        return Err("Downloaded installer changed".into());
    }
    Ok((installer_path, image_handle))
}

async fn run_cancellable<T>(
    operation: impl Future<Output = Result<T>>,
    cancel: impl Future<Output = ()>,
) -> Result<Option<T>> {
    tokio::select! {
        biased;
        () = cancel => Ok(None),
        result = operation => result.map(Some),
    }
}

async fn update(
    install_root: &Path,
    installed_version: &str,
    status: &Status<'_>,
    owner: Option<&Process>,
    cancel_event: Option<NamedEvent>,
    fetch_releases: impl Future<Output = Result<Vec<Release>>>,
) -> Result<()> {
    let mut stopped_any = false;
    let result = perform_update(
        install_root,
        installed_version,
        status,
        owner,
        cancel_event,
        fetch_releases,
        &mut stopped_any,
    )
    .await;
    let owner_exited = owner.is_some_and(|proc| proc.wait(0).unwrap_or(false));
    finish_update(status, installed_version, result, || {
        if stopped_any || owner_exited {
            reopen_panel_after_update(install_root)?;
        }
        Ok(())
    })
}

fn reopen_panel_after_update(root: &Path) -> Result<()> {
    let native = root.join("eaw-agent.exe");
    if native.is_file() {
        std::process::Command::new(&native)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .args(["panel", "--after-update", "--project-root"])
            .arg(root)
            .current_dir(root)
            .spawn()?;
        return Ok(());
    }
    if root.join("scripts/start-agent-ui.ps1").is_file() {
        desktop_commands::settings(root, &["-AfterUpdate"])?;
    }
    Ok(())
}

fn finish_update(
    status: &Status<'_>,
    version: &str,
    result: Result<()>,
    reopen: impl FnOnce() -> Result<()>,
) -> Result<()> {
    // Success and cancellation already have a terminal record. Publish errors
    // before starting the panel, which reads the file immediately on startup.
    if let Err(e) = &result {
        status.report("error", &e.to_string(), version, 0, 0)?;
    }
    if let Err(e) = reopen() {
        eprintln!("Could not reopen Agent settings: {e}");
    }
    result
}

async fn perform_update(
    install_root: &Path,
    installed_version: &str,
    status: &Status<'_>,
    owner: Option<&Process>,
    cancel_event: Option<NamedEvent>,
    fetch_releases: impl Future<Output = Result<Vec<Release>>>,
    stopped_any: &mut bool,
) -> Result<()> {
    let report_cancelled = || status.report("cancelled", "Update cancelled", "", 0, 0);
    let cancel_ref = cancel_event.as_ref();
    // Bind `_work_dir` BEFORE `_image_handle`: Rust drops local bindings in reverse order, so
    // `_image_handle` closes its FILE_SHARE_READ handle before `TempWorkDir::drop` removes the directory.
    let (target_version, installer_path, _work_dir, _image_handle) = {
        let cancel_signal = async {
            let ctrl_c = async {
                if tokio::signal::ctrl_c().await.is_err() {
                    std::future::pending::<()>().await
                }
            };
            let named_cancel = async {
                let Some(event) = cancel_ref else {
                    std::future::pending::<()>().await;
                    return;
                };
                while !event.is_signaled() {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            };
            tokio::select! {
                () = ctrl_c => {}
                () = named_cancel => {}
            }
        };
        tokio::pin!(cancel_signal);
        if cancel_ref.is_some_and(NamedEvent::is_signaled) {
            return report_cancelled();
        }
        if status.install {
            status.report(
                "checking",
                "Checking GitHub Releases",
                installed_version,
                0,
                0,
            )?;
        }
        let Some(release_list) = run_cancellable(fetch_releases, &mut cancel_signal).await? else {
            return report_cancelled();
        };
        let Some(selected) = select_newer_release(installed_version, &release_list)? else {
            return status.report("current", "No newer release", installed_version, 0, 0);
        };
        if !status.install {
            return status.report("available", "Update available", &selected.version, 0, 0);
        }
        let updates_dir = status.state.join("updates");
        fs::create_dir_all(&updates_dir)?;
        let temp_dir_path = updates_dir.join(Uuid::new_v4().simple().to_string());
        fs::create_dir(&temp_dir_path)?;
        let work_dir = TempWorkDir(temp_dir_path);
        let Some((installer_path, image_handle)) = run_cancellable(
            download_and_verify_installer(status, &selected, &work_dir.0),
            &mut cancel_signal,
        )
        .await?
        else {
            return report_cancelled();
        };
        (selected.version, installer_path, work_dir, image_handle)
    };
    if let Some(owner_process) = owner
        && owner_process.wait(0)?
    {
        return report_cancelled();
    }
    if read_installed_version(install_root)? != installed_version {
        return Err("Installation changed while downloading".into());
    }
    // Atomically check final cancellation and close the cancel event under the
    // operation's cancel lock so `--cancel` either wins cleanly before `installing`
    // or sees the closed event and reports an error.
    let cancelled_late = {
        let _cancel_lock = match status.operation_id {
            Some(op_id) => Some(
                MutexGuard::acquire_timeout(&cancel_lock_name(op_id), 5000)?
                    .ok_or("Timed out waiting for cancellation lock")?,
            ),
            None => None,
        };
        let was_signaled = cancel_event.as_ref().is_some_and(NamedEvent::is_signaled);
        drop(cancel_event);
        was_signaled
    };
    if cancelled_late {
        return report_cancelled();
    }
    status.report("installing", "Starting Setup", &target_version, 0, 0)?;
    let _stopping_gate = {
        let _start_gate = MutexGuard::acquire_timeout(AGENT_START_GATE_MUTEX, 5000)?
            .ok_or("Timed out waiting for Agent startup gate")?;
        NamedEvent::create(UPDATE_STOPPING_EVENT, true, true)?
    };
    stop_installation_processes(install_root, status.state, owner, stopped_any).await?;
    let setup_args = format!(
        "/SILENT /SP- /NORESTART /RESTARTEXITCODE=3010 /CLOSEAPPLICATIONS /NORESTARTAPPLICATIONS /DIR=\"{}\"",
        install_root.display()
    );
    match desktop::run_setup(&installer_path, &setup_args)? {
        None | Some(2 | 5) => report_cancelled(),
        Some(0) if read_installed_version(install_root)? == target_version => {
            status.report("complete", "Client updated", &target_version, 0, 0)
        }
        Some(3010) if read_installed_version(install_root)? == target_version => status.report(
            "restart-required",
            "Client updated; restart Windows to finish",
            &target_version,
            0,
            0,
        ),
        Some(0 | 3010) => Err("Setup did not update this client".into()),
        Some(code) => Err(format!("Setup exited with {code}").into()),
    }
}

fn cancel_event_name(id: Uuid) -> String {
    format!(r"Local\EaWHubClientUpdateCancel-{id}")
}

fn cancel_lock_name(id: Uuid) -> String {
    format!(r"Local\EaWHubClientUpdateCancelLock-{id}")
}

fn ready_event_name(id: Uuid) -> String {
    format!(r"Local\EaWHubClientUpdateReady-{id}")
}

fn go_event_name(id: Uuid) -> String {
    format!(r"Local\EaWHubClientUpdateGo-{id}")
}

struct WorkerCleanupGuard {
    installed_exe: PathBuf,
    worker_id: Option<Uuid>,
}
impl Drop for WorkerCleanupGuard {
    fn drop(&mut self) {
        if let Some(id) = self.worker_id {
            let _ = std::process::Command::new(&self.installed_exe)
                .creation_flags(CREATE_NO_WINDOW)
                .args(["update", "--cleanup-worker", &id.to_string()])
                .spawn();
        }
    }
}

// Windows locks the executable image until exit. Hand off only explicit installs,
// never checks. Cleanup is restricted to a generated worker name in local state.
fn worker_exe_path(state_dir: &Path, worker_id: Uuid) -> PathBuf {
    state_dir.join(format!("update-{worker_id}.exe"))
}

fn worker_id_for_exe(exe: &Path, state_dir: &Path) -> Option<Uuid> {
    let stem = exe.file_stem()?.to_str()?;
    let (prefix, rest) = stem.split_at_checked("update-".len())?;
    if !prefix.eq_ignore_ascii_case("update-") {
        return None;
    }
    let id = rest.parse::<Uuid>().ok()?;
    desktop::same_image_path(exe, &worker_exe_path(state_dir, id)).then_some(id)
}

fn cleanup_worker_file(state_dir: &Path, worker_id: Uuid) -> Result<()> {
    let path = worker_exe_path(state_dir, worker_id);
    for _ in 0..100 {
        match fs::remove_file(&path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                std::thread::sleep(Duration::from_millis(100))
            }
            Err(err) => return Err(err.into()),
        }
    }
    Err("Update worker still running".into())
}

fn sweep_stale_workers(state: &Path, current_exe: &Path) {
    let Ok(entries) = fs::read_dir(state) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if worker_id_for_exe(&path, state).is_some()
            && !desktop::same_image_path(&path, current_exe)
        {
            let _ = fs::remove_file(path);
        }
    }
}

pub async fn run(args: &[String]) -> Result<()> {
    let state = eaw_win::local_data_dir()?;
    if let [flag, id] = args
        && flag == "--cleanup-worker"
    {
        return cleanup_worker_file(&state, id.parse()?);
    }
    let mut flags = Vec::new();
    let mut mode = None;
    let mut json = false;
    let mut cancel_target = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--install" | "--check" if mode.is_none() && cancel_target.is_none() => {
                mode = Some(arg == "--install")
            }
            "--cancel" if mode.is_none() && cancel_target.is_none() => {
                let id = iter.next().ok_or("Missing operation ID for --cancel")?;
                cancel_target = Some(id.parse::<Uuid>()?);
            }
            "--json" if !json => json = true,
            _ => flags.push(arg.clone()),
        }
    }
    if let Some(id) = cancel_target {
        if !flags.is_empty() {
            return Err("Unexpected arguments with --cancel".into());
        }
        let _cancel_lock = MutexGuard::acquire_timeout(&cancel_lock_name(id), 5000)?
            .ok_or("Update operation is busy; retry cancel")?;
        let signaled = NamedEvent::signal_existing(&cancel_event_name(id))?;
        if json {
            let _ = writeln!(
                std::io::stdout(),
                "{}",
                serde_json::json!({ "OperationId": id.to_string(), "Signaled": signaled })
            );
        }
        if !signaled {
            return Err("Update operation is not active or can no longer be cancelled".into());
        }
        return Ok(());
    }
    let install = mode.ok_or("Specify --check, --install, or --cancel <uuid>")?;
    let opts = desktop_commands::options(
        &flags,
        &[
            "--project-root",
            "--owner-process-id",
            "--owner-started-at-ticks",
            "--operation-id",
        ],
    )?;
    let root = std::path::absolute(opts.get("--project-root").ok_or("Missing --project-root")?)?;
    let exe = std::env::current_exe()?;
    let installed_exe = root.join("eaw-agent.exe");
    // Register RAII worker cleanup immediately so early validation failures still remove
    // the temporary update-<uuid>.exe copy.
    let worker_id = if install {
        worker_id_for_exe(&exe, &state)
    } else {
        None
    };
    let _worker_cleanup = WorkerCleanupGuard {
        installed_exe: installed_exe.clone(),
        worker_id,
    };
    let operation_id = if install {
        Some(match opts.get("--operation-id") {
            Some(raw) => raw.parse::<Uuid>()?,
            None => Uuid::new_v4(),
        })
    } else {
        None
    };
    if root.to_string_lossy().contains(['"', '\r', '\n']) {
        return Err("Invalid installation path".into());
    }
    if install
        && let (Ok(current_canonical), Ok(installed_canonical)) =
            (fs::canonicalize(&exe), fs::canonicalize(&installed_exe))
        && current_canonical == installed_canonical
    {
        let _ = read_installed_version(&root)?;
        let op_id = operation_id.ok_or("Missing operation ID")?;
        // Two-way handshake: parent holds the cancel event continuously and creates
        // `go_ev` unsignaled. Only if the worker signals `ready_ev` within the
        // deadline does the parent signal `go_ev` and publish `starting`; otherwise
        // the delayed worker aborts cleanly without touching client state.
        let _cancel_hold = NamedEvent::create(&cancel_event_name(op_id), false, false)?;
        let ready_ev = NamedEvent::create(&ready_event_name(op_id), false, false)?;
        let go_ev = NamedEvent::create(&go_event_name(op_id), false, false)?;
        fs::create_dir_all(&state)?;
        let worker_copy = worker_exe_path(&state, Uuid::new_v4());
        if let Err(err) = fs::copy(&exe, &worker_copy) {
            let _ = fs::remove_file(&worker_copy);
            return Err(err.into());
        }
        let mut cmd = std::process::Command::new(&worker_copy);
        cmd.creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .arg("update")
            .args(args);
        if !opts.contains_key("--operation-id") {
            cmd.args(["--operation-id", &op_id.to_string()]);
        }
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                let _ = fs::remove_file(&worker_copy);
                return Err(err.into());
            }
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready_ev.wait_ms(50)? {
            if child.try_wait()?.is_some() {
                let _ = fs::remove_file(&worker_copy);
                return Err("Update worker exited before initializing".into());
            }
            if Instant::now() >= deadline {
                return Err("Update worker did not initialize in time".into());
            }
        }
        if child.try_wait()?.is_some() {
            let _ = fs::remove_file(&worker_copy);
            return Err("Update worker exited before starting".into());
        }
        go_ev.set()?;
        if json {
            let status = Status {
                state: &state,
                install: false,
                json: true,
                operation_id: Some(op_id),
            };
            let _ = status.report("starting", "Updater started", "", 0, 0);
        }
        return Ok(());
    }
    let status = Status {
        state: &state,
        install,
        json,
        operation_id,
    };
    // Open the worker's own handle to the cancel event BEFORE completing the two-way
    // handshake with the parent so ownership is continuous and timed-out workers abort.
    let cancel_event = if let Some(op_id) = operation_id {
        let cancel_ev = NamedEvent::create(&cancel_event_name(op_id), false, false)?;
        if worker_id.is_some() {
            let Some(go_ev) = NamedEvent::open_wait(&go_event_name(op_id))? else {
                return Err("Update parent timed out before handshake".into());
            };
            if !NamedEvent::signal_existing(&ready_event_name(op_id))? {
                return Err("Update parent timed out before handshake".into());
            }
            if !go_ev.wait_ms(5000)? {
                let msg = "Update parent did not confirm start";
                status.report_isolated_error(msg, "");
                return Err(msg.into());
            }
        }
        Some(cancel_ev)
    } else {
        None
    };
    let Some(_mutex) = MutexGuard::acquire(r"Local\EaWHubClientUpdater")? else {
        let msg = "Updater already running";
        status.report_isolated_error(msg, "");
        return Err(msg.into());
    };
    if install {
        fs::create_dir_all(&state)?;
        sweep_stale_workers(&state, &exe);
    }
    let init = (|| -> Result<(String, Option<Process>)> {
        let installed_version = read_installed_version(&root)?;
        let owner = if !install {
            None
        } else {
            match (
                opts.get("--owner-process-id"),
                opts.get("--owner-started-at-ticks"),
            ) {
                (None, None) => None,
                (Some(pid), Some(ticks)) => {
                    let owner_process = Process::open(pid.parse()?)?;
                    if owner_process.started_ticks()? != ticks.parse::<u64>()?
                        || owner_process.wait(0)?
                    {
                        return Err("Update owner changed".into());
                    }
                    Some(owner_process)
                }
                _ => return Err("Specify both owner PID and start ticks".into()),
            }
        };
        Ok((installed_version, owner))
    })();
    let (installed_version, owner) = match init {
        Ok(ready) => ready,
        Err(err) => {
            if install {
                let _ = status.report("error", &err.to_string(), "", 0, 0);
            }
            return Err(err);
        }
    };
    update(
        &root,
        &installed_version,
        &status,
        owner.as_ref(),
        cancel_event,
        fetch_github_releases(),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    fn release(tag: &str, v: &str) -> Release {
        let installer = format!("EaW-Localisation-Hub-Setup-{v}.exe");
        Release {
            draft: false,
            tag_name: tag.into(),
            assets: [installer.clone(), format!("{installer}.sha256")]
                .map(|name| Asset {
                    browser_download_url: format!("{PREFIX}{tag}/{name}"),
                    name,
                    size: 3,
                    digest: None,
                    state: "uploaded".into(),
                })
                .into(),
        }
    }
    fn temp() -> TempWorkDir {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        TempWorkDir(dir)
    }
    #[tokio::test]
    async fn check_does_not_create_state_or_download() {
        let dir = temp();
        let state = dir.0.join("state");
        let status = Status {
            state: &state,
            install: false,
            json: true,
            operation_id: None,
        };
        assert!(read_installed_version(&dir.0).is_err());
        let mut list = [
            release("v0.8.9-beta.4", "0.8.9F4"),
            release("v.0.8.9F5", "0.8.9-beta.5"),
            release("v1.0.0F1", "1.0.0F1"),
        ];
        list[1].assets.pop();
        list[2].draft = true;
        assert!(
            select_newer_release("0.8.9-beta.4", &list)
                .unwrap()
                .is_none()
        );
        let selected = select_newer_release("0.8.9F3", &list).unwrap().unwrap();
        assert_eq!(selected.version, "0.8.9F4");
        let hash = "a".repeat(64);
        assert!(
            verify_installer_checksum(
                &selected,
                &hash,
                &format!("{hash}  {}\r\n", selected.installer.name)
            )
            .is_ok()
        );
        assert!(
            verify_installer_checksum(
                &selected,
                &hash,
                &format!("{}  {}", "b".repeat(64), selected.installer.name)
            )
            .is_err()
        );
        assert!(
            verify_installer_checksum(&selected, &hash, &format!("{hash}  wrong.exe")).is_err()
        );
        update(&dir.0, "0.8.9F3", &status, None, None, async {
            Ok(list.into())
        })
        .await
        .unwrap();
        assert!(!state.exists());
        let mut bad = release("v0.8.9F4", "0.8.9F4");
        bad.assets[0].browser_download_url = "https://example.org/setup.exe".into();
        assert!(select_newer_release("0.8.9F3", &[bad]).is_err());
    }

    #[test]
    fn instance_time_accepts_js_and_dotnet_precision_with_the_same_tolerance() {
        let ticks = 621_355_968_001_234_567;
        for at in [
            "1970-01-01T00:00:00.123Z",
            "1970-01-01T00:00:00.1234567Z",
            "1970-01-01T03:00:00.1234567+03:00",
            "1970-01-01T00:00:10.1234567Z",
        ] {
            assert!(desktop_commands::matches_start(at, ticks), "{at}");
        }
        for at in [
            "1970-01-01T00:00:10.1234568Z",
            "1969-12-31T23:59:50.1234566Z",
            "bad",
        ] {
            assert!(!desktop_commands::matches_start(at, ticks), "{at}");
        }
    }

    #[tokio::test]
    async fn stop_ignores_stale_corrupt_and_recycled_instance_records() {
        let dir = temp();
        let root = dir.0.join("install");
        let state = dir.0.join("state");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&state).unwrap();

        // Corrupt JSON must not block updates.
        fs::write(state.join("agent-instance.json"), "{truncated").unwrap();
        let mut stopped = false;
        stop_installation_processes(&root, &state, None, &mut stopped)
            .await
            .unwrap();
        assert!(stopped);

        // Recycled PID (current test process with old timestamp) must not block updates.
        let recycled = serde_json::json!({
            "schema": 1,
            "pid": std::process::id(),
            "startedAt": "2000-01-01T00:00:00.000Z"
        });
        fs::write(state.join("agent-instance.json"), recycled.to_string()).unwrap();
        stopped = false;
        stop_installation_processes(&root, &state, None, &mut stopped)
            .await
            .unwrap();
        assert!(stopped);

        // Elevated/SYSTEM PID (PID 4 = Windows System process -> ERROR_ACCESS_DENIED)
        // with no matching live_session must be treated as stale, not fatal.
        let system = serde_json::json!({
            "schema": 1,
            "pid": 4,
            "startedAt": "2000-01-01T00:00:00.000Z"
        });
        fs::write(state.join("agent-instance.json"), system.to_string()).unwrap();
        stopped = false;
        stop_installation_processes(&root, &state, None, &mut stopped)
            .await
            .unwrap();
        assert!(stopped);
    }

    #[test]
    fn worker_cleanup_handles_case_mixed_paths_missing_files_and_stale_sweeps() {
        let dir = temp();
        let id = Uuid::new_v4();
        let mixed = PathBuf::from(format!(
            "{}/UPDATE-{}.EXE",
            dir.0.to_string_lossy().to_uppercase(),
            id
        ));
        assert_eq!(worker_id_for_exe(&mixed, &dir.0), Some(id));
        assert_eq!(
            worker_id_for_exe(&dir.0.join("other/update-not-here.exe"), &dir.0),
            None
        );

        // Already-deleted worker file is idempotent.
        cleanup_worker_file(&dir.0, id).unwrap();

        // Sweep deletes stale update-<uuid>.exe files while keeping current exe and unrelated files.
        let stale = worker_exe_path(&dir.0, Uuid::new_v4());
        let active = worker_exe_path(&dir.0, Uuid::new_v4());
        let unrelated = dir.0.join("update-status.json");
        fs::write(&stale, b"old").unwrap();
        fs::write(&active, b"active").unwrap();
        fs::write(&unrelated, b"{}").unwrap();

        sweep_stale_workers(&dir.0, &active);
        assert!(!stale.exists());
        assert!(active.exists());
        assert!(unrelated.exists());
    }

    #[test]
    fn panel_observes_terminal_status_and_cannot_overwrite_it() {
        let dir = temp();
        let status = Status {
            state: &dir.0,
            install: true,
            json: false,
            operation_id: Some(Uuid::new_v4()),
        };
        let stage = || {
            serde_json::from_slice::<serde_json::Value>(
                &fs::read(dir.0.join("update-status.json")).unwrap(),
            )
            .unwrap()["Stage"]
                .clone()
        };
        for expected in ["complete", "restart-required", "cancelled", "error"] {
            status
                .report("installing", "Setup", "1.2.3F4", 0, 0)
                .unwrap();
            let result = if expected == "error" {
                Err("Setup failed".into())
            } else {
                status.report(expected, "done", "1.2.3F4", 0, 0)
            };
            let mut opened = false;
            let outcome = finish_update(&status, "1.2.3F4", result, || {
                opened = true;
                assert_eq!(stage(), expected);
                Err("Panel failed".into())
            });
            assert!(opened);
            assert_eq!(outcome.is_err(), expected == "error");
            assert_eq!(stage(), expected);
        }
    }

    #[test]
    fn update_progress_replaces_status_atomically() {
        let dir = temp();
        let status = Status {
            state: &dir.0,
            install: true,
            json: false,
            operation_id: Some(Uuid::new_v4()),
        };
        for n in [0, 5, 10] {
            status
                .report("downloading", "test", "1.2.3F4", n, 10)
                .unwrap();
            let raw = fs::read(dir.0.join("update-status.json")).unwrap();
            let record: serde_json::Value = serde_json::from_slice(&raw).unwrap();
            assert_eq!(record["ProgressPercent"], n * 10);
            assert_eq!(record["BytesReceived"], n);
            assert_eq!(
                record["OperationId"],
                status.operation_id.unwrap().to_string()
            );
            assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
        }
    }

    #[tokio::test]
    async fn named_cancel_event_cancels_update_and_isolated_error_preserves_active_status() {
        let dir = temp();
        let active_id = Uuid::new_v4();
        let active = Status {
            state: &dir.0,
            install: true,
            json: false,
            operation_id: Some(active_id),
        };
        active
            .report("downloading", "Active download", "1.2.3F4", 5, 10)
            .unwrap();

        let rival_id = Uuid::new_v4();
        let rival = Status {
            state: &dir.0,
            install: true,
            json: false,
            operation_id: Some(rival_id),
        };
        rival.report_isolated_error("Updater already running", "");

        let active_json: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.0.join("update-status.json")).unwrap()).unwrap();
        assert_eq!(active_json["OperationId"], active_id.to_string());
        assert_eq!(active_json["Stage"], "downloading");

        let rival_json: serde_json::Value = serde_json::from_slice(
            &fs::read(dir.0.join(format!("update-op-{rival_id}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(rival_json["OperationId"], rival_id.to_string());
        assert_eq!(rival_json["Stage"], "error");

        let op_id = Uuid::new_v4();
        let cancel_ev = NamedEvent::create(&cancel_event_name(op_id), false, false).unwrap();
        let status = Status {
            state: &dir.0,
            install: true,
            json: false,
            operation_id: Some(op_id),
        };
        assert!(NamedEvent::signal_existing(&cancel_event_name(op_id)).unwrap());
        update(
            &dir.0,
            "0.8.9F3",
            &status,
            None,
            Some(cancel_ev),
            std::future::pending(),
        )
        .await
        .unwrap();
        let cancelled_json: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.0.join("update-status.json")).unwrap()).unwrap();
        assert_eq!(cancelled_json["Stage"], "cancelled");
        assert_eq!(cancelled_json["OperationId"], op_id.to_string());

        // Missing cancel event returns an error from `--cancel <uuid>` instead of silent success.
        let absent = Uuid::new_v4();
        assert!(run(&["--cancel".into(), absent.to_string()]).await.is_err());
    }

    #[test]
    fn work_dir_drop_succeeds_when_share_mode_image_handle_drops_first() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let file = dir.join("setup.exe");
        fs::write(&file, b"installer").unwrap();
        {
            let (_work, _image) = {
                let work = TempWorkDir(dir.clone());
                let image = fs::OpenOptions::new()
                    .read(true)
                    .share_mode(1)
                    .open(&file)
                    .unwrap();
                (work, image)
            };
        }
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn transfer_limits_progress_cancel_and_idle() {
        use axum::{Router, body::Body, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route("/", get(|| async { "abc" })).route(
            "/stall",
            get(|| async {
                use futures_util::{StreamExt, stream};
                Body::from_stream(
                    stream::iter([Ok::<_, std::io::Error>(vec![1u8])]).chain(stream::pending()),
                )
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = Client::builder().no_proxy().build().unwrap();
        let dir = temp();
        let mut asset = release("v1.0.0F1", "1.0.0F1").assets.remove(0);
        asset.browser_download_url = base.clone();
        let mut bytes = 0;
        let out = dir.0.join("test");
        assert_eq!(
            download_asset(&http, &asset, &out, IDLE, |received| {
                bytes = received;
                Ok(())
            })
            .await
            .unwrap(),
            hex::encode(Sha256::digest(b"abc"))
        );
        assert_eq!(bytes, 3);
        fs::remove_file(&out).unwrap();
        asset.size = 4;
        assert!(
            download_asset(&http, &asset, &out, IDLE, |_| Ok(()))
                .await
                .is_err()
        );
        asset.size = 3;
        asset.digest = Some("sha256:wrong".into());
        assert!(
            download_asset(&http, &asset, &out, IDLE, |_| Ok(()))
                .await
                .unwrap_err()
                .to_string()
                .contains("digest")
        );
        fs::remove_file(&out).unwrap();
        asset.browser_download_url = format!("{base}/stall");
        assert!(
            download_asset(&http, &asset, &out, Duration::from_millis(100), |_| Ok(()))
                .await
                .unwrap_err()
                .is::<tokio::time::error::Elapsed>()
        );
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut tx = Some(tx);
        let cancel_path = dir.0.join("cancel");
        let op = download_asset(&http, &asset, &cancel_path, IDLE, |_| {
            tx.take().unwrap().send(()).unwrap();
            Ok(())
        });
        assert!(
            run_cancellable(op, async { rx.await.unwrap() })
                .await
                .unwrap()
                .is_none()
        );
        server.abort();
    }
}
