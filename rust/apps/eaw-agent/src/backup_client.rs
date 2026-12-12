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
    _files: (),
}

fn validate_files<'de, D: serde::Deserializer<'de>>(input: D) -> Result<(), D::Error> {
    use base64::Engine;
    use serde::de::{Error, SeqAccess, Visitor};

    #[derive(serde::Deserialize)]
    struct Entry {
        path: String,
        #[serde(rename = "dataBase64")]
        data: String,
    }

    struct Files;
    impl<'de> Visitor<'de> for Files {
        type Value = ();

        fn expecting(&self, fmt: &mut std::fmt::Formatter) -> std::fmt::Result {
            fmt.write_str("an array of backup files")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut files: A) -> Result<(), A::Error> {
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
            }
            Ok(())
        }
    }
    input.deserialize_seq(Files)
}

pub fn validate_gzip_backup_payload(compressed: &[u8]) -> Result<(), String> {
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
    Ok(())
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
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Could not finalize backup file: {err}"));
    }
    Ok(())
}

pub async fn run_backup_command(argv: &[String]) -> Result<(), String> {
    let options = parse_backup_args(argv)?;
    if options.token.is_empty() {
        return Err("Set EAW_HUB_ADMIN_TOKEN or pass --token-file PATH".into());
    }
    if !options.unencrypted && options.passphrase.is_empty() {
        return Err(
            "Set EAW_HUB_BACKUP_PASSPHRASE, use --passphrase-file, or explicitly pass --unencrypted"
                .into(),
        );
    }
    if !options.unencrypted && options.passphrase.encode_utf16().count() < 12 {
        return Err("Backup passphrase must contain at least 12 characters".into());
    }

    let (base, loopback) = normalize_backup_http_base(&options.server)?;
    let url = format!("{base}/api/admin/backup");
    let mut builder = reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(BACKUP_TIMEOUT);
    if loopback {
        builder = builder.no_proxy();
    }
    let client = builder
        .build()
        .map_err(|err| format!("Could not initialize HTTP client: {err}"))?;

    let response = client
        .get(&url)
        .bearer_auth(options.token.as_str())
        .send()
        .await
        .map_err(|err| format!("Backup download failed: {err}"))?;

    let status = response.status();
    if status != StatusCode::OK {
        let err_body = read_bounded(response, MAX_ERROR_BODY_BYTES)
            .await
            .unwrap_or_default();
        return Err(format_http_error(status, &err_body));
    }

    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    validate_backup_content_type(content_type.as_deref())?;

    let downloaded = read_bounded(response, MAX_BACKUP_BYTES).await?;
    let passphrase = options.passphrase.clone();
    let unencrypted = options.unencrypted;
    let bundle = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
        validate_gzip_backup_payload(&downloaded)?;
        if unencrypted {
            Ok(downloaded)
        } else {
            encrypt_backup(&downloaded, passphrase.as_str())
        }
    })
    .await
    .map_err(|err| format!("Backup processing task failed: {err}"))??;

    let output = match options.output {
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
    };

    write_backup_file(&output, &bundle)?;
    let summary = json!({
        "backup": output.to_string_lossy(),
        "bytes": bundle.len(),
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&summary).unwrap_or_else(|_| summary.to_string())
    );
    Ok(())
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
