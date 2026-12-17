use eaw_win::desktop::{self, NamedEvent, Process};
use std::{
    fs,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command},
    time::Duration,
};
pub(crate) type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub(crate) const CREATE_NO_WINDOW: u32 = 0x08000000;
pub const UPDATE_STOPPING_EVENT: &str = r"Local\EaWHubClientUpdateStopping";
pub const AGENT_START_GATE_MUTEX: &str = r"Local\EaWHubAgentStartGate";

pub(crate) fn matches_start(at: &str, ticks: u64) -> bool {
    const UNIX_EPOCH_TICKS: i128 = 621_355_968_000_000_000;
    let start_ns = (i128::from(ticks) - UNIX_EPOCH_TICKS) * 100;
    at.parse::<jiff::Timestamp>().is_ok_and(|stamp| {
        stamp.as_nanosecond().abs_diff(start_ns) <= Duration::from_secs(10).as_nanos()
    })
}

pub(crate) enum RegisteredAgent {
    None,
    Native { pid: u32, process: Process },
    LegacyNode { pid: u32, process: Process },
    OtherInstallation,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct AgentConfig {
    #[serde(default)]
    repo: PathBuf,
    #[serde(default)]
    server: String,
    #[serde(default)]
    user: String,
    #[serde(default)]
    color: String,
}

/// Start `eaw-agent.exe` from saved `agent-config.json`. Returns `Ok(None)` when
/// configuration is missing or incomplete so the caller can open settings UI.
pub(crate) fn spawn_configured_agent(
    exe: &Path,
    root: &Path,
    state: &Path,
) -> Result<Option<Child>> {
    if NamedEvent::is_open_and_signaled(UPDATE_STOPPING_EVENT) {
        return Err("Client update in progress".into());
    }
    let config = state.join("agent-config.json");
    if !config.is_file() {
        return Ok(None);
    }
    let raw = fs::read(config)?;
    let c: AgentConfig = serde_json::from_slice(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw))?;
    if c.repo.as_os_str().is_empty() || c.server.trim().is_empty() || c.user.trim().is_empty() {
        return Ok(None);
    }
    let color = if c.color.trim().is_empty() {
        "#6aa9ff"
    } else {
        c.color.trim()
    };
    let logs = state.join("logs");
    fs::create_dir_all(&logs)?;
    let log = |name| {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(logs.join(name))
    };
    if NamedEvent::is_open_and_signaled(UPDATE_STOPPING_EVENT) {
        return Err("Client update in progress".into());
    }
    let child = Command::new(exe)
        .creation_flags(CREATE_NO_WINDOW)
        .env_remove("EAW_HUB_TOKEN")
        .current_dir(root)
        .arg("--repo")
        .arg(c.repo)
        .args([
            "--server",
            c.server.trim(),
            "--user",
            c.user.trim(),
            "--color",
            color,
            "--state",
        ])
        .arg(state)
        .arg("--windows-credentials")
        .stdin(std::process::Stdio::null())
        .stdout(log("agent.out.log")?)
        .stderr(log("agent.err.log")?)
        .spawn()?;
    Ok(Some(child))
}

/// Re-open a verified legacy `node.exe` process with `PROCESS_TERMINATE`,
/// confirming its start time and image path still match the pinned handle before
/// terminating. Prevents killing a recycled PID.
pub(crate) fn terminate_verified_legacy_node(pid: u32, verified: &Process) -> Result<()> {
    if verified.wait(0)? {
        return Ok(());
    }
    let expected_ticks = verified.started_ticks()?;
    let expected_image = verified.image()?;
    let Some(term) = Process::if_running(pid)? else {
        return Ok(());
    };
    if term.started_ticks()? != expected_ticks
        || !desktop::same_image_path(&term.image()?, &expected_image)
    {
        return Ok(());
    }
    term.terminate()?;
    if !term.wait(10000)? {
        return Err("Legacy Agent did not exit in time".into());
    }
    Ok(())
}

fn is_known_agent_filename(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("eaw-agent.exe") || name.eq_ignore_ascii_case("node.exe")
        })
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstanceSummary {
    pid: u32,
    started_at: String,
}

/// Inspect `agent-instance.json` (and fall back to `review-session.json` when the
/// instance record is missing, corrupt, or points to a stale/recycled PID).
pub(crate) async fn inspect_registered_agent(
    state: &Path,
    expected_native_exe: &Path,
    legacy_node_exe: Option<&Path>,
) -> Result<RegisteredAgent> {
    let file = state.join("agent-instance.json");
    if let Ok(raw) = fs::read(&file)
        && let Ok(record) = crate::instance_registry::parse_record::<InstanceSummary>(&raw)
    {
        match Process::if_running_query_sync(record.pid) {
            Ok(Some(process)) => {
                if let (Ok(ticks), Ok(image)) = (process.started_ticks(), process.image())
                    && matches_start(&record.started_at, ticks)
                {
                    if desktop::same_image_path(&image, expected_native_exe) {
                        return Ok(RegisteredAgent::Native {
                            pid: record.pid,
                            process,
                        });
                    }
                    if legacy_node_exe.is_some_and(|node| desktop::same_image_path(&image, node)) {
                        return Ok(RegisteredAgent::LegacyNode {
                            pid: record.pid,
                            process,
                        });
                    }
                    if is_known_agent_filename(&image) {
                        return Ok(RegisteredAgent::OtherInstallation);
                    }
                }
            }
            Ok(None) => {}
            Err(err) if desktop::is_access_denied(&err) => {
                // Likely a recycled elevated/SYSTEM PID; fall through to live_session
                // so a genuine active session is still detected.
            }
            Err(err) => return Err(err.into()),
        }
    }

    if let Some(session) = crate::review_launcher::live_session(state).await {
        let Some(process) = Process::if_running_query_sync(session.pid)? else {
            return Ok(RegisteredAgent::None);
        };
        let image = process.image()?;
        if desktop::same_image_path(&image, expected_native_exe) {
            return Ok(RegisteredAgent::Native {
                pid: session.pid,
                process,
            });
        }
        return Ok(RegisteredAgent::OtherInstallation);
    }

    Ok(RegisteredAgent::None)
}

pub(crate) fn options<'a>(
    args: &'a [String],
    allowed: &[&str],
) -> Result<std::collections::HashMap<&'a str, &'a str>> {
    let mut map = std::collections::HashMap::new();
    for pair in args.chunks(2) {
        let [key, value] = pair else {
            return Err("Expected option value".into());
        };
        if !allowed.contains(&key.as_str())
            || value.is_empty()
            || value.starts_with("--")
            || map.insert(key.as_str(), value.as_str()).is_some()
        {
            return Err(format!("Invalid or duplicate option {key}").into());
        }
    }
    Ok(map)
}

pub(crate) async fn shutdown(state: &Path, pid: u32) -> Result<()> {
    let session = crate::review_launcher::live_session(state)
        .await
        .filter(|s| s.pid == pid)
        .ok_or("Cannot confirm Desktop Agent session")?;
    let response = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(3))
        .build()?
        .post(format!("{}/api/shutdown", session.origin))
        .bearer_auth(session.token)
        .send()
        .await?;
    if !response.status().is_success() {
        return Err(format!("Shutdown failed: {}", response.status()).into());
    }
    Ok(())
}

pub(crate) fn open_panel(exe: &Path, root: &Path, extra_args: &[&str]) -> Result<Child> {
    use std::process::Stdio;
    Ok(Command::new(exe)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .arg("panel")
        .args(extra_args)
        .arg("--project-root")
        .arg(root)
        .current_dir(root)
        .spawn()?)
}

pub(crate) fn settings(root: &Path, flags: &[&str]) -> Result<std::process::Child> {
    use std::os::windows::process::CommandExt;
    Ok(std::process::Command::new("powershell.exe")
        .creation_flags(0x08000000)
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(root.join("scripts/start-agent-ui.ps1"))
        .args(flags)
        .current_dir(root)
        .spawn()?)
}
pub fn install_codex(args: &[String]) -> Result<()> {
    use crate::codex::executable::codex_executable;
    use eaw_win::UiLanguage;
    let language = match args {
        [] => UiLanguage::load(eaw_win::local_data_dir().ok().as_deref()),
        [key, value] if key == "--language" => match value.as_str() {
            "ru" | "russian" => UiLanguage::Russian,
            "en" | "english" => UiLanguage::English,
            _ => return Err("Expected ru or en".into()),
        },
        _ => return Err("Usage: eaw-agent install-codex [--language ru|en]".into()),
    };
    if codex_executable().is_ok() {
        return Ok(());
    }
    let _ = std::process::Command::new("winget.exe")
        .args([
            "install",
            "--id",
            "OpenAI.Codex",
            "--exact",
            "--source",
            "winget",
            "--scope",
            "user",
            "--no-upgrade",
        ])
        .status();
    if codex_executable().is_ok() {
        return Ok(());
    }
    let message=language.choose("Could not install Codex CLI through WinGet. Hub is already installed. Open the OpenAI installation instructions?", "Не удалось установить Codex CLI через WinGet. Hub уже установлен. Открыть инструкцию OpenAI по установке Codex?");
    eaw_win::desktop::codex_help(message)?;
    Err(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn inspect_registered_agent_distinguishes_live_native_from_unrelated_and_stale() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&dir).unwrap();
        let pid = std::process::id();
        let exe = std::env::current_exe().unwrap();
        let ticks = Process::open_query_sync(pid)
            .unwrap()
            .started_ticks()
            .unwrap();
        let unix_ns = (i128::from(ticks) - 621_355_968_000_000_000) * 100;
        let started_at = jiff::Timestamp::from_nanosecond(unix_ns)
            .unwrap()
            .to_string();

        let record = serde_json::json!({
            "schema": 1,
            "pid": pid,
            "startedAt": started_at,
        });
        fs::write(dir.join("agent-instance.json"), record.to_string()).unwrap();

        // Matching executable path and timestamp resolves as Native.
        assert!(matches!(
            inspect_registered_agent(&dir, &exe, None).await.unwrap(),
            RegisteredAgent::Native { pid: found, .. } if found == pid
        ));

        // Unrelated executable (test runner binary, not eaw-agent.exe / node.exe)
        // that happens to share the start window is treated as None, not OtherInstallation.
        assert!(matches!(
            inspect_registered_agent(
                &dir,
                &dir.join("eaw-agent.exe"),
                Some(&dir.join("node.exe"))
            )
            .await
            .unwrap(),
            RegisteredAgent::None
        ));

        fs::remove_dir_all(&dir).unwrap();
    }
}
