//! Async SSH & SFTP transport built on `russh` + `russh-sftp`.

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate, decode_secret_key};
use russh::{ChannelMsg, Disconnect, client};
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::OpenFlags;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use zeroize::Zeroizing;

use crate::deployment_core::DeploymentRequest;

const READY_TIMEOUT: Duration = Duration::from_secs(20);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
const DEFAULT_EXEC_TIMEOUT: Duration = Duration::from_secs(120);
pub const DEPLOY_EXEC_TIMEOUT: Duration = Duration::from_secs(1200);
const SFTP_IO_TIMEOUT: Duration = Duration::from_secs(60);
const UPLOAD_CHUNK_BYTES: usize = 64 * 1024;

struct PinningHandler {
    expected_fingerprint: Option<String>,
    allow_untrusted: bool,
    observed_fingerprint: Arc<Mutex<Option<String>>>,
}

impl client::Handler for PinningHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let observed = server_public_key
            .public_key()
            .fingerprint(HashAlg::Sha256)
            .to_string();
        if let Ok(mut guard) = self.observed_fingerprint.lock() {
            *guard = Some(observed.clone());
        }
        if self.allow_untrusted {
            return Ok(true);
        }
        let Some(ref expected) = self.expected_fingerprint else {
            return Ok(false);
        };
        let eq = expected.len() == observed.len()
            && bool::from(expected.as_bytes().ct_eq(observed.as_bytes()));
        Ok(eq)
    }
}

pub struct SshConnection {
    handle: client::Handle<PinningHandler>,
    pub fingerprint: String,
}

#[derive(Debug)]
pub struct CommandOutput {
    pub stdout: String,
    pub stderr: String,
}

impl SshConnection {
    pub async fn connect(
        request: &DeploymentRequest,
        allow_untrusted: bool,
    ) -> Result<Self, String> {
        let config = client::Config {
            keepalive_interval: Some(KEEPALIVE_INTERVAL),
            keepalive_max: 3,
            ..Default::default()
        };

        let observed = Arc::new(Mutex::new(None));
        let handler = PinningHandler {
            expected_fingerprint: request.host_fingerprint.clone(),
            allow_untrusted,
            observed_fingerprint: Arc::clone(&observed),
        };

        let addr = (request.host.as_str(), request.port);
        let connect_and_auth = async {
            let mut handle = client::connect(Arc::new(config), addr, handler)
                .await
                .map_err(|err| format!("Ошибка SSH-подключения: {err}"))?;

            let fingerprint = observed
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .ok_or_else(|| "Не удалось получить SSH-отпечаток сервера.".to_owned())?;

            let mut authenticated = false;

            if let Some(ref key_path) = request.private_key_path {
                let key_pem = Zeroizing::new(fs::read_to_string(key_path).map_err(|err| {
                    format!(
                        "Не удалось прочитать SSH-ключ {}: {err}",
                        key_path.display()
                    )
                })?);
                let passphrase = request.private_key_passphrase.as_ref().map(|p| p.as_str());
                let secret_key = decode_secret_key(key_pem.as_str(), passphrase)
                    .map_err(|err| format!("Не удалось расшифровать SSH-ключ: {err}"))?;
                let hash_alg = if secret_key.algorithm().is_rsa() {
                    handle
                        .best_supported_rsa_hash()
                        .await
                        .map_err(|err| format!("Ошибка согласования RSA-хеша: {err}"))?
                        .flatten()
                } else {
                    None
                };
                let auth = handle
                    .authenticate_publickey(
                        request.username.as_str(),
                        PrivateKeyWithHashAlg::new(Arc::new(secret_key), hash_alg),
                    )
                    .await
                    .map_err(|err| format!("Ошибка аутентификации по SSH-ключу: {err}"))?;
                authenticated = auth.success();
            }

            if !authenticated && let Some(ref password) = request.password {
                let auth = handle
                    .authenticate_password(request.username.as_str(), password.as_str())
                    .await
                    .map_err(|err| format!("Ошибка аутентификации по паролю: {err}"))?;
                authenticated = auth.success();
            }

            if !authenticated {
                let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
                return Err("SSH-аутентификация отклонена сервером.".into());
            }

            Ok(Self {
                handle,
                fingerprint,
            })
        };

        tokio::time::timeout(READY_TIMEOUT, connect_and_auth)
            .await
            .map_err(|_| {
                format!(
                    "Превышен таймаут SSH-подключения и аутентификации к {}:{}",
                    request.host, request.port
                )
            })?
    }

    pub async fn execute<F>(&self, command: &str, on_line: F) -> Result<CommandOutput, String>
    where
        F: FnMut(&str, &str),
    {
        self.execute_with_timeout(command, DEFAULT_EXEC_TIMEOUT, on_line)
            .await
    }

    pub async fn execute_with_timeout<F>(
        &self,
        command: &str,
        timeout: Duration,
        mut on_line: F,
    ) -> Result<CommandOutput, String>
    where
        F: FnMut(&str, &str),
    {
        let mut channel = tokio::time::timeout(READY_TIMEOUT, self.handle.channel_open_session())
            .await
            .map_err(|_| "Превышен таймаут открытия SSH-канала.".to_owned())?
            .map_err(|err| format!("Не удалось открыть SSH-канал: {err}"))?;
        tokio::time::timeout(READY_TIMEOUT, channel.exec(true, command))
            .await
            .map_err(|_| "Превышен таймаут запуска удалённой команды.".to_owned())?
            .map_err(|err| format!("Не удалось запустить удалённую команду: {err}"))?;

        let mut stdout_all = Vec::<u8>::new();
        let mut stderr_all = Vec::<u8>::new();
        let mut stdout_line = Vec::<u8>::new();
        let mut stderr_line = Vec::<u8>::new();
        let mut exit_status: Option<u32> = None;

        fn drain_lines<F: FnMut(&str, &str)>(
            kind: &str,
            line_buf: &mut Vec<u8>,
            chunk: &[u8],
            full: &mut Vec<u8>,
            on_line: &mut F,
        ) {
            full.extend_from_slice(chunk);
            line_buf.extend_from_slice(chunk);
            while let Some(pos) = line_buf.iter().position(|&b| b == b'\n') {
                let mut raw_line = &line_buf[..pos];
                if raw_line.ends_with(b"\r") {
                    raw_line = &raw_line[..raw_line.len() - 1];
                }
                if !raw_line.is_empty() {
                    let decoded = String::from_utf8_lossy(raw_line);
                    on_line(kind, &decoded);
                }
                line_buf.drain(..=pos);
            }
        }

        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let msg = match tokio::time::timeout_at(deadline, channel.wait()).await {
                Ok(Some(msg)) => msg,
                Ok(None) => break,
                Err(_) => {
                    let _ = tokio::time::timeout(Duration::from_secs(5), channel.close()).await;
                    return Err(format!(
                        "Превышен таймаут выполнения удалённой команды ({} с).",
                        timeout.as_secs()
                    ));
                }
            };
            match msg {
                ChannelMsg::Data { data } => {
                    drain_lines(
                        "stdout",
                        &mut stdout_line,
                        data.as_ref(),
                        &mut stdout_all,
                        &mut on_line,
                    );
                }
                ChannelMsg::ExtendedData { data, ext: 1 } => {
                    drain_lines(
                        "stderr",
                        &mut stderr_line,
                        data.as_ref(),
                        &mut stderr_all,
                        &mut on_line,
                    );
                }
                ChannelMsg::ExitStatus { exit_status: code } => {
                    exit_status = Some(code);
                }
                ChannelMsg::Close => break,
                _ => {}
            }
        }

        for (kind, rest) in [
            ("stdout", stdout_line.as_slice()),
            ("stderr", stderr_line.as_slice()),
        ] {
            let trimmed = rest.strip_suffix(b"\r").unwrap_or(rest);
            if !trimmed.is_empty() {
                let decoded = String::from_utf8_lossy(trimmed);
                on_line(kind, &decoded);
            }
        }

        let stdout = String::from_utf8_lossy(&stdout_all).into_owned();
        let stderr = String::from_utf8_lossy(&stderr_all).into_owned();

        match exit_status {
            Some(0) => Ok(CommandOutput { stdout, stderr }),
            Some(code) => {
                let detail = if stderr.is_empty() {
                    stdout.as_str()
                } else {
                    stderr.as_str()
                };
                Err(format!(
                    "Удалённая команда завершилась с кодом {code}: {detail}"
                ))
            }
            None => Err("Удалённая команда завершилась без кода выхода.".into()),
        }
    }

    pub async fn upload(&self, local_path: &Path, remote_path: &str) -> Result<(), String> {
        let sftp = tokio::time::timeout(READY_TIMEOUT, async {
            let channel = self
                .handle
                .channel_open_session()
                .await
                .map_err(|err| format!("Не удалось открыть SFTP-канал: {err}"))?;
            channel
                .request_subsystem(true, "sftp")
                .await
                .map_err(|err| format!("Не удалось запустить SFTP-подсистему: {err}"))?;
            SftpSession::new(channel.into_stream())
                .await
                .map_err(|err| format!("Ошибка инициализации SFTP-сессии: {err}"))
        })
        .await
        .map_err(|_| "Превышен таймаут инициализации SFTP-сессии.".to_owned())??;

        let mut local = tokio::fs::File::open(local_path)
            .await
            .map_err(|err| format!("Не удалось открыть локальный архив: {err}"))?;
        let mut remote = tokio::time::timeout(
            SFTP_IO_TIMEOUT,
            sftp.open_with_flags(
                remote_path,
                OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
            ),
        )
        .await
        .map_err(|_| format!("Превышен таймаут создания удалённого файла {remote_path}."))?
        .map_err(|err| format!("Не удалось создать удалённый файл {remote_path}: {err}"))?;

        let mut buf = vec![0u8; UPLOAD_CHUNK_BYTES];
        let transfer_result: Result<(), String> = async {
            loop {
                let n = local
                    .read(&mut buf)
                    .await
                    .map_err(|err| format!("Ошибка чтения локального архива: {err}"))?;
                if n == 0 {
                    break;
                }
                tokio::time::timeout(SFTP_IO_TIMEOUT, remote.write_all(&buf[..n]))
                    .await
                    .map_err(|_| "Превышен таймаут простоя передачи SFTP.".to_owned())?
                    .map_err(|err| format!("Ошибка передачи SFTP: {err}"))?;
            }
            tokio::time::timeout(SFTP_IO_TIMEOUT, remote.flush())
                .await
                .map_err(|_| "Превышен таймаут сброса SFTP-буфера.".to_owned())?
                .map_err(|err| format!("Ошибка сброса SFTP-буфера: {err}"))?;
            tokio::time::timeout(SFTP_IO_TIMEOUT, remote.shutdown())
                .await
                .map_err(|_| "Превышен таймаут закрытия удалённого файла SFTP.".to_owned())?
                .map_err(|err| format!("Ошибка закрытия удалённого файла: {err}"))?;
            Ok(())
        }
        .await;
        drop(remote);
        if transfer_result.is_err() {
            let _ =
                tokio::time::timeout(Duration::from_secs(5), sftp.remove_file(remote_path)).await;
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), sftp.close()).await;
        transfer_result
    }

    pub async fn close(self) {
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            self.handle.disconnect(Disconnect::ByApplication, "", "en"),
        )
        .await;
    }
}
