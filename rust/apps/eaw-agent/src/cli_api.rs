//! Local Agent CLI v1 HTTP API, grant manager, and protocol (`cli-protocol.mjs`, `cli-api.mjs`).
//!
//! 1-to-1 compatible with the native `eaw-hub.exe` CLI (`rust/apps/eaw-cli`).

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::Write;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use uuid::Uuid;

use crate::format_utc_iso;
use crate::review_host::random_base64url_token;

type HmacSha256 = Hmac<Sha256>;

pub const CLI_ROUTE: &str = "/api/cli/v1/";
pub const MAX_GRANTS: usize = 16;
pub const MAX_REQUESTS: usize = 4;
pub const MAX_COMMAND_BODY_BYTES: usize = 110 * 1024;
pub const MAX_SETTINGS_BODY_BYTES: usize = 2048;

#[derive(Debug, Clone)]
pub struct CliError {
    pub code: &'static str,
    pub message: String,
    pub status: u16,
}

impl CliError {
    pub fn new(code: &'static str, message: impl Into<String>, status: u16) -> Self {
        Self {
            code,
            message: message.into(),
            status,
        }
    }
}

pub fn is_cli_uuid(value: &str) -> bool {
    let b = value.as_bytes();
    if b.len() != 36 {
        return false;
    }
    b.iter().enumerate().all(|(i, &ch)| match i {
        8 | 13 | 18 | 23 => ch == b'-',
        _ => ch.is_ascii_digit() || (b'a'..=b'f').contains(&ch),
    })
}

pub fn cli_digest(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}

pub fn cli_proof(digest_hex: &str, id: &str, nonce: &str) -> String {
    let key = hex::decode(digest_hex).unwrap_or_default();
    let mut mac = HmacSha256::new_from_slice(&key).expect("HMAC accepts any key size");
    mac.update(format!("eaw-cli-v1:{id}:{nonce}").as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCliToken {
    pub port: u16,
    pub id: String,
    pub secret: String,
}

pub fn parse_cli_token(token: &str) -> Option<ParsedCliToken> {
    let mut parts = token.split('.');
    let version = parts.next()?;
    let port_str = parts.next()?;
    let id = parts.next()?;
    let secret = parts.next()?;
    if parts.next().is_some() || version != "eaw1" {
        return None;
    }
    if port_str.is_empty()
        || port_str.len() > 5
        || port_str.starts_with('0')
        || !port_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let port = port_str.parse::<u16>().ok()?;
    if port == 0 || !is_cli_uuid(id) {
        return None;
    }
    if secret.len() != 43
        || !secret
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return None;
    }
    Some(ParsedCliToken {
        port,
        id: id.to_owned(),
        secret: secret.to_owned(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CliMode {
    Off,
    Read,
    Write,
}

impl CliMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CliScope {
    Read,
    Propose,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliGrantSummary {
    pub id: String,
    pub scope: CliScope,
    pub expires_at: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliSettingsSnapshot {
    pub mode: CliMode,
    pub grants: Vec<CliGrantSummary>,
}

#[derive(Debug, Clone)]
pub struct CliGrantRecord {
    pub id: String,
    pub digest: String,
    pub scope: CliScope,
    pub label: String,
    pub account: String,
    pub session_revision: u64,
    pub expires_at: SystemTime,
}

/// Pre-authenticated CLI command slot holding its concurrency permit and
/// live revocation watchers (acquired before reading the HTTP request body).
pub struct AuthorizedCliCommand {
    pub grant: CliGrantRecord,
    _permit: OwnedSemaphorePermit,
    revoked_rx: watch::Receiver<bool>,
    write_revoked_rx: watch::Receiver<bool>,
}
struct LiveGrant {
    record: CliGrantRecord,
    revoked_tx: watch::Sender<bool>,
    write_revoked_tx: watch::Sender<bool>,
}

impl LiveGrant {
    fn revoke(&self) {
        let _ = self.revoked_tx.send(true);
        let _ = self.write_revoked_tx.send(true);
    }

    fn revoke_write(&self) {
        let _ = self.write_revoked_tx.send(true);
    }
}

impl CliGrantRecord {
    pub fn summary(&self) -> CliGrantSummary {
        CliGrantSummary {
            id: self.id.clone(),
            scope: self.scope,
            expires_at: format_utc_iso(self.expires_at),
            label: self.label.clone(),
        }
    }
}

/// Live hub state queried by `CliApi` for session/account binding and command execution.
pub trait CliHubAccess: Send + Sync {
    fn repository_path(&self) -> PathBuf;
    fn session_revision(&self) -> u64;
    fn signed_in_account_id(&self) -> Option<String>;
    fn review_access_allowed(&self) -> bool;
    fn has_hub_token(&self) -> bool;

    fn require_review_access(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>>;

    fn execute_cli_command<'a>(
        &'a self,
        grant: &'a CliGrantRecord,
        input: Value,
        auth_guard: CliAuthorizationGuard,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CliError>> + Send + 'a>>;

    fn remove_cli_grant(&self, _grant_id: &str) {}
}

/// Synchronously re-verifies that the CLI grant, session, and write scope are
/// still active right at the point of performing a side effect.
#[derive(Clone)]
pub struct CliAuthorizationGuard {
    hub: Arc<dyn CliHubAccess>,
    state: Arc<Mutex<CliState>>,
    grant_id: String,
    is_write: bool,
}

impl CliAuthorizationGuard {
    pub fn ensure_authorized(&self) -> Result<(), CliError> {
        let mut g = self.state.lock().expect("cli state lock");
        if g.closed || g.mode == CliMode::Off {
            return Err(CliError::new(
                "CLI_DISABLED",
                "CLI access is disabled in EaW Localisation Hub.",
                403,
            ));
        }
        if !self.hub.review_access_allowed() || !self.hub.has_hub_token() {
            return Err(CliError::new(
                "GRANT_REVOKED",
                "This grant has expired or was revoked.",
                401,
            ));
        }
        let now = SystemTime::now();
        let current_rev = self.hub.session_revision();
        let current_account = self.hub.signed_in_account_id();
        let Some(live) = g.grants.get(&self.grant_id) else {
            return Err(CliError::new(
                "GRANT_REVOKED",
                "This grant has expired or was revoked.",
                401,
            ));
        };
        if live.record.expires_at <= now
            || live.record.session_revision != current_rev
            || current_account.as_deref() != Some(live.record.account.as_str())
        {
            if let Some(removed) = g.grants.remove(&self.grant_id) {
                removed.revoke();
            }
            return Err(CliError::new(
                "GRANT_REVOKED",
                "This grant has expired or was revoked.",
                401,
            ));
        }
        if self.is_write && (g.mode != CliMode::Write || live.record.scope != CliScope::Propose) {
            return Err(CliError::new("READ_ONLY", "CLI is now read-only.", 403));
        }
        Ok(())
    }
}

struct CliState {
    mode: CliMode,
    settings_revision: u64,
    grants: HashMap<String, LiveGrant>,
    closed: bool,
}

#[derive(Clone)]
pub struct CliApi {
    state_dir: PathBuf,
    settings_path: PathBuf,
    hub: Arc<dyn CliHubAccess>,
    state: Arc<Mutex<CliState>>,
    settings_lock: Arc<tokio::sync::Mutex<()>>,
    request_slots: Arc<Semaphore>,
    management_slots: Arc<Semaphore>,
}

impl CliApi {
    pub fn new(hub: Arc<dyn CliHubAccess>, state_dir: PathBuf) -> Self {
        let settings_path = state_dir.join("cli-access.json");
        let mode = fs::read_to_string(&settings_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| {
                v.get("mode")
                    .and_then(Value::as_str)
                    .and_then(CliMode::parse)
            })
            .unwrap_or(CliMode::Off);
        Self {
            state_dir,
            settings_path,
            hub,
            state: Arc::new(Mutex::new(CliState {
                mode,
                settings_revision: 0,
                grants: HashMap::new(),
                closed: false,
            })),
            settings_lock: Arc::new(tokio::sync::Mutex::new(())),
            request_slots: Arc::new(Semaphore::new(MAX_REQUESTS)),
            management_slots: Arc::new(Semaphore::new(MAX_REQUESTS)),
        }
    }

    pub fn close(&self) {
        let removed: Vec<String> = {
            let mut g = self.state.lock().expect("cli state lock");
            g.closed = true;
            g.grants
                .drain()
                .map(|(id, live)| {
                    live.revoke();
                    id
                })
                .collect()
        };
        for id in removed {
            self.hub.remove_cli_grant(&id);
        }
    }

    pub fn clear_grants(&self) {
        let removed: Vec<String> = {
            let mut g = self.state.lock().expect("cli state lock");
            g.grants
                .drain()
                .map(|(id, live)| {
                    live.revoke();
                    id
                })
                .collect()
        };
        for id in removed {
            self.hub.remove_cli_grant(&id);
        }
    }

    fn lookup_locked(
        &self,
        g: &mut CliState,
        id: &str,
    ) -> Option<(CliGrantRecord, watch::Receiver<bool>, watch::Receiver<bool>)> {
        let now = SystemTime::now();
        let current_session = self.hub.session_revision();
        let current_account = self.hub.signed_in_account_id();
        let access_ok = self.hub.review_access_allowed();

        let expired = g.grants.get(id).is_some_and(|live| {
            g.mode == CliMode::Off
                || live.record.expires_at <= now
                || live.record.session_revision != current_session
                || current_account.as_deref() != Some(live.record.account.as_str())
                || !access_ok
        });
        if expired {
            if let Some(live) = g.grants.remove(id) {
                live.revoke();
            }
            self.hub.remove_cli_grant(id);
            return None;
        }
        g.grants.get(id).map(|live| {
            (
                live.record.clone(),
                live.revoked_tx.subscribe(),
                live.write_revoked_tx.subscribe(),
            )
        })
    }

    fn prune_grants_locked(&self, g: &mut CliState) -> Vec<CliGrantSummary> {
        let ids: Vec<String> = g.grants.keys().cloned().collect();
        let mut live = Vec::new();
        for id in ids {
            if let Some((grant, _, _)) = self.lookup_locked(g, &id) {
                live.push(grant.summary());
            }
        }
        live
    }

    pub fn settings(&self) -> CliSettingsSnapshot {
        let mut g = self.state.lock().expect("cli state lock");
        let grants = self.prune_grants_locked(&mut g);
        CliSettingsSnapshot {
            mode: g.mode,
            grants,
        }
    }

    pub async fn change_settings(
        &self,
        value: Option<&str>,
    ) -> Result<CliSettingsSnapshot, CliError> {
        let Some(new_mode) = value.and_then(CliMode::parse) else {
            return Err(CliError::new(
                "INVALID_ARGUMENT",
                "Expected off, read or write.",
                400,
            ));
        };
        let guard = Arc::clone(&self.settings_lock).lock_owned().await;
        {
            let mut g = self.state.lock().expect("cli state lock");
            if g.mode == new_mode {
                let grants = self.prune_grants_locked(&mut g);
                return Ok(CliSettingsSnapshot {
                    mode: g.mode,
                    grants,
                });
            }
        }

        let state_dir = self.state_dir.clone();
        let settings_path = self.settings_path.clone();
        let mode_str = match new_mode {
            CliMode::Off => "off",
            CliMode::Read => "read",
            CliMode::Write => "write",
        };
        let state_ref = Arc::clone(&self.state);
        let hub_ref = Arc::clone(&self.hub);
        let snapshot =
            tokio::task::spawn_blocking(move || -> Result<CliSettingsSnapshot, CliError> {
                let _guard = guard;
                fs::create_dir_all(&state_dir).map_err(|_| {
                    CliError::new("REQUEST_FAILED", "Could not persist CLI settings.", 500)
                })?;
                let temp = state_dir.join(format!("cli-access.json.{}.tmp", Uuid::new_v4()));
                struct TmpGuard(Option<PathBuf>);
                impl Drop for TmpGuard {
                    fn drop(&mut self) {
                        if let Some(p) = &self.0 {
                            let _ = fs::remove_file(p);
                        }
                    }
                }
                let mut cleanup = TmpGuard(Some(temp.clone()));
                {
                    let mut f = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&temp)
                        .map_err(|_| {
                            CliError::new("REQUEST_FAILED", "Could not persist CLI settings.", 500)
                        })?;
                    f.write_all(json!({ "mode": mode_str }).to_string().as_bytes())
                        .map_err(|_| {
                            CliError::new("REQUEST_FAILED", "Could not persist CLI settings.", 500)
                        })?;
                }
                fs::rename(&temp, &settings_path).map_err(|_| {
                    CliError::new("REQUEST_FAILED", "Could not persist CLI settings.", 500)
                })?;
                cleanup.0 = None;

                let mut removed_for_downgrade = Vec::new();
                let grants_out = {
                    let mut g = state_ref.lock().expect("cli state lock");
                    g.mode = new_mode;
                    g.settings_revision += 1;
                    if new_mode == CliMode::Off {
                        for (id, live) in g.grants.drain() {
                            live.revoke();
                            removed_for_downgrade.push(id);
                        }
                    } else if new_mode == CliMode::Read {
                        for live in g.grants.values_mut() {
                            if live.record.scope == CliScope::Propose {
                                live.record.scope = CliScope::Read;
                                live.revoke_write();
                                removed_for_downgrade.push(live.record.id.clone());
                            }
                        }
                    }
                    g.grants
                        .values()
                        .map(|l| l.record.summary())
                        .collect::<Vec<_>>()
                };
                for id in removed_for_downgrade {
                    hub_ref.remove_cli_grant(&id);
                }
                Ok(CliSettingsSnapshot {
                    mode: new_mode,
                    grants: grants_out,
                })
            })
            .await
            .map_err(|_| {
                CliError::new("REQUEST_FAILED", "Could not persist CLI settings.", 500)
            })??;

        Ok(snapshot)
    }

    pub fn list_grants(&self) -> Value {
        let mut g = self.state.lock().expect("cli state lock");
        let grants = self.prune_grants_locked(&mut g);
        json!({ "grants": grants })
    }

    pub fn revoke_grant(&self, id: Option<&str>) -> Result<Value, CliError> {
        let Some(id) = id.filter(|v| is_cli_uuid(v)) else {
            return Err(CliError::new("INVALID_ARGUMENT", "Invalid grant ID.", 400));
        };
        let existed = {
            let mut g = self.state.lock().expect("cli state lock");
            if let Some(live) = g.grants.remove(id) {
                live.revoke();
                true
            } else {
                false
            }
        };
        if existed {
            self.hub.remove_cli_grant(id);
        }
        Ok(json!({ "revoked": true }))
    }

    pub fn session_revision(&self) -> u64 {
        self.hub.session_revision()
    }

    pub async fn create_grant(&self, body: &Value, port: u16) -> Result<Value, CliError> {
        self.create_grant_for_revision(None, body, port).await
    }

    pub async fn create_grant_for_revision(
        &self,
        expected_session_rev: Option<u64>,
        body: &Value,
        port: u16,
    ) -> Result<Value, CliError> {
        let initial_rev = {
            let g = self.state.lock().expect("cli state lock");
            if g.closed {
                return Err(CliError::new(
                    "AGENT_STOPPING",
                    "Desktop Agent is stopping.",
                    503,
                ));
            }
            if g.mode == CliMode::Off {
                return Err(CliError::new(
                    "CLI_DISABLED",
                    "Enable CLI access in Desktop Agent.",
                    403,
                ));
            }
            g.settings_revision
        };
        let initial_account = self.hub.signed_in_account_id();
        let initial_session = expected_session_rev.unwrap_or_else(|| self.hub.session_revision());
        if self.hub.session_revision() != initial_session {
            return Err(CliError::new(
                "ACCOUNT_CHANGED",
                "The signed-in account changed during this request. Try again.",
                409,
            ));
        }

        let Ok(_mgmt_permit) = self.management_slots.try_acquire() else {
            return Err(CliError::new("BUSY", "Too many grant requests.", 429));
        };
        if self.hub.require_review_access().await.is_err() {
            return Err(CliError::new(
                "SIGN_IN_REQUIRED",
                "Sign in to Desktop Agent first.",
                401,
            ));
        }

        let minutes = body.get("minutes").and_then(Value::as_u64).unwrap_or(0);
        let label = body.get("label").and_then(Value::as_str).unwrap_or("");
        if !matches!(minutes, 15 | 60 | 240)
            || label.trim().is_empty()
            || label.len() > 80
            || label.chars().any(|c| (c as u32) <= 0x1F)
        {
            return Err(CliError::new(
                "INVALID_ARGUMENT",
                "Invalid expiry or label.",
                400,
            ));
        }

        let mut g = self.state.lock().expect("cli state lock");
        if g.mode == CliMode::Off {
            return Err(CliError::new(
                "CLI_DISABLED",
                "Enable CLI access in Desktop Agent.",
                403,
            ));
        }
        if g.settings_revision != initial_rev {
            return Err(CliError::new(
                "CLI_SETTING_CHANGED",
                "CLI settings changed during this request.",
                409,
            ));
        }
        let current_account = self.hub.signed_in_account_id();
        let current_session = self.hub.session_revision();
        if current_session != initial_session
            || (initial_account.is_some() && current_account != initial_account)
        {
            return Err(CliError::new(
                "ACCOUNT_CHANGED",
                "The signed-in account changed during this request. Try again.",
                409,
            ));
        }
        let Some(account_id) = current_account else {
            return Err(CliError::new(
                "SIGN_IN_REQUIRED",
                "Sign in to Desktop Agent and connect to the Hub first.",
                401,
            ));
        };
        if g.closed || !self.hub.review_access_allowed() || !self.hub.has_hub_token() {
            return Err(CliError::new(
                "SIGN_IN_REQUIRED",
                "Sign in to Desktop Agent and connect to the Hub first.",
                401,
            ));
        }

        self.prune_grants_locked(&mut g);
        if g.grants.len() >= MAX_GRANTS {
            return Err(CliError::new(
                "BUSY",
                "Revoke an existing grant first.",
                429,
            ));
        }
        let id = Uuid::new_v4().to_string();
        let secret = random_base64url_token().map_err(|_| {
            CliError::new("REQUEST_FAILED", "Could not generate grant secret.", 500)
        })?;
        let scope = if g.mode == CliMode::Write {
            CliScope::Propose
        } else {
            CliScope::Read
        };
        let grant = CliGrantRecord {
            id: id.clone(),
            digest: cli_digest(&secret),
            scope,
            label: label.to_owned(),
            account: account_id,
            session_revision: current_session,
            expires_at: SystemTime::now() + Duration::from_secs(minutes * 60),
        };
        let summary = grant.summary();
        let (revoked_tx, _) = watch::channel(false);
        let (write_revoked_tx, _) = watch::channel(false);
        g.grants.insert(
            id.clone(),
            LiveGrant {
                record: grant,
                revoked_tx,
                write_revoked_tx,
            },
        );
        Ok(json!({
            "id": summary.id,
            "scope": summary.scope,
            "expiresAt": summary.expires_at,
            "label": summary.label,
            "token": format!("eaw1.{port}.{id}.{secret}"),
            "repository": self.hub.repository_path().to_string_lossy(),
        }))
    }

    /// Evaluates `HEAD /api/cli/v1/owner?id=<uuid>&nonce=<hex32>`.
    pub fn owner_probe(&self, id: &str, nonce: &str) -> Result<Option<String>, CliError> {
        let mut g = self.state.lock().expect("cli state lock");
        if g.closed {
            return Err(CliError::new(
                "AGENT_STOPPING",
                "Desktop Agent is stopping.",
                503,
            ));
        }
        if g.mode == CliMode::Off {
            return Err(CliError::new(
                "CLI_DISABLED",
                "Enable CLI access in Desktop Agent.",
                403,
            ));
        }
        let valid_nonce = nonce.len() == 32
            && nonce
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !is_cli_uuid(id) || !valid_nonce {
            return Ok(None);
        }
        Ok(self
            .lookup_locked(&mut g, id)
            .map(|(grant, _, _)| cli_proof(&grant.digest, id, nonce)))
    }

    /// Authenticates the CLI bearer grant and reserves a concurrency slot
    /// BEFORE reading the HTTP request body (JS `cli-api.mjs` parity).
    pub fn authenticate_command(
        &self,
        bearer: &str,
        port: u16,
    ) -> Result<AuthorizedCliCommand, CliError> {
        let (grant, revoked_rx, write_revoked_rx) = {
            let mut g = self.state.lock().expect("cli state lock");
            if g.closed {
                return Err(CliError::new(
                    "AGENT_STOPPING",
                    "Desktop Agent is stopping.",
                    503,
                ));
            }
            if g.mode == CliMode::Off {
                return Err(CliError::new(
                    "CLI_DISABLED",
                    "Enable CLI access in Desktop Agent.",
                    403,
                ));
            }
            let parsed = parse_cli_token(bearer).filter(|t| t.port == port);
            let Some(parsed) = parsed else {
                return Err(CliError::new(
                    "GRANT_REQUIRED",
                    "A valid CLI grant is required.",
                    401,
                ));
            };
            let Some((grant, rev_rx, w_rx)) = self.lookup_locked(&mut g, &parsed.id) else {
                return Err(CliError::new(
                    "GRANT_REQUIRED",
                    "A valid CLI grant is required.",
                    401,
                ));
            };
            let expected = hex::decode(&grant.digest).unwrap_or_default();
            let actual = hex::decode(cli_digest(&parsed.secret)).unwrap_or_default();
            if expected.len() != actual.len() || !bool::from(expected.ct_eq(&actual)) {
                return Err(CliError::new(
                    "GRANT_REQUIRED",
                    "A valid CLI grant is required.",
                    401,
                ));
            }
            (grant, rev_rx, w_rx)
        };

        let Ok(permit) = Arc::clone(&self.request_slots).try_acquire_owned() else {
            return Err(CliError::new(
                "BUSY",
                "Wait for other CLI requests to finish.",
                429,
            ));
        };

        Ok(AuthorizedCliCommand {
            grant,
            _permit: permit,
            revoked_rx,
            write_revoked_rx,
        })
    }

    /// Executes an already-authenticated CLI command, prioritizing revocation,
    /// read-only downgrade, and grant expiry over command completion.
    pub async fn execute_authorized(
        &self,
        mut auth: AuthorizedCliCommand,
        input: Value,
    ) -> Result<Value, CliError> {
        let Some(command_name) = input.get("command").and_then(Value::as_str) else {
            return Err(CliError::new(
                "INVALID_ARGUMENT",
                "Expected a CLI command.",
                400,
            ));
        };
        let is_write = matches!(
            command_name,
            "preview" | "submit" | "reply" | "comment" | "reserve"
        );
        {
            let mut g = self.state.lock().expect("cli state lock");
            let Some((live, _, _)) = self.lookup_locked(&mut g, &auth.grant.id) else {
                return Err(CliError::new(
                    "GRANT_REVOKED",
                    "This grant has expired or was revoked.",
                    401,
                ));
            };
            if is_write && (g.mode != CliMode::Write || live.scope != CliScope::Propose) {
                return Err(CliError::new(
                    "READ_ONLY",
                    "This CLI grant is read-only.",
                    403,
                ));
            }
        }

        let Some(remaining) = auth.grant.expires_at.duration_since(SystemTime::now()).ok() else {
            return Err(CliError::new(
                "GRANT_REVOKED",
                "This grant has expired or was revoked.",
                401,
            ));
        };
        let expiry = tokio::time::sleep(remaining);
        tokio::pin!(expiry);

        let auth_guard = CliAuthorizationGuard {
            hub: Arc::clone(&self.hub),
            state: Arc::clone(&self.state),
            grant_id: auth.grant.id.clone(),
            is_write,
        };
        let cmd_fut = self.hub.execute_cli_command(&auth.grant, input, auth_guard);
        let result = tokio::select! {
            biased;
            _ = async {
                while !*auth.revoked_rx.borrow() {
                    if auth.revoked_rx.changed().await.is_err() {
                        break;
                    }
                }
            } => {
                return Err(CliError::new(
                    "GRANT_REVOKED",
                    "This grant has expired or was revoked.",
                    401,
                ));
            }
            _ = async {
                while !*auth.write_revoked_rx.borrow() {
                    if auth.write_revoked_rx.changed().await.is_err() {
                        break;
                    }
                }
            }, if is_write => {
                return Err(CliError::new("READ_ONLY", "CLI is now read-only.", 403));
            }
            _ = &mut expiry => {
                let _ = self.revoke_grant(Some(&auth.grant.id));
                return Err(CliError::new(
                    "GRANT_REVOKED",
                    "This grant has expired or was revoked.",
                    401,
                ));
            }
            res = cmd_fut => res?,
        };

        // Re-verify grant is still active after command finishes.
        {
            let mut g = self.state.lock().expect("cli state lock");
            let Some((live, _, _)) = self.lookup_locked(&mut g, &auth.grant.id) else {
                return Err(CliError::new(
                    "GRANT_REVOKED",
                    "This grant has expired or was revoked.",
                    401,
                ));
            };
            if is_write && (g.mode != CliMode::Write || live.scope != CliScope::Propose) {
                return Err(CliError::new("READ_ONLY", "CLI is now read-only.", 403));
            }
        }
        Ok(result)
    }

    /// Authenticates and executes `POST /api/cli/v1/command`.
    pub async fn execute_command(
        &self,
        bearer: &str,
        port: u16,
        input: Value,
    ) -> Result<Value, CliError> {
        let auth = self.authenticate_command(bearer, port)?;
        self.execute_authorized(auth, input).await
    }
}

impl AuthorizedCliCommand {
    /// Resolves as soon as this grant is revoked or reaches its expiration
    /// timestamp (used to abort stalled HTTP body reads and free the slot).
    pub async fn wait_revoked_or_expired(&mut self) -> CliError {
        let remaining = self
            .grant
            .expires_at
            .duration_since(SystemTime::now())
            .unwrap_or_default();
        let expiry = tokio::time::sleep(remaining);
        tokio::pin!(expiry);
        tokio::select! {
            biased;
            _ = async {
                while !*self.revoked_rx.borrow() {
                    if self.revoked_rx.changed().await.is_err() {
                        break;
                    }
                }
            } => CliError::new("GRANT_REVOKED", "This grant has expired or was revoked.", 401),
            _ = &mut expiry => CliError::new("GRANT_REVOKED", "This grant has expired or was revoked.", 401),
        }
    }
}
