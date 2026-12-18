//! Native tray controller. The shell thread never performs HTTP or waits for
//! an Agent process. The panel adapter can be replaced independently in 3C.
use crate::{
    desktop_commands::{
        self, AGENT_START_GATE_MUTEX, CREATE_NO_WINDOW, RegisteredAgent, Result,
        UPDATE_STOPPING_EVENT,
    },
    review_launcher::live_session,
};
use eaw_core::ui_language::{UiCatalog, UiLanguage};
use eaw_win::{
    desktop::{MutexGuard, NamedEvent, Process},
    tray::{self, Event, Reply},
};
use std::{
    future::Future,
    os::windows::process::CommandExt,
    path::PathBuf,
    process::{Child, Command},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};

const EXIT_BUDGET: Duration = Duration::from_secs(10);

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
    requested_at: Option<Instant>,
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

struct Controller {
    exe: PathBuf,
    root: PathBuf,
    state: PathBuf,
    panel: Option<Child>,
    starting_child: Option<Child>,
}
impl Controller {
    fn settings(&mut self) -> Result<()> {
        // `eaw-agent panel` owns its own singleton mutex and activates the existing
        // WebView2 Control Panel window if already open.
        if let Some(p) = &mut self.panel
            && p.try_wait()?.is_some()
        {
            self.panel = None;
        }
        let child = desktop_commands::open_panel(&self.exe, &self.root, &["--native-tray"])?;
        if self.panel.is_none() {
            self.panel = Some(child);
        }
        Ok(())
    }
    async fn start(
        &mut self,
        exit_rx: &mut watch::Receiver<ExitSignal>,
        handled_seq: u64,
    ) -> Result<()> {
        if has_pending_exit(exit_rx, handled_seq) {
            return Ok(());
        }
        if NamedEvent::is_open_and_signaled(UPDATE_STOPPING_EVENT) {
            return Err("Client update in progress".into());
        }
        if live_session(&self.state).await.is_some() {
            return Ok(());
        }
        if let Some(ref mut existing) = self.starting_child {
            if existing.try_wait()?.is_none() {
                return Err("Agent is already starting".into());
            }
            self.starting_child = None;
        }
        let Some(mut child) =
            desktop_commands::spawn_configured_agent(&self.exe, &self.root, &self.state)?
        else {
            self.settings()?;
            return Err("Configure Desktop Agent first".into());
        };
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
                return Err(
                    format!("Agent exited. See {}", self.state.join("logs").display()).into(),
                );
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
    async fn stop(
        &mut self,
        deadline: Instant,
        interrupt_on_window_close: Option<Arc<AtomicBool>>,
        allow_other_installation: bool,
    ) -> Result<()> {
        // Always verify installation ownership via inspect_registered_agent first
        // so a dev tray never shuts down an installed Agent (or vice versa).
        let target = {
            match desktop_commands::inspect_registered_agent(&self.state, &self.exe, None).await? {
                RegisteredAgent::None => return Ok(()),
                RegisteredAgent::LegacyNode { .. } | RegisteredAgent::OtherInstallation => {
                    if allow_other_installation {
                        return Ok(());
                    }
                    return Err("Another installation owns the Agent".into());
                }
                RegisteredAgent::Native { pid, process } => {
                    if process.wait(0)? {
                        return Ok(());
                    }
                    (pid, process.started_ticks()?, process.image()?)
                }
            }
        };
        let (pid, expected_ticks, expected_image) = target;
        if live_session(&self.state)
            .await
            .is_some_and(|s| s.pid == pid)
        {
            desktop_commands::shutdown(&self.state, pid).await?;
        } else {
            return Err("Agent is not ready for shutdown".into());
        }
        tokio::task::spawn_blocking(move || -> Result<()> {
            let Some(process) = Process::if_running_query_sync(pid)? else {
                return Ok(());
            };
            if process.started_ticks()? != expected_ticks
                || !eaw_win::desktop::same_image_path(&process.image()?, &expected_image)
            {
                return Ok(());
            }
            loop {
                if process.wait(0)? {
                    return Ok(());
                }
                if interrupt_on_window_close
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::Acquire))
                {
                    return Ok(());
                }
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err("Agent is still stopping".into());
                };
                let slice_ms = remaining.min(Duration::from_millis(200)).as_millis() as u32;
                if process.wait(slice_ms.max(1))? {
                    return Ok(());
                }
            }
        })
        .await??;
        Ok(())
    }
    fn close_panel_best_effort(&mut self) {
        crate::panel_server::close_existing_panel_window(&self.state, &self.root, &self.exe);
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
        window_close_pending: Arc<AtomicBool>,
    ) -> Result<()> {
        match action {
            Action::Settings => self.settings()?,
            Action::Review => {
                self.start(exit_rx, handled_seq).await?;
                if has_pending_exit(exit_rx, handled_seq) {
                    return Ok(());
                }
                Command::new(&self.exe)
                    .creation_flags(CREATE_NO_WINDOW)
                    .arg("review")
                    .spawn()?;
            }
            Action::Start => self.start(exit_rx, handled_seq).await?,
            Action::Stop => {
                self.stop(
                    Instant::now() + EXIT_BUDGET,
                    Some(window_close_pending),
                    false,
                )
                .await?
            }
            Action::Exit => {}
        }
        Ok(())
    }
    async fn handle_exit(&mut self, mode: ExitMode, requested_at: Instant) -> Result<()> {
        let deadline = requested_at + EXIT_BUDGET;
        // Keep ownership of any mid-startup child until it exits or publishes
        // live_session so we never leave an untracked Agent starting in the background.
        if let Some(ref mut child) = self.starting_child {
            loop {
                if child.try_wait()?.is_some() {
                    self.starting_child = None;
                    break;
                }
                if live_session(&self.state).await.is_some() {
                    self.starting_child = None;
                    break;
                }
                if Instant::now() >= deadline {
                    return Err("Agent is still starting; retry exit shortly".into());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        // When the updater initiated WM_CLOSE (holding UPDATE_STOPPING_EVENT), it
        // performs the authoritative Agent shutdown right after the tray exits.
        // We only waited above to ensure no unregistered starting_child remained.
        if mode == ExitMode::WindowClose && NamedEvent::is_open_and_signaled(UPDATE_STOPPING_EVENT)
        {
            self.close_panel_best_effort();
            return Ok(());
        }
        let stop_result = self.stop(deadline, None, true).await;
        if stop_result.is_ok() {
            self.close_panel_best_effort();
        }
        stop_result
    }
}

async fn run_worker<RunAction, ActionFut, RunExit, ExitFut>(
    mut actions: mpsc::Receiver<Action>,
    exit_tx: watch::Sender<ExitSignal>,
    reply: mpsc::Sender<Reply>,
    should_exit: Arc<AtomicBool>,
    window_close_pending: Arc<AtomicBool>,
    mut run_action: RunAction,
    mut run_exit: RunExit,
) where
    RunAction: FnMut(Action, watch::Receiver<ExitSignal>, u64) -> ActionFut,
    ActionFut: Future<Output = Result<()>>,
    RunExit: FnMut(ExitMode, Instant) -> ExitFut,
    ExitFut: Future<Output = Result<()>>,
{
    let mut exit_rx = exit_tx.subscribe();
    let mut handled_seq = 0u64;
    loop {
        let signal = *exit_rx.borrow_and_update();
        if signal.mode != ExitMode::None && signal.seq > handled_seq {
            handled_seq = signal.seq;
            let requested_at = signal.requested_at.unwrap_or_else(Instant::now);
            match run_exit(signal.mode, requested_at).await {
                Ok(()) => {
                    should_exit.store(true, Ordering::Release);
                    let _ = reply.try_send(Reply::Exit);
                    break;
                }
                Err(e) => {
                    // Reset exit state if no newer exit request arrived while we ran,
                    // so subsequent Stop actions wait normally and future exit retries
                    // receive a fresh deadline.
                    exit_tx.send_if_modified(|s| {
                        if s.seq == handled_seq {
                            s.mode = ExitMode::None;
                            s.requested_at = None;
                            window_close_pending.store(false, Ordering::Release);
                            true
                        } else {
                            false
                        }
                    });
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
    let (start, ensure_running) = match args {
        [] => (false, false),
        [a] if a == "--start" => (true, false),
        [a] if a == "--ensure-running" => (false, true),
        [a, b] if a == "--autostart" && matches!(b.as_str(), "on" | "off") => {
            tray::set_autostart(b == "on")?;
            return Ok(());
        }
        _ => {
            return Err(
                "Usage: eaw-agent tray [--start | --ensure-running | --autostart on|off]".into(),
            );
        }
    };
    tray::detach_private_console();
    // Hold `AGENT_START_GATE_MUTEX` until the tray HWND is actually created so an
    // updater's `close_for_update()` can never miss a concurrently starting tray window.
    let Some(start_gate) = MutexGuard::acquire_timeout(AGENT_START_GATE_MUTEX, 5_000)? else {
        return Ok(());
    };
    if NamedEvent::is_open_and_signaled(UPDATE_STOPPING_EVENT) {
        return Ok(());
    }
    let Some(_guard) = MutexGuard::acquire(r"Local\EaWHubNativeTray")? else {
        drop(start_gate);
        if ensure_running {
            return Ok(());
        }
        for _ in 0..40 {
            if tray::activate_existing().is_ok() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        return Err("Cannot activate tray".into());
    };
    if NamedEvent::is_open_and_signaled(UPDATE_STOPPING_EVENT) {
        return Ok(());
    }
    let state = eaw_win::local_data_dir()?;
    let lang = match eaw_win::UiLanguage::load(Some(&state)) {
        eaw_win::UiLanguage::Russian => UiLanguage::Ru,
        eaw_win::UiLanguage::English => UiLanguage::En,
    };
    let exe = std::env::current_exe()?;
    let root = crate::panel_server::locate_install_root(&exe, None)?;
    let controller = Arc::new(tokio::sync::Mutex::new(Controller {
        state,
        root,
        exe,
        panel: None,
        starting_child: None,
    }));
    let (send, actions) = mpsc::channel(8);
    let (reply, mut replies) = mpsc::channel(8);
    let (exit_tx, _exit_rx) = watch::channel(ExitSignal {
        seq: 0,
        mode: ExitMode::None,
        requested_at: None,
    });
    let should_exit = Arc::new(AtomicBool::new(false));
    let window_close_pending = Arc::new(AtomicBool::new(false));
    let worker_exit = Arc::clone(&should_exit);
    let worker_wc = Arc::clone(&window_close_pending);
    let worker_exit_tx = exit_tx.clone();
    let worker = tokio::spawn(async move {
        let ctrl_action = Arc::clone(&controller);
        let ctrl_exit = Arc::clone(&controller);
        let action_wc = Arc::clone(&worker_wc);
        run_worker(
            actions,
            worker_exit_tx,
            reply,
            worker_exit,
            worker_wc,
            move |action, mut rx, seq| {
                let ctrl = Arc::clone(&ctrl_action);
                let wc = Arc::clone(&action_wc);
                async move { ctrl.lock().await.handle(action, &mut rx, seq, wc).await }
            },
            move |mode, requested_at| {
                let ctrl = Arc::clone(&ctrl_exit);
                async move { ctrl.lock().await.handle_exit(mode, requested_at).await }
            },
        )
        .await;
    });
    if start {
        send.try_send(Action::Start)
            .map_err(|_| "Tray unavailable")?;
    }
    let mut start_gate = Some(start_gate);
    let result = tray::run_with_ready(
        &labels(lang),
        move || {
            let keep_running = !NamedEvent::is_open_and_signaled(UPDATE_STOPPING_EVENT);
            drop(start_gate.take());
            keep_running
        },
        |event| match event {
            Event::Exit => {
                exit_tx.send_modify(|s| {
                    window_close_pending.store(true, Ordering::Release);
                    s.seq += 1;
                    if s.mode != ExitMode::WindowClose {
                        s.requested_at = Some(Instant::now());
                    }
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
                            s.requested_at = Some(Instant::now());
                        }
                    });
                    return Reply::Continue;
                }
                match send.try_send(action) {
                    Ok(()) => Reply::Continue,
                    Err(_) => Reply::Notify("EaW Hub busy".into()),
                }
            }
        },
    );
    worker.abort();
    result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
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
        let (exit_tx, _exit_rx) = watch::channel(ExitSignal {
            seq: 0,
            mode: ExitMode::None,
            requested_at: None,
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
            exit_tx.clone(),
            reply,
            Arc::clone(&should_exit),
            Arc::new(AtomicBool::new(false)),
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
            move |mode, _requested_at| {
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
            s.requested_at = Some(Instant::now());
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
        let (exit_tx, _exit_rx) = watch::channel(ExitSignal {
            seq: 0,
            mode: ExitMode::None,
            requested_at: None,
        });
        let should_exit = Arc::new(AtomicBool::new(false));
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_worker = Arc::clone(&attempts);

        let wc = Arc::new(AtomicBool::new(false));
        let worker = tokio::spawn(run_worker(
            actions,
            exit_tx.clone(),
            reply,
            Arc::clone(&should_exit),
            Arc::clone(&wc),
            |_, _, _| async { Ok(()) },
            move |mode, _requested_at| {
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
            s.requested_at = Some(Instant::now());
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
            s.requested_at = Some(Instant::now());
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
        let mut ctrl = Controller {
            exe: dir.join("eaw-agent.exe"),
            root: dir.clone(),
            state: dir.clone(),
            panel: None,
            starting_child: None,
        };
        // Corrupt JSON must not block tray stop/exit.
        fs::write(dir.join("agent-instance.json"), "{broken").unwrap();
        ctrl.stop(Instant::now() + Duration::from_secs(1), None, false)
            .await
            .unwrap();

        // Recycled PID (current test process with mismatched timestamp and different image).
        let stale = serde_json::json!({
            "schema": 1,
            "pid": std::process::id(),
            "startedAt": "2000-01-01T00:00:00.000Z"
        });
        fs::write(dir.join("agent-instance.json"), stale.to_string()).unwrap();
        ctrl.stop(Instant::now() + Duration::from_secs(1), None, false)
            .await
            .unwrap();

        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn failed_window_close_resets_state_and_gives_next_attempt_a_fresh_deadline() {
        let (_send, actions) = mpsc::channel(2);
        let (reply, mut replies) = mpsc::channel(8);
        let (exit_tx, exit_rx) = watch::channel(ExitSignal {
            seq: 0,
            mode: ExitMode::None,
            requested_at: None,
        });
        let should_exit = Arc::new(AtomicBool::new(false));
        let wc = Arc::new(AtomicBool::new(false));
        let seen_times = Arc::new(tokio::sync::Mutex::new(Vec::<Instant>::new()));
        let seen_worker = Arc::clone(&seen_times);
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_worker = Arc::clone(&attempts);

        let worker = tokio::spawn(run_worker(
            actions,
            exit_tx.clone(),
            reply,
            Arc::clone(&should_exit),
            Arc::clone(&wc),
            |_, _, _| async { Ok(()) },
            move |_mode, requested_at| {
                let seen = Arc::clone(&seen_worker);
                let attempts = Arc::clone(&attempts_worker);
                async move {
                    seen.lock().await.push(requested_at);
                    if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        Err("Agent is still starting".into())
                    } else {
                        Ok(())
                    }
                }
            },
        ));

        let old_time = Instant::now() - Duration::from_secs(30);
        wc.store(true, Ordering::Release);
        exit_tx.send_modify(|s| {
            s.seq += 1;
            s.mode = ExitMode::WindowClose;
            s.requested_at = Some(old_time);
        });
        let first = tokio::time::timeout(Duration::from_secs(2), replies.recv())
            .await
            .unwrap();
        assert!(matches!(first, Some(Reply::Notify(_))));
        // Failed WM_CLOSE must clear window_close_pending and reset mode/requested_at.
        assert!(!wc.load(Ordering::Acquire));
        assert_eq!(exit_rx.borrow().mode, ExitMode::None);
        assert!(exit_rx.borrow().requested_at.is_none());

        // Subsequent WM_CLOSE receives a fresh requested_at timestamp and exits cleanly.
        wc.store(true, Ordering::Release);
        let fresh = Instant::now();
        exit_tx.send_modify(|s| {
            s.seq += 1;
            if s.mode != ExitMode::WindowClose {
                s.requested_at = Some(fresh);
            }
            s.mode = ExitMode::WindowClose;
        });
        tokio::time::timeout(Duration::from_secs(2), worker)
            .await
            .unwrap()
            .unwrap();
        assert!(should_exit.load(Ordering::Acquire));
        let recorded = seen_times.lock().await;
        assert_eq!(recorded.len(), 2);
        assert!(recorded[1] > recorded[0]);
    }

    #[tokio::test]
    async fn exit_allows_closing_tray_when_another_installation_owns_agent() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&dir).unwrap();
        let pid = std::process::id();
        let ticks = Process::open_query_sync(pid)
            .unwrap()
            .started_ticks()
            .unwrap();
        let unix_ns = (i128::from(ticks) - 621_355_968_000_000_000) * 100;
        let started_at = jiff::Timestamp::from_nanosecond(unix_ns)
            .unwrap()
            .to_string();
        // Copy current test binary as "eaw-agent.exe" in another dir isn't possible for live PID,
        // so verify directly via inspect_registered_agent semantics: a matching eaw-agent.exe
        // in another dir returns OtherInstallation when filename is eaw-agent.exe; here we check
        // allow_other_installation behavior on stop vs exit with a mock session pointing to current PID
        // at a different path.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "a".repeat(43);
        let session = serde_json::json!({
            "schema": 1,
            "pid": pid,
            "origin": format!("http://127.0.0.1:{port}"),
            "token": token,
            "repository": dir.to_string_lossy(),
            "workspace": "main"
        });
        fs::write(dir.join("review-session.json"), session.to_string()).unwrap();
        let token_probe = token.clone();
        let app = axum::Router::new().route(
            crate::review_host::OWNER_PROBE_PATH,
            axum::routing::head(
                move |axum::extract::Query(params): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >| {
                    let token = token_probe.clone();
                    async move {
                        let nonce = params.get("nonce").map(String::as_str).unwrap_or_default();
                        let proof = crate::review_host::review_owner_proof(&token, nonce);
                        (
                            axum::http::StatusCode::NO_CONTENT,
                            [("X-EaW-Review-Owner", proof)],
                        )
                    }
                },
            ),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        // Also write instance record for completeness (non-matching filename falls back to live_session).
        let inst = serde_json::json!({"schema": 1, "pid": pid, "startedAt": started_at});
        fs::write(dir.join("agent-instance.json"), inst.to_string()).unwrap();

        let mut ctrl = Controller {
            exe: dir.join("other-install/eaw-agent.exe"),
            root: dir.clone(),
            state: dir.clone(),
            panel: None,
            starting_child: None,
        };
        // Stop must refuse to shut down another installation's Agent.
        let err = ctrl
            .stop(Instant::now() + Duration::from_secs(1), None, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Another installation"));

        // Exit must still allow this tray to close without touching the other Agent.
        ctrl.handle_exit(ExitMode::Menu, Instant::now())
            .await
            .unwrap();

        server.abort();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn handle_exit_keeps_live_starting_child_and_refuses_exit_on_deadline() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&dir).unwrap();
        let child = Command::new("cmd.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .args(["/C", "ping -n 6 127.0.0.1 >nul"])
            .spawn()
            .unwrap();
        let child_pid = child.id();
        let mut ctrl = Controller {
            exe: dir.join("eaw-agent.exe"),
            root: dir.clone(),
            state: dir.clone(),
            panel: None,
            starting_child: Some(child),
        };
        // Already-expired deadline must fail instead of abandoning starting_child.
        let err = ctrl
            .handle_exit(ExitMode::WindowClose, Instant::now() - EXIT_BUDGET)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("still starting"));
        assert!(ctrl.starting_child.is_some());
        // Clean up the test child process.
        if let Some(mut c) = ctrl.starting_child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        // Make sure test child exited.
        if let Ok(Some(p)) = Process::if_running_query_sync(child_pid) {
            let _ = p.wait(1000);
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
