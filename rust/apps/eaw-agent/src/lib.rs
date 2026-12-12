//! EaW Localisation Hub native Desktop Agent.
//!
//! - Stage 2B-1: core OS, Git, handle-verified tracked-FS, diff cache, parallel
//!   key indexer, RU/EN audit, and transactional key-replacement workflow.
//! - Stage 2B-2: loopback Axum HTTP/WS Review server with strict CSP, CLI v1 API,
//!   Review endpoint/host launcher, session & Credential Manager helpers,
//!   non-interactive Git repository sync, and Codex/DeepSeek/Kimi proofreading RPC.
//! - Stage 2B-3: live Hub, CRDT document rooms, checkout coordination, disk
//!   reconciliation and file watching.

#![forbid(unsafe_code)]

pub mod agent_hub;
pub mod backup_client;
pub mod checkout_gate;
pub mod cli_api;
mod cli_commands;
pub mod client_updater;
pub mod codex;
pub mod config;
pub mod crdt;
mod desktop_commands;
pub use desktop_commands::{AGENT_START_GATE_MUTEX, UPDATE_STOPPING_EVENT, install_codex};
pub mod diff_cache;
mod document;
mod document_actions;
mod document_disk;
mod document_recovery;
pub mod git;
pub mod instance_registry;
pub mod localisation;
mod panel_admin;
pub mod panel_server;
pub mod repo_sync;
pub mod review_host;
pub mod review_launcher;
pub mod review_server;
pub mod session;
mod ticket_workflow;
pub mod tracked_fs;
pub mod tray;

use std::time::{SystemTime, UNIX_EPOCH};

/// Formats a `SystemTime` as a UTC ISO-8601 timestamp (`YYYY-MM-DDTHH:MM:SS.sssZ`)
/// without external date/time crate dependencies.
pub fn format_utc_iso(time: SystemTime) -> String {
    let duration = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = duration.as_secs();
    let millis = duration.subsec_millis();
    let days = (total_secs / 86_400) as i64;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil-from-days algorithm (exact Gregorian calendar).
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

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}
