//! Deployment request validation, shell quoting, payload packaging, and remote scripts
//! (`apps/deployer/src/deployment-core.mjs`).

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use flate2::Compression;
use flate2::write::GzEncoder;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use tar::{Builder, Header};
use uuid::Uuid;
use zeroize::Zeroizing;

pub const RUNTIME_SECURITY_BASELINE: &str = "2026-10-21";
pub const REMOTE_UPLOAD_DIR: &str = "/tmp/eaw-hub-deploy-uploads";

pub const LOCAL_DEPLOY_FILES: [&str; 5] = [
    ".env",
    "docker-compose.override.yml",
    "docker-compose.override.yaml",
    "compose.override.yml",
    "compose.override.yaml",
];

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawDeploymentRequest {
    pub host: Option<String>,
    pub port: Option<serde_json::Value>,
    pub username: Option<String>,
    pub remote_root: Option<String>,
    pub password: Option<String>,
    pub private_key_path: Option<String>,
    pub private_key_passphrase: Option<String>,
    pub host_fingerprint: Option<String>,
    #[serde(default)]
    pub accept_new_host_key: bool,
    #[serde(default)]
    pub prefer_offline: bool,
    pub process_id: Option<serde_json::Value>,
    pub signal: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DeploymentRequest {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub remote_root: String,
    pub password: Option<Zeroizing<String>>,
    pub private_key_path: Option<PathBuf>,
    pub private_key_passphrase: Option<Zeroizing<String>>,
    pub host_fingerprint: Option<String>,
    pub accept_new_host_key: bool,
    pub prefer_offline: bool,
    pub process_id: Option<u32>,
    pub signal: Option<String>,
}

fn is_safe_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-')
}

fn is_safe_remote_path_char(ch: char) -> bool {
    is_safe_ident_char(ch) || ch == '/'
}

fn is_safe_release_id(value: &str) -> bool {
    !value.is_empty() && value.chars().all(is_safe_ident_char)
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn parse_port(raw: Option<&serde_json::Value>) -> Result<u16, String> {
    let Some(val) = raw else {
        return Ok(22);
    };
    let n = match val {
        serde_json::Value::Number(num) => num.as_i64(),
        serde_json::Value::String(s) if !s.trim().is_empty() => s.trim().parse::<i64>().ok(),
        serde_json::Value::Null => return Ok(22),
        _ => None,
    };
    match n {
        Some(p) if (1..=65535).contains(&p) => Ok(p as u16),
        _ => Err("SSH-порт должен быть числом от 1 до 65535.".into()),
    }
}

fn parse_process_id(raw: Option<&serde_json::Value>) -> Option<u32> {
    let val = raw?;
    let n = match val {
        serde_json::Value::Number(num) => num.as_i64(),
        serde_json::Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }?;
    u32::try_from(n).ok()
}

pub fn canonicalize_remote_root(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('/') || !trimmed.chars().all(is_safe_remote_path_char) {
        return Err(
            "Удалённый каталог должен быть безопасным абсолютным путём, но не корнем файловой системы."
                .into(),
        );
    }
    let mut segments = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(
                "Удалённый каталог должен быть безопасным абсолютным путём, но не корнем файловой системы."
                    .into(),
            );
        }
        segments.push(seg);
    }
    if segments.is_empty() {
        return Err(
            "Удалённый каталог должен быть безопасным абсолютным путём, но не корнем файловой системы."
                .into(),
        );
    }
    Ok(format!("/{}", segments.join("/")))
}

pub fn validate_deployment_request(raw: RawDeploymentRequest) -> Result<DeploymentRequest, String> {
    let host = raw.host.unwrap_or_default().trim().to_owned();
    if host.is_empty()
        || host
            .chars()
            .any(|c| c.is_whitespace() || c == '/' || c == '\\' || c.is_control())
    {
        return Err("Укажите корректный адрес VPS.".into());
    }

    let username = raw.username.unwrap_or_default().trim().to_owned();
    if username.is_empty() || !username.chars().all(is_safe_ident_char) {
        return Err("Укажите корректного SSH-пользователя.".into());
    }

    let port = parse_port(raw.port.as_ref())?;

    let remote_root = canonicalize_remote_root(&raw.remote_root.unwrap_or_default())?;

    let password = raw.password.filter(|s| !s.is_empty()).map(Zeroizing::new);
    let private_key_path = raw
        .private_key_path
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    if password.is_none() && private_key_path.is_none() {
        return Err("Укажите пароль или SSH-ключ.".into());
    }

    let private_key_passphrase = raw
        .private_key_passphrase
        .filter(|s| !s.is_empty())
        .map(Zeroizing::new);
    let host_fingerprint = raw
        .host_fingerprint
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    Ok(DeploymentRequest {
        host,
        port,
        username,
        remote_root,
        password,
        private_key_path,
        private_key_passphrase,
        host_fingerprint,
        accept_new_host_key: raw.accept_new_host_key,
        prefer_offline: raw.prefer_offline,
        process_id: parse_process_id(raw.process_id.as_ref()),
        signal: raw.signal,
    })
}

pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r#"'"'"'"#))
}

pub fn fingerprint_sha256(raw_key: &[u8]) -> String {
    let digest = Sha256::digest(raw_key);
    format!("SHA256:{}", STANDARD_NO_PAD.encode(digest))
}

fn utc_components(time: SystemTime) -> (i64, u64, u64, u64, u64, u64) {
    let total_secs = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = (total_secs / 86_400) as i64;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    (year, month, day, hour, minute, second)
}

fn format_iso_utc(time: SystemTime) -> String {
    let (year, month, day, hour, minute, second) = utc_components(time);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

pub fn deployment_id(version: &str, now: SystemTime) -> Result<String, String> {
    let (year, month, day, hour, minute, second) = utc_components(now);
    let stamp = format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z");
    let nonce = &Uuid::new_v4().simple().to_string()[..8];
    let result = format!("{version}-{stamp}-{nonce}");
    if !is_safe_release_id(&result) {
        return Err("Не удалось сформировать безопасный идентификатор выпуска.".into());
    }
    Ok(result)
}

pub fn remote_inspection_command(remote_root: &str) -> String {
    let canonical =
        canonicalize_remote_root(remote_root).unwrap_or_else(|_| remote_root.to_owned());
    let root = shell_quote(&canonical);
    [
        "set -eu".to_owned(),
        "command -v docker >/dev/null 2>&1".to_owned(),
        "docker compose version >/dev/null 2>&1".to_owned(),
        format!(
            "if [ -f {root}/VERSION ]; then cat {root}/VERSION; else printf '%s\\n' '<not-installed>'; fi"
        ),
    ]
    .join("\n")
}

pub struct RemoteDeploymentParams<'a> {
    pub remote_root: &'a str,
    pub upload_path: &'a str,
    pub release_id: &'a str,
    pub expected_digest: &'a str,
    pub expected_version: &'a str,
    pub expected_protocol: u32,
    pub prefer_offline: bool,
}

pub fn remote_deployment_command(params: &RemoteDeploymentParams<'_>) -> Result<String, String> {
    if !is_safe_release_id(params.release_id) {
        return Err("Unsafe release id.".into());
    }
    if !is_sha256_hex(params.expected_digest) {
        return Err("Unsafe deployment digest.".into());
    }
    if params.expected_version.is_empty() || !is_safe_release_id(params.expected_version) {
        return Err("Unsafe expected version.".into());
    }
    let canonical_root = canonicalize_remote_root(params.remote_root)?;
    let root = shell_quote(&canonical_root);
    let release_id = shell_quote(params.release_id);
    let upload = shell_quote(params.upload_path);
    let upload_dir = shell_quote(REMOTE_UPLOAD_DIR);
    let rollback_image = shell_quote(&format!("eaw-hub-rollback:{}", params.release_id));
    let expected_version = shell_quote(params.expected_version);
    let expected_protocol = shell_quote(&params.expected_protocol.to_string());
    let preserve_files = LOCAL_DEPLOY_FILES
        .iter()
        .map(|name| format!("! -name {}", shell_quote(name)))
        .collect::<Vec<_>>()
        .join(" ");
    let clean_deploy = format!(
        r#"find "$ROOT/deploy" -mindepth 1 -maxdepth 1 {preserve_files} ! -name backups ! -name rollbacks -exec rm -rf -- {{}} + 2>/dev/null || true"#
    );
    let quoted_local_files = LOCAL_DEPLOY_FILES
        .iter()
        .map(|name| shell_quote(name))
        .collect::<Vec<_>>()
        .join(" ");

    let lines = vec![
        "set -eu".to_owned(),
        format!("RAW_ROOT={root}"),
        format!("RELEASE_ID={release_id}"),
        format!("UPLOAD={upload}"),
        format!("UPLOAD_DIR={upload_dir}"),
        format!("ROLLBACK_IMAGE={rollback_image}"),
        // Ensure the uploaded archive is removed even if physical ROOT resolution fails
        // before the full `on_exit` trap is installed below.
        r#"trap 'rm -f -- "$UPLOAD"' EXIT"#.to_owned(),
        r#"mkdir -p -- "$(dirname "$RAW_ROOT")""#.to_owned(),
        // Resolve physical target path on the VPS before computing lock/staging/rollback paths
        // so symlink aliases (e.g. /srv/current -> /srv/eaw) share a single deployment lock.
        r#"if [ -d "$RAW_ROOT" ]; then ROOT=$(cd -P -- "$RAW_ROOT" && pwd -P); else PARENT_PHYS=$(cd -P -- "$(dirname "$RAW_ROOT")" && pwd -P); ROOT="${PARENT_PHYS%/}/$(basename "$RAW_ROOT")"; fi"#.to_owned(),
        r#"case "$ROOT" in ''|'/') echo "Refusing unsafe physical deployment root: $ROOT" >&2; exit 23 ;; esac"#.to_owned(),
        r#"STAGE="${ROOT}.stage-${RELEASE_ID}""#.to_owned(),
        r#"ROLLBACK_DIR="${ROOT}.rollbacks""#.to_owned(),
        r#"ROLLBACK="${ROLLBACK_DIR}/${RELEASE_ID}.tar.gz""#.to_owned(),
        r#"LOCK_FILE="${ROOT}.deploy.lock""#.to_owned(),
        r#"LOCK_DIR="${ROOT}.deploy.lockdir""#.to_owned(),
        "LOCK_HELD=0".to_owned(),
        "LOCK_DIR_HELD=0".to_owned(),
        r#"HEALTH_JSON="${STAGE}.health.json""#.to_owned(),
        format!("EXPECTED_VERSION={expected_version}"),
        format!("EXPECTED_PROTOCOL={expected_protocol}"),
        "PREVIOUS_IMAGE=''".to_owned(),
        "RESTORE_IMAGE=''".to_owned(),
        "ROLLBACK_IMAGE_TAGGED=0".to_owned(),
        "DEPLOY_STARTED=0".to_owned(),
        "DEPLOY_SUCCEEDED=0".to_owned(),
        r#"check_health_json() { awk -v want_ver="$1" -v want_proto="$2" '{ buf = buf $0 "\n" } END { n = length(buf); i = 1; ok = 0; ver_ok = 0; proto_ok = 0; ok_seen = 0; ver_seen = 0; proto_seen = 0; closed = 0; while (i <= n && substr(buf, i, 1) ~ /[ \t\r\n]/) i++; if (substr(buf, i, 1) != "{") exit 1; i++; expect_next = 0; while (i <= n) { while (i <= n && substr(buf, i, 1) ~ /[ \t\r\n]/) i++; if (i > n) exit 1; c = substr(buf, i, 1); if (c == "}") { closed = 1; i++; break } if (expect_next) { if (c != ",") exit 1; i++; while (i <= n && substr(buf, i, 1) ~ /[ \t\r\n]/) i++; c = substr(buf, i, 1) } if (c != "\"") exit 1; i++; key = ""; key_closed = 0; while (i <= n) { c = substr(buf, i, 1); i++; if (c == "\\") { if (i > n) exit 1; key = key substr(buf, i, 1); i++; continue } if (c == "\"") { key_closed = 1; break } key = key c } if (!key_closed) exit 1; while (i <= n && substr(buf, i, 1) ~ /[ \t\r\n]/) i++; if (substr(buf, i, 1) != ":") exit 1; i++; while (i <= n && substr(buf, i, 1) ~ /[ \t\r\n]/) i++; if (i > n) exit 1; c = substr(buf, i, 1); if (c == "\"") { i++; val = ""; val_closed = 0; while (i <= n) { c = substr(buf, i, 1); i++; if (c == "\\") { if (i > n) exit 1; val = val substr(buf, i, 1); i++; continue } if (c == "\"") { val_closed = 1; break } val = val c } if (!val_closed) exit 1; if (key == "version") { if (ver_seen) exit 1; ver_seen = 1; if (val == want_ver) ver_ok = 1 } else if (key == "ok") { if (ok_seen) exit 1; ok_seen = 1 } else if (key == "protocol") { if (proto_seen) exit 1; proto_seen = 1 } } else if (c == "{" || c == "[") { depth = 0; instr = 0; while (i <= n) { c = substr(buf, i, 1); i++; if (instr) { if (c == "\\") { if (i > n) exit 1; i++; continue } if (c == "\"") instr = 0 } else { if (c == "\"") instr = 1; else if (c == "{" || c == "[") depth++; else if (c == "}" || c == "]") { depth--; if (depth == 0) break } } } if (depth != 0 || instr != 0) exit 1; if (key == "ok") { if (ok_seen) exit 1; ok_seen = 1 } else if (key == "version") { if (ver_seen) exit 1; ver_seen = 1 } else if (key == "protocol") { if (proto_seen) exit 1; proto_seen = 1 } } else { val = ""; while (i <= n && substr(buf, i, 1) !~ /[,}\t\r\n ]/) { val = val substr(buf, i, 1); i++ } if (val == "") exit 1; if (key == "ok") { if (ok_seen) exit 1; ok_seen = 1; if (val == "true") ok = 1 } else if (key == "protocol") { if (proto_seen) exit 1; proto_seen = 1; if (val == want_proto) proto_ok = 1 } else if (key == "version") { if (ver_seen) exit 1; ver_seen = 1 } } expect_next = 1 } if (!closed) exit 1; while (i <= n && substr(buf, i, 1) ~ /[ \t\r\n]/) i++; if (i <= n) exit 1; exit (ok && ver_ok && proto_ok) ? 0 : 1 }' "$3"; }"#.to_owned(),
        r#"cleanup() { rm -rf -- "$STAGE" "${STAGE}.rollback"; rm -f -- "$UPLOAD" "$HEALTH_JSON"; if [ "$ROLLBACK_IMAGE_TAGGED" = 1 ]; then docker image rm "$ROLLBACK_IMAGE" >/dev/null 2>&1 || true; fi; if [ "$LOCK_HELD" = 1 ] && [ -d "$UPLOAD_DIR" ]; then find "$UPLOAD_DIR" -maxdepth 1 -type f -name 'eaw-hub-*.tar.gz' -mmin +60 -delete 2>/dev/null || true; fi; if [ "$LOCK_DIR_HELD" = 1 ]; then rmdir "$LOCK_DIR" 2>/dev/null || true; fi; }"#.to_owned(),
        "rollback() {".to_owned(),
        r#"  echo "Deployment failed; restoring previous release." >&2"#.to_owned(),
        r#"  if [ -f "$ROLLBACK" ]; then"#.to_owned(),
        r#"    ROLLBACK_STAGE="${STAGE}.rollback""#.to_owned(),
        r#"    rm -rf -- "$ROLLBACK_STAGE" && mkdir -p -- "$ROLLBACK_STAGE" || return 1"#.to_owned(),
        r#"    tar -xzf "$ROLLBACK" -C "$ROLLBACK_STAGE" || return 1"#.to_owned(),
        r#"    for dir in apps packages deploy; do test -d "$ROLLBACK_STAGE/$dir" || return 1; done"#.to_owned(),
        r#"    for file in Dockerfile package.json package-lock.json VERSION deploy/docker-compose.yml; do test -f "$ROLLBACK_STAGE/$file" || return 1; done"#.to_owned(),
        r#"    rm -rf -- "$ROOT/apps" "$ROOT/packages" || return 1"#.to_owned(),
        r#"    rm -f -- "$ROOT/Dockerfile" "$ROOT/package.json" "$ROOT/package-lock.json" "$ROOT/VERSION" || return 1"#.to_owned(),
        r#"    cp -a "$ROLLBACK_STAGE/apps" "$ROLLBACK_STAGE/packages" "$ROOT/" || return 1"#.to_owned(),
        r#"    cp "$ROLLBACK_STAGE/Dockerfile" "$ROLLBACK_STAGE/package.json" "$ROLLBACK_STAGE/package-lock.json" "$ROLLBACK_STAGE/VERSION" "$ROOT/" || return 1"#.to_owned(),
        r#"    if [ -d "$ROLLBACK_STAGE/scripts" ]; then mkdir -p "$ROOT/scripts" && cp -a "$ROLLBACK_STAGE/scripts/." "$ROOT/scripts/" || return 1; fi"#.to_owned(),
        format!("    {clean_deploy}"),
        r#"    cp -a "$ROLLBACK_STAGE/deploy/." "$ROOT/deploy/" || return 1"#.to_owned(),
        r#"    if [ "$ROLLBACK_IMAGE_TAGGED" = 1 ]; then docker tag "$ROLLBACK_IMAGE" "$RESTORE_IMAGE" || return 1; fi"#.to_owned(),
        r#"    (cd "$ROOT/deploy" && docker compose up -d --no-build server) || return 1"#.to_owned(),
        "  fi".to_owned(),
        "}".to_owned(),
        "on_exit() {".to_owned(),
        "  EXIT_CODE=$?; trap - EXIT INT TERM HUP".to_owned(),
        r#"  if [ "$DEPLOY_STARTED" = 1 ] && [ "$DEPLOY_SUCCEEDED" != 1 ]; then"#.to_owned(),
        r#"    if ! rollback; then echo "Rollback failed. Check $ROLLBACK and $ROLLBACK_IMAGE before retrying." >&2; ROLLBACK_IMAGE_TAGGED=0; EXIT_CODE=32; fi"#.to_owned(),
        "  fi".to_owned(),
        "  cleanup; exit \"$EXIT_CODE\"".to_owned(),
        "}".to_owned(),
        "trap on_exit EXIT".to_owned(),
        "trap 'exit 129' HUP".to_owned(),
        "trap 'exit 130' INT".to_owned(),
        "trap 'exit 143' TERM".to_owned(),
        r#"if command -v flock >/dev/null 2>&1; then exec 9>"$LOCK_FILE"; flock -n 9 || { echo "Another deployment is already running for $ROOT" >&2; exit 22; }; LOCK_HELD=1; else mkdir "$LOCK_DIR" 2>/dev/null || { echo "Another deployment is already running for $ROOT" >&2; exit 22; }; LOCK_DIR_HELD=1; LOCK_HELD=1; fi"#.to_owned(),
        r#"command -v docker >/dev/null 2>&1 || { echo "Docker is not installed" >&2; exit 20; }"#.to_owned(),
        r#"docker compose version >/dev/null 2>&1 || { echo "Docker Compose v2 is not installed" >&2; exit 21; }"#.to_owned(),
        format!(
            r#"printf '%s  %s\n' {} "$UPLOAD" | sha256sum -c -"#,
            shell_quote(params.expected_digest)
        ),
        r#"rm -rf -- "$STAGE""#.to_owned(),
        r#"mkdir -p -- "$STAGE" "$ROLLBACK_DIR""#.to_owned(),
        r#"tar -xzf "$UPLOAD" -C "$STAGE""#.to_owned(),
        r#"test -f "$STAGE/Dockerfile" && test -f "$STAGE/deploy/docker-compose.yml" && test -f "$STAGE/VERSION" || exit 28"#.to_owned(),
        r#"if [ -d "$ROOT" ]; then"#.to_owned(),
        r#"  if [ -f "$ROOT/deploy/docker-compose.yml" ]; then"#.to_owned(),
        r#"    PREVIOUS_IMAGE=$(cd "$ROOT/deploy" && docker compose images -q server)"#.to_owned(),
        r#"    RESTORE_IMAGE=$(cd "$ROOT/deploy" && docker compose config --images server)"#.to_owned(),
        r#"    if [ -z "$PREVIOUS_IMAGE" ] && docker image inspect "$RESTORE_IMAGE" >/dev/null 2>&1; then PREVIOUS_IMAGE=$RESTORE_IMAGE; fi"#.to_owned(),
        "  fi".to_owned(),
        r#"  if [ -n "$PREVIOUS_IMAGE" ]; then"#.to_owned(),
        r#"    test -n "$RESTORE_IMAGE" || exit 29"#.to_owned(),
        r#"    docker tag "$PREVIOUS_IMAGE" "$ROLLBACK_IMAGE" || exit 29"#.to_owned(),
        "    ROLLBACK_IMAGE_TAGGED=1".to_owned(),
        "  fi".to_owned(),
        r#"  tar -czf "$ROLLBACK" --exclude=deploy/backups --exclude=deploy/rollbacks -C "$ROOT" ."#.to_owned(),
        format!("  for config in {quoted_local_files}; do"),
        r#"    if [ -f "$ROOT/deploy/$config" ]; then cp -p "$ROOT/deploy/$config" "$STAGE/deploy/$config"; fi"#.to_owned(),
        "  done".to_owned(),
        "fi".to_owned(),
        r#"mkdir -p "$STAGE/deploy/backups""#.to_owned(),
        "DEPLOY_STARTED=1".to_owned(),
        r#"mkdir -p -- "$ROOT""#.to_owned(),
        r#"rm -rf -- "$ROOT/apps" "$ROOT/packages""#.to_owned(),
        r#"rm -f -- "$ROOT/Dockerfile" "$ROOT/package.json" "$ROOT/package-lock.json" "$ROOT/VERSION""#.to_owned(),
        r#"cp -a "$STAGE/apps" "$STAGE/packages" "$ROOT/""#.to_owned(),
        r#"cp "$STAGE/Dockerfile" "$STAGE/package.json" "$STAGE/package-lock.json" "$STAGE/VERSION" "$ROOT/""#.to_owned(),
        r#"mkdir -p "$ROOT/scripts""#.to_owned(),
        r#"cp -a "$STAGE/scripts/." "$ROOT/scripts/""#.to_owned(),
        r#"mkdir -p "$ROOT/deploy/backups""#.to_owned(),
        clean_deploy,
        r#"cp -a "$STAGE/deploy/." "$ROOT/deploy/""#.to_owned(),
        r#"cd "$ROOT/deploy""#.to_owned(),
        format!(
            "ONLINE_BUILD_OK={}",
            if params.prefer_offline { "0" } else { "pending" }
        ),
        r#"if [ "$ONLINE_BUILD_OK" = pending ] && timeout 300 docker compose build --pull server; then ONLINE_BUILD_OK=1; fi"#.to_owned(),
        r#"if [ "$ONLINE_BUILD_OK" != 1 ]; then"#.to_owned(),
        r#"  echo "Online build failed; trying the existing server image as an offline base." >&2"#.to_owned(),
        r#"  test -n "${PREVIOUS_IMAGE:-}" || exit 30"#.to_owned(),
        r#"  BASELINE=$(docker image inspect --format '{{ index .Config.Labels "org.eawhub.runtime-security" }}' "$PREVIOUS_IMAGE" 2>/dev/null || true)"#.to_owned(),
        format!(
            r#"  if [ "$BASELINE" != {} ]; then echo "Offline base lacks the required Node.js and CA security baseline; perform an online rebuild." >&2; exit 30; fi"#,
            shell_quote(RUNTIME_SECURITY_BASELINE)
        ),
        r#"  TARGET_IMAGE=$(docker compose config --images server)"#.to_owned(),
        r#"  docker build --build-arg "PREVIOUS_IMAGE=$PREVIOUS_IMAGE" -f Dockerfile.incremental -t "$TARGET_IMAGE" .. || exit 30"#.to_owned(),
        "fi".to_owned(),
        r#"docker compose up -d --no-build server || exit 30"#.to_owned(),
        r#"PUBLISHED_ADDR=$(docker compose port server 3210 2>/dev/null | head -n 1 || true)"#.to_owned(),
        r#"PUBLISHED_PORT=${PUBLISHED_ADDR##*:}"#.to_owned(),
        r#"if [ -z "$PUBLISHED_PORT" ] && [ -f "$ROOT/deploy/.env" ]; then PUBLISHED_PORT=$(sed -n 's/^[[:space:]]*HUB_PORT[[:space:]]*=[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$ROOT/deploy/.env" | head -n 1 || true); fi"#.to_owned(),
        r#"HEALTH_PORT=${PUBLISHED_PORT:-${HUB_PORT:-3210}}"#.to_owned(),
        r#"HEALTH_HOST=${PUBLISHED_ADDR%:*}"#.to_owned(),
        r#"case "$HEALTH_HOST" in ''|0.0.0.0) HEALTH_HOST=127.0.0.1 ;; '[::]'|'::') HEALTH_HOST='[::1]' ;; esac"#.to_owned(),
        r#"HEALTH_URL="http://${HEALTH_HOST}:${HEALTH_PORT}/health""#.to_owned(),
        "healthy=0".to_owned(),
        "attempt=0".to_owned(),
        r#"HEALTH_DEADLINE=$(( $(date +%s) + 90 ))"#.to_owned(),
        r#"while [ "$attempt" -lt 30 ]; do"#.to_owned(),
        r#"  REMAINING=$(( HEALTH_DEADLINE - $(date +%s) ))"#.to_owned(),
        r#"  if [ "$REMAINING" -le 0 ]; then break; fi"#.to_owned(),
        r#"  ATTEMPT_TIMEOUT=5; if [ "$REMAINING" -lt "$ATTEMPT_TIMEOUT" ]; then ATTEMPT_TIMEOUT=$REMAINING; fi"#.to_owned(),
        r#"  CONNECT_TIMEOUT=3; if [ "$ATTEMPT_TIMEOUT" -lt "$CONNECT_TIMEOUT" ]; then CONNECT_TIMEOUT=$ATTEMPT_TIMEOUT; fi"#.to_owned(),
        r#"  fetched=0"#.to_owned(),
        r#"  if command -v curl >/dev/null 2>&1 && curl -fsS --connect-timeout "$CONNECT_TIMEOUT" --max-time "$ATTEMPT_TIMEOUT" "$HEALTH_URL" >"$HEALTH_JSON" 2>/dev/null; then fetched=1; fi"#.to_owned(),
        r#"  if [ "$fetched" -ne 1 ] && command -v wget >/dev/null 2>&1; then REMAINING=$(( HEALTH_DEADLINE - $(date +%s) )); if [ "$REMAINING" -le 0 ]; then break; fi; WGET_TIMEOUT=5; if [ "$REMAINING" -lt "$WGET_TIMEOUT" ]; then WGET_TIMEOUT=$REMAINING; fi; if command -v timeout >/dev/null 2>&1; then if timeout "$WGET_TIMEOUT" wget -q --tries=1 --timeout="$WGET_TIMEOUT" -O "$HEALTH_JSON" "$HEALTH_URL" 2>/dev/null; then fetched=1; fi; else if wget -q --tries=1 --timeout="$WGET_TIMEOUT" -O "$HEALTH_JSON" "$HEALTH_URL" 2>/dev/null; then fetched=1; fi; fi; fi"#.to_owned(),
        r#"  if [ "$fetched" -eq 1 ] && check_health_json "$EXPECTED_VERSION" "$EXPECTED_PROTOCOL" "$HEALTH_JSON"; then healthy=1; break; fi"#.to_owned(),
        r#"  attempt=$((attempt + 1))"#.to_owned(),
        r#"  REMAINING=$(( HEALTH_DEADLINE - $(date +%s) ))"#.to_owned(),
        r#"  if [ "$REMAINING" -le 0 ]; then break; fi"#.to_owned(),
        r#"  SLEEP_SEC=2; if [ "$REMAINING" -lt "$SLEEP_SEC" ]; then SLEEP_SEC=$REMAINING; fi"#.to_owned(),
        r#"  sleep "$SLEEP_SEC""#.to_owned(),
        "done".to_owned(),
        r#"if [ "$healthy" -ne 1 ]; then docker compose logs --tail=80 server >&2 || true; exit 31; fi"#.to_owned(),
        "DEPLOY_SUCCEEDED=1".to_owned(),
        r#"cat "$HEALTH_JSON""#.to_owned(),
        r#"printf "\nDEPLOYED_VERSION="; cat "$ROOT/VERSION""#.to_owned(),
    ];
    Ok(lines.join("\n"))
}

pub struct ServerPayload {
    pub archive_path: PathBuf,
    pub digest: String,
    temp_root: PathBuf,
}

impl Drop for ServerPayload {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.temp_root);
    }
}

fn append_bytes_entry<W: Write>(
    builder: &mut Builder<W>,
    archive_rel: &str,
    bytes: &[u8],
    mode: u32,
) -> Result<(), String> {
    let mut header = Header::new_gnu();
    header.set_size(bytes.len() as u64);
    header.set_mode(mode);
    header.set_cksum();
    builder
        .append_data(&mut header, archive_rel, bytes)
        .map_err(|err| format!("Failed to add {archive_rel} to server archive: {err}"))
}

fn append_file_entry<W: Write>(
    builder: &mut Builder<W>,
    source: &Path,
    archive_rel: &str,
) -> Result<(), String> {
    let meta = fs::symlink_metadata(source)
        .map_err(|err| format!("Required deployment file is missing ({archive_rel}): {err}"))?;
    if !meta.is_file() {
        return Err(format!(
            "Deployment source is not a regular file: {archive_rel}"
        ));
    }
    let bytes = fs::read(source).map_err(|err| format!("Could not read {archive_rel}: {err}"))?;
    let mode = if archive_rel.ends_with(".sh") {
        0o755
    } else {
        0o644
    };
    append_bytes_entry(builder, archive_rel, &bytes, mode)
}

fn is_excluded_deploy_entry(rel_prefix: &str, file_name: &str, is_dir: bool) -> bool {
    let lower = file_name.to_ascii_lowercase();
    if is_dir && matches!(lower.as_str(), "backups" | "rollbacks") {
        return true;
    }
    if !is_dir {
        if LOCAL_DEPLOY_FILES.iter().any(|name| *name == lower) {
            return true;
        }
        if rel_prefix.starts_with("deploy") && (lower.ends_with(".log") || lower.ends_with(".tmp"))
        {
            return true;
        }
    }
    false
}

fn append_dir_recursive<W: Write>(
    builder: &mut Builder<W>,
    source_dir: &Path,
    archive_prefix: &str,
) -> Result<(), String> {
    let meta = fs::symlink_metadata(source_dir).map_err(|err| {
        format!("Required deployment directory is missing ({archive_prefix}): {err}")
    })?;
    if !meta.is_dir() {
        return Err(format!(
            "Expected directory for deployment source: {archive_prefix}"
        ));
    }

    let mut entries: Vec<_> = fs::read_dir(source_dir)
        .map_err(|err| format!("Could not read directory {archive_prefix}: {err}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| format!("Could not iterate directory {archive_prefix}: {err}"))?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let name_os = entry.file_name();
        let name = name_os
            .to_str()
            .ok_or_else(|| format!("Non-UTF-8 path inside {archive_prefix}"))?;
        let full_path = entry.path();
        let entry_meta = fs::symlink_metadata(&full_path)
            .map_err(|err| format!("Could not inspect {archive_prefix}/{name}: {err}"))?;
        if entry_meta.file_type().is_symlink() {
            continue;
        }
        let is_dir = entry_meta.is_dir();
        if is_excluded_deploy_entry(archive_prefix, name, is_dir) {
            continue;
        }
        let next_rel = format!("{archive_prefix}/{name}");
        if is_dir {
            append_dir_recursive(builder, &full_path, &next_rel)?;
        } else if entry_meta.is_file() {
            append_file_entry(builder, &full_path, &next_rel)?;
        }
    }
    Ok(())
}

pub fn create_server_payload(project_root: &Path, version: &str) -> Result<ServerPayload, String> {
    let temp_root =
        std::env::temp_dir().join(format!("eaw-hub-deploy-{}", Uuid::new_v4().simple()));
    fs::create_dir_all(&temp_root)
        .map_err(|err| format!("Could not create temporary staging directory: {err}"))?;

    let archive_path = temp_root.join(format!("eaw-hub-server-{version}.tar.gz"));
    let build_result = (|| -> Result<String, String> {
        let file = File::create(&archive_path)
            .map_err(|err| format!("Could not create server archive: {err}"))?;
        let encoder = GzEncoder::new(file, Compression::default());
        let mut builder = Builder::new(encoder);

        for file_rel in [
            "Dockerfile",
            "package.json",
            "package-lock.json",
            "VERSION",
            "scripts/manage-server.mjs",
            "scripts/check-node-runtime.mjs",
        ] {
            append_file_entry(&mut builder, &project_root.join(file_rel), file_rel)?;
        }

        for dir_rel in ["apps/server", "packages/shared", "deploy"] {
            append_dir_recursive(&mut builder, &project_root.join(dir_rel), dir_rel)?;
        }

        let manifest = json!({
            "version": version,
            "createdAt": format_iso_utc(SystemTime::now()),
        });
        let manifest_bytes = serde_json::to_vec(&manifest)
            .map_err(|err| format!("Could not serialize deployment.json: {err}"))?;
        append_bytes_entry(&mut builder, "deployment.json", &manifest_bytes, 0o644)?;

        let encoder = builder
            .into_inner()
            .map_err(|err| format!("Failed to finalize tar stream: {err}"))?;
        encoder
            .finish()
            .map_err(|err| format!("Failed to finish gzip stream: {err}"))?;

        let archive_bytes = fs::read(&archive_path)
            .map_err(|err| format!("Could not hash generated server archive: {err}"))?;
        Ok(hex::encode(Sha256::digest(&archive_bytes)))
    })();

    match build_result {
        Ok(digest) => Ok(ServerPayload {
            archive_path,
            digest,
            temp_root,
        }),
        Err(err) => {
            let _ = fs::remove_dir_all(&temp_root);
            Err(err)
        }
    }
}
