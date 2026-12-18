//! Shared SSH/SFTP deployment operations used by both the CLI and WebView2 UI.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use eaw_core::constants::{DISPLAY_VERSION, PROTOCOL_VERSION};
use serde_json::{Value, json};

use crate::deployment_core::{
    DeploymentRequest, REMOTE_UPLOAD_DIR, RemoteDeploymentParams, create_server_payload,
    deployment_id, remote_deployment_command, remote_inspection_command, shell_quote,
};
use crate::ssh_client::{DEPLOY_EXEC_TIMEOUT, SshConnection};

pub fn resolve_project_root(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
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

pub async fn run_inspect<F>(request: &DeploymentRequest, emit: F) -> Result<(), String>
where
    F: Fn(&str, Value),
{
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

pub async fn run_deploy<F>(
    request: &DeploymentRequest,
    project_root: &Path,
    emit: F,
) -> Result<(), String>
where
    F: Fn(&str, Value),
{
    if request.host_fingerprint.is_none() {
        return Err("Сначала проверьте VPS и подтвердите его SSH-отпечаток.".into());
    }
    emit(
        "progress",
        json!({ "message": format!("Сборка серверного пакета {DISPLAY_VERSION}…") }),
    );
    let payload = create_server_payload(project_root, DISPLAY_VERSION)?;
    let release_id = deployment_id(DISPLAY_VERSION, SystemTime::now())?;
    let upload_path = format!("{REMOTE_UPLOAD_DIR}/eaw-hub-{release_id}.tar.gz");

    emit(
        "progress",
        json!({ "message": format!("SHA-256 пакета: {}", payload.digest) }),
    );
    let conn = SshConnection::connect(request, false).await?;
    let fingerprint = conn.fingerprint.clone();

    emit("progress", json!({ "message": "Загрузка пакета на VPS…" }));
    let mkdir_cmd = format!(
        "mkdir -p -- {dir} && chmod 700 -- {dir}",
        dir = shell_quote(REMOTE_UPLOAD_DIR)
    );
    if let Err(err) = conn
        .execute_with_timeout(&mkdir_cmd, Duration::from_secs(10), |_, _| {})
        .await
    {
        conn.close().await;
        return Err(err);
    }
    if let Err(err) = conn.upload(&payload.archive_path, &upload_path).await {
        let rm_cmd = format!("rm -f -- {}", shell_quote(&upload_path));
        let _ = conn
            .execute_with_timeout(&rm_cmd, Duration::from_secs(5), |_, _| {})
            .await;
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
        expected_version: DISPLAY_VERSION,
        expected_protocol: PROTOCOL_VERSION,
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

pub async fn run_diagnose<F>(request: &DeploymentRequest, emit: F) -> Result<(), String>
where
    F: Fn(&str, Value),
{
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

pub async fn run_terminate_process<F>(request: &DeploymentRequest, emit: F) -> Result<(), String>
where
    F: Fn(&str, Value),
{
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
