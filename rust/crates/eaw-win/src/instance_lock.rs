//! Exclusive single-instance Agent lock backed by a Windows Named Pipe.
//!
//! Uses the same pipe namespace as `apps/agent/src/instance-registry.mts`
//! (`\\.\pipe\eaw-hub-agent-<sha256(lowercase_canonical_state_dir)>`) so a
//! native Rust Agent and a Node.js Agent cannot run concurrently on the same
//! state directory. The OS kernel automatically releases the pipe on process
//! termination, including forced termination.

use std::io;
use std::path::Path;

use sha2::{Digest, Sha256};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY, HANDLE, INVALID_HANDLE_VALUE,
};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows::Win32::System::Pipes::{
    CreateNamedPipeW, PIPE_NOWAIT, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
};
use windows::core::HSTRING;

/// Strips the Windows verbatim prefix (`\\?\` or `\\?\UNC\`) so the canonical
/// path matches Node.js `fs.realpath` output on Windows.
pub fn strip_verbatim_prefix(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        stripped.to_owned()
    } else {
        raw.into_owned()
    }
}

/// Computes the exact Named Pipe address used for `state_dir`.
pub fn pipe_name_for_state_dir(state_dir: &Path) -> io::Result<String> {
    std::fs::create_dir_all(state_dir)?;
    let canonical = std::fs::canonicalize(state_dir)?;
    let identity = strip_verbatim_prefix(&canonical).to_lowercase();
    let digest = hex::encode(Sha256::digest(identity.as_bytes()));
    Ok(format!(r"\\.\pipe\eaw-hub-agent-{digest}"))
}

#[derive(Debug)]
pub struct AgentInstanceLock {
    handle: HANDLE,
    pipe_name: String,
}

// SAFETY: A Windows Named Pipe HANDLE is an OS kernel handle not tied to a
// specific thread and can be transferred across threads before CloseHandle.
unsafe impl Send for AgentInstanceLock {}

impl AgentInstanceLock {
    pub fn acquire(state_dir: &Path) -> io::Result<Self> {
        let pipe_name = pipe_name_for_state_dir(state_dir)?;
        let wide = HSTRING::from(&pipe_name);
        // SAFETY: `wide` is NUL-terminated and lives across CreateNamedPipeW.
        // FILE_FLAG_FIRST_PIPE_INSTANCE guarantees atomic exclusion; PIPE_REJECT_REMOTE_CLIENTS
        // prevents remote SMB access.
        let handle = unsafe {
            CreateNamedPipeW(
                &wide,
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                0,
                0,
                0,
                None,
            )
        };
        if handle.is_invalid() || handle == INVALID_HANDLE_VALUE {
            let err = io::Error::last_os_error();
            if matches!(
                err.raw_os_error(),
                Some(code)
                    if code == ERROR_ACCESS_DENIED.0 as i32 || code == ERROR_PIPE_BUSY.0 as i32
            ) {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "Desktop Agent is already running for this state directory",
                ));
            }
            return Err(err);
        }
        Ok(Self { handle, pipe_name })
    }

    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }
}

impl Drop for AgentInstanceLock {
    fn drop(&mut self) {
        if !self.handle.is_invalid() && self.handle != INVALID_HANDLE_VALUE {
            // SAFETY: This guard uniquely owns the kernel handle returned by CreateNamedPipeW.
            let _ = unsafe { CloseHandle(self.handle) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquires_and_blocks_duplicate_instance_lock_until_dropped() {
        let dir = std::env::temp_dir().join(format!("eaw-win-lock-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = AgentInstanceLock::acquire(&dir).expect("first lock succeeds");
        assert!(first.pipe_name().starts_with(r"\\.\pipe\eaw-hub-agent-"));

        let second = AgentInstanceLock::acquire(&dir);
        assert!(second.is_err());
        assert_eq!(second.unwrap_err().kind(), io::ErrorKind::AddrInUse);

        drop(first);
        let third = AgentInstanceLock::acquire(&dir).expect("lock re-acquirable after drop");
        drop(third);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
