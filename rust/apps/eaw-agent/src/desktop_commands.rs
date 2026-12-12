use std::{path::Path, time::Duration};
pub(crate) type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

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
