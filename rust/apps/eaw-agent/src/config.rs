//! Agent CLI argument parsing and security validation (`apps/agent/src/main.mjs`).

use std::fs;
use std::path::{Path, PathBuf};

use url::Url;

use crate::git::run_git_sync;

pub const USAGE: &str = "\
Usage: eaw-agent --repo PATH [--server ws://127.0.0.1:3210]
       [--user NAME] [--color #RRGGBB] [--workspace BRANCH] [--state PATH]
       [--token TOKEN | --token-file PATH] [--windows-credentials]
       eaw-agent backup --server URL [--output FILE] [--token-file PATH]
       [--passphrase-file PATH] [--unencrypted]
       eaw-agent review [FILE]
       eaw-agent tray [--start | --autostart on|off]
       eaw-agent update --project-root DIR (--check | --install) [--json]
       eaw-agent install-codex [--language ru|en]
       eaw-agent backup-run --server URL [--destination DIR] [--keep N]
       [--credential-target TARGET] [--passphrase-target TARGET]
       eaw-agent backup-schedule --server URL [--destination DIR] [--keep N]
       [--at HH:MM:SS] [--task-name NAME]
       eaw-agent --check-codex | --client-metadata
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentOptions {
    pub server: String,
    pub repo: PathBuf,
    pub user: String,
    pub color: String,
    pub token: String,
    pub workspace: String,
    pub workspace_explicit: bool,
    pub state: PathBuf,
    pub use_windows_credentials: bool,
    pub review_host_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseOutcome {
    Help,
    Run(Box<AgentOptions>),
}

fn default_state_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(local) = eaw_win::local_data_dir() {
            return local;
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA")
        && !local.trim().is_empty()
    {
        return PathBuf::from(local).join("EaWLocalisationHub");
    }
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE"))
        && !home.trim().is_empty()
    {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("EaWLocalisationHub");
    }
    PathBuf::from("EaWLocalisationHub")
}

fn resolve_path(raw: &str) -> PathBuf {
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

pub fn validate_server_url(server: &str) -> Result<(), String> {
    let parsed = Url::parse(server).map_err(|_| "Invalid server URL".to_owned())?;
    let scheme = parsed.scheme();
    if scheme != "ws" && scheme != "wss" {
        return Err("Server URL must use ws:// or wss://".into());
    }
    let host = parsed.host_str().unwrap_or("");
    let loopback = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
    if scheme == "ws" && !loopback {
        return Err("Refusing a plaintext remote connection; use wss://".into());
    }
    Ok(())
}

pub fn parse_arguments(argv: &[String], env_token: Option<String>) -> Result<ParseOutcome, String> {
    let mut server = "ws://127.0.0.1:3210".to_owned();
    let mut repo = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut user = std::env::var("EAW_HUB_USER")
        .or_else(|_| std::env::var("USERNAME"))
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "translator".to_owned());
    let mut color = std::env::var("EAW_HUB_COLOR").unwrap_or_else(|_| "#6aa9ff".to_owned());
    let mut token = env_token.map(|v| v.trim().to_owned()).unwrap_or_default();
    let mut workspace: Option<String> = None;
    let mut workspace_explicit = false;
    let mut state = default_state_dir();
    let mut use_windows_credentials = false;

    let mut i = 0usize;
    while i < argv.len() {
        let arg = argv[i].as_str();
        let next = |idx: &mut usize, flag: &str| -> Result<&str, String> {
            *idx += 1;
            argv.get(*idx)
                .map(String::as_str)
                .ok_or_else(|| format!("Missing value for {flag}"))
        };
        match arg {
            "--help" | "-h" => return Ok(ParseOutcome::Help),
            "--server" => server = next(&mut i, "--server")?.to_owned(),
            "--repo" => repo = resolve_path(next(&mut i, "--repo")?),
            "--user" => user = next(&mut i, "--user")?.to_owned(),
            "--color" => color = next(&mut i, "--color")?.to_owned(),
            "--token" => token = next(&mut i, "--token")?.to_owned(),
            "--token-file" => {
                let p = resolve_path(next(&mut i, "--token-file")?);
                let content = fs::read_to_string(&p)
                    .map_err(|e| format!("Could not read --token-file: {e}"))?;
                token = content.trim().to_owned();
            }
            "--state" => state = resolve_path(next(&mut i, "--state")?),
            "--windows-credentials" => {
                #[cfg(windows)]
                {
                    use_windows_credentials = true;
                }
            }
            "--workspace" => {
                workspace = Some(next(&mut i, "--workspace")?.to_owned());
                workspace_explicit = true;
            }
            other => return Err(format!("Unknown argument: {other}")),
        }
        i += 1;
    }

    validate_server_url(&server)?;

    let workspace = match workspace {
        Some(ws) if !ws.trim().is_empty() => ws,
        _ => detect_current_branch(&repo)?,
    };

    let review_host_dir = if cfg!(windows) {
        Some(default_state_dir().join("review-host"))
    } else {
        None
    };

    Ok(ParseOutcome::Run(Box::new(AgentOptions {
        server,
        repo,
        user,
        color,
        token,
        workspace,
        workspace_explicit,
        state,
        use_windows_credentials,
        review_host_dir,
    })))
}

fn detect_current_branch(repo: &Path) -> Result<String, String> {
    let out = run_git_sync(&["branch", "--show-current"], repo)
        .map_err(|e| format!("Не удалось определить текущую Git-ветку: {e}"))?;
    let branch = out.stdout.trim();
    if out.status != 0 || branch.is_empty() {
        let detail = out.stderr.trim();
        return Err(if detail.is_empty() {
            "Репозиторий находится в detached HEAD либо текущая Git-ветка недоступна.".into()
        } else {
            format!("Не удалось определить текущую Git-ветку: {detail}")
        });
    }
    Ok(branch.to_owned())
}
