//! GitHub release selection, bounded download and explicit Inno Setup handoff.
use crate::desktop_commands::{self, RegisteredAgent, Result};
use eaw_win::desktop::{self, MutexGuard, Process};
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

const CREATE_NO_WINDOW: u32 = 0x08000000;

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

fn version(s: &str) -> Option<[u32; 4]> {
    let (base, rev) = s.split_once("-beta.").or_else(|| s.split_once('F'))?;
    let parts = base
        .split('.')
        .chain([rev])
        .map(|s| {
            if s.bytes().all(|b| b.is_ascii_digit()) {
                s.parse().ok()
            } else {
                None
            }
        })
        .collect::<Option<Vec<_>>>()?;
    parts.try_into().ok()
}
fn select<'a>(installed: &str, releases: &'a [Release]) -> Result<Option<Selection<'a>>> {
    let mut highest = version(installed).ok_or("Invalid installed version")?;
    let mut best = None;
    for r in releases.iter().filter(|r| !r.draft) {
        let tag = r
            .tag_name
            .strip_prefix("v.")
            .or_else(|| r.tag_name.strip_prefix('v'))
            .unwrap_or(&r.tag_name);
        let Some(parts) = version(tag) else { continue };
        if parts <= highest {
            continue;
        }
        let canonical = tag.replace('F', "-beta.");
        for v in [canonical, tag.replace("-beta.", "F")] {
            let name = format!("EaW-Localisation-Hub-Setup-{v}.exe");
            let find = |n: &str| {
                r.assets
                    .iter()
                    .find(|a| a.name == n && a.state == "uploaded")
            };
            if let (Some(installer), Some(checksum)) =
                (find(&name), find(&format!("{name}.sha256")))
            {
                for a in [installer, checksum] {
                    if a.browser_download_url != format!("{PREFIX}{}/{}", r.tag_name, a.name) {
                        return Err("Unexpected GitHub release URL".into());
                    }
                }
                if installer.size == 0 || !(1..=1024).contains(&checksum.size) {
                    return Err("Invalid asset size".into());
                }
                highest = parts;
                best = Some(Selection {
                    version: v,
                    installer,
                    checksum,
                });
                break;
            }
        }
    }
    Ok(best)
}

fn client(api: bool) -> Result<Client> {
    Ok(Client::builder()
        .user_agent("EaWLocalisationHub-Updater")
        .https_only(true)
        .min_tls_version(reqwest::tls::Version::TLS_1_2)
        .redirect(if api {
            Policy::none()
        } else {
            Policy::limited(8)
        })
        .connect_timeout(Duration::from_secs(15))
        .build()?)
}
async fn releases() -> Result<Vec<Release>> {
    let mut r = client(true)?
        .get(API)
        .timeout(Duration::from_secs(20))
        .send()
        .await?;
    if r.status() != StatusCode::OK {
        return Err(format!("GitHub API: {}", r.status()).into());
    }
    let mut buf = Vec::new();
    while let Some(chunk) = r.chunk().await? {
        if buf.len() + chunk.len() > 16 * 1024 * 1024 {
            return Err("Release list too large".into());
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&buf)?)
}

async fn save(
    http: &Client,
    a: &Asset,
    path: &Path,
    idle: Duration,
    mut progress: impl FnMut(u64) -> Result<()>,
) -> Result<String> {
    let mut r = tokio::time::timeout(
        idle,
        http.get(&a.browser_download_url)
            .timeout(Duration::from_secs(600))
            .send(),
    )
    .await??;
    if r.status() != StatusCode::OK || r.content_length().is_some_and(|n| n != a.size) {
        return Err("Unexpected response status or size".into());
    }
    let mut file = fs::File::create_new(path)?;
    let mut hash = Sha256::new();
    let mut received = 0;
    let mut last = None::<Instant>;
    while let Some(chunk) = tokio::time::timeout(idle, r.chunk()).await?? {
        received += chunk.len() as u64;
        if received > a.size {
            return Err("Oversized asset".into());
        }
        file.write_all(&chunk)?;
        hash.update(&chunk);
        if last.is_none_or(|t| t.elapsed() >= Duration::from_millis(250)) || received == a.size {
            progress(received)?;
            last = Some(Instant::now());
        }
    }
    if received != a.size {
        return Err("Incomplete asset".into());
    }
    file.sync_all()?;
    let actual = hex::encode(hash.finalize());
    if a.digest
        .as_ref()
        .is_some_and(|s| !s.eq_ignore_ascii_case(&format!("sha256:{actual}")))
    {
        return Err("GitHub digest mismatch".into());
    }
    Ok(actual)
}

fn verify(selection: &Selection, hash: &str, text: &str) -> Result<()> {
    let (expected, filename) = text
        .trim()
        .split_once([' ', '\t'])
        .ok_or("Invalid checksum")?;
    if filename.trim_start_matches([' ', '\t']) != selection.installer.name
        || !expected.eq_ignore_ascii_case(hash)
    {
        return Err("Installer checksum or name mismatch".into());
    }
    Ok(())
}

struct Status<'a> {
    state: &'a Path,
    install: bool,
    json: bool,
}
impl Status<'_> {
    fn report(&self, stage: &str, message: &str, v: &str, n: u64, total: u64) -> Result<()> {
        let percent = if total > 0 {
            Some((100 * u128::from(n)) / u128::from(total))
        } else if stage == "complete" {
            Some(100)
        } else {
            None
        };
        let record = serde_json::json!({"Stage":stage,"Message":message,"Version":v,"InstallRequested":self.install,"ProgressPercent":percent,"BytesReceived":n,"BytesTotal":total,"UpdatedAt":crate::format_utc_iso(SystemTime::now())});
        if self.install {
            let tmp = self
                .state
                .join(format!("update-status.{}.tmp", Uuid::new_v4()));
            if let Err(e) = fs::write(&tmp, record.to_string())
                .and_then(|_| fs::rename(&tmp, self.state.join("update-status.json")))
            {
                let _ = fs::remove_file(tmp);
                return Err(e.into());
            }
        }
        if self.json {
            let _ = writeln!(std::io::stdout(), "{record}");
        } else if stage != "downloading" {
            let _ = writeln!(std::io::stdout(), "{stage} {v} {message}");
        }
        Ok(())
    }
}

fn installed(root: &Path) -> Result<String> {
    if !root.join("eaw-agent.exe").is_file() || !root.join("review/EaWReview.exe").is_file() {
        return Err("Expected an installed client, not a source checkout".into());
    }
    let v = fs::read_to_string(root.join("VERSION"))?
        .trim_start_matches('\u{feff}')
        .trim()
        .to_owned();
    version(&v).ok_or("Invalid VERSION")?;
    let meta = root.join("client-metadata.json");
    if meta.exists()
        && serde_json::from_slice::<serde_json::Value>(&fs::read(meta)?)?["version"] != v
    {
        return Err("Inconsistent client metadata".into());
    }
    Ok(v)
}

fn finish(process: &Process, timeout: u32) -> Result<()> {
    if process.wait(0)? {
        return Ok(());
    }
    process.close_windows()?;
    if !process.wait(timeout)? {
        process.terminate()?;
        if !process.wait(5000)? {
            return Err("Process still running".into());
        }
    }
    Ok(())
}

async fn stop(
    root: &Path,
    state: &Path,
    owner: Option<&Process>,
    stopped: &mut bool,
) -> Result<()> {
    for review in desktop::processes_at(&root.join("review").join("EaWReview.exe"))? {
        if owner.is_none() {
            *stopped = true;
        }
        finish(&review, 3000)?;
    }
    match desktop_commands::inspect_registered_agent(
        state,
        &root.join("eaw-agent.exe"),
        Some(&root.join("node.exe")),
    )
    .await?
    {
        RegisteredAgent::None => {}
        RegisteredAgent::LegacyNode { pid } => {
            if let Some(p) = Process::if_running(pid)? {
                if owner.is_none() {
                    *stopped = true;
                }
                p.terminate()?;
                if !p.wait(10000)? {
                    return Err("Legacy Agent did not exit in time".into());
                }
            }
        }
        RegisteredAgent::Native { pid, process } => {
            if owner.is_none() {
                *stopped = true;
            }
            // The connection can close while the Agent is already draining.
            // Keep the original process handle and re-confirm the listener
            // before retrying. Never interrupt a pending checkout write.
            if desktop_commands::shutdown(state, pid).await.is_err()
                && !process.wait(1000)?
                && let Err(error) = desktop_commands::shutdown(state, pid).await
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
    eaw_win::tray::close_for_update(&root.join("eaw-agent.exe"))?;
    *stopped = true;
    if let Some(owner) = owner {
        finish(owner, 5000)?;
    }
    Ok(())
}

struct Work(PathBuf);
impl Drop for Work {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn download(
    status: &Status<'_>,
    selected: &Selection<'_>,
    work: &Path,
) -> Result<(PathBuf, fs::File)> {
    let a = selected.installer;
    let path = work.join(&a.name);
    let http = client(false)?;
    status.report(
        "downloading",
        "Downloading installer",
        &selected.version,
        0,
        a.size,
    )?;
    let hash = save(&http, a, &path, IDLE, |n| {
        status.report(
            "downloading",
            "Downloading installer",
            &selected.version,
            n,
            a.size,
        )
    })
    .await?;
    status.report("verifying", "Verifying SHA-256", &selected.version, 0, 0)?;
    let checksum = work.join(&selected.checksum.name);
    tokio::time::timeout(
        IDLE,
        save(&http, selected.checksum, &checksum, IDLE, |_| Ok(())),
    )
    .await??;
    verify(selected, &hash, &fs::read_to_string(checksum)?)?;
    // Hold a read-only sharing handle until Setup exits. Verify the bytes
    // actually on disk, including the final size, before stopping anything.
    use std::os::windows::fs::OpenOptionsExt;
    let mut image = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&path)?;
    let mut stored = Sha256::new();
    if std::io::copy(&mut image, &mut stored)? != a.size || hex::encode(stored.finalize()) != hash {
        return Err("Downloaded installer changed".into());
    }
    Ok((path, image))
}

async fn cancellable<T>(
    operation: impl Future<Output = Result<T>>,
    cancel: impl Future<Output = ()>,
) -> Result<Option<T>> {
    tokio::select! {biased; _=cancel=>Ok(None),result=operation=>result.map(Some)}
}

async fn update(
    root: &Path,
    installed_version: &str,
    status: &Status<'_>,
    owner: Option<&Process>,
    fetch: impl Future<Output = Result<Vec<Release>>>,
) -> Result<()> {
    let mut stopped = false;
    let result = perform_update(root, installed_version, status, owner, fetch, &mut stopped).await;
    finish_update(status, installed_version, result, || {
        if stopped && root.join("scripts/start-agent-ui.ps1").is_file() {
            desktop_commands::settings(root, &["-AfterUpdate"])?;
        }
        Ok(())
    })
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
    root: &Path,
    installed_version: &str,
    status: &Status<'_>,
    owner: Option<&Process>,
    fetch: impl Future<Output = Result<Vec<Release>>>,
    stopped: &mut bool,
) -> Result<()> {
    let cancelled = || status.report("cancelled", "Update cancelled", "", 0, 0);
    let signal = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await
        }
    };
    tokio::pin!(signal);
    if status.install {
        status.report(
            "checking",
            "Checking GitHub Releases",
            installed_version,
            0,
            0,
        )?;
    }
    let Some(list) = cancellable(fetch, &mut signal).await? else {
        return cancelled();
    };
    let Some(s) = select(installed_version, &list)? else {
        return status.report("current", "No newer release", installed_version, 0, 0);
    };
    if !status.install {
        return status.report("available", "Update available", &s.version, 0, 0);
    }
    let updates = status.state.join("updates");
    fs::create_dir_all(&updates)?;
    let dir = updates.join(Uuid::new_v4().simple().to_string());
    fs::create_dir(&dir)?;
    let work = Work(dir);
    let Some((path, _image)) = cancellable(download(status, &s, &work.0), &mut signal).await?
    else {
        return cancelled();
    };
    if let Some(p) = owner
        && p.wait(0)?
    {
        return cancelled();
    }
    if installed(root)? != installed_version {
        return Err("Installation changed while downloading".into());
    }
    status.report("installing", "Starting Setup", &s.version, 0, 0)?;
    stop(root, status.state, owner, stopped).await?;
    let args = format!(
        "/SILENT /SP- /NORESTART /RESTARTEXITCODE=3010 /CLOSEAPPLICATIONS /NORESTARTAPPLICATIONS /DIR=\"{}\"",
        root.display()
    );
    match desktop::run_setup(&path, &args)? {
        None | Some(2 | 5) => cancelled(),
        Some(0) if installed(root)? == s.version => {
            status.report("complete", "Client updated", &s.version, 0, 0)
        }
        Some(0) => Err("Setup did not update this client".into()),
        Some(code) => Err(format!("Setup exited with {code}").into()),
    }
}

// Windows locks the executable image until exit. Hand off only explicit installs,
// never checks. Cleanup is restricted to a generated worker name in local state.
fn worker(state: &Path, id: Uuid) -> PathBuf {
    state.join(format!("update-{id}.exe"))
}

fn worker_id_for_exe(exe: &Path, state: &Path) -> Option<Uuid> {
    let stem = exe.file_stem()?.to_str()?;
    let (prefix, rest) = stem.split_at_checked("update-".len())?;
    if !prefix.eq_ignore_ascii_case("update-") {
        return None;
    }
    let id = rest.parse::<Uuid>().ok()?;
    desktop::same_image_path(exe, &worker(state, id)).then_some(id)
}

fn cleanup_worker_file(state: &Path, id: Uuid) -> Result<()> {
    let path = worker(state, id);
    for _ in 0..100 {
        match fs::remove_file(&path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                std::thread::sleep(Duration::from_millis(100))
            }
            Err(e) => return Err(e.into()),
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
    for arg in args {
        match arg.as_str() {
            "--install" | "--check" if mode.is_none() => mode = Some(arg == "--install"),
            "--json" if !json => json = true,
            _ => flags.push(arg.clone()),
        }
    }
    let install = mode.ok_or("Specify --check or --install")?;
    let opts = desktop_commands::options(
        &flags,
        &[
            "--project-root",
            "--owner-process-id",
            "--owner-started-at-ticks",
        ],
    )?;
    let root = std::path::absolute(opts.get("--project-root").ok_or("Missing --project-root")?)?;
    if root.to_string_lossy().contains(['"', '\r', '\n']) {
        return Err("Invalid installation path".into());
    }
    let v = installed(&root)?;
    let exe = std::env::current_exe()?;
    let installed_exe = root.join("eaw-agent.exe");
    if install && fs::canonicalize(&exe)? == fs::canonicalize(&installed_exe)? {
        fs::create_dir_all(&state)?;
        let copy = worker(&state, Uuid::new_v4());
        fs::copy(&exe, &copy)?;
        if let Err(e) = std::process::Command::new(&copy)
            .creation_flags(CREATE_NO_WINDOW)
            .arg("update")
            .args(args)
            .spawn()
        {
            let _ = fs::remove_file(copy);
            return Err(e.into());
        }
        return Ok(());
    }
    let status = Status {
        state: &state,
        install,
        json,
    };
    let result = async {
        let _mutex =
            MutexGuard::acquire(r"Local\EaWHubClientUpdater")?.ok_or("Updater already running")?;
        if install {
            fs::create_dir_all(&state)?;
            sweep_stale_workers(&state, &exe);
        }
        let owner = if !install {
            None
        } else {
            match (
                opts.get("--owner-process-id"),
                opts.get("--owner-started-at-ticks"),
            ) {
                (None, None) => None,
                (Some(pid), Some(ticks)) => {
                    let p = Process::open(pid.parse()?)?;
                    if p.started_ticks()? != ticks.parse::<u64>()? || p.wait(0)? {
                        return Err("Update owner changed".into());
                    }
                    Some(p)
                }
                _ => return Err("Specify both owner PID and start ticks".into()),
            }
        };
        update(&root, &v, &status, owner.as_ref(), releases()).await
    }
    .await;
    if install && let Some(id) = worker_id_for_exe(&exe, &state) {
        let _ = std::process::Command::new(installed_exe)
            .creation_flags(CREATE_NO_WINDOW)
            .args(["update", "--cleanup-worker", &id.to_string()])
            .spawn();
    }
    result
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
    fn temp() -> Work {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        Work(dir)
    }
    #[tokio::test]
    async fn check_does_not_create_state_or_download() {
        let dir = temp();
        let state = dir.0.join("state");
        let status = Status {
            state: &state,
            install: false,
            json: true,
        };
        assert!(installed(&dir.0).is_err());
        let mut list = [
            release("v0.8.9-beta.4", "0.8.9F4"),
            release("v.0.8.9F5", "0.8.9-beta.5"),
            release("v1.0.0F1", "1.0.0F1"),
        ];
        list[1].assets.pop();
        list[2].draft = true;
        assert!(select("0.8.9-beta.4", &list).unwrap().is_none());
        let s = select("0.8.9F3", &list).unwrap().unwrap();
        assert_eq!(s.version, "0.8.9F4");
        let hash = "a".repeat(64);
        assert!(verify(&s, &hash, &format!("{hash}  {}\r\n", s.installer.name)).is_ok());
        assert!(
            verify(
                &s,
                &hash,
                &format!("{}  {}", "b".repeat(64), s.installer.name)
            )
            .is_err()
        );
        assert!(verify(&s, &hash, &format!("{hash}  wrong.exe")).is_err());
        update(&dir.0, "0.8.9F3", &status, None, async { Ok(list.into()) })
            .await
            .unwrap();
        assert!(!state.exists());
        let mut bad = release("v0.8.9F4", "0.8.9F4");
        bad.assets[0].browser_download_url = "https://example.org/setup.exe".into();
        assert!(select("0.8.9F3", &[bad]).is_err());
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
        stop(&root, &state, None, &mut stopped).await.unwrap();
        assert!(stopped);

        // Recycled PID (current test process with old timestamp) must not block updates.
        let recycled = serde_json::json!({
            "schema": 1,
            "pid": std::process::id(),
            "startedAt": "2000-01-01T00:00:00.000Z"
        });
        fs::write(state.join("agent-instance.json"), recycled.to_string()).unwrap();
        stopped = false;
        stop(&root, &state, None, &mut stopped).await.unwrap();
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
        stop(&root, &state, None, &mut stopped).await.unwrap();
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
        let stale = worker(&dir.0, Uuid::new_v4());
        let active = worker(&dir.0, Uuid::new_v4());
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
        };
        let stage = || {
            serde_json::from_slice::<serde_json::Value>(
                &fs::read(dir.0.join("update-status.json")).unwrap(),
            )
            .unwrap()["Stage"]
                .clone()
        };
        for expected in ["complete", "cancelled", "error"] {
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
        };
        for n in [0, 5, 10] {
            status
                .report("downloading", "test", "1.2.3F4", n, 10)
                .unwrap();
            let raw = fs::read(dir.0.join("update-status.json")).unwrap();
            let record: serde_json::Value = serde_json::from_slice(&raw).unwrap();
            assert_eq!(record["ProgressPercent"], n * 10);
            assert_eq!(record["BytesReceived"], n);
            assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
        }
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
        let mut a = release("v1.0.0F1", "1.0.0F1").assets.remove(0);
        a.browser_download_url = base.clone();
        let mut bytes = 0;
        let out = dir.0.join("test");
        assert_eq!(
            save(&http, &a, &out, IDLE, |n| {
                bytes = n;
                Ok(())
            })
            .await
            .unwrap(),
            hex::encode(Sha256::digest(b"abc"))
        );
        assert_eq!(bytes, 3);
        fs::remove_file(&out).unwrap();
        a.size = 4;
        assert!(save(&http, &a, &out, IDLE, |_| Ok(())).await.is_err());
        a.size = 3;
        a.digest = Some("sha256:wrong".into());
        assert!(
            save(&http, &a, &out, IDLE, |_| Ok(()))
                .await
                .unwrap_err()
                .to_string()
                .contains("digest")
        );
        fs::remove_file(&out).unwrap();
        a.browser_download_url = format!("{base}/stall");
        assert!(
            save(&http, &a, &out, Duration::from_millis(100), |_| Ok(()))
                .await
                .unwrap_err()
                .is::<tokio::time::error::Elapsed>()
        );
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut tx = Some(tx);
        let cancel_path = dir.0.join("cancel");
        let op = save(&http, &a, &cancel_path, IDLE, |_| {
            tx.take().unwrap().send(()).unwrap();
            Ok(())
        });
        assert!(
            cancellable(op, async { rx.await.unwrap() })
                .await
                .unwrap()
                .is_none()
        );
        server.abort();
    }
}
