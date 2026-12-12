//! Native tray controller. The shell thread never performs HTTP or waits for
//! an Agent process. The panel adapter can be replaced independently in 3C.
use crate::{
    desktop_commands::{self, RegisteredAgent, Result},
    review_launcher::live_session,
};
use eaw_core::ui_language::{UiCatalog, UiLanguage};
use eaw_win::{
    desktop::{MutexGuard, Process},
    tray::{self, Event, Reply},
};
use std::{
    fs,
    future::Future,
    os::windows::process::CommandExt,
    path::PathBuf,
    process::{Child, Command},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{mpsc, watch};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExitMode {
    None,
    Menu,
    WindowClose,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ExitSignal {
    seq: u64,
    mode: ExitMode,
}

fn has_pending_exit(exit_rx: &watch::Receiver<ExitSignal>, handled_seq: u64) -> bool {
    let signal = *exit_rx.borrow();
    signal.mode != ExitMode::None && signal.seq > handled_seq
}

async fn wait_for_exit(exit_rx: &mut watch::Receiver<ExitSignal>, handled_seq: u64) {
    loop {
        if has_pending_exit(exit_rx, handled_seq) {
            return;
        }
        if exit_rx.changed().await.is_err() {
            return;
        }
    }
}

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
    starting_child: Option<Child>,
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
    async fn start(
        &mut self,
        exit_rx: &mut watch::Receiver<ExitSignal>,
        handled_seq: u64,
    ) -> Result<()> {
        if has_pending_exit(exit_rx, handled_seq) || live_session(&self.state).await.is_some() {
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
        if has_pending_exit(exit_rx, handled_seq) {
            return Ok(());
        }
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
            if has_pending_exit(exit_rx, handled_seq) {
                self.starting_child = Some(child);
                return Ok(());
            }
            if live_session(&self.state).await.is_some() {
                return Ok(());
            }
            if child.try_wait()?.is_some() {
                self.settings()?;
                return Err(format!("Agent exited. See {}", logs.display()).into());
            }
            tokio::select! {
                biased;
                () = wait_for_exit(exit_rx, handled_seq) => {
                    self.starting_child = Some(child);
                    return Ok(());
                }
                () = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        }
        self.starting_child = Some(child);
        Err("Agent startup timed out".into())
    }
    async fn stop(&self, wait_ms: u32) -> Result<()> {
        if let Some(session) = live_session(&self.state).await {
            desktop_commands::shutdown(&self.state, session.pid).await?;
            let pid = session.pid;
            tokio::task::spawn_blocking(move || -> Result<()> {
                if let Some(p) = Process::if_running_query_sync(pid)?
                    && !p.wait(wait_ms)?
                {
                    return Err("Agent is still stopping".into());
                }
                Ok(())
            })
            .await??;
            return Ok(());
        }
        match desktop_commands::inspect_registered_agent(&self.state, &self.exe, None).await? {
            RegisteredAgent::None => Ok(()),
            RegisteredAgent::Native { .. } => Err("Agent is not ready for shutdown".into()),
            RegisteredAgent::LegacyNode { .. } | RegisteredAgent::OtherInstallation => {
                Err("Another installation owns the Agent".into())
            }
        }
    }
    fn close_panel_best_effort(&mut self) {
        if let Some(p) = &mut self.panel
            && p.try_wait().ok().flatten().is_none()
            && let Ok(Some(proc)) = Process::if_running_query_sync(p.id())
        {
            let _ = proc.close_windows();
        }
    }
    async fn handle(
        &mut self,
        action: Action,
        exit_rx: &mut watch::Receiver<ExitSignal>,
        handled_seq: u64,
    ) -> Result<()> {
        match action {
            Action::Settings => self.settings()?,
            Action::Review => {
                self.start(exit_rx, handled_seq).await?;
                if has_pending_exit(exit_rx, handled_seq) {
                    return Ok(());
                }
                Command::new(&self.exe)
                    .creation_flags(0x08000000)
                    .arg("review")
                    .spawn()?;
            }
            Action::Start => self.start(exit_rx, handled_seq).await?,
            Action::Stop => self.stop(10000).await?,
            Action::Exit => {}
        }
        Ok(())
    }
    async fn handle_exit(&mut self, mode: ExitMode) -> Result<()> {
        // If a newly spawned Agent was interrupted right before binding its HTTP
        // listener, give it a brief window to publish review-session.json so we can
        // shut it down gracefully instead of leaving it running during an update.
        if let Some(mut child) = self.starting_child.take()
            && child.try_wait().ok().flatten().is_none()
        {
            for _ in 0..30 {
                if live_session(&self.state).await.is_some()
                    || child.try_wait().ok().flatten().is_some()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        // On WM_CLOSE (e.g. updater close_for_update), keep the wait bounded so
        // the tray always exits well inside close_for_update's 15s timeout.
        let wait_ms = if mode == ExitMode::WindowClose {
            5000
        } else {
            10000
        };
        let stop_result = self.stop(wait_ms).await;
        if mode == ExitMode::WindowClose || stop_result.is_ok() {
            self.close_panel_best_effort();
        }
        if mode == ExitMode::WindowClose {
            return Ok(());
        }
        stop_result
    }
}

async fn run_worker<RunAction, ActionFut, RunExit, ExitFut>(
    mut actions: mpsc::Receiver<Action>,
    mut exit_rx: watch::Receiver<ExitSignal>,
    reply: mpsc::Sender<Reply>,
    should_exit: Arc<AtomicBool>,
    mut run_action: RunAction,
    mut run_exit: RunExit,
) where
    RunAction: FnMut(Action, watch::Receiver<ExitSignal>, u64) -> ActionFut,
    ActionFut: Future<Output = Result<()>>,
    RunExit: FnMut(ExitMode) -> ExitFut,
    ExitFut: Future<Output = Result<()>>,
{
    let mut handled_seq = 0u64;
    loop {
        let signal = *exit_rx.borrow_and_update();
        if signal.mode != ExitMode::None && signal.seq > handled_seq {
            handled_seq = signal.seq;
            match run_exit(signal.mode).await {
                Ok(()) => {
                    should_exit.store(true, Ordering::Release);
                    let _ = reply.try_send(Reply::Exit);
                    break;
                }
                Err(e) => {
                    let _ = reply.try_send(Reply::Notify(e.to_string()));
                    continue;
                }
            }
        }
        tokio::select! {
            biased;
            changed = exit_rx.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            maybe_action = actions.recv() => {
                let Some(action) = maybe_action else {
                    break;
                };
                if has_pending_exit(&exit_rx, handled_seq) {
                    continue;
                }
                if let Err(e) = run_action(action, exit_rx.clone(), handled_seq).await
                    && !has_pending_exit(&exit_rx, handled_seq)
                {
                    let _ = reply.try_send(Reply::Notify(e.to_string()));
                }
            }
        }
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
    let controller = Arc::new(tokio::sync::Mutex::new(Controller {
        state,
        root,
        exe,
        panel: None,
        starting_child: None,
    }));
    let (send, actions) = mpsc::channel(8);
    let (reply, mut replies) = mpsc::channel(8);
    let (exit_tx, exit_rx) = watch::channel(ExitSignal {
        seq: 0,
        mode: ExitMode::None,
    });
    let should_exit = Arc::new(AtomicBool::new(false));
    let worker_exit = Arc::clone(&should_exit);
    let worker = tokio::spawn(async move {
        let ctrl_action = Arc::clone(&controller);
        let ctrl_exit = Arc::clone(&controller);
        run_worker(
            actions,
            exit_rx,
            reply,
            worker_exit,
            move |action, mut rx, seq| {
                let ctrl = Arc::clone(&ctrl_action);
                async move { ctrl.lock().await.handle(action, &mut rx, seq).await }
            },
            move |mode| {
                let ctrl = Arc::clone(&ctrl_exit);
                async move { ctrl.lock().await.handle_exit(mode).await }
            },
        )
        .await;
    });
    if start {
        send.try_send(Action::Start)
            .map_err(|_| "Tray unavailable")?;
    }
    let result = tray::run(&labels(lang), |event| match event {
        Event::Exit => {
            exit_tx.send_modify(|s| {
                s.seq += 1;
                s.mode = ExitMode::WindowClose;
            });
            Reply::Continue
        }
        Event::Poll => {
            if should_exit.load(Ordering::Acquire) {
                return Reply::Exit;
            }
            match replies.try_recv() {
                Ok(reply) => reply,
                Err(mpsc::error::TryRecvError::Empty) => Reply::Continue,
                Err(_) => Reply::Exit,
            }
        }
        Event::Select(index) => {
            let action = ACTIONS[index];
            if action == Action::Exit {
                exit_tx.send_modify(|s| {
                    s.seq += 1;
                    if s.mode != ExitMode::WindowClose {
                        s.mode = ExitMode::Menu;
                    }
                });
                return Reply::Continue;
            }
            match send.try_send(action) {
                Ok(()) => Reply::Continue,
                Err(_) => Reply::Notify("EaW Hub busy".into()),
            }
        }
    });
    worker.abort();
    result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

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

    #[tokio::test]
    async fn window_close_bypasses_full_queue_and_cancels_running_action() {
        let (send, actions) = mpsc::channel(2);
        let (reply, mut replies) = mpsc::channel(8);
        let (exit_tx, exit_rx) = watch::channel(ExitSignal {
            seq: 0,
            mode: ExitMode::None,
        });
        let should_exit = Arc::new(AtomicBool::new(false));
        let started = Arc::new(tokio::sync::Notify::new());
        let started_flag = Arc::clone(&started);
        let action_count = Arc::new(AtomicUsize::new(0));
        let action_count_worker = Arc::clone(&action_count);
        let exit_mode_seen = Arc::new(tokio::sync::Mutex::new(None));
        let exit_mode_worker = Arc::clone(&exit_mode_seen);

        let worker = tokio::spawn(run_worker(
            actions,
            exit_rx,
            reply,
            Arc::clone(&should_exit),
            move |_action, mut rx, seq| {
                let started = Arc::clone(&started_flag);
                let count = Arc::clone(&action_count_worker);
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    started.notify_one();
                    wait_for_exit(&mut rx, seq).await;
                    Ok(())
                }
            },
            move |mode| {
                let seen = Arc::clone(&exit_mode_worker);
                async move {
                    *seen.lock().await = Some(mode);
                    Ok(())
                }
            },
        ));

        send.try_send(Action::Start).unwrap();
        started.notified().await;
        // Fill the action queue completely before sending WM_CLOSE.
        send.try_send(Action::Start).unwrap();
        send.try_send(Action::Review).unwrap();
        assert!(send.try_send(Action::Settings).is_err());

        exit_tx.send_modify(|s| {
            s.seq += 1;
            s.mode = ExitMode::WindowClose;
        });

        tokio::time::timeout(Duration::from_secs(2), worker)
            .await
            .expect("worker must exit promptly on WM_CLOSE")
            .unwrap();
        assert!(should_exit.load(Ordering::Acquire));
        assert_eq!(*exit_mode_seen.lock().await, Some(ExitMode::WindowClose));
        assert_eq!(action_count.load(Ordering::SeqCst), 1);
        assert!(matches!(replies.try_recv(), Ok(Reply::Exit)));
    }

    #[tokio::test]
    async fn menu_exit_notifies_on_live_agent_error_then_allows_retry_and_window_close() {
        let (_send, actions) = mpsc::channel(2);
        let (reply, mut replies) = mpsc::channel(8);
        let (exit_tx, exit_rx) = watch::channel(ExitSignal {
            seq: 0,
            mode: ExitMode::None,
        });
        let should_exit = Arc::new(AtomicBool::new(false));
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_worker = Arc::clone(&attempts);

        let worker = tokio::spawn(run_worker(
            actions,
            exit_rx,
            reply,
            Arc::clone(&should_exit),
            |_, _, _| async { Ok(()) },
            move |mode| {
                let attempts = Arc::clone(&attempts_worker);
                async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    if mode == ExitMode::Menu {
                        Err("Agent is still stopping".into())
                    } else {
                        Ok(())
                    }
                }
            },
        ));

        exit_tx.send_modify(|s| {
            s.seq += 1;
            s.mode = ExitMode::Menu;
        });
        let first = tokio::time::timeout(Duration::from_secs(2), replies.recv())
            .await
            .unwrap();
        assert!(matches!(first, Some(Reply::Notify(msg)) if msg.contains("still stopping")));
        assert!(!should_exit.load(Ordering::Acquire));

        // Clicking menu Exit again retries cleanly; then WM_CLOSE forces exit.
        exit_tx.send_modify(|s| {
            s.seq += 1;
            s.mode = ExitMode::WindowClose;
        });
        tokio::time::timeout(Duration::from_secs(2), worker)
            .await
            .unwrap()
            .unwrap();
        assert!(should_exit.load(Ordering::Acquire));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn stop_ignores_stale_corrupt_and_recycled_instance_records() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&dir).unwrap();
        let ctrl = Controller {
            exe: dir.join("eaw-agent.exe"),
            root: dir.clone(),
            state: dir.clone(),
            panel: None,
            starting_child: None,
        };
        // Corrupt JSON must not block tray stop/exit.
        fs::write(dir.join("agent-instance.json"), "{broken").unwrap();
        ctrl.stop(1000).await.unwrap();

        // Recycled PID (current test process with mismatched timestamp and different image).
        let stale = serde_json::json!({
            "schema": 1,
            "pid": std::process::id(),
            "startedAt": "2000-01-01T00:00:00.000Z"
        });
        fs::write(dir.join("agent-instance.json"), stale.to_string()).unwrap();
        ctrl.stop(1000).await.unwrap();

        fs::remove_dir_all(&dir).unwrap();
    }
}
