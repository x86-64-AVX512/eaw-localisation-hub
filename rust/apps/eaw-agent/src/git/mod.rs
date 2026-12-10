//! Local Git executable discovery and subprocess runner (`git-executable.mts`).

pub mod context;
pub mod history;
pub mod recovery;

use std::collections::HashSet;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use tokio::io::AsyncReadExt;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone)]
pub struct GitOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

fn cached_executable() -> &'static Mutex<Option<PathBuf>> {
    static CACHE: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

pub fn reset_git_executable_for_tests() {
    if let Ok(mut guard) = cached_executable().lock() {
        *guard = None;
    }
}

fn natural_cmp_desc(left: &str, right: &str) -> std::cmp::Ordering {
    fn key(s: &str) -> Vec<(bool, u64, String)> {
        let mut parts = Vec::new();
        let mut chars = s.chars().peekable();
        while let Some(&ch) = chars.peek() {
            if ch.is_ascii_digit() {
                let mut num = 0u64;
                while let Some(&d) = chars.peek() {
                    if let Some(digit) = d.to_digit(10) {
                        num = num.saturating_mul(10).saturating_add(u64::from(digit));
                        chars.next();
                    } else {
                        break;
                    }
                }
                parts.push((true, num, String::new()));
            } else {
                let mut text = String::new();
                while let Some(&c) = chars.peek() {
                    if c.is_ascii_digit() {
                        break;
                    }
                    text.push(c.to_ascii_lowercase());
                    chars.next();
                }
                parts.push((false, 0, text));
            }
        }
        parts
    }
    key(right).cmp(&key(left))
}

fn github_desktop_candidates(local_appdata: Option<&str>) -> Vec<PathBuf> {
    let Some(local) = local_appdata.filter(|s| !s.trim().is_empty()) else {
        return Vec::new();
    };
    let root = PathBuf::from(local).join("GitHubDesktop");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut versions: Vec<String> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| name.starts_with("app-"))
        .collect();
    versions.sort_by(|a, b| natural_cmp_desc(a, b));
    let mut out = Vec::new();
    for version in versions {
        let bundled = root.join(version).join("resources").join("app").join("git");
        out.push(bundled.join("cmd").join("git.exe"));
        out.push(bundled.join("mingw64").join("bin").join("git.exe"));
    }
    out
}

pub fn git_executable_candidates() -> Vec<PathBuf> {
    let mut raw = Vec::new();
    if let Ok(explicit) = std::env::var("EAW_HUB_GIT")
        && !explicit.trim().is_empty()
    {
        raw.push(PathBuf::from(explicit.trim()));
    }
    raw.push(PathBuf::from("git"));
    if cfg!(windows) {
        let local_appdata = std::env::var("LOCALAPPDATA").ok();
        raw.extend(github_desktop_candidates(local_appdata.as_deref()));
        for env_key in [
            "LOCALAPPDATA",
            "ProgramFiles",
            "ProgramW6432",
            "ProgramFiles(x86)",
        ] {
            if let Ok(root) = std::env::var(env_key)
                && !root.trim().is_empty()
            {
                let base = if env_key == "LOCALAPPDATA" {
                    PathBuf::from(root).join("Programs")
                } else {
                    PathBuf::from(root)
                };
                raw.push(base.join("Git").join("cmd").join("git.exe"));
            }
        }
    }
    let mut seen = HashSet::new();
    let mut deduped = Vec::new();
    for candidate in raw {
        let key = candidate.to_string_lossy().to_lowercase();
        if seen.insert(key) {
            deduped.push(candidate);
        }
    }
    deduped
}

fn probe_git(candidate: &Path) -> bool {
    let mut cmd = Command::new(candidate);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.status().is_ok_and(|s| s.success())
}

pub fn discover_git_executable() -> io::Result<PathBuf> {
    for candidate in git_executable_candidates() {
        if probe_git(&candidate) {
            return Ok(candidate);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "Git не найден. Установите Git for Windows либо GitHub Desktop и полностью перезапустите Desktop Agent.",
    ))
}

pub fn git_executable() -> io::Result<PathBuf> {
    if let Ok(guard) = cached_executable().lock()
        && let Some(path) = guard.as_ref()
    {
        return Ok(path.clone());
    }
    let found = discover_git_executable()?;
    if let Ok(mut guard) = cached_executable().lock() {
        *guard = Some(found.clone());
    }
    Ok(found)
}

const DEFAULT_MAX_SYNC_STDOUT_BYTES: usize = 32 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 256 * 1024;

fn drain_bounded_sync<R: Read>(mut reader: R, cap: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    while let Ok(n) = reader.read(&mut chunk) {
        if n == 0 {
            break;
        }
        let room = cap.saturating_sub(out.len());
        if room > 0 {
            out.extend_from_slice(&chunk[..n.min(room)]);
        }
    }
    out
}

fn apply_non_interactive_env(cmd: &mut Command) {
    let ssh = std::env::var("GIT_SSH_COMMAND")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "ssh".to_owned());
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "Never")
        .env("GIT_SSH_COMMAND", format!("{ssh} -o BatchMode=yes"));
}

fn apply_non_interactive_env_async(cmd: &mut tokio::process::Command) {
    let ssh = std::env::var("GIT_SSH_COMMAND")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "ssh".to_owned());
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "Never")
        .env("GIT_SSH_COMMAND", format!("{ssh} -o BatchMode=yes"));
}

pub fn run_git_sync_bounded(
    args: &[&str],
    cwd: &Path,
    max_stdout_bytes: usize,
) -> io::Result<GitOutput> {
    run_git_sync_impl(args, cwd, max_stdout_bytes, false)
}

pub fn run_git_sync_non_interactive(
    args: &[&str],
    cwd: &Path,
    max_stdout_bytes: usize,
) -> io::Result<GitOutput> {
    run_git_sync_impl(args, cwd, max_stdout_bytes, true)
}

fn run_git_sync_impl(
    args: &[&str],
    cwd: &Path,
    max_stdout_bytes: usize,
    non_interactive: bool,
) -> io::Result<GitOutput> {
    let exe = git_executable()?;
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if non_interactive {
        apply_non_interactive_env(&mut cmd);
    }
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd.spawn()?;
    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("Git stdout pipe unavailable"))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("Git stderr pipe unavailable"))?;

    let stderr_thread =
        std::thread::spawn(move || drain_bounded_sync(stderr_pipe, MAX_STDERR_BYTES));

    let mut stdout_buf = Vec::new();
    let mut limited = stdout_pipe.take((max_stdout_bytes as u64).saturating_add(1));
    let read_res = limited.read_to_end(&mut stdout_buf);
    drop(limited);

    if read_res.is_err() || stdout_buf.len() > max_stdout_bytes {
        let _ = child.kill();
        let _ = child.wait();
        let _ = stderr_thread.join();
        read_res?;
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Git output exceeds maximum allowed size",
        ));
    }

    let status = child.wait()?;
    let stderr_buf = stderr_thread.join().unwrap_or_default();
    Ok(GitOutput {
        status: status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&stdout_buf).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_buf).into_owned(),
    })
}

pub fn run_git_sync(args: &[&str], cwd: &Path) -> io::Result<GitOutput> {
    run_git_sync_bounded(args, cwd, DEFAULT_MAX_SYNC_STDOUT_BYTES)
}

async fn read_stdout_bounded_async<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    max_stdout_bytes: usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut buf = Vec::new();
    let mut limited = reader.take((max_stdout_bytes as u64).saturating_add(1));
    limited.read_to_end(&mut buf).await?;
    if buf.len() > max_stdout_bytes {
        Ok(None)
    } else {
        Ok(Some(buf))
    }
}

async fn drain_bounded_async<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    cap: usize,
) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let room = cap.saturating_sub(out.len());
        if room > 0 {
            out.extend_from_slice(&chunk[..n.min(room)]);
        }
    }
    Ok(out)
}

pub async fn run_git_async(
    args: &[&str],
    cwd: &Path,
    timeout: Duration,
    max_stdout_bytes: usize,
) -> io::Result<GitOutput> {
    run_git_async_impl(args, cwd, timeout, max_stdout_bytes, false).await
}

pub async fn run_git_async_non_interactive(
    args: &[&str],
    cwd: &Path,
    timeout: Duration,
    max_stdout_bytes: usize,
) -> io::Result<GitOutput> {
    run_git_async_impl(args, cwd, timeout, max_stdout_bytes, true).await
}

async fn run_git_async_impl(
    args: &[&str],
    cwd: &Path,
    timeout: Duration,
    max_stdout_bytes: usize,
    non_interactive: bool,
) -> io::Result<GitOutput> {
    let exe = git_executable()?;
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if non_interactive {
        apply_non_interactive_env_async(&mut cmd);
    }
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd.spawn()?;
    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("Git stdout pipe unavailable"))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("Git stderr pipe unavailable"))?;

    struct AbortOnDrop<T>(Option<tokio::task::JoinHandle<T>>);
    impl<T> Drop for AbortOnDrop<T> {
        fn drop(&mut self) {
            if let Some(handle) = self.0.take() {
                handle.abort();
            }
        }
    }

    let io_fut = async {
        let mut stderr_guard = AbortOnDrop(Some(tokio::spawn(drain_bounded_async(
            stderr_pipe,
            MAX_STDERR_BYTES,
        ))));
        let stdout_res = read_stdout_bounded_async(stdout_pipe, max_stdout_bytes).await;
        match stdout_res {
            Ok(Some(stdout_buf)) => {
                let status = child.wait().await?;
                let stderr_buf = match stderr_guard.0.as_mut() {
                    Some(handle) => handle.await.ok().and_then(Result::ok).unwrap_or_default(),
                    None => Vec::new(),
                };
                stderr_guard.0 = None;
                Ok(GitOutput {
                    status: status.code().unwrap_or(-1),
                    stdout: String::from_utf8_lossy(&stdout_buf).into_owned(),
                    stderr: String::from_utf8_lossy(&stderr_buf).into_owned(),
                })
            }
            Ok(None) => {
                let _ = child.start_kill();
                drop(stderr_guard);
                let _ = child.wait().await;
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Git output exceeds maximum allowed size",
                ))
            }
            Err(err) => {
                let _ = child.start_kill();
                drop(stderr_guard);
                let _ = child.wait().await;
                Err(err)
            }
        }
    };

    tokio::time::timeout(timeout, io_fut)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Git command timed out"))?
}
