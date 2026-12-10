//! Local Git recovery backup writer (`git-recovery.mts`).

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use sha2::{Digest, Sha256};

use crate::format_utc_iso;
use crate::git::run_git_sync;
use crate::tracked_fs::read_tracked_bytes_bounded;

const MAX_RECOVERY_BYTES: u64 = 16 * 1024 * 1024;

pub fn has_local_git_changes(repository: &Path, relative_path: &str) -> bool {
    run_git_sync(
        &[
            "-c",
            "core.quotepath=false",
            "status",
            "--porcelain",
            "--",
            relative_path,
        ],
        repository,
    )
    .is_ok_and(|out| out.status == 0 && !out.stdout.trim().is_empty())
}

/// Copies a locally modified tracked file into `<state_dir>/git-recovery/<sha16>/`
/// using handle-verified reading so uncommitted translator work is preserved
/// before a room enters `file-outdated` or `conflict`.
pub fn preserve_changed_file(
    repository: &Path,
    state_dir: &Path,
    relative_path: &str,
    absolute_path: &Path,
) -> Result<Option<PathBuf>, String> {
    if !has_local_git_changes(repository, relative_path) {
        return Ok(None);
    }
    let (_, bytes) = read_tracked_bytes_bounded(repository, absolute_path, MAX_RECOVERY_BYTES)
        .map_err(|e| e.to_string())?;
    let digest = hex::encode(Sha256::digest(relative_path.as_bytes()));
    let hash_dir = &digest[..16];
    let timestamp = format_utc_iso(SystemTime::now()).replace(':', "-");
    let file_name = Path::new(relative_path)
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "Invalid Git recovery path".to_owned())?;
    if file_name.contains(['/', '\\', '\0']) || file_name == "." || file_name == ".." {
        return Err("Invalid Git recovery path".into());
    }
    let directory = state_dir.join("git-recovery").join(hash_dir);
    let target = directory.join(format!("{timestamp}-{file_name}"));
    if target.parent() != Some(directory.as_path()) {
        return Err("Invalid Git recovery path".into());
    }
    fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
    fs::write(&target, &bytes).map_err(|e| e.to_string())?;
    Ok(Some(target))
}
