#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use eaw_agent::agent_hub::AgentHub;
use eaw_agent::backup_client::run_backup_command;
use eaw_agent::cli_api::CliApi;
use eaw_agent::codex::assistant::CodexLocalisationAssistant;
use eaw_agent::codex::executable::codex_executable;
use eaw_agent::config::{AgentOptions, ParseOutcome, USAGE, parse_arguments};
use eaw_agent::diff_cache::DiffCache;
use eaw_agent::instance_registry::{acquire_instance_lock, register_instance, unregister_instance};
use eaw_agent::repo_sync::RepositorySyncService;
use eaw_agent::review_server::{ReviewServerHandle, ReviewServerOptions};
use eaw_agent::session::SessionWatchEvent;
use eaw_core::constants::{DISPLAY_VERSION, PROTOCOL_VERSION};

#[tokio::main]
async fn main() -> ExitCode {
    let env_token = std::env::var("EAW_HUB_TOKEN").ok();
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if let Some(first) = argv.first().map(String::as_str) {
        match first {
            "--client-metadata" if argv.len() == 1 => {
                println!(
                    "{}",
                    serde_json::json!({
                        "version": DISPLAY_VERSION,
                        "protocol": PROTOCOL_VERSION,
                    })
                );
                return ExitCode::SUCCESS;
            }
            "--check-codex" if argv.len() == 1 => {
                return match codex_executable() {
                    Ok(path) => {
                        println!("{}", path.display());
                        ExitCode::SUCCESS
                    }
                    Err(err) => {
                        eprintln!("{err}");
                        ExitCode::FAILURE
                    }
                };
            }
            "tray" => {
                return match eaw_agent::tray::run(&argv[1..]) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(e) => {
                        eprintln!("Error: {e}");
                        ExitCode::FAILURE
                    }
                };
            }
            "panel" => {
                return match eaw_agent::panel_server::run(&argv[1..]).await {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(e) => {
                        eprintln!("Error: {e}");
                        ExitCode::FAILURE
                    }
                };
            }
            "backup-run" | "backup-schedule" | "install-codex" => {
                let result = if first == "install-codex" {
                    eaw_agent::install_codex(&argv[1..])
                } else {
                    eaw_agent::backup_client::managed(&argv[1..], first == "backup-schedule").await
                };
                return match result {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(e) => {
                        eprintln!("Error: {e}");
                        ExitCode::FAILURE
                    }
                };
            }
            "update" => {
                return match eaw_agent::client_updater::run(&argv[1..]).await {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(err) => {
                        eprintln!("{err}");
                        ExitCode::FAILURE
                    }
                };
            }
            "review" => {
                return match eaw_agent::review_launcher::launch(&argv[1..]).await {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(err) => {
                        eprintln!("{err}");
                        ExitCode::FAILURE
                    }
                };
            }
            "backup" => {
                return match run_backup_command(&argv[1..]).await {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(err) => {
                        eprintln!("Error: {err}");
                        ExitCode::FAILURE
                    }
                };
            }
            _ => {}
        }
    }
    let options = match parse_arguments(&argv, env_token) {
        Ok(ParseOutcome::Help) => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(ParseOutcome::Run(opts)) => opts,
        Err(err) => {
            eprintln!("[agent] {err}");
            return ExitCode::FAILURE;
        }
    };

    // Serialize startup lock/registration against the client updater's stop gate so
    // no Agent (whether launched natively or via PowerShell) can start during an update.
    let (_lock, registration) = {
        let _start_gate = match eaw_win::desktop::MutexGuard::acquire_timeout(
            eaw_agent::AGENT_START_GATE_MUTEX,
            5000,
        ) {
            Ok(Some(gate)) => gate,
            Ok(None) => {
                eprintln!("[agent] Timed out waiting for client update gate");
                return ExitCode::FAILURE;
            }
            Err(err) => {
                eprintln!("[agent] Failed to acquire startup gate: {err}");
                return ExitCode::FAILURE;
            }
        };
        if eaw_win::desktop::NamedEvent::is_open_and_signaled(eaw_agent::UPDATE_STOPPING_EVENT) {
            eprintln!("[agent] Client update in progress; refusing to start");
            return ExitCode::FAILURE;
        }
        let lock = match acquire_instance_lock(&options.state) {
            Ok(lock) => lock,
            Err(err) => {
                eprintln!("[agent] {err}");
                return ExitCode::FAILURE;
            }
        };
        if eaw_win::desktop::NamedEvent::is_open_and_signaled(eaw_agent::UPDATE_STOPPING_EVENT) {
            eprintln!("[agent] Client update in progress; refusing to start");
            return ExitCode::FAILURE;
        }
        let registration = match register_instance(
            &options.state,
            &options.server,
            &options.repo,
            DISPLAY_VERSION,
        ) {
            Ok(reg) => reg,
            Err(err) => {
                eprintln!("[agent] failed to register instance: {err}");
                return ExitCode::FAILURE;
            }
        };
        (lock, registration)
    };

    println!("[agent] EaW Localisation Hub {DISPLAY_VERSION} (native Rust core)");
    println!(
        "[agent] workspace: {} | repo: {}",
        options.workspace,
        options.repo.display()
    );

    let result = run(*options).await;
    unregister_instance(&registration);
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("[agent] {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(mut options: AgentOptions) -> Result<(), String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let bin = executable.parent().ok_or("Не найден каталог агента.")?;
    let web_root = [
        bin.join("review-web"),
        bin.join("apps/agent/review-web"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../apps/agent/review-web"),
    ]
    .into_iter()
    .find(|path| path.join("index.html").is_file())
    .ok_or("Не найден собранный Review (review-web/index.html).")?;
    if options.use_windows_credentials {
        let token = eaw_agent::session::read_windows_agent_token(&options.server)
            .map_err(|error| error.to_string())?;
        options.token = token.to_string();
    }
    let review_options = ReviewServerOptions {
        repo: options.repo.clone(),
        state: options.state.clone(),
        workspace: options.workspace.clone(),
        user: options.user.clone(),
        color: options.color.clone(),
        web_root,
        review_host_dir: options.review_host_dir.clone(),
        review_host_exe: [
            bin.join("review/EaWReview.exe"),
            bin.join("EaWReview.exe"),
            bin.join("EawReview/EaWReview.exe"),
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../dist/EawReview/EaWReview.exe"),
        ]
        .into_iter()
        .find(|path| path.is_file()),
    };
    let state_dir = options.state.clone();
    let repo = options.repo.clone();
    let workspace = options.workspace.clone();
    let hub = Arc::new(AgentHub::new(options)?);
    let sync = RepositorySyncService::with_checkout_gate(
        state_dir.clone(),
        repo,
        workspace,
        hub.clone(),
        hub.checkout_gate().clone(),
    );
    let cli = CliApi::new(hub.clone(), state_dir.clone());
    let mut server = ReviewServerHandle::start(
        review_options,
        hub.clone(),
        cli,
        Arc::new(DiffCache::new(state_dir.join("diff-cache"))),
        Some(sync.clone()),
        CodexLocalisationAssistant::new(Some(state_dir.join("codex-review")), None, None),
    )
    .await?;
    println!("[agent] review application: ready");
    let mut access_changes = hub.access_changes();
    let mut shutdown_requested = server.shutdown_requested();
    let account_hub = Arc::clone(&hub);
    let account_task = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(15));
        loop {
            tick.tick().await;
            let _ = account_hub.periodic_account_refresh().await;
        }
    });
    let watcher_hub = Arc::clone(&hub);
    let (stop_session, mut session_stop_rx) = tokio::sync::watch::channel(false);
    let mut credential_changes = hub.credential_changes();
    let session_task = tokio::spawn(async move {
        loop {
            if *session_stop_rx.borrow() {
                break;
            }
            let event = watcher_hub.watch_session(session_stop_rx.clone()).await;
            if *session_stop_rx.borrow() {
                break;
            }
            match event {
                SessionWatchEvent::Rejected { .. } | SessionWatchEvent::Unsupported => {
                    if !watcher_hub.has_token_reader() {
                        break;
                    }
                    // Wait until Control Panel loads a new credential or the agent shuts down.
                    tokio::select! {
                        res = session_stop_rx.changed() => {
                            if res.is_err() || *session_stop_rx.borrow() {
                                break;
                            }
                        }
                        res = credential_changes.changed() => {
                            if res.is_err() {
                                break;
                            }
                        }
                    }
                }
                SessionWatchEvent::Disconnected => {
                    tokio::select! {
                        res = session_stop_rx.changed() => {
                            if res.is_err() || *session_stop_rx.borrow() {
                                break;
                            }
                        }
                        res = credential_changes.changed() => {
                            if res.is_err() {
                                break;
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    }
                }
            }
        }
    });
    let checkout_hub = Arc::clone(&hub);
    let checkout_task = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        loop {
            tick.tick().await;
            checkout_hub.refresh_checkout().await;
        }
    });
    let sync_task = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        loop {
            tick.tick().await;
            let _ = sync.tick().await;
        }
    });
    let signal = tokio::signal::ctrl_c();
    tokio::pin!(signal);
    let stopped = loop {
        if *shutdown_requested.borrow() {
            break Ok(());
        }
        tokio::select! {
            result = &mut signal => break result,
            changed = shutdown_requested.changed() => {
                if changed.is_err() || *shutdown_requested.borrow() {
                    break Ok(());
                }
            }
            change = access_changes.changed() => {
                if change.is_err() { break Ok(()); }
                server.notify_access_lost();
            }
        }
    };
    server.begin_shutdown();
    hub.begin_shutdown();
    let _ = stop_session.send(true);
    account_task.abort();
    checkout_task.abort();
    sync_task.abort();
    let _ = account_task.await;
    let _ = checkout_task.await;
    let _ = sync_task.await;
    let _ = session_task.await;
    server.close().await;
    hub.close().await;
    stopped.map_err(|error| error.to_string())
}
