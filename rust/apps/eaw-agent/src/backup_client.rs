//! Native encrypted server backup client (`scripts/manage-server.mjs backup`).

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use eaw_core::backup_crypto::encrypt_backup;
use flate2::read::MultiGzDecoder;
use futures_util::StreamExt;
use reqwest::StatusCode;
use reqwest::header::CONTENT_TYPE;
use reqwest::redirect::Policy;
use serde_json::json;
use url::Url;
use zeroize::Zeroizing;

use crate::format_utc_iso;

const MAX_BACKUP_BYTES: usize = 512 * 1024 * 1024;
const MAX_UNCOMPRESSED_BACKUP_BYTES: usize = 1024 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const BACKUP_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug)]
struct BackupOptions {
    server: String,
    token: Zeroizing<String>,
    token_file: Option<PathBuf>,
    passphrase: Zeroizing<String>,
    passphrase_file: Option<PathBuf>,
    output: Option<PathBuf>,
    empty_output: Option<PathBuf>,
    unencrypted: bool,
}

fn resolve_path(raw: &str) -> PathBuf {
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

fn parse_backup_args(argv: &[String]) -> Result<BackupOptions, String> {
    let env_token = std::env::var("EAW_HUB_ADMIN_TOKEN")
        .or_else(|_| std::env::var("EAW_HUB_TOKEN"))
        .unwrap_or_default();
    let env_passphrase = std::env::var("EAW_HUB_BACKUP_PASSPHRASE").unwrap_or_default();

    let mut options = BackupOptions {
        server: "http://127.0.0.1:3210".to_owned(),
        token: Zeroizing::new(env_token),
        token_file: None,
        passphrase: Zeroizing::new(env_passphrase),
        passphrase_file: None,
        output: None,
        empty_output: None,
        unencrypted: false,
    };

    let mut i = 0usize;
    while i < argv.len() {
        let arg = argv[i].as_str();
        let next = |idx: &mut usize, flag: &str| -> Result<&str, String> {
            *idx += 1;
            argv.get(*idx)
                .map(String::as_str)
                .ok_or_else(|| format!("Missing value for {flag}"))
        };
        match arg {
            "--server" => options.server = next(&mut i, "--server")?.to_owned(),
            "--token-file" => {
                options.token_file = Some(resolve_path(next(&mut i, "--token-file")?))
            }
            "--passphrase-file" => {
                options.passphrase_file = Some(resolve_path(next(&mut i, "--passphrase-file")?));
            }
            "--output" => options.output = Some(resolve_path(next(&mut i, "--output")?)),
            "--unencrypted" => options.unencrypted = true,
            other => return Err(format!("Unknown argument: {other}")),
        }
        i += 1;
    }

    if let Some(ref path) = options.token_file {
        let raw = fs::read_to_string(path)
            .map_err(|err| format!("Could not read --token-file: {err}"))?;
        options.token = Zeroizing::new(raw.trim().to_owned());
    }
    if let Some(ref path) = options.passphrase_file {
        let raw = fs::read_to_string(path)
            .map_err(|err| format!("Could not read --passphrase-file: {err}"))?;
        options.passphrase = Zeroizing::new(raw.trim_end().to_owned());
    }
    Ok(options)
}

pub fn normalize_backup_http_base(value: &str) -> Result<(String, bool), String> {
    let mut url = Url::parse(value).map_err(|_| "Invalid server URL".to_owned())?;
    let scheme = match url.scheme() {
        "ws" => "http",
        "wss" => "https",
        "http" => "http",
        "https" => "https",
        _ => return Err("Server URL must use http(s) or ws(s)".into()),
    };
    let host = url.host_str().unwrap_or("");
    let loopback = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
    if scheme == "http" && !loopback {
        return Err(
            "Refusing to send an administrator token over plaintext HTTP; use HTTPS/WSS".into(),
        );
    }
    url.set_scheme(scheme)
        .map_err(|()| "Server URL must use http(s) or ws(s)".to_owned())?;
    url.set_path("");
    url.set_query(None);
    url.set_fragment(None);
    Ok((url.as_str().trim_end_matches('/').to_owned(), loopback))
}

fn format_http_error(status: reqwest::StatusCode, body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let mut detail = text.trim().to_owned();
    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(msg) = parsed
            .get("error")
            .or_else(|| parsed.get("message"))
            .and_then(|v| v.as_str())
    {
        detail = msg.trim().to_owned();
    }
    let truncated: String = detail.chars().take(500).collect();
    let final_detail = if truncated.is_empty() {
        "No error details"
    } else {
        truncated.as_str()
    };
    match status.canonical_reason() {
        Some(reason) if !reason.is_empty() => {
            format!("{} {}: {}", status.as_u16(), reason, final_detail)
        }
        _ => format!("{}: {}", status.as_u16(), final_detail),
    }
}

/// Typed error returned by backup client operations so callers (e.g. Control Panel
/// automatic token refresh) can match HTTP 401 and validation errors without parsing text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupError {
    InvalidArgument(String),
    Unauthorized(String),
    Http { status: u16, message: String },
    AlreadyRunning,
    Other(String),
}

impl BackupError {
    fn from_http(status: reqwest::StatusCode, body: &[u8]) -> Self {
        let message = format_http_error(status, body);
        if status == reqwest::StatusCode::UNAUTHORIZED {
            Self::Unauthorized(message)
        } else {
            Self::Http {
                status: status.as_u16(),
                message,
            }
        }
    }
}

impl std::fmt::Display for BackupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidArgument(msg)
            | Self::Unauthorized(msg)
            | Self::Http { message: msg, .. }
            | Self::Other(msg) => f.write_str(msg),
            Self::AlreadyRunning => f.write_str("Backup is already running"),
        }
    }
}

impl std::error::Error for BackupError {}

impl From<BackupError> for String {
    fn from(err: BackupError) -> Self {
        err.to_string()
    }
}

pub(crate) struct ManagedBackupRequest {
    pub server: String,
    pub destination: Option<String>,
    pub keep: u16,
    pub credential_target: Option<String>,
    pub passphrase_target: Option<String>,
}

async fn read_bounded(response: reqwest::Response, limit: usize) -> Result<Vec<u8>, String> {
    if let Some(len) = response.content_length()
        && len as usize > limit
    {
        return Err(format!("Backup response exceeds {limit} bytes limit"));
    }
    let mut out = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|err| format!("Failed to read backup response: {err}"))?;
        if out.len().saturating_add(chunk.len()) > limit {
            return Err(format!("Backup response exceeds {limit} bytes limit"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn validate_backup_content_type(content_type: Option<&str>) -> Result<(), String> {
    let mime = content_type
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim();
    if mime.eq_ignore_ascii_case("application/gzip") {
        return Ok(());
    }
    Err(format!(
        "Unexpected backup Content-Type '{mime}', expected application/gzip"
    ))
}

// Check one file at a time so validation never retains the entire expanded bundle.
#[derive(serde::Deserialize)]
struct BackupManifest {
    schema: u32,
    #[serde(deserialize_with = "validate_files", rename = "files")]
    file_count: usize,
}

fn validate_files<'de, D: serde::Deserializer<'de>>(input: D) -> Result<usize, D::Error> {
    use base64::Engine;
    use serde::de::{Error, SeqAccess, Visitor};
    use std::collections::HashSet;

    #[derive(serde::Deserialize)]
    struct Entry {
        path: String,
        #[serde(rename = "dataBase64")]
        data: String,
    }

    struct Files;
    impl<'de> Visitor<'de> for Files {
        type Value = usize;

        fn expecting(&self, fmt: &mut std::fmt::Formatter) -> std::fmt::Result {
            fmt.write_str("an array of backup files")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut files: A) -> Result<usize, A::Error> {
            let mut seen = HashSet::new();
            let mut count = 0usize;
            while let Some(file) = files.next_element::<Entry>()? {
                let path = file.path.replace('\\', "/");
                let supported = matches!(
                    path.as_str(),
                    "auth.json"
                        | "tickets.json"
                        | "branch-merges.json"
                        | "room-index.json"
                        | "recovery-pepper.key"
                        | "events.json"
                ) || path.starts_with("documents/")
                    || path.starts_with("audit/");
                if !supported || path.split('/').any(|part| matches!(part, "" | "." | "..")) {
                    return Err(A::Error::custom("invalid backup path"));
                }
                if !seen.insert(path) {
                    return Err(A::Error::custom("duplicate backup path"));
                }
                let mut buf = [0; 3072];
                let mut chunks = file.data.as_bytes().chunks(4096).peekable();
                while let Some(chunk) = chunks.next() {
                    if chunks.peek().is_some() && chunk.ends_with(b"=") {
                        return Err(A::Error::custom("unexpected base64 padding"));
                    }
                    base64::engine::general_purpose::STANDARD
                        .decode_slice(chunk, &mut buf)
                        .map_err(A::Error::custom)?;
                }
                count += 1;
            }
            Ok(count)
        }
    }
    input.deserialize_seq(Files)
}

pub fn validate_gzip_backup_payload(compressed: &[u8]) -> Result<usize, String> {
    let decoder = MultiGzDecoder::new(compressed);
    let mut bounded = decoder.take(MAX_UNCOMPRESSED_BACKUP_BYTES as u64 + 1);
    let parsed =
        serde_json::from_reader::<_, BackupManifest>(std::io::BufReader::new(&mut bounded));
    if bounded.limit() == 0 {
        return Err("Downloaded backup exceeds uncompressed size limit".into());
    }
    let manifest = parsed.map_err(|err| format!("Invalid gzip backup or manifest: {err}"))?;
    if manifest.schema != 1 {
        return Err("Unsupported backup schema".into());
    }
    Ok(manifest.file_count)
}

fn write_backup_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| format!("Could not create backup directory: {err}"))?;
    }
    let tmp_name = format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("backup"),
        uuid::Uuid::new_v4().simple()
    );
    let tmp_path = path.with_file_name(tmp_name);
    if let Err(err) = fs::write(&tmp_path, bytes) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Could not write temporary backup file: {err}"));
    }
    // Verify the exact encrypted bytes before publishing the name or rotating older files.
    let verify = || -> std::io::Result<()> {
        let mut file = fs::File::open(&tmp_path)?;
        let mut buf = vec![0; 65536];
        if file.metadata()?.len() != bytes.len() as u64 {
            return Err(std::io::Error::other("Unexpected length"));
        }
        for chunk in bytes.chunks(buf.len()) {
            file.read_exact(&mut buf[..chunk.len()])?;
            if &buf[..chunk.len()] != chunk {
                return Err(std::io::Error::other("Read-back mismatch"));
            }
        }
        Ok(())
    };
    if let Err(err) = verify() {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Backup verification failed: {err}"));
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Could not finalize backup file: {err}"));
    }
    Ok(())
}

pub async fn run_backup_command(argv: &[String]) -> Result<(), String> {
    let (summary, _file_count) = execute(parse_backup_args(argv)?).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&summary).unwrap_or_else(|_| summary.to_string())
    );
    Ok(())
}

async fn execute(options: BackupOptions) -> Result<(serde_json::Value, usize), BackupError> {
    if options.token.is_empty() {
        return Err(BackupError::InvalidArgument(
            "Set EAW_HUB_ADMIN_TOKEN or pass --token-file PATH".into(),
        ));
    }
    if !options.unencrypted && options.passphrase.is_empty() {
        return Err(BackupError::InvalidArgument(
            "Set EAW_HUB_BACKUP_PASSPHRASE, use --passphrase-file, or explicitly pass --unencrypted"
                .into(),
        ));
    }
    if !options.unencrypted && options.passphrase.encode_utf16().count() < 12 {
        return Err(BackupError::InvalidArgument(
            "Backup passphrase must contain at least 12 characters".into(),
        ));
    }

    let (base, loopback) =
        normalize_backup_http_base(&options.server).map_err(BackupError::InvalidArgument)?;
    let url = format!("{base}/api/admin/backup");
    let mut builder = reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(BACKUP_TIMEOUT);
    if loopback {
        builder = builder.no_proxy();
    }
    let client = builder
        .build()
        .map_err(|err| BackupError::Other(format!("Could not initialize HTTP client: {err}")))?;

    let response = client
        .get(&url)
        .bearer_auth(options.token.as_str())
        .send()
        .await
        .map_err(|err| BackupError::Other(format!("Backup download failed: {err}")))?;

    let status = response.status();
    if status != StatusCode::OK {
        let err_body = read_bounded(response, MAX_ERROR_BODY_BYTES)
            .await
            .unwrap_or_default();
        return Err(BackupError::from_http(status, &err_body));
    }

    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    validate_backup_content_type(content_type.as_deref()).map_err(BackupError::Other)?;

    let downloaded = read_bounded(response, MAX_BACKUP_BYTES)
        .await
        .map_err(BackupError::Other)?;
    let passphrase = options.passphrase.clone();
    let unencrypted = options.unencrypted;
    let (bundle, file_count) =
        tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, usize), String> {
            let file_count = validate_gzip_backup_payload(&downloaded)?;
            let bytes = if unencrypted {
                downloaded
            } else {
                encrypt_backup(&downloaded, passphrase.as_str())?
            };
            Ok((bytes, file_count))
        })
        .await
        .map_err(|err| BackupError::Other(format!("Backup processing task failed: {err}")))?
        .map_err(BackupError::Other)?;

    let output = if file_count == 0
        && let Some(empty_path) = options.empty_output
    {
        empty_path
    } else {
        match options.output {
            Some(path) => path,
            None => {
                let ext = if options.unencrypted {
                    ".eawhub.gz"
                } else {
                    ".eawhub.enc"
                };
                let stamp = format_utc_iso(SystemTime::now()).replace(':', "-");
                resolve_path(&format!("eaw-hub-{stamp}{ext}"))
            }
        }
    };

    if !options.unencrypted
        && (bundle.len() <= 55 || !eaw_core::backup_crypto::is_encrypted_backup(&bundle))
    {
        return Err(BackupError::Other("Missing encrypted backup header".into()));
    }
    let output_for_write = output.clone();
    let bundle_len = bundle.len();
    tokio::task::spawn_blocking(move || write_backup_file(&output_for_write, &bundle))
        .await
        .map_err(|err| BackupError::Other(format!("Backup write task failed: {err}")))?
        .map_err(BackupError::Other)?;
    let summary = json!({
        "backup": output.to_string_lossy(),
        "bytes": bundle_len,
        "files": file_count,
    });
    Ok((summary, file_count))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_backup_urls_and_rejects_plaintext_remote() {
        assert_eq!(
            normalize_backup_http_base("wss://eawhub.example:10443/ws").unwrap(),
            ("https://eawhub.example:10443".to_owned(), false)
        );
        assert_eq!(
            normalize_backup_http_base("ws://127.0.0.1:3210/anything").unwrap(),
            ("http://127.0.0.1:3210".to_owned(), true)
        );
        assert!(normalize_backup_http_base("http://eawhub.example:3210").is_err());
        assert!(normalize_backup_http_base("ws://eawhub.example:3210").is_err());
        assert!(normalize_backup_http_base("ftp://127.0.0.1:21").is_err());
    }

    #[test]
    fn formats_json_and_plain_http_errors() {
        assert_eq!(
            format_http_error(
                reqwest::StatusCode::UNAUTHORIZED,
                br#"{"error":"Backup token required"}"#
            ),
            "401 Unauthorized: Backup token required"
        );
        assert_eq!(
            format_http_error(
                reqwest::StatusCode::SERVICE_UNAVAILABLE,
                b"Backup upstream unavailable"
            ),
            "503 Service Unavailable: Backup upstream unavailable"
        );
        let unauth = BackupError::from_http(
            reqwest::StatusCode::UNAUTHORIZED,
            br#"{"error":"invalid token"}"#,
        );
        assert_eq!(
            unauth,
            BackupError::Unauthorized("401 Unauthorized: invalid token".into())
        );
        assert_eq!(unauth.to_string(), "401 Unauthorized: invalid token");
        let srv_err = BackupError::from_http(reqwest::StatusCode::INTERNAL_SERVER_ERROR, b"boom");
        assert!(matches!(srv_err, BackupError::Http { status: 500, .. }));
    }

    #[test]
    fn validates_backup_content_type_and_gzip_integrity() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        assert!(validate_backup_content_type(Some("application/gzip")).is_ok());
        assert!(validate_backup_content_type(Some("application/octet-stream")).is_err());
        assert!(validate_backup_content_type(None).is_err());
        assert!(validate_backup_content_type(Some("text/html; charset=utf-8")).is_err());
        assert!(validate_backup_content_type(Some("application/json")).is_err());

        for invalid in [
            r#"{"schema":2,"files":[]}"#,
            r#"{"schema":1}"#,
            r#"{"schema":1,"files":["#,
            r#"{"schema":1,"files":[{}]}"#,
        ] {
            let mut writer = GzEncoder::new(Vec::new(), Compression::default());
            writer.write_all(invalid.as_bytes()).unwrap();
            assert!(validate_gzip_backup_payload(&writer.finish().unwrap()).is_err());
        }
        // Plain HTML with HTTP 200 must be rejected before encryption.
        assert!(validate_gzip_backup_payload(b"<html><body>Proxy error</body></html>").is_err());

        // Valid gzip with non-backup content must be rejected.
        let mut enc_html = GzEncoder::new(Vec::new(), Compression::default());
        enc_html.write_all(b"<html>not a backup</html>").unwrap();
        let gz_html = enc_html.finish().unwrap();
        assert!(validate_gzip_backup_payload(&gz_html).is_err());

        // Valid gzip EaW Hub backup manifest passes, truncated stream fails.
        let mut enc_ok = GzEncoder::new(Vec::new(), Compression::default());
        enc_ok
            .write_all(br#"{"schema":1,"version":"0.8.9-beta.6","files":[]}"#)
            .unwrap();
        let gz_ok = enc_ok.finish().unwrap();
        assert!(validate_gzip_backup_payload(&gz_ok).is_ok());
        assert!(validate_gzip_backup_payload(&gz_ok[..gz_ok.len() - 4]).is_err());
    }
}

fn clock_time(at: &str) -> bool {
    let b = at.as_bytes();
    b.len() == 8
        && b[2] == b':'
        && b[5] == b':'
        && [0, 1, 3, 4, 6, 7].iter().all(|&i| b[i].is_ascii_digit())
        && b[..2] <= b"23"[..]
        && b[3] < b'6'
        && b[6] < b'6'
}

fn scheduled_xml(
    exe: &str,
    server: &str,
    dest: &str,
    keep: u16,
    at: &str,
) -> Result<String, String> {
    if !clock_time(at) {
        return Err("Expected HH:MM:SS between 00:00:00 and 23:59:59".into());
    }
    if [exe, server, dest]
        .iter()
        .any(|s| s.contains('"') || s.chars().any(char::is_control))
    {
        return Err("Invalid scheduled task argument".into());
    }
    let escape = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let quoted = |s: &str| {
        format!(
            "\"{}{}\"",
            escape(s),
            "\\".repeat(s.len() - s.trim_end_matches('\\').len())
        )
    };
    let today = eaw_win::desktop::local_date();
    let exe = escape(exe);
    let server = quoted(server);
    let dest = quoted(dest);
    Ok(format!(
        r#"<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
<Triggers><CalendarTrigger><StartBoundary>{today}T{at}</StartBoundary><ScheduleByDay><DaysInterval>1</DaysInterval></ScheduleByDay></CalendarTrigger></Triggers>
<Principals><Principal id="User"><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
<Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries><StartWhenAvailable>true</StartWhenAvailable><ExecutionTimeLimit>PT30M</ExecutionTimeLimit></Settings>
<Actions Context="User"><Exec><Command>{exe}</Command><Arguments>backup-run --server {server} --destination {dest} --keep {keep}</Arguments></Exec></Actions>
</Task>"#
    ))
}

fn server_backup_tag(normalized_base: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(normalized_base.as_bytes());
    hex::encode(&digest[..4])
}

fn server_backup_prefix(normalized_base: &str) -> String {
    format!("eaw-hub-{}-", server_backup_tag(normalized_base))
}

fn empty_server_backup_prefix(normalized_base: &str) -> String {
    format!("eaw-hub-empty-{}-", server_backup_tag(normalized_base))
}

fn rotate(dir: &Path, new: &Path, prefix: &str, keep: usize) -> std::io::Result<usize> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if entry.path() != new
            && name.starts_with(prefix)
            && name.ends_with(".eawhub.enc")
            && entry.file_type()?.is_file()
        {
            files.push((entry.metadata()?.modified()?, entry.path()));
        }
    }
    files.sort_unstable_by(|a, b| b.cmp(a));
    for (_, path) in files.iter().skip(keep - 1) {
        fs::remove_file(path)?;
    }
    Ok((files.len() + 1).min(keep))
}

/// Owns a Win32 named mutex on a dedicated blocking thread so it can be held safely
/// across `.await` points (`Send`) while guaranteeing `ReleaseMutex` runs on the exact
/// OS thread that acquired it.
struct AsyncNamedMutexGuard {
    release_tx: Option<tokio::sync::oneshot::Sender<()>>,
    holder: Option<tokio::task::JoinHandle<()>>,
}

impl AsyncNamedMutexGuard {
    async fn acquire(name: &'static str) -> Result<Option<Self>, BackupError> {
        let (acquired_tx, acquired_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let holder =
            tokio::task::spawn_blocking(move || {
                match eaw_win::desktop::MutexGuard::acquire(name) {
                    Ok(Some(_guard)) => {
                        let _ = acquired_tx.send(Ok(true));
                        let _ = release_rx.blocking_recv();
                    }
                    Ok(None) => {
                        let _ = acquired_tx.send(Ok(false));
                    }
                    Err(err) => {
                        let _ = acquired_tx.send(Err(err.to_string()));
                    }
                }
            });
        match acquired_rx.await {
            Ok(Ok(true)) => Ok(Some(Self {
                release_tx: Some(release_tx),
                holder: Some(holder),
            })),
            Ok(Ok(false)) => {
                let _ = holder.await;
                Ok(None)
            }
            Ok(Err(err)) => {
                let _ = holder.await;
                Err(BackupError::Other(err))
            }
            Err(_) => Err(BackupError::Other("Backup lock task aborted".into())),
        }
    }

    async fn release(mut self) {
        if let Some(tx) = self.release_tx.take() {
            let _ = tx.send(());
        }
        if let Some(holder) = self.holder.take() {
            let _ = holder.await;
        }
    }
}

impl Drop for AsyncNamedMutexGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.release_tx.take() {
            let _ = tx.send(());
        }
    }
}

pub(crate) async fn run_managed_backup(
    request: ManagedBackupRequest,
) -> Result<serde_json::Value, BackupError> {
    use eaw_win::credentials;
    let (normalized_base, _) =
        normalize_backup_http_base(&request.server).map_err(BackupError::InvalidArgument)?;
    let default_target = credentials::target(&request.server, "BackupToken")
        .map_err(|err| BackupError::InvalidArgument(err.to_string()))?;
    let dest = match request
        .destination
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(path) => std::path::absolute(path)
            .map_err(|err| BackupError::InvalidArgument(err.to_string()))?,
        None => eaw_win::documents_dir()
            .map_err(|err| BackupError::Other(err.to_string()))?
            .join("EaW Hub Backups"),
    };
    if !(1..=365).contains(&request.keep) {
        return Err(BackupError::InvalidArgument(
            "Expected --keep 1..365".into(),
        ));
    }
    let read_secret = |target: &str| -> Result<Zeroizing<String>, BackupError> {
        let entry = credentials::read(target)
            .map_err(|err| BackupError::Other(err.to_string()))?
            .filter(|c| !c.secret.is_empty())
            .ok_or_else(|| BackupError::InvalidArgument(format!("No credential for {target}")))?;
        Ok(entry.secret)
    };
    let token = read_secret(
        request
            .credential_target
            .as_deref()
            .unwrap_or(default_target.as_str()),
    )?;
    let passphrase = read_secret(
        request
            .passphrase_target
            .as_deref()
            .unwrap_or("EaWLocalisationHub.BackupPassphrase"),
    )?;
    if passphrase.encode_utf16().count() < 12 {
        return Err(BackupError::InvalidArgument(
            "Backup passphrase must contain at least 12 characters".into(),
        ));
    }
    let prefix = server_backup_prefix(&normalized_base);
    let empty_prefix = empty_server_backup_prefix(&normalized_base);
    let stamp = format_utc_iso(SystemTime::now()).replace(':', "-");
    let unique = uuid::Uuid::new_v4().simple().to_string();
    let output = dest.join(format!("{prefix}{stamp}-{unique}.eawhub.enc"));
    let empty_output = dest.join(format!("{empty_prefix}{stamp}-{unique}.eawhub.enc"));
    let options = BackupOptions {
        server: request.server,
        token,
        passphrase,
        output: Some(output.clone()),
        empty_output: Some(empty_output),
        unencrypted: false,
        token_file: None,
        passphrase_file: None,
    };
    let guard = AsyncNamedMutexGuard::acquire(r"Local\EaWHubBackupRun")
        .await?
        .ok_or(BackupError::AlreadyRunning)?;
    let outcome = async {
        let (mut result, file_count) = execute(options).await?;
        if file_count == 0 {
            result["rotationSkippedEmpty"] = true.into();
        } else {
            let dest_for_rotate = dest.clone();
            let output_for_rotate = output.clone();
            let prefix_for_rotate = prefix.clone();
            let keep = request.keep as usize;
            let retained = tokio::task::spawn_blocking(move || {
                rotate(
                    &dest_for_rotate,
                    &output_for_rotate,
                    &prefix_for_rotate,
                    keep,
                )
            })
            .await
            .map_err(|err| BackupError::Other(format!("Backup rotation task failed: {err}")))?
            .map_err(|err| BackupError::Other(err.to_string()))?;
            result["retained"] = retained.into();
        }
        Ok(result)
    }
    .await;
    guard.release().await;
    outcome
}

pub async fn managed(args: &[String], schedule: bool) -> crate::desktop_commands::Result<()> {
    use eaw_win::credentials;
    let mut allowed = vec!["--server", "--destination", "--keep"];
    allowed.extend(if schedule {
        ["--at", "--task-name"]
    } else {
        ["--credential-target", "--passphrase-target"]
    });
    let flags = crate::desktop_commands::options(args, &allowed)?;
    let server = *flags.get("--server").ok_or("Missing --server")?;
    let keep = flags.get("--keep").unwrap_or(&"14").parse::<u16>()?;
    if !(1..=365).contains(&keep) {
        return Err("Expected --keep 1..365".into());
    }
    if schedule {
        let _ = normalize_backup_http_base(server)?;
        let default = credentials::target(server, "BackupToken")?;
        let dest = match flags.get("--destination") {
            Some(s) => std::path::absolute(s)?,
            None => eaw_win::documents_dir()?.join("EaW Hub Backups"),
        };
        let secret = |target: &str| -> crate::desktop_commands::Result<_> {
            Ok(credentials::read(target)?
                .filter(|c| !c.secret.is_empty())
                .ok_or(format!("No credential for {target}"))?
                .secret)
        };
        let _token = secret(&default)?;
        let passphrase = secret("EaWLocalisationHub.BackupPassphrase")?;
        if passphrase.encode_utf16().count() < 12 {
            return Err("Backup passphrase must contain at least 12 characters".into());
        }
        let name = *flags
            .get("--task-name")
            .unwrap_or(&"EaW Localisation Hub Backup");
        if name.trim().is_empty() || name.contains(['\\', '/', '"', '\r', '\n']) {
            return Err("Invalid task name".into());
        }
        let exe = std::env::current_exe()?;
        let xml = scheduled_xml(
            exe.to_str().ok_or("Invalid executable path")?,
            server,
            dest.to_str().ok_or("Invalid destination")?,
            keep,
            flags.get("--at").unwrap_or(&"03:00:00"),
        )?;
        eaw_win::desktop::register_interactive_task(name, &xml)?;
        println!("Scheduled {name}");
        return Ok(());
    }
    eaw_win::desktop::detach_private_console();
    let result = run_managed_backup(ManagedBackupRequest {
        server: server.to_owned(),
        destination: flags.get("--destination").map(|s| (*s).to_owned()),
        keep,
        credential_target: flags.get("--credential-target").map(|s| (*s).to_owned()),
        passphrase_target: flags.get("--passphrase-target").map(|s| (*s).to_owned()),
    })
    .await?;
    println!("{result}");
    Ok(())
}

#[cfg(test)]
mod managed_tests {
    use super::*;
    #[test]
    fn scheduler_quotes_and_validates() {
        for t in ["00:00:00", "23:59:59"] {
            assert!(clock_time(t))
        }
        for t in ["24:00:00", "23:60:00", "23:59:60", "3:00:00", "🚀:11:33"] {
            assert!(!clock_time(t))
        }
        let xml = scheduled_xml(
            "a & b.exe",
            "wss://example.test",
            r"C:\a & b\",
            1,
            "03:00:00",
        )
        .unwrap();
        assert!(xml.contains(r#""C:\a &amp; b\\""#));
        assert!(
            xml.contains("backup-run")
                && xml.contains("InteractiveToken")
                && xml.contains("LeastPrivilege")
        );
        assert!(scheduled_xml("a", "b", "a\"\r", 1, "03:00:00").is_err());
    }
    #[test]
    #[ignore = "requires local Windows Task Scheduler service; parses XML without registration"]
    fn native_scheduler_accepts_xml() {
        let xml = scheduled_xml(
            r"C:\EaW Hub\eaw-agent.exe",
            "https://example.test",
            r"C:\A & B",
            14,
            "03:00:00",
        )
        .unwrap();
        eaw_win::desktop::validate_task_xml(&xml).unwrap();
    }
    #[test]
    fn rotation_isolates_servers_preserves_legacy_and_skips_deletion_on_empty_manifest() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        // Duplicate paths in a backup manifest must be rejected.
        let mut enc_dup = GzEncoder::new(Vec::new(), Compression::default());
        enc_dup
            .write_all(
                br#"{"schema":1,"files":[{"path":"auth.json","dataBase64":"e30="},{"path":"auth.json","dataBase64":"e30="}]}"#,
            )
            .unwrap();
        assert!(validate_gzip_backup_payload(&enc_dup.finish().unwrap()).is_err());

        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let prefix_a = server_backup_prefix("https://server-a.example");
        let empty_prefix_a = empty_server_backup_prefix("https://server-a.example");
        let prefix_b = server_backup_prefix("https://server-b.example");
        assert_ne!(prefix_a, prefix_b);
        assert!(!empty_prefix_a.starts_with(&prefix_a));

        let a1 = dir.join(format!("{prefix_a}2026-01-01.eawhub.enc"));
        let empty_b = dir.join(format!("{empty_prefix_a}2026-01-02.eawhub.enc"));
        let a2 = dir.join(format!("{prefix_a}2026-01-03.eawhub.enc"));
        let only_b = dir.join(format!("{prefix_b}2026-01-01.eawhub.enc"));
        let legacy = dir.join("eaw-hub-2025-12-31T00-00-00.000Z.eawhub.enc");
        let unrelated = dir.join("keep.txt");
        for path in [&a1, &empty_b, &a2, &only_b, &legacy, &unrelated] {
            fs::write(path, "data").unwrap();
        }

        // With keep=2, an empty backup saved under empty_prefix_a must NOT displace a1 when a2 arrives.
        assert_eq!(rotate(&dir, &a2, &prefix_a, 2).unwrap(), 2);
        assert!(a1.exists() && a2.exists() && empty_b.exists());

        // With keep=1, only server A's older meaningful backup a1 is removed; empty_b, server B, legacy and unrelated remain.
        assert_eq!(rotate(&dir, &a2, &prefix_a, 1).unwrap(), 1);
        assert!(a2.exists());
        assert!(!a1.exists());
        assert!(empty_b.exists());
        assert!(only_b.exists());
        assert!(legacy.exists());
        assert!(unrelated.exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
