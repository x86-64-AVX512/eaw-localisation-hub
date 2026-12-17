//! Native SSH/SFTP Server Deployer CLI & WebView2 UI (`apps/deployer/src/main.mjs`).

#![forbid(unsafe_code)]

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use eaw_deployer::actions::{
    resolve_project_root, run_deploy, run_diagnose, run_inspect, run_terminate_process,
};
use eaw_deployer::deployment_core::{
    DeploymentRequest, RawDeploymentRequest, validate_deployment_request,
};
use serde_json::{Value, json};
use zeroize::Zeroizing;

const USAGE: &str = "Usage: eaw-deployer [--project-root PATH] ui|inspect|deploy|diagnose|terminate-process\n\
Reads a single JSON request line from stdin for CLI actions and emits JSONL events to stdout.\n";

fn emit_stdout(event: &str, mut detail: Value) {
    if let Some(map) = detail.as_object_mut() {
        map.insert("event".to_owned(), Value::String(event.to_owned()));
    } else {
        detail = json!({ "event": event });
    }
    let mut stdout = io::stdout().lock();
    let _ = writeln!(stdout, "{detail}");
    let _ = stdout.flush();
}

fn read_request() -> Result<DeploymentRequest, String> {
    let mut line = Zeroizing::new(String::new());
    let mut stdin = io::stdin().lock();
    stdin
        .read_line(&mut line)
        .map_err(|err| format!("Не удалось прочитать запрос Deployer из stdin: {err}"))?;
    let trimmed = line.trim_start_matches('\u{FEFF}').trim();
    if trimmed.is_empty() {
        return Err("Deployer did not receive a request.".into());
    }
    let raw: RawDeploymentRequest = serde_json::from_str(trimmed)
        .map_err(|err| format!("Некорректный JSON-запрос Deployer: {err}"))?;
    validate_deployment_request(raw)
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut project_root_override: Option<PathBuf> = None;
    let mut action: Option<String> = None;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => {
                print!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            "--project-root" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    emit_stdout(
                        "error",
                        json!({ "message": "Missing value for --project-root" }),
                    );
                    return ExitCode::FAILURE;
                };
                project_root_override = Some(PathBuf::from(val));
            }
            other if action.is_none() => action = Some(other.to_owned()),
            other => {
                emit_stdout(
                    "error",
                    json!({ "message": format!("Unknown argument: {other}") }),
                );
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }

    if action.as_deref() == Some("ui") {
        #[cfg(windows)]
        {
            match eaw_deployer::ui_server::run_ui(project_root_override).await {
                Ok(()) => return ExitCode::SUCCESS,
                Err(message) => {
                    eprintln!("{message}");
                    return ExitCode::FAILURE;
                }
            }
        }
        #[cfg(not(windows))]
        {
            eprintln!("Deployer WebView2 UI requires Windows.");
            return ExitCode::FAILURE;
        }
    }

    let result: Result<(), String> = async {
        let Some(act) = action.as_deref() else {
            return Err(
                "Использование: eaw-deployer ui|inspect|deploy (JSON передаётся через stdin)."
                    .into(),
            );
        };
        let request = read_request()?;
        match act {
            "inspect" => run_inspect(&request, emit_stdout).await,
            "deploy" => {
                let root = resolve_project_root(project_root_override)?;
                run_deploy(&request, &root, emit_stdout).await
            }
            "diagnose" => run_diagnose(&request, emit_stdout).await,
            "terminate-process" => run_terminate_process(&request, emit_stdout).await,
            _ => Err(
                "Использование: eaw-deployer ui|inspect|deploy (JSON передаётся через stdin)."
                    .into(),
            ),
        }
    }
    .await;

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            emit_stdout("error", json!({ "message": message }));
            ExitCode::FAILURE
        }
    }
}
