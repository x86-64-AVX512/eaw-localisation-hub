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
        let mut handle = tokio::time::timeout(
            READY_TIMEOUT,
            client::connect(Arc::new(config), addr, handler),
        )
        .await
        .map_err(|_| {
            format!(
                "Превышен таймаут SSH-подключения к {}:{}",
                request.host, request.port
            )
        })?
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
    }

    pub async fn execute<F>(&self, command: &str, mut on_line: F) -> Result<CommandOutput, String>
    where
        F: FnMut(&str, &str),
    {
        let mut channel = self
            .handle
            .channel_open_session()
            .await
            .map_err(|err| format!("Не удалось открыть SSH-канал: {err}"))?;
        channel
            .exec(true, command)
            .await
            .map_err(|err| format!("Не удалось запустить удалённую команду: {err}"))?;

        let mut stdout = String::new();
        let mut stderr = String::new();
        let mut stdout_buf = String::new();
        let mut stderr_buf = String::new();
        let mut exit_status: Option<u32> = None;

        fn drain_lines<F: FnMut(&str, &str)>(
            kind: &str,
            buf: &mut String,
            chunk: &str,
            full: &mut String,
            on_line: &mut F,
        ) {
            full.push_str(chunk);
            buf.push_str(chunk);
            while let Some(pos) = buf.find('\n') {
                let line = buf[..pos].trim_end_matches('\r');
                if !line.is_empty() {
                    on_line(kind, line);
                }
                buf.drain(..=pos);
            }
        }

        while let Some(msg) = channel.wait().await {
            match msg {
                ChannelMsg::Data { data } => {
                    let text = String::from_utf8_lossy(data.as_ref());
                    drain_lines("stdout", &mut stdout_buf, &text, &mut stdout, &mut on_line);
                }
                ChannelMsg::ExtendedData { data, ext: 1 } => {
                    let text = String::from_utf8_lossy(data.as_ref());
                    drain_lines("stderr", &mut stderr_buf, &text, &mut stderr, &mut on_line);
                }
                ChannelMsg::ExitStatus { exit_status: code } => {
                    exit_status = Some(code);
                }
                ChannelMsg::Close => break,
                _ => {}
            }
        }

        for (kind, rest) in [
            ("stdout", stdout_buf.as_str()),
            ("stderr", stderr_buf.as_str()),
        ] {
            let trimmed = rest.trim_end_matches('\r');
            if !trimmed.is_empty() {
                on_line(kind, trimmed);
            }
        }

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
        let channel = self
            .handle
            .channel_open_session()
            .await
            .map_err(|err| format!("Не удалось открыть SFTP-канал: {err}"))?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|err| format!("Не удалось запустить SFTP-подсистему: {err}"))?;
        let sftp = SftpSession::new(channel.into_stream())
            .await
            .map_err(|err| format!("Ошибка инициализации SFTP-сессии: {err}"))?;

        let mut local = tokio::fs::File::open(local_path)
            .await
            .map_err(|err| format!("Не удалось открыть локальный архив: {err}"))?;
        let mut remote = sftp
            .open_with_flags(
                remote_path,
                OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
            )
            .await
            .map_err(|err| format!("Не удалось создать удалённый файл {remote_path}: {err}"))?;

        let mut buf = vec![0u8; UPLOAD_CHUNK_BYTES];
        loop {
            let n = local
                .read(&mut buf)
                .await
                .map_err(|err| format!("Ошибка чтения локального архива: {err}"))?;
            if n == 0 {
                break;
            }
            remote
                .write_all(&buf[..n])
                .await
                .map_err(|err| format!("Ошибка передачи SFTP: {err}"))?;
        }
        remote
            .flush()
            .await
            .map_err(|err| format!("Ошибка сброса SFTP-буфера: {err}"))?;
        remote
            .shutdown()
            .await
            .map_err(|err| format!("Ошибка закрытия удалённого файла: {err}"))?;
        let _ = sftp.close().await;
        Ok(())
    }

    pub async fn close(self) {
        let _ = self
            .handle
            .disconnect(Disconnect::ByApplication, "", "en")
            .await;
    }
}
