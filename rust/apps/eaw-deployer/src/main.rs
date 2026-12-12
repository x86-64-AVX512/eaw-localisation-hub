//! Native SSH/SFTP Server Deployer CLI (`apps/deployer/src/main.mjs`).

#![forbid(unsafe_code)]

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::SystemTime;

use eaw_core::constants::DISPLAY_VERSION;
use eaw_deployer::deployment_core::{
    DeploymentRequest, RawDeploymentRequest, RemoteDeploymentParams, create_server_payload,
    deployment_id, remote_deployment_command, remote_inspection_command,
    validate_deployment_request,
};
use eaw_deployer::ssh_client::{DEPLOY_EXEC_TIMEOUT, SshConnection};
use serde_json::{Value, json};
use zeroize::Zeroizing;

const USAGE: &str = "Usage: eaw-deployer [--project-root PATH] inspect|deploy|diagnose|terminate-process\n\
Reads a single JSON request line from stdin and emits JSONL events to stdout.\n";

fn emit(event: &str, mut detail: Value) {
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

fn resolve_project_root(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(root) = explicit {
        return Ok(root);
    }
    let exe = std::env::current_exe().map_err(|err| err.to_string())?;
    let bin_dir = exe.parent().ok_or("Не найден каталог eaw-deployer.")?;
    let candidates = [
        bin_dir.to_path_buf(),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.."),
    ];
    candidates
        .into_iter()
        .find(|dir| dir.join("Dockerfile").is_file() && dir.join("apps/server").is_dir())
        .ok_or_else(|| "Не найден каталог серверных файлов (Dockerfile и apps/server).".to_owned())
}

async fn run_inspect(request: &DeploymentRequest) -> Result<(), String> {
    let conn = SshConnection::connect(request, request.accept_new_host_key).await?;
    let command = remote_inspection_command(&request.remote_root);
    let result = conn.execute(&command, |_, _| {}).await;
    let fingerprint = conn.fingerprint.clone();
    conn.close().await;
    let output = result?;
    let remote_version = output
        .stdout
        .trim()
        .lines()
        .last()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("<unknown>");
    emit(
        "inspection",
        json!({
            "fingerprint": fingerprint,
            "remoteVersion": remote_version,
            "localVersion": DISPLAY_VERSION,
        }),
    );
    Ok(())
}

async fn run_deploy(request: &DeploymentRequest, project_root: &Path) -> Result<(), String> {
    if request.host_fingerprint.is_none() {
        return Err("Сначала проверьте VPS и подтвердите его SSH-отпечаток.".into());
    }
    emit(
        "progress",
        json!({ "message": format!("Сборка серверного пакета {DISPLAY_VERSION}…") }),
    );
    let payload = create_server_payload(project_root, DISPLAY_VERSION)?;
    let release_id = deployment_id(DISPLAY_VERSION, SystemTime::now())?;
    let upload_path = format!("/tmp/eaw-hub-{release_id}.tar.gz");

    emit(
        "progress",
        json!({ "message": format!("SHA-256 пакета: {}", payload.digest) }),
    );
    let conn = SshConnection::connect(request, false).await?;
    let fingerprint = conn.fingerprint.clone();

    emit("progress", json!({ "message": "Загрузка пакета на VPS…" }));
    if let Err(err) = conn.upload(&payload.archive_path, &upload_path).await {
        conn.close().await;
        return Err(err);
    }

    emit(
        "progress",
        json!({ "message": "Создание резервной копии и обновление контейнера…" }),
    );
    let command = remote_deployment_command(&RemoteDeploymentParams {
        remote_root: &request.remote_root,
        upload_path: &upload_path,
        release_id: &release_id,
        expected_digest: &payload.digest,
        prefer_offline: request.prefer_offline,
    })?;
    let exec_result = conn
        .execute_with_timeout(&command, DEPLOY_EXEC_TIMEOUT, |kind, line| {
            emit("remote", json!({ "kind": kind, "line": line }));
        })
        .await;
    conn.close().await;

    let output = exec_result?;
    emit(
        "deployed",
        json!({
            "version": DISPLAY_VERSION,
            "fingerprint": fingerprint,
            "output": output.stdout.trim(),
        }),
    );
    Ok(())
}

async fn run_diagnose(request: &DeploymentRequest) -> Result<(), String> {
    let conn = SshConnection::connect(request, false).await?;
    let command = [
        "set -eu",
        r#"printf "PROCESSES\n""#,
        "ps -eo pid,etime,stat,comm,args | grep -E 'docker|buildkit|apk|npm' | grep -v grep || true",
        r#"printf "CONTAINERS\n""#,
        "docker ps --format '{{.Names}}|{{.Image}}|{{.Status}}'",
    ]
    .join("\n");
    let result = conn.execute(&command, |_, _| {}).await;
    conn.close().await;
    let output = result?;
    emit("diagnosis", json!({ "output": output.stdout.trim() }));
    Ok(())
}

async fn run_terminate_process(request: &DeploymentRequest) -> Result<(), String> {
    let pid = request
        .process_id
        .filter(|&id| id >= 2)
        .ok_or_else(|| "Некорректный PID для остановки.".to_owned())?;
    let signal = if request.signal.as_deref() == Some("KILL") {
        "KILL"
    } else {
        "TERM"
    };
    let conn = SshConnection::connect(request, false).await?;
    let command = format!("kill -{signal} {pid}");
    let result = conn.execute(&command, |_, _| {}).await;
    conn.close().await;
    result?;
    emit("terminated", json!({ "processId": pid, "signal": signal }));
    Ok(())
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
                    emit(
                        "error",
                        json!({ "message": "Missing value for --project-root" }),
                    );
                    return ExitCode::FAILURE;
                };
                project_root_override = Some(PathBuf::from(val));
            }
            other if action.is_none() => action = Some(other.to_owned()),
            other => {
                emit(
                    "error",
                    json!({ "message": format!("Unknown argument: {other}") }),
                );
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }

    let result: Result<(), String> = async {
        let Some(act) = action.as_deref() else {
            return Err(
                "Использование: eaw-deployer inspect|deploy (JSON передаётся через stdin).".into(),
            );
        };
        let request = read_request()?;
        match act {
            "inspect" => run_inspect(&request).await,
            "deploy" => {
                let root = resolve_project_root(project_root_override)?;
                run_deploy(&request, &root).await
            }
            "diagnose" => run_diagnose(&request).await,
            "terminate-process" => run_terminate_process(&request).await,
            _ => Err(
                "Использование: eaw-deployer inspect|deploy (JSON передаётся через stdin).".into(),
            ),
        }
    }
    .await;

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            emit("error", json!({ "message": message }));
            ExitCode::FAILURE
        }
    }
}
