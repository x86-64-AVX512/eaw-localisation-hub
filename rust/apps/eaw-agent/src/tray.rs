//! Native tray controller. The shell thread never performs HTTP or waits for
//! an Agent process. The panel adapter can be replaced independently in 3C.
use crate::{
    desktop_commands::{self, Result},
    review_launcher::live_session,
};
use eaw_core::ui_language::{UiCatalog, UiLanguage};
use eaw_win::{
    desktop::{MutexGuard, Process},
    tray::{self, Event, Reply},
};
use std::{
    fs,
    os::windows::process::CommandExt,
    path::PathBuf,
    process::{Child, Command},
    time::Duration,
};
use tokio::sync::mpsc;

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Settings,
    Review,
    Start,
    Stop,
    Exit,
}
const ACTIONS: [Action; 5] = [
    Action::Settings,
    Action::Review,
    Action::Start,
    Action::Stop,
    Action::Exit,
];

fn labels(lang: UiLanguage) -> [String; 5] {
    let t = |s| UiCatalog::global().ui_text(lang, s, &[]);
    [
        t("Открыть настройки"),
        format!("{} Review", t("Открыть")),
        t("Запустить Agent"),
        t("Остановить Agent"),
        t("Закрыть Agent"),
    ]
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Config {
    repo: PathBuf,
    server: String,
    user: String,
    color: String,
}

struct Controller {
    exe: PathBuf,
    root: PathBuf,
    state: PathBuf,
    panel: Option<Child>,
}
impl Controller {
    fn settings(&mut self) -> Result<()> {
        if let Some(p) = &mut self.panel
            && p.try_wait()?.is_none()
        {
            tray::activate_panel(p.id())?;
        } else {
            self.panel = Some(desktop_commands::settings(&self.root, &["-NativeTray"])?);
        }
        Ok(())
    }
    async fn start(&mut self) -> Result<()> {
        if live_session(&self.state).await.is_some() {
            return Ok(());
        }
        let config = self.state.join("agent-config.json");
        if !config.is_file() {
            self.settings()?;
            return Err("Configure Desktop Agent first".into());
        }
        let raw = fs::read(config)?;
        let c: Config = serde_json::from_slice(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw))?;
        let logs = self.state.join("logs");
        fs::create_dir_all(&logs)?;
        let log = |name| {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(logs.join(name))
        };
        let mut child = Command::new(&self.exe)
            .creation_flags(0x08000000)
            .env_remove("EAW_HUB_TOKEN")
            .current_dir(&self.root)
            .arg("--repo")
            .arg(c.repo)
            .args([
                "--server", &c.server, "--user", &c.user, "--color", &c.color, "--state",
            ])
            .arg(&self.state)
            .arg("--windows-credentials")
            .stdout(log("agent.out.log")?)
            .stderr(log("agent.err.log")?)
            .spawn()?;
        for _ in 0..100 {
            if live_session(&self.state).await.is_some() {
                return Ok(());
            }
            if child.try_wait()?.is_some() {
                self.settings()?;
                return Err(format!("Agent exited. See {}", logs.display()).into());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Err("Agent startup timed out".into())
    }
    async fn stop(&self) -> Result<()> {
        if let Some(session) = live_session(&self.state).await {
            desktop_commands::shutdown(&self.state, session.pid).await?;
            let pid = session.pid;
            tokio::task::spawn_blocking(move || -> Result<()> {
                if let Some(p) = Process::if_running(pid)?
                    && !p.wait(10000)?
                {
                    return Err("Agent is still stopping".into());
                }
                Ok(())
            })
            .await??;
        } else if self.state.join("agent-instance.json").exists() {
            let raw = fs::read(self.state.join("agent-instance.json"))?;
            let record: crate::instance_registry::AgentInstanceRecord =
                crate::instance_registry::parse_record(&raw)?;
            if Process::if_running(record.pid)?.is_some() {
                return Err("Agent is not ready for shutdown".into());
            }
        }
        Ok(())
    }
    async fn handle(&mut self, action: Action) -> Result<()> {
        match action {
            Action::Settings => self.settings()?,
            Action::Review => {
                self.start().await?;
                Command::new(&self.exe)
                    .creation_flags(0x08000000)
                    .arg("review")
                    .spawn()?;
            }
            Action::Start => self.start().await?,
            Action::Stop => self.stop().await?,
            Action::Exit => {
                self.stop().await?;
                if let Some(p) = &mut self.panel
                    && p.try_wait()?.is_none()
                {
                    Process::open(p.id())?.close_windows()?;
                }
            }
        }
        Ok(())
    }
}

pub fn run(args: &[String]) -> Result<()> {
    let start = match args {
        [] => false,
        [a] if a == "--start" => true,
        [a, b] if a == "--autostart" && matches!(b.as_str(), "on" | "off") => {
            tray::set_autostart(b == "on")?;
            return Ok(());
        }
        _ => return Err("Usage: eaw-agent tray [--start | --autostart on|off]".into()),
    };
    tray::detach_private_console();
    let Some(_guard) = MutexGuard::acquire(r"Local\EaWHubNativeTray")? else {
        for _ in 0..40 {
            if tray::activate_existing().is_ok() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        return Err("Cannot activate tray".into());
    };
    let state = eaw_win::local_data_dir()?;
    let lang = match eaw_win::UiLanguage::load(Some(&state)) {
        eaw_win::UiLanguage::Russian => UiLanguage::Ru,
        eaw_win::UiLanguage::English => UiLanguage::En,
    };
    let exe = std::env::current_exe()?;
    let root = exe
        .ancestors()
        .skip(1)
        .find(|p| p.join("scripts/start-agent-ui.ps1").is_file())
        .ok_or("Missing Agent panel")?
        .to_owned();
    let mut controller = Controller {
        state,
        root,
        exe,
        panel: None,
    };
    let (send, mut actions) = mpsc::channel(8);
    let (reply, mut replies) = mpsc::channel(8);
    let worker = tokio::spawn(async move {
        while let Some(action) = actions.recv().await {
            let response = match controller.handle(action).await {
                Ok(()) if action == Action::Exit => Reply::Exit,
                Ok(()) => Reply::Continue,
                Err(e) => Reply::Notify(e.to_string()),
            };
            let exit = matches!(response, Reply::Exit);
            if reply.send(response).await.is_err() || exit {
                break;
            }
        }
    });
    if start {
        send.try_send(Action::Start)
            .map_err(|_| "Tray unavailable")?;
    }
    let result = tray::run(&labels(lang), |event| {
        let action = match event {
            Event::Exit => Action::Exit,
            Event::Poll => {
                return match replies.try_recv() {
                    Ok(reply) => reply,
                    Err(mpsc::error::TryRecvError::Empty) => Reply::Continue,
                    Err(_) => Reply::Exit,
                };
            }
            Event::Select(index) => ACTIONS[index],
        };
        match send.try_send(action) {
            Ok(()) => Reply::Continue,
            Err(_) => Reply::Notify("EaW Hub busy".into()),
        }
    });
    worker.abort();
    result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn menu_follows_catalog_and_action_order() {
        assert_eq!(
            labels(UiLanguage::En),
            [
                "Open settings",
                "Open Review",
                "Start Agent",
                "Stop Agent",
                "Exit Agent"
            ]
        );
        assert_eq!(labels(UiLanguage::Ru)[1], "Открыть Review");
    }
}
