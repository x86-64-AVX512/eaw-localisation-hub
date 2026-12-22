//! Stage 3C-2: Admin, Team Management, Audit Log, and Encrypted Backup routes
//! for the native WebView2 Control Panel (`panel_server.rs`).
//!
//! Management session tokens stay exclusively in Rust memory (`Zeroizing`) and
//! are revoked on panel exit. Sensitive mutations enforce the 100-second
//! re-authentication freshness window matching `server-admin-ui.ps1`.

use std::collections::HashMap;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::extract::{Query, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use eaw_win::credentials;
use serde::Deserialize;
use serde_json::{Value, json};
use url::form_urlencoded;
use zeroize::Zeroizing;

use crate::desktop_commands::CREATE_NO_WINDOW;
use crate::panel_server::{
    PanelState, call_hub_api, err_json, ok_json, read_stored_agent_token, verify_request_auth,
    with_security_headers,
};

const FRESH_SESSION_WINDOW: Duration = Duration::from_secs(100);
const PASSPHRASE_CREDENTIAL_TARGET: &str = "EaWLocalisationHub.BackupPassphrase";

pub(crate) struct AdminSession {
    token: Zeroizing<String>,
    server: String,
    issued_at: Instant,
    user: Value,
}

fn user_has_role(user: &Value, role: &str) -> bool {
    user.get("roles")
        .and_then(Value::as_array)
        .is_some_and(|roles| roles.iter().any(|r| r.as_str() == Some(role)))
}

fn encode_segment(raw: &str) -> std::result::Result<String, Response> {
    if raw.is_empty() || raw == "." || raw == ".." {
        return Err(err_json(StatusCode::BAD_REQUEST, "Invalid identifier"));
    }
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    Ok(out)
}

async fn revoke_management_token(server: &str, token: &str) {
    let _ = call_hub_api(
        server,
        Method::DELETE,
        "/api/management/session",
        Some(token),
        None,
    )
    .await;
}

pub(crate) async fn take_admin_session_and_bump_epoch(state: &PanelState) -> Option<AdminSession> {
    // Advance auth_epoch before taking the session so any concurrent admin_session_open
    // sees the change and revokes its late token instead of reviving a stale session.
    state.auth_epoch.fetch_add(1, Ordering::SeqCst);
    state.admin_session.lock().await.take()
}

pub(crate) async fn revoke_displaced_admin_session(session: AdminSession) {
    revoke_management_token(&session.server, session.token.as_str()).await;
}

pub(crate) async fn close_admin_session(state: &PanelState) {
    let existing = {
        let _cred_guard = state.credential_lock.lock().await;
        take_admin_session_and_bump_epoch(state).await
    };
    if let Some(session) = existing {
        revoke_displaced_admin_session(session).await;
    }
}

fn reauth_response(message: impl Into<String>) -> Response {
    with_security_headers(
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": message.into(), "reauthRequired": true })),
        )
            .into_response(),
    )
}

async fn get_valid_admin_token(
    state: &PanelState,
    server: &str,
    fresh: bool,
) -> std::result::Result<Zeroizing<String>, Response> {
    let guard = state.admin_session.lock().await;
    let Some(session) = guard.as_ref() else {
        return Err(reauth_response(
            "Confirm your password to open a management session.",
        ));
    };
    if session.server != server.trim() {
        return Err(reauth_response(
            "Server URL changed; confirm your password again.",
        ));
    }
    if fresh && session.issued_at.elapsed() >= FRESH_SESSION_WINDOW {
        return Err(reauth_response(
            "Re-enter your password to confirm this sensitive action.",
        ));
    }
    Ok(session.token.clone())
}

async fn invoke_admin_api(
    state: &PanelState,
    server: &str,
    method: Method,
    route: &str,
    body: Option<&Value>,
    fresh: bool,
) -> Response {
    let token = match get_valid_admin_token(state, server, fresh).await {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    match call_hub_api(server, method, route, Some(token.as_str()), body).await {
        Ok((StatusCode::UNAUTHORIZED, resp_body)) => {
            let mut guard = state.admin_session.lock().await;
            if guard
                .as_ref()
                .is_some_and(|s| s.token.as_str() == token.as_str())
            {
                *guard = None;
            }
            drop(guard);
            let msg = resp_body
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Management session expired; confirm your password again.");
            reauth_response(msg)
        }
        Ok((status, resp_body)) => with_security_headers((status, Json(resp_body)).into_response()),
        Err(err) => err_json(StatusCode::BAD_GATEWAY, err),
    }
}

// --- Management session endpoints ---

async fn admin_session_status(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let guard = state.admin_session.lock().await;
    let Some(session) = guard.as_ref() else {
        return ok_json(json!({ "active": false }));
    };
    let remaining = FRESH_SESSION_WINDOW
        .saturating_sub(session.issued_at.elapsed())
        .as_secs();
    ok_json(json!({
        "active": true,
        "server": session.server,
        "user": session.user,
        "isAdmin": user_has_role(&session.user, "admin"),
        "isTeamManager": user_has_role(&session.user, "admin") || user_has_role(&session.user, "senior translator"),
        "freshRemainingSecs": remaining,
    }))
}

#[derive(Deserialize)]
struct OpenSessionPayload {
    server: String,
    password: String,
}

async fn open_admin_session_with_agent_token(
    state: &PanelState,
    server: String,
    agent_token: Zeroizing<String>,
    password: Zeroizing<String>,
    open_epoch: u64,
) -> Response {
    // Verify the saved account actually holds a management role before opening a session.
    match call_hub_api(
        &server,
        Method::GET,
        "/api/auth/me",
        Some(agent_token.as_str()),
        None,
    )
    .await
    {
        Ok((status, body)) if status.is_success() => {
            let user = body.get("user").unwrap_or(&Value::Null);
            if !user_has_role(user, "admin") && !user_has_role(user, "senior translator") {
                return err_json(
                    StatusCode::FORBIDDEN,
                    "Saved account does not have admin or senior translator role",
                );
            }
        }
        Ok((status, body)) => return with_security_headers((status, Json(body)).into_response()),
        Err(err) => return err_json(StatusCode::BAD_GATEWAY, err),
    }

    if state.auth_epoch.load(Ordering::SeqCst) != open_epoch {
        return err_json(
            StatusCode::CONFLICT,
            "Account changed while opening management session; try again.",
        );
    }

    let req_body = json!({ "password": password.as_str() });
    match call_hub_api(
        &server,
        Method::POST,
        "/api/management/session",
        Some(agent_token.as_str()),
        Some(&req_body),
    )
    .await
    {
        Ok((status, body)) if status.is_success() => {
            let Some(raw_token) = body.get("token").and_then(Value::as_str) else {
                return err_json(
                    StatusCode::BAD_GATEWAY,
                    "Server did not return a management session token",
                );
            };
            let new_token = Zeroizing::new(raw_token.to_owned());
            let user = body.get("user").cloned().unwrap_or(Value::Null);
            let is_admin = user_has_role(&user, "admin");
            let is_team = is_admin || user_has_role(&user, "senior translator");

            let replaced = {
                let mut guard = state.admin_session.lock().await;
                if state.auth_epoch.load(Ordering::SeqCst) != open_epoch {
                    drop(guard);
                    revoke_management_token(&server, new_token.as_str()).await;
                    return err_json(
                        StatusCode::CONFLICT,
                        "Account changed while opening management session; try again.",
                    );
                }
                guard.replace(AdminSession {
                    token: new_token,
                    server: server.clone(),
                    issued_at: Instant::now(),
                    user: user.clone(),
                })
            };
            if let Some(old) = replaced {
                revoke_management_token(&old.server, old.token.as_str()).await;
            }
            ok_json(json!({
                "active": true,
                "server": server,
                "user": user,
                "isAdmin": is_admin,
                "isTeamManager": is_team,
                "freshRemainingSecs": FRESH_SESSION_WINDOW.as_secs(),
            }))
        }
        Ok((status, body)) => with_security_headers((status, Json(body)).into_response()),
        Err(err) => err_json(StatusCode::BAD_GATEWAY, err),
    }
}

async fn admin_session_open(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<OpenSessionPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let server = payload.server.trim().to_owned();
    let password = Zeroizing::new(payload.password);
    if password.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "Password is required");
    }
    let (agent_token, open_epoch) = {
        // Pair the stored AgentToken with auth_epoch atomically under credential_lock so a
        // concurrent credential write/logout can never split them across different accounts.
        let _cred_guard = state.credential_lock.lock().await;
        let token = match read_stored_agent_token(&server) {
            Ok(t) => t,
            Err(err) => return err_json(StatusCode::UNAUTHORIZED, err),
        };
        let epoch = state.auth_epoch.load(Ordering::SeqCst);
        (token, epoch)
    };
    open_admin_session_with_agent_token(&state, server, agent_token, password, open_epoch).await
}

async fn admin_session_close(State(state): State<Arc<PanelState>>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    close_admin_session(&state).await;
    ok_json(json!({ "active": false }))
}

// --- Users ---

async fn admin_list_users(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let server = params.get("server").map(String::as_str).unwrap_or_default();
    invoke_admin_api(
        &state,
        server,
        Method::GET,
        "/api/management/users",
        None,
        false,
    )
    .await
}

#[derive(Deserialize)]
struct ToggleUserPayload {
    server: String,
    id: String,
    enable: bool,
}

async fn admin_toggle_user(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<ToggleUserPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let op = if payload.enable { "enable" } else { "disable" };
    let id = match encode_segment(&payload.id) {
        Ok(seg) => seg,
        Err(resp) => return resp,
    };
    let route = format!("/api/management/users/{id}/{op}");
    invoke_admin_api(&state, &payload.server, Method::POST, &route, None, true).await
}

#[derive(Deserialize)]
struct UserRolesPayload {
    server: String,
    id: String,
    roles: Vec<String>,
}

async fn admin_set_user_roles(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<UserRolesPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    if payload.roles.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "Select at least one role");
    }
    let id = match encode_segment(&payload.id) {
        Ok(seg) => seg,
        Err(resp) => return resp,
    };
    let route = format!("/api/management/users/{id}/roles");
    let body = json!({ "roles": payload.roles });
    invoke_admin_api(
        &state,
        &payload.server,
        Method::PUT,
        &route,
        Some(&body),
        true,
    )
    .await
}

#[derive(Deserialize)]
struct UserIdPayload {
    server: String,
    id: String,
}

async fn admin_recovery_authorize(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<UserIdPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let id = match encode_segment(&payload.id) {
        Ok(seg) => seg,
        Err(resp) => return resp,
    };
    let route = format!("/api/management/users/{id}/recovery-authorize");
    invoke_admin_api(&state, &payload.server, Method::POST, &route, None, true).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TemporaryPasswordPayload {
    server: String,
    id: String,
    temporary_password: String,
}

async fn admin_temporary_password(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<TemporaryPasswordPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let password = Zeroizing::new(payload.temporary_password);
    if password.encode_utf16().count() < 12 {
        return err_json(
            StatusCode::BAD_REQUEST,
            "Temporary password must contain at least 12 characters",
        );
    }
    let id = match encode_segment(&payload.id) {
        Ok(seg) => seg,
        Err(resp) => return resp,
    };
    let route = format!("/api/management/users/{id}/temporary-password");
    let body = json!({ "temporaryPassword": password.as_str() });
    invoke_admin_api(
        &state,
        &payload.server,
        Method::POST,
        &route,
        Some(&body),
        true,
    )
    .await
}

async fn admin_delete_user(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<UserIdPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let id = match encode_segment(&payload.id) {
        Ok(seg) => seg,
        Err(resp) => return resp,
    };
    let route = format!("/api/management/users/{id}");
    invoke_admin_api(&state, &payload.server, Method::DELETE, &route, None, true).await
}

// --- Invites ---

async fn admin_list_invites(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let server = params.get("server").map(String::as_str).unwrap_or_default();
    invoke_admin_api(
        &state,
        server,
        Method::GET,
        "/api/management/invites",
        None,
        false,
    )
    .await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateInvitePayload {
    server: String,
    roles: Vec<String>,
    max_uses: u32,
    expires_in_hours: u32,
}

async fn admin_create_invite(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<CreateInvitePayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    if payload.roles.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "Select at least one role");
    }
    let body = json!({
        "roles": payload.roles,
        "maxUses": payload.max_uses.clamp(1, 30),
        "expiresInHours": payload.expires_in_hours.clamp(1, 720),
    });
    invoke_admin_api(
        &state,
        &payload.server,
        Method::POST,
        "/api/management/invites",
        Some(&body),
        true,
    )
    .await
}

async fn admin_revoke_invite(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<UserIdPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let id = match encode_segment(&payload.id) {
        Ok(seg) => seg,
        Err(resp) => return resp,
    };
    let route = format!("/api/management/invites/{id}/revoke");
    invoke_admin_api(&state, &payload.server, Method::POST, &route, None, true).await
}

async fn admin_delete_invite(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<UserIdPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let id = match encode_segment(&payload.id) {
        Ok(seg) => seg,
        Err(resp) => return resp,
    };
    let route = format!("/api/management/invites/{id}");
    invoke_admin_api(&state, &payload.server, Method::DELETE, &route, None, true).await
}

// --- Audit Log ---

async fn admin_audit(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let server = params.get("server").map(String::as_str).unwrap_or_default();
    let route = {
        let mut query = form_urlencoded::Serializer::new(String::new());
        query.append_pair("limit", "100");
        for key in ["actor", "action", "from", "to", "before"] {
            if let Some(val) = params.get(key)
                && !val.trim().is_empty()
            {
                query.append_pair(key, val.trim());
            }
        }
        format!("/api/admin/audit?{}", query.finish())
    };
    invoke_admin_api(&state, server, Method::GET, &route, None, false).await
}

// --- Encrypted Backups ---

async fn admin_backup_status(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let server = params.get("server").map(String::as_str).unwrap_or_default();
    let has_backup_token = credentials::target(server, "BackupToken")
        .ok()
        .and_then(|t| credentials::read(&t).ok().flatten())
        .is_some_and(|c| !c.secret.is_empty());
    let has_passphrase = credentials::read(PASSPHRASE_CREDENTIAL_TARGET)
        .ok()
        .flatten()
        .is_some_and(|c| !c.secret.is_empty());
    let default_destination = eaw_win::documents_dir()
        .map(|d| d.join("EaW Hub Backups").display().to_string())
        .unwrap_or_default();
    ok_json(json!({
        "hasBackupToken": has_backup_token,
        "hasPassphrase": has_passphrase,
        "defaultDestination": default_destination,
    }))
}

#[derive(Deserialize)]
struct SavePassphrasePayload {
    passphrase: String,
}

async fn admin_backup_save_passphrase(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<SavePassphrasePayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let secret = Zeroizing::new(payload.passphrase);
    if secret.encode_utf16().count() < 12 {
        return err_json(
            StatusCode::BAD_REQUEST,
            "Backup passphrase must contain at least 12 characters",
        );
    }
    if let Err(err) = credentials::write(
        PASSPHRASE_CREDENTIAL_TARGET,
        "EaW Hub backup encryption",
        secret.as_str(),
    ) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string());
    }
    ok_json(json!({ "ok": true }))
}

enum BackupTokenRefreshMode<'a> {
    Always,
    IfMissing,
    IfMatches(&'a str),
}

async fn refresh_backup_credential(
    state: &PanelState,
    server: &str,
    mode: BackupTokenRefreshMode<'_>,
) -> std::result::Result<String, Response> {
    let target = credentials::target(server.trim(), "BackupToken")
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, e.to_string()))?;
    let _token_guard = state.backup_token_lock.lock().await;
    let existing = credentials::read(&target)
        .ok()
        .flatten()
        .map(|c| c.secret)
        .filter(|s| !s.is_empty());
    match mode {
        BackupTokenRefreshMode::Always => {}
        BackupTokenRefreshMode::IfMissing => {
            if existing.is_some() {
                return Ok(target);
            }
        }
        BackupTokenRefreshMode::IfMatches(failed_token) => {
            if existing
                .as_deref()
                .is_some_and(|current| current != failed_token)
            {
                return Ok(target);
            }
        }
    }
    let admin_token = get_valid_admin_token(state, server, true).await?;
    let (status, body) = call_hub_api(
        server,
        Method::POST,
        "/api/admin/backup-token",
        Some(admin_token.as_str()),
        None,
    )
    .await
    .map_err(|e| err_json(StatusCode::BAD_GATEWAY, e))?;
    if status == StatusCode::UNAUTHORIZED {
        let mut guard = state.admin_session.lock().await;
        if guard
            .as_ref()
            .is_some_and(|s| s.token.as_str() == admin_token.as_str())
        {
            *guard = None;
        }
        drop(guard);
        return Err(reauth_response(
            "Management session expired; confirm your password again.",
        ));
    }
    if !status.is_success() {
        return Err(with_security_headers((status, Json(body)).into_response()));
    }
    let backup_token = Zeroizing::new(
        body.get("token")
            .and_then(Value::as_str)
            .filter(|s| s.starts_with("eaw_backup_"))
            .ok_or_else(|| {
                err_json(
                    StatusCode::BAD_GATEWAY,
                    "Server did not return a valid backup token",
                )
            })?
            .to_owned(),
    );
    credentials::write(&target, "EaW Hub scheduled backup", backup_token.as_str())
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(target)
}

#[derive(Deserialize)]
struct BackupRunPayload {
    server: String,
    #[serde(default)]
    destination: String,
    #[serde(default)]
    keep: Option<u16>,
}

async fn admin_backup_run(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<BackupRunPayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let server = payload.server.trim().to_owned();
    let target = match credentials::target(&server, "BackupToken") {
        Ok(t) => t,
        Err(err) => return err_json(StatusCode::BAD_REQUEST, err.to_string()),
    };
    let has_token = credentials::read(&target)
        .ok()
        .flatten()
        .is_some_and(|c| !c.secret.is_empty());
    if !has_token
        && let Err(resp) =
            refresh_backup_credential(&state, &server, BackupTokenRefreshMode::IfMissing).await
    {
        return resp;
    }

    let destination =
        (!payload.destination.trim().is_empty()).then(|| payload.destination.trim().to_owned());
    let keep = payload.keep.unwrap_or(14);

    for attempt in 0..2 {
        let attempted_token = if attempt == 0 {
            credentials::read(&target)
                .ok()
                .flatten()
                .map(|c| c.secret)
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        let request = crate::backup_client::ManagedBackupRequest {
            server: server.clone(),
            destination: destination.clone(),
            keep,
            credential_target: Some(target.clone()),
            passphrase_target: None,
        };
        match crate::backup_client::run_managed_backup(request).await {
            Ok(summary) => return ok_json(summary),
            Err(crate::backup_client::BackupError::Unauthorized(_)) if attempt == 0 => {
                let mode = match attempted_token.as_deref() {
                    Some(token) => BackupTokenRefreshMode::IfMatches(token),
                    None => BackupTokenRefreshMode::Always,
                };
                if let Err(resp) = refresh_backup_credential(&state, &server, mode).await {
                    return resp;
                }
            }
            Err(crate::backup_client::BackupError::InvalidArgument(msg)) => {
                return err_json(StatusCode::BAD_REQUEST, msg);
            }
            Err(crate::backup_client::BackupError::AlreadyRunning) => {
                return err_json(StatusCode::CONFLICT, "Backup is already running");
            }
            Err(err) => return err_json(StatusCode::BAD_GATEWAY, err.to_string()),
        }
    }
    err_json(StatusCode::BAD_GATEWAY, "Backup failed")
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackupSchedulePayload {
    server: String,
    #[serde(default)]
    at: String,
    #[serde(default)]
    destination: String,
    #[serde(default)]
    keep: Option<u16>,
    #[serde(default)]
    task_name: String,
}

async fn admin_backup_schedule(
    State(state): State<Arc<PanelState>>,
    headers: HeaderMap,
    Json(payload): Json<BackupSchedulePayload>,
) -> Response {
    if let Err(resp) = verify_request_auth(&state, &headers) {
        return resp;
    }
    let server = payload.server.trim().to_owned();
    if let Err(resp) =
        refresh_backup_credential(&state, &server, BackupTokenRefreshMode::Always).await
    {
        return resp;
    }
    let exe = state.exe.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut cmd = Command::new(&exe);
        cmd.creation_flags(CREATE_NO_WINDOW)
            .args(["backup-schedule", "--server", &server]);
        if !payload.at.trim().is_empty() {
            cmd.args(["--at", payload.at.trim()]);
        }
        if !payload.destination.trim().is_empty() {
            cmd.args(["--destination", payload.destination.trim()]);
        }
        if let Some(k) = payload.keep {
            cmd.args(["--keep", &k.to_string()]);
        }
        if !payload.task_name.trim().is_empty() {
            cmd.args(["--task-name", payload.task_name.trim()]);
        }
        cmd.output()
    })
    .await;
    match result {
        Ok(Ok(out)) if out.status.success() => {
            let msg = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            ok_json(json!({ "ok": true, "message": msg }))
        }
        Ok(Ok(out)) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            err_json(
                StatusCode::BAD_REQUEST,
                if stderr.is_empty() {
                    "Could not schedule backup".to_owned()
                } else {
                    stderr
                },
            )
        }
        Ok(Err(err)) => err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        Err(err) => err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

pub(crate) fn admin_routes() -> Router<Arc<PanelState>> {
    Router::new()
        .route("/api/panel/admin/session", get(admin_session_status))
        .route("/api/panel/admin/session/open", post(admin_session_open))
        .route("/api/panel/admin/session/close", post(admin_session_close))
        .route("/api/panel/admin/users", get(admin_list_users))
        .route("/api/panel/admin/users/toggle", post(admin_toggle_user))
        .route("/api/panel/admin/users/roles", post(admin_set_user_roles))
        .route(
            "/api/panel/admin/users/recovery-authorize",
            post(admin_recovery_authorize),
        )
        .route(
            "/api/panel/admin/users/temporary-password",
            post(admin_temporary_password),
        )
        .route("/api/panel/admin/users/delete", post(admin_delete_user))
        .route("/api/panel/admin/invites", get(admin_list_invites))
        .route("/api/panel/admin/invites", post(admin_create_invite))
        .route("/api/panel/admin/invites/revoke", post(admin_revoke_invite))
        .route("/api/panel/admin/invites/delete", post(admin_delete_invite))
        .route("/api/panel/admin/audit", get(admin_audit))
        .route("/api/panel/admin/backup/status", get(admin_backup_status))
        .route(
            "/api/panel/admin/backup/passphrase",
            post(admin_backup_save_passphrase),
        )
        .route("/api/panel/admin/backup/run", post(admin_backup_run))
        .route(
            "/api/panel/admin/backup/schedule",
            post(admin_backup_schedule),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
    use std::sync::atomic::{AtomicBool, Ordering};

    use axum::routing::delete;
    use tokio::net::TcpListener;

    use crate::panel_server::test_support::spawn_test_panel_with_state;

    #[test]
    fn encode_segment_percent_encodes_and_rejects_traversal() {
        assert_eq!(encode_segment("user-1_a.b~").unwrap(), "user-1_a.b~");
        assert_eq!(encode_segment("a b/c?d#e").unwrap(), "a%20b%2Fc%3Fd%23e");
        assert!(encode_segment("").is_err());
        assert!(encode_segment(".").is_err());
        assert!(encode_segment("..").is_err());
    }

    #[tokio::test]
    async fn admin_proxy_enforces_freshness_server_binding_and_revokes_on_close() {
        let revoked = Arc::new(AtomicBool::new(false));
        let revoked_flag = Arc::clone(&revoked);

        let mock_listener =
            TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
                .await
                .unwrap();
        let mock_port = mock_listener.local_addr().unwrap().port();
        let mock_server_url = format!("ws://127.0.0.1:{mock_port}");

        let mock_app = Router::new()
            .route(
                "/api/management/users",
                get(|headers: HeaderMap| async move {
                    if headers.get(axum::http::header::AUTHORIZATION)
                        != Some(&axum::http::HeaderValue::from_static("Bearer admin-secret"))
                    {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({ "error": "expired" })),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({ "users": [{ "id": "u1", "displayName": "Alice" }] })),
                    )
                }),
            )
            .route(
                "/api/management/users/u1/disable",
                post(|| async { (StatusCode::OK, Json(json!({ "ok": true }))) }),
            )
            .route(
                "/api/admin/audit",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    Json(json!({
                        "records": [],
                        "echo": q,
                    }))
                }),
            )
            .route(
                "/api/management/session",
                delete(move || {
                    let flag = Arc::clone(&revoked_flag);
                    async move {
                        flag.store(true, Ordering::SeqCst);
                        StatusCode::NO_CONTENT
                    }
                }),
            );
        let mock_task = tokio::spawn(async move {
            let _ = axum::serve(mock_listener, mock_app).await;
        });

        let (base, token, state, panel_task, dir) = spawn_test_panel_with_state().await;
        let http = reqwest::Client::new();

        // Seed an active fresh management session directly without touching Windows Credential Manager.
        *state.admin_session.lock().await = Some(AdminSession {
            token: Zeroizing::new("admin-secret".to_owned()),
            server: mock_server_url.clone(),
            issued_at: Instant::now(),
            user: json!({ "displayName": "Admin", "roles": ["admin"] }),
        });

        // Fresh read & write succeed.
        let users: Value = http
            .get(format!(
                "{base}/api/panel/admin/users?server={mock_server_url}"
            ))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(users["users"][0]["displayName"], "Alice");

        let toggle_ok = http
            .post(format!("{base}/api/panel/admin/users/toggle"))
            .bearer_auth(&token)
            .json(&json!({ "server": mock_server_url, "id": "u1", "enable": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(toggle_ok.status(), StatusCode::OK);

        // Path traversal ID is rejected locally with 400.
        let bad_id = http
            .post(format!("{base}/api/panel/admin/users/delete"))
            .bearer_auth(&token)
            .json(&json!({ "server": mock_server_url, "id": ".." }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_id.status(), StatusCode::BAD_REQUEST);

        // Audit filters are properly forwarded.
        let audit: Value = http
            .get(format!(
                "{base}/api/panel/admin/audit?server={mock_server_url}&actor=Alice%20B&action=ticket-"
            ))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(audit["echo"]["actor"], "Alice B");
        assert_eq!(audit["echo"]["action"], "ticket-");
        assert_eq!(audit["echo"]["limit"], "100");

        // Mismatched server URL triggers reauthRequired.
        let wrong_server = http
            .get(format!(
                "{base}/api/panel/admin/users?server=ws://127.0.0.1:1"
            ))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_server.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            wrong_server.json::<Value>().await.unwrap()["reauthRequired"],
            true
        );

        // Stale session (> 100s) still allows non-fresh reads, but blocks sensitive writes.
        state.admin_session.lock().await.as_mut().unwrap().issued_at =
            Instant::now() - Duration::from_secs(105);
        assert_eq!(
            http.get(format!(
                "{base}/api/panel/admin/users?server={mock_server_url}"
            ))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .status(),
            StatusCode::OK
        );
        let stale_write = http
            .post(format!("{base}/api/panel/admin/users/toggle"))
            .bearer_auth(&token)
            .json(&json!({ "server": mock_server_url, "id": "u1", "enable": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(stale_write.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            stale_write.json::<Value>().await.unwrap()["reauthRequired"],
            true
        );

        // Closing the admin session revokes it upstream and clears state.
        close_admin_session(&state).await;
        assert!(revoked.load(Ordering::SeqCst));
        assert!(state.admin_session.lock().await.is_none());

        // Upstream 401 clears matching session and surfaces reauthRequired.
        *state.admin_session.lock().await = Some(AdminSession {
            token: Zeroizing::new("wrong-secret".to_owned()),
            server: mock_server_url.clone(),
            issued_at: Instant::now(),
            user: json!({ "displayName": "Admin", "roles": ["admin"] }),
        });
        let upstream_401 = http
            .get(format!(
                "{base}/api/panel/admin/users?server={mock_server_url}"
            ))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(upstream_401.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            upstream_401.json::<Value>().await.unwrap()["reauthRequired"],
            true
        );
        assert!(state.admin_session.lock().await.is_none());

        // Account logout also revokes and clears any active admin session.
        revoked.store(false, Ordering::SeqCst);
        *state.admin_session.lock().await = Some(AdminSession {
            token: Zeroizing::new("admin-secret".to_owned()),
            server: mock_server_url.clone(),
            issued_at: Instant::now(),
            user: json!({ "displayName": "Admin", "roles": ["admin"] }),
        });
        assert_eq!(
            http.post(format!("{base}/api/panel/account/logout"))
                .bearer_auth(&token)
                .json(&json!({ "server": mock_server_url }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert!(revoked.load(Ordering::SeqCst));
        assert!(state.admin_session.lock().await.is_none());

        mock_task.abort();
        panel_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn delayed_admin_session_open_revokes_late_token_after_account_change() {
        use tokio::sync::Notify;

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let late_revoked = Arc::new(AtomicBool::new(false));

        let entered_srv = Arc::clone(&entered);
        let release_srv = Arc::clone(&release);
        let revoked_srv = Arc::clone(&late_revoked);

        let mock_listener =
            TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
                .await
                .unwrap();
        let mock_port = mock_listener.local_addr().unwrap().port();
        let mock_server_url = format!("ws://127.0.0.1:{mock_port}");

        let mock_app = Router::new()
            .route(
                "/api/auth/me",
                get(|| async {
                    Json(json!({ "user": { "displayName": "AdminA", "roles": ["admin"] } }))
                }),
            )
            .route(
                "/api/management/session",
                post(move || {
                    let entered = Arc::clone(&entered_srv);
                    let release = Arc::clone(&release_srv);
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        Json(json!({
                            "token": "late-token-a",
                            "user": { "displayName": "AdminA", "roles": ["admin"] }
                        }))
                    }
                })
                .delete(move |headers: HeaderMap| {
                    let flag = Arc::clone(&revoked_srv);
                    async move {
                        if headers.get(axum::http::header::AUTHORIZATION)
                            == Some(&axum::http::HeaderValue::from_static("Bearer late-token-a"))
                        {
                            flag.store(true, Ordering::SeqCst);
                        }
                        StatusCode::NO_CONTENT
                    }
                }),
            );
        let mock_task = tokio::spawn(async move {
            let _ = axum::serve(mock_listener, mock_app).await;
        });

        let (_base, _token, state, panel_task, dir) = spawn_test_panel_with_state().await;
        let state_open = Arc::clone(&state);
        let url_open = mock_server_url.clone();
        let open_epoch = state.auth_epoch.load(Ordering::SeqCst);
        let open_task = tokio::spawn(async move {
            open_admin_session_with_agent_token(
                &state_open,
                url_open,
                Zeroizing::new("agent-token-a".to_owned()),
                Zeroizing::new("password-a".to_owned()),
                open_epoch,
            )
            .await
        });

        // Wait until account A's management session request is in flight, then switch/logout.
        entered.notified().await;
        close_admin_session(&state).await;
        release.notify_one();

        let resp = open_task.await.unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert!(state.admin_session.lock().await.is_none());
        assert!(late_revoked.load(Ordering::SeqCst));

        mock_task.abort();
        panel_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
