//! Agent single-instance lock and `agent-instance.json` registration
//! (`apps/agent/src/instance-registry.mts`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::format_utc_iso;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInstanceRecord {
    pub schema: u32,
    pub pid: u32,
    pub started_at: String,
    pub server: String,
    pub repository: String,
    pub version: String,
}

#[derive(Debug)]
pub struct AgentInstanceRegistration {
    pub target: PathBuf,
    pub record: AgentInstanceRecord,
}

pub(crate) fn parse_record<T: serde::de::DeserializeOwned>(raw: &[u8]) -> serde_json::Result<T> {
    serde_json::from_slice(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw))
}

pub fn instance_registry_path(state_dir: &Path) -> PathBuf {
    state_dir.join("agent-instance.json")
}

#[test]
fn instance_with_or_without_utf8_bom() {
    let json = r#"{"schema":1,"pid":42,"startedAt":"2026-12-12T12:00:00.1234567Z","server":"ws://localhost","repository":"repo","version":"1"}"#;
    for prefix in ["", "\u{feff}"] {
        let raw = format!("{prefix}{json}");
        assert_eq!(
            parse_record::<AgentInstanceRecord>(raw.as_bytes())
                .unwrap()
                .pid,
            42
        );
    }
}

/// Acquires the OS-enforced exclusive lock for `state_dir`.
#[cfg(windows)]
pub fn acquire_instance_lock(
    state_dir: &Path,
) -> io::Result<eaw_win::instance_lock::AgentInstanceLock> {
    eaw_win::instance_lock::AgentInstanceLock::acquire(state_dir)
}

/// Atomically writes `agent-instance.json` in `state_dir`.
pub fn register_instance(
    state_dir: &Path,
    server: &str,
    repo: &Path,
    version: &str,
) -> io::Result<AgentInstanceRegistration> {
    let target = instance_registry_path(state_dir);
    fs::create_dir_all(state_dir)?;
    let pid = std::process::id();
    let record = AgentInstanceRecord {
        schema: 1,
        pid,
        started_at: format_utc_iso(SystemTime::now()),
        server: server.to_owned(),
        repository: repo.to_string_lossy().into_owned(),
        version: version.to_owned(),
    };
    let mut payload = serde_json::to_string(&record)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    payload.push('\n');

    let tmp = state_dir.join(format!("agent-instance.json.{pid}.tmp"));
    struct TmpCleanup(Option<PathBuf>);
    impl Drop for TmpCleanup {
        fn drop(&mut self) {
            if let Some(p) = &self.0 {
                let _ = fs::remove_file(p);
            }
        }
    }
    fs::write(&tmp, payload.as_bytes())?;
    let mut cleanup = TmpCleanup(Some(tmp.clone()));
    if let Err(err) = fs::rename(&tmp, &target) {
        if matches!(
            err.kind(),
            io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
        ) {
            let _ = fs::remove_file(&target);
            fs::rename(&tmp, &target)?;
        } else {
            return Err(err);
        }
    }
    cleanup.0 = None;
    Ok(AgentInstanceRegistration { target, record })
}

/// Removes `agent-instance.json` only if it still belongs to this process and start time.
pub fn unregister_instance(registration: &AgentInstanceRegistration) {
    let Ok(raw) = fs::read(&registration.target) else {
        return;
    };
    let Ok(current) = parse_record::<AgentInstanceRecord>(&raw) else {
        return;
    };
    if current.pid == registration.record.pid
        && current.started_at == registration.record.started_at
    {
        let _ = fs::remove_file(&registration.target);
    }
}
