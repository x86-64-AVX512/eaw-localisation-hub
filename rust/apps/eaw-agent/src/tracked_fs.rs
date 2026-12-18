//! Safe handle-verified tracked repository file I/O (`packages/shared/src/text.mts`).
//!
//! On Windows, opens the file handle first and verifies both kernel-canonical
//! containment (`GetFinalPathNameByHandleW`) and file identity
//! (`GetFileInformationByHandle`) before reading or atomically replacing.

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use eaw_core::constants::is_tracked_relative_path;
use eaw_core::text::{
    dominant_line_ending, normalise_line_endings, preserve_line_endings, without_utf8_bom,
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::git::run_git_sync;

pub const MAX_TRACKED_TEXT_BYTES: u64 = 16 * 1024 * 1024;

/// Receipt returned after an atomic tracked write, binding rollback to the
/// exact canonical path and byte digest that was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrittenReceipt {
    pub canonical_rel: String,
    pub written_sha256: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackedFsError {
    ExternalChange(String),
    OutsideScope(String),
    IdentityChanged(String),
    Io(String),
}

impl fmt::Display for TrackedFsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExternalChange(m)
            | Self::OutsideScope(m)
            | Self::IdentityChanged(m)
            | Self::Io(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for TrackedFsError {}

/// Normalises path syntax lexically (resolving `.` and `..` without touching disk)
/// and returns a `/`-separated relative path if `file` is strictly inside `root`.
fn lexical_relative(root: &Path, file: &Path) -> Option<String> {
    let norm_root = lexical_clean(root);
    let norm_file = lexical_clean(file);
    let rel = strip_prefix_case_aware(&norm_root, &norm_file)?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            _ => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

fn lexical_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn strip_prefix_components(
    root: &Path,
    target: &Path,
    case_insensitive_names: bool,
) -> Option<PathBuf> {
    if let Ok(rel) = target.strip_prefix(root) {
        return Some(rel.to_path_buf());
    }
    #[cfg(windows)]
    {
        let root_norm = PathBuf::from(eaw_win::instance_lock::strip_verbatim_prefix(root));
        let target_norm = PathBuf::from(eaw_win::instance_lock::strip_verbatim_prefix(target));
        let mut root_comps = root_norm.components();
        let mut target_comps = target_norm.components();
        for rc in root_comps.by_ref() {
            let tc = target_comps.next()?;
            let equal = match (rc, tc) {
                (Component::RootDir, Component::RootDir)
                | (Component::CurDir, Component::CurDir)
                | (Component::ParentDir, Component::ParentDir) => true,
                (Component::Prefix(a), Component::Prefix(b)) => {
                    a.as_os_str().to_string_lossy().to_lowercase()
                        == b.as_os_str().to_string_lossy().to_lowercase()
                }
                (Component::Normal(a), Component::Normal(b)) => {
                    if case_insensitive_names {
                        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
                    } else {
                        a == b
                    }
                }
                _ => false,
            };
            if !equal {
                return None;
            }
        }
        let mut rel = PathBuf::new();
        for tc in target_comps {
            rel.push(tc.as_os_str());
        }
        Some(rel)
    }
    #[cfg(not(windows))]
    {
        let _ = case_insensitive_names;
        None
    }
}

fn strip_prefix_case_aware(root: &Path, target: &Path) -> Option<PathBuf> {
    strip_prefix_components(root, target, true)
}

/// Validates that `canonical_file` is strictly contained within `canonical_root`.
///
/// Both arguments must be kernel-canonical paths (`fs::canonicalize` or
/// `GetFinalPathNameByHandleW`), so directory/file components are compared with
/// exact on-disk casing (preventing cross-directory confusion on case-sensitive NTFS).
pub fn assert_canonical_containment(
    canonical_root: &Path,
    canonical_file: &Path,
    display_path: &Path,
) -> Result<String, TrackedFsError> {
    let Some(rel) = strip_prefix_components(canonical_root, canonical_file, false) else {
        return Err(TrackedFsError::OutsideScope(format!(
            "File resolves outside the configured repository: {}",
            display_path.display()
        )));
    };
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            _ => {
                return Err(TrackedFsError::OutsideScope(format!(
                    "File resolves outside the configured repository: {}",
                    display_path.display()
                )));
            }
        }
    }
    if parts.is_empty() {
        return Err(TrackedFsError::OutsideScope(format!(
            "File resolves outside the configured repository: {}",
            display_path.display()
        )));
    }
    Ok(parts.join("/"))
}

/// Validates that `absolute_path` is inside `repo_root`, matches the tracked
/// localisation pattern, and canonically resolves inside `repo_root`.
pub fn normalise_tracked_path(
    repo_root: &Path,
    absolute_path: &Path,
) -> Result<String, TrackedFsError> {
    let (full_file, _) = resolve_tracked_relative(repo_root, absolute_path)?;
    let canonical_root =
        fs::canonicalize(repo_root).map_err(|e| TrackedFsError::Io(e.to_string()))?;
    let canonical_file =
        fs::canonicalize(&full_file).map_err(|e| TrackedFsError::Io(e.to_string()))?;
    let canonical_rel = assert_canonical_containment(&canonical_root, &canonical_file, &full_file)?;
    if !is_tracked_relative_path(&canonical_rel) {
        return Err(TrackedFsError::OutsideScope(format!(
            "File canonically resolves outside the prototype scope: {canonical_rel}"
        )));
    }
    Ok(canonical_rel)
}

fn resolve_tracked_relative(
    repo_root: &Path,
    absolute_path: &Path,
) -> Result<(PathBuf, String), TrackedFsError> {
    let full_root = if repo_root.is_absolute() {
        repo_root.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| TrackedFsError::Io(e.to_string()))?
            .join(repo_root)
    };
    let full_file = if absolute_path.is_absolute() {
        absolute_path.to_path_buf()
    } else {
        full_root.join(absolute_path)
    };
    let Some(relative) = lexical_relative(&full_root, &full_file) else {
        return Err(TrackedFsError::OutsideScope(format!(
            "File is outside the configured repository: {}",
            absolute_path.display()
        )));
    };
    if !is_tracked_relative_path(&relative) {
        return Err(TrackedFsError::OutsideScope(format!(
            "File is outside the prototype scope: {relative}"
        )));
    }
    Ok((full_file, relative))
}

/// Opens a tracked file and proves via handle identity + kernel final path that
/// the opened handle refers to a regular file inside the canonical repository root.
///
/// Returns `(handle, canonical_relative_path, canonical_path, file_identity)`.
pub fn open_verified_tracked_file(
    repo_root: &Path,
    absolute_path: &Path,
    write_access: bool,
) -> Result<(File, String, PathBuf, eaw_win::file_identity::FileIdentity), TrackedFsError> {
    let (full_file, _) = resolve_tracked_relative(repo_root, absolute_path)?;
    let file = OpenOptions::new()
        .read(true)
        .write(write_access)
        .open(&full_file)
        .map_err(|e| TrackedFsError::Io(e.to_string()))?;

    let canonical_root =
        fs::canonicalize(repo_root).map_err(|e| TrackedFsError::Io(e.to_string()))?;
    let handle_path = eaw_win::file_identity::final_path_by_handle(&file)
        .map_err(|e| TrackedFsError::Io(e.to_string()))?;
    let canonical_rel = assert_canonical_containment(&canonical_root, &handle_path, &full_file)?;
    if !is_tracked_relative_path(&canonical_rel) {
        return Err(TrackedFsError::OutsideScope(format!(
            "File canonically resolves outside the prototype scope: {canonical_rel}"
        )));
    }

    let opened_id = eaw_win::file_identity::file_identity(&file)
        .map_err(|e| TrackedFsError::Io(e.to_string()))?;
    if opened_id.is_directory {
        return Err(TrackedFsError::OutsideScope(format!(
            "Tracked path is not a regular file: {}",
            full_file.display()
        )));
    }

    let recheck = File::open(&handle_path).map_err(|e| TrackedFsError::Io(e.to_string()))?;
    let current_id = eaw_win::file_identity::file_identity(&recheck)
        .map_err(|e| TrackedFsError::Io(e.to_string()))?;
    if !opened_id.same_file(&current_id) {
        return Err(TrackedFsError::IdentityChanged(format!(
            "File changed identity during secure open: {}",
            full_file.display()
        )));
    }
    Ok((file, canonical_rel, handle_path, opened_id))
}

/// Securely reads a tracked UTF-8 localisation file (bounded to `MAX_TRACKED_TEXT_BYTES`,
/// lossy UTF-8 matching Node.js) and returns `(relative_path, text)`.
pub fn read_tracked_text_file_with_relative(
    repo_root: &Path,
    absolute_path: &Path,
) -> Result<(String, String), TrackedFsError> {
    let (mut file, relative, _, opened_id) =
        open_verified_tracked_file(repo_root, absolute_path, false)?;
    if opened_id.size > MAX_TRACKED_TEXT_BYTES {
        return Err(TrackedFsError::Io(
            "Tracked file exceeds maximum allowed size.".into(),
        ));
    }
    let mut raw =
        Vec::with_capacity((opened_id.size as usize).min(MAX_TRACKED_TEXT_BYTES as usize));
    let mut limited = (&mut file).take(MAX_TRACKED_TEXT_BYTES + 1);
    limited
        .read_to_end(&mut raw)
        .map_err(|e| TrackedFsError::Io(e.to_string()))?;
    if raw.len() as u64 > MAX_TRACKED_TEXT_BYTES {
        return Err(TrackedFsError::Io(
            "Tracked file exceeds maximum allowed size.".into(),
        ));
    }
    let text = String::from_utf8(raw).map_err(|_| {
        TrackedFsError::Io(format!(
            "Файл локализации содержит некорректные байты UTF-8: {relative}"
        ))
    })?;
    Ok((relative, text))
}

/// Securely reads a tracked strict-UTF-8 localisation file (bounded).
pub fn read_tracked_text_file(
    repo_root: &Path,
    absolute_path: &Path,
) -> Result<String, TrackedFsError> {
    Ok(read_tracked_text_file_with_relative(repo_root, absolute_path)?.1)
}

/// Securely reads raw bytes of a tracked file up to `max_bytes`, verifying the
/// file did not change size or timestamps during the read.
pub fn read_tracked_bytes_bounded(
    repo_root: &Path,
    absolute_path: &Path,
    max_bytes: u64,
) -> Result<(String, Vec<u8>), TrackedFsError> {
    let (mut file, relative, _, opened_id) =
        open_verified_tracked_file(repo_root, absolute_path, false)?;
    if opened_id.size > max_bytes {
        return Err(TrackedFsError::Io(
            "Localisation file exceeds the analysis size limit.".into(),
        ));
    }
    let mut bytes = Vec::with_capacity((opened_id.size as usize).min(max_bytes as usize));
    let mut limited = (&mut file).take(max_bytes + 1);
    limited
        .read_to_end(&mut bytes)
        .map_err(|e| TrackedFsError::Io(e.to_string()))?;
    let after_id = eaw_win::file_identity::file_identity(&file)
        .map_err(|e| TrackedFsError::Io(e.to_string()))?;
    if !after_id.unchanged_from(&opened_id) || bytes.len() as u64 != opened_id.size {
        return Err(TrackedFsError::ExternalChange(
            "File changed during analysis.".into(),
        ));
    }
    Ok((relative, bytes))
}

fn eol_cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn clear_tracked_line_ending_preferences() {
    if let Ok(mut guard) = eol_cache().lock() {
        guard.clear();
    }
}

fn preferred_tracked_line_ending(
    repo_root: &Path,
    relative_path: &str,
    current_text: &str,
) -> String {
    let current_ending = dominant_line_ending(current_text);
    if !current_ending.is_empty() && current_ending != "\n" {
        return current_ending.to_owned();
    }
    let cache_key = format!("{}\0{relative_path}", repo_root.display());
    if let Ok(guard) = eol_cache().lock()
        && let Some(cached) = guard.get(&cache_key)
    {
        return cached.clone();
    }

    let computed = compute_git_eol_preference(repo_root, relative_path, current_ending);
    if let Ok(mut guard) = eol_cache().lock() {
        guard.insert(cache_key, computed.clone());
    }
    computed
}

fn compute_git_eol_preference(
    repo_root: &Path,
    relative_path: &str,
    current_ending: &str,
) -> String {
    let attrs = run_git_sync(
        &["check-attr", "-z", "eol", "text", "--", relative_path],
        repo_root,
    )
    .ok()
    .filter(|o| o.status == 0)
    .map(|o| o.stdout)
    .unwrap_or_default();

    let fields: Vec<&str> = attrs.split('\0').collect();
    let mut eol_attr = "";
    let mut text_attr = "";
    for chunk in fields.as_chunks::<3>().0 {
        match chunk[1] {
            "eol" => eol_attr = chunk[2],
            "text" => text_attr = chunk[2],
            _ => {}
        }
    }
    if eol_attr == "crlf" {
        return "\r\n".into();
    }
    if eol_attr == "lf" {
        return "\n".into();
    }
    if !matches!(text_attr, "set" | "auto") {
        return current_ending.to_owned();
    }

    let auto_crlf = run_git_sync(&["config", "--get", "core.autocrlf"], repo_root)
        .ok()
        .filter(|o| o.status == 0)
        .map(|o| o.stdout.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if auto_crlf == "true" {
        return "\r\n".into();
    }
    if auto_crlf == "input" {
        return "\n".into();
    }

    let core_eol = run_git_sync(&["config", "--get", "core.eol"], repo_root)
        .ok()
        .filter(|o| o.status == 0)
        .map(|o| o.stdout.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if core_eol == "crlf" {
        return "\r\n".into();
    }
    if core_eol == "lf" {
        return "\n".into();
    }

    if cfg!(windows) {
        "\r\n".into()
    } else {
        "\n".into()
    }
}

/// Atomically writes `text` to a tracked repository file with handle-identity
/// verification, canonical-path guard, expected-content guard, EOL preservation,
/// size bound check, `sync_all`, and atomic rename (never unlinking destination).
///
/// `before_recheck` runs after staging/syncing the temp file and BEFORE the
/// final target-handle identity verification (suitable for slower checks such as
/// verifying Git HEAD). `before_commit` runs AFTER the final identity check
/// directly before `fs::rename` and should be a fast, non-blocking check
/// (such as live role/session validity).
pub fn write_tracked_text_file_checked<G, P, F>(
    repo_root: &Path,
    absolute_path: &Path,
    text: &str,
    expected_text: Option<&str>,
    check_canonical_rel: G,
    before_recheck: P,
    before_commit: F,
) -> Result<Option<WrittenReceipt>, TrackedFsError>
where
    G: FnOnce(&str) -> Result<(), TrackedFsError>,
    P: FnOnce(&str) -> Result<bool, TrackedFsError>,
    F: FnOnce(&str) -> Result<bool, TrackedFsError>,
{
    let (full_file, _) = resolve_tracked_relative(repo_root, absolute_path)?;
    let (mut handle, canonical_rel, canonical_file, opened_id) =
        open_verified_tracked_file(repo_root, &full_file, true)?;
    check_canonical_rel(&canonical_rel)?;

    if opened_id.size > MAX_TRACKED_TEXT_BYTES {
        return Err(TrackedFsError::Io(
            "Tracked file exceeds maximum allowed size.".into(),
        ));
    }
    let mut raw_current =
        Vec::with_capacity((opened_id.size as usize).min(MAX_TRACKED_TEXT_BYTES as usize));
    let mut limited = (&mut handle).take(MAX_TRACKED_TEXT_BYTES + 1);
    limited
        .read_to_end(&mut raw_current)
        .map_err(|e| TrackedFsError::Io(e.to_string()))?;
    if raw_current.len() as u64 > MAX_TRACKED_TEXT_BYTES {
        return Err(TrackedFsError::Io(
            "Tracked file exceeds maximum allowed size.".into(),
        ));
    }
    let current = String::from_utf8(raw_current).map_err(|_| {
        TrackedFsError::Io(format!(
            "Файл локализации содержит некорректные байты UTF-8 и не может быть безопасно перезаписан: {canonical_rel}"
        ))
    })?;

    if let Some(expected) = expected_text
        && normalise_line_endings(without_utf8_bom(&current)) != expected
    {
        return Err(TrackedFsError::ExternalChange(format!(
            "File changed before materialisation: {}",
            full_file.display()
        )));
    }

    let preferred_ending = preferred_tracked_line_ending(repo_root, &canonical_rel, &current);
    let materialised = preserve_line_endings(text, &current, &preferred_ending);
    if materialised == current {
        return Ok(None);
    }
    if materialised.len() as u64 > MAX_TRACKED_TEXT_BYTES {
        return Err(TrackedFsError::Io(
            "Materialised file exceeds maximum allowed size.".into(),
        ));
    }

    let written_bytes = materialised.as_bytes();
    let written_sha256: [u8; 32] = Sha256::digest(written_bytes).into();
    let replaced = atomic_replace_tracked_file(
        repo_root,
        &full_file,
        handle,
        &canonical_rel,
        &canonical_file,
        opened_id,
        written_bytes,
        before_recheck,
        before_commit,
    )?;
    if replaced {
        Ok(Some(WrittenReceipt {
            canonical_rel,
            written_sha256,
        }))
    } else {
        Ok(None)
    }
}

/// Atomically writes `text` to a tracked repository file.
pub fn write_tracked_text_file<F>(
    repo_root: &Path,
    absolute_path: &Path,
    text: &str,
    expected_text: Option<&str>,
    is_current: F,
) -> Result<bool, TrackedFsError>
where
    F: FnOnce() -> bool,
{
    Ok(write_tracked_text_file_checked(
        repo_root,
        absolute_path,
        text,
        expected_text,
        |_| Ok(()),
        |_| Ok(true),
        |_| Ok(is_current()),
    )?
    .is_some())
}

/// Atomically restores exact `original_bytes` to a tracked file during rollback,
/// without running line-ending conversion, after verifying both the canonical
/// relative path and exact SHA-256 byte digest recorded in `receipt`.
pub fn restore_tracked_raw_bytes(
    repo_root: &Path,
    absolute_path: &Path,
    original_bytes: &[u8],
    receipt: &WrittenReceipt,
) -> Result<bool, TrackedFsError> {
    let (full_file, _) = resolve_tracked_relative(repo_root, absolute_path)?;
    let (mut handle, actual_rel, canonical_file, opened_id) =
        open_verified_tracked_file(repo_root, &full_file, true)?;
    if actual_rel != receipt.canonical_rel {
        return Err(TrackedFsError::IdentityChanged(format!(
            "Canonical path changed before rollback: {} -> {actual_rel}",
            receipt.canonical_rel
        )));
    }
    let mut raw_current = Vec::new();
    let cap = MAX_TRACKED_TEXT_BYTES.max(original_bytes.len() as u64);
    (&mut handle)
        .take(cap.saturating_add(1))
        .read_to_end(&mut raw_current)
        .map_err(|e| TrackedFsError::Io(e.to_string()))?;
    if raw_current.len() as u64 > cap {
        return Err(TrackedFsError::Io(
            "Tracked file exceeds maximum allowed size during rollback.".into(),
        ));
    }
    let current_sha256: [u8; 32] = Sha256::digest(&raw_current).into();
    if current_sha256 != receipt.written_sha256 {
        return Err(TrackedFsError::ExternalChange(format!(
            "File bytes changed before rollback: {}",
            full_file.display()
        )));
    }
    if raw_current == original_bytes {
        return Ok(false);
    }
    atomic_replace_tracked_file(
        repo_root,
        &full_file,
        handle,
        &actual_rel,
        &canonical_file,
        opened_id,
        original_bytes,
        |_| Ok(true),
        |_| Ok(true),
    )
}

#[allow(clippy::too_many_arguments)]
fn atomic_replace_tracked_file<P, F>(
    repo_root: &Path,
    full_file: &Path,
    handle: File,
    canonical_rel: &str,
    canonical_file: &Path,
    opened_id: eaw_win::file_identity::FileIdentity,
    payload: &[u8],
    before_recheck: P,
    before_commit: F,
) -> Result<bool, TrackedFsError>
where
    P: FnOnce(&str) -> Result<bool, TrackedFsError>,
    F: FnOnce(&str) -> Result<bool, TrackedFsError>,
{
    let parent = canonical_file
        .parent()
        .ok_or_else(|| TrackedFsError::Io("Tracked file has no parent directory".into()))?;
    let file_name = canonical_file
        .file_name()
        .ok_or_else(|| TrackedFsError::Io("Tracked file has no filename".into()))?
        .to_string_lossy();
    let temp_path = parent.join(format!(".{file_name}.{}.tmp", Uuid::new_v4()));

    struct TempCleanup(Option<PathBuf>);
    impl Drop for TempCleanup {
        fn drop(&mut self) {
            if let Some(p) = &self.0 {
                let _ = fs::remove_file(p);
            }
        }
    }
    let mut cleanup = TempCleanup(Some(temp_path.clone()));

    {
        let mut staged = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .map_err(|e| TrackedFsError::Io(e.to_string()))?;
        staged
            .write_all(payload)
            .map_err(|e| TrackedFsError::Io(e.to_string()))?;
        staged
            .sync_all()
            .map_err(|e| TrackedFsError::Io(e.to_string()))?;
    }

    // Run any slower caller check (e.g., Git HEAD verification) BEFORE releasing
    // the handle and re-verifying file identity so concurrent editor saves during
    // that check are still caught below.
    if !before_recheck(canonical_rel)? {
        return Ok(false);
    }

    // Release handle before atomic replace on Windows, then immediately re-verify
    // canonical containment and exact file identity + timestamps.
    drop(handle);

    let recheck = File::open(full_file).map_err(|e| TrackedFsError::Io(e.to_string()))?;
    let latest_path = eaw_win::file_identity::final_path_by_handle(&recheck)
        .map_err(|e| TrackedFsError::Io(e.to_string()))?;
    let canonical_root =
        fs::canonicalize(repo_root).map_err(|e| TrackedFsError::Io(e.to_string()))?;
    let latest_rel = assert_canonical_containment(&canonical_root, &latest_path, full_file)?;
    if !is_tracked_relative_path(&latest_rel) {
        return Err(TrackedFsError::OutsideScope(format!(
            "File canonically resolves outside the prototype scope: {latest_rel}"
        )));
    }
    let latest_id = eaw_win::file_identity::file_identity(&recheck)
        .map_err(|e| TrackedFsError::Io(e.to_string()))?;
    drop(recheck);

    if latest_path != canonical_file || !latest_id.unchanged_from(&opened_id) {
        return Err(TrackedFsError::IdentityChanged(format!(
            "File changed during atomic write: {}",
            full_file.display()
        )));
    }

    // Run fast in-memory authorization check right after handle re-verification,
    // immediately before `fs::rename`.
    if !before_commit(&latest_rel)? {
        return Ok(false);
    }

    // Never unlink destination as fallback: failed replace preserves the old file intact.
    fs::rename(&temp_path, canonical_file).map_err(|e| {
        if e.kind() == io::ErrorKind::PermissionDenied {
            TrackedFsError::Io(format!(
                "Could not replace tracked file (locked or denied): {}",
                full_file.display()
            ))
        } else {
            TrackedFsError::Io(e.to_string())
        }
    })?;
    cleanup.0 = None;
    Ok(true)
}
