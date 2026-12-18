use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use eaw_core::constants::MAX_MESSAGE_BYTES;
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

const DIRECTORY: &str = "native-pending-document-updates";
const LEGACY_DIRECTORY: &str = "pending-document-updates";

fn workspace_prefix(repo: &Path, workspace: &str) -> String {
    hex::encode(Sha256::digest(json!([repo, workspace]).to_string()))
}

fn strip_windows_verbatim(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.into_owned()
    };
    if cfg!(windows) {
        let normalized = stripped.replace('/', "\\");
        // Match Node.js `path.resolve`: trim trailing separator except drive root (`C:\`).
        if normalized.len() > 3 && normalized.ends_with('\\') {
            normalized.trim_end_matches('\\').to_owned()
        } else {
            normalized
        }
    } else if stripped.len() > 1 && stripped.ends_with('/') {
        stripped.trim_end_matches('/').to_owned()
    } else {
        stripped
    }
}

/// Returns candidate strings matching Node.js `path.resolve(repo)` so legacy JS
/// `pending-document-updates` files written before the Rust cutover are discovered.
pub(crate) fn legacy_repo_candidates(repo: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_unique = |candidate: String| {
        if !candidate.is_empty() && !out.iter().any(|existing| existing == &candidate) {
            out.push(candidate);
        }
    };
    if let Ok(abs) = std::path::absolute(repo) {
        push_unique(strip_windows_verbatim(&abs));
    }
    push_unique(strip_windows_verbatim(repo));
    if let Ok(canon) = fs::canonicalize(repo) {
        push_unique(strip_windows_verbatim(&canon));
    }
    out
}

pub(crate) fn canonical_server_id(server: &str) -> String {
    let trimmed = server.trim();
    if let Ok(parsed) = url::Url::parse(trimmed) {
        parsed.as_str().trim_end_matches('/').to_owned()
    } else {
        trimmed.trim_end_matches('/').to_owned()
    }
}

pub(crate) fn legacy_server_candidates(server: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_unique = |candidate: String| {
        if !candidate.is_empty() && !out.iter().any(|existing| existing == &candidate) {
            out.push(candidate);
        }
    };
    let trimmed = server.trim();
    if trimmed.is_empty() {
        return out;
    }
    push_unique(canonical_server_id(trimmed));
    push_unique(trimmed.to_owned());
    let without_slash = trimmed.trim_end_matches('/');
    push_unique(without_slash.to_owned());
    push_unique(format!("{without_slash}/"));
    if let Ok(parsed) = url::Url::parse(trimmed) {
        let canonical = parsed.as_str();
        push_unique(canonical.to_owned());
        push_unique(canonical.trim_end_matches('/').to_owned());
    }
    out
}

pub(crate) fn legacy_update_filename(
    repo_candidate: &str,
    server: &str,
    document_id: &str,
) -> String {
    let digest = hex::encode(Sha256::digest(
        json!([repo_candidate, server, document_id]).to_string(),
    ));
    format!("{digest}.update")
}

pub(crate) fn has_pending_update(state: &Path, repo: &Path, workspace: &str) -> bool {
    let prefix = workspace_prefix(repo, workspace);
    let ws_prefix = format!("ws-{prefix}-");
    let legacy_native_prefix = format!("{prefix}-");
    fs::read_dir(state.join(DIRECTORY)).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            entry.file_name().to_str().is_some_and(|name| {
                name.ends_with(".update")
                    && (name.starts_with(&ws_prefix) || name.starts_with(&legacy_native_prefix))
            })
        })
    })
}

/// Migrates pre-3E-5 native workspace recovery files (`{prefix}-{hash}.update`) whose
/// hash matches a tracked repository file for `(server, account, workspace)` onto the
/// explicit `ws-{prefix}-{canon_id}.update` naming scheme, and logs diagnostics for any
/// remaining unrecognized legacy native files.
pub(crate) fn migrate_legacy_native_updates(
    state: &Path,
    repo: &Path,
    workspace: &str,
    server: &str,
    account: &str,
) {
    let dir = state.join(DIRECTORY);
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    let prefix = workspace_prefix(repo, workspace);
    let legacy_native_prefix = format!("{prefix}-");
    let legacy_files: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if name.starts_with(&legacy_native_prefix) && name.ends_with(".update") {
                Some((name, entry.path()))
            } else {
                None
            }
        })
        .collect();
    if legacy_files.is_empty() {
        return;
    }
    let canon_server = canonical_server_id(server);
    let server_candidates = legacy_server_candidates(server);
    let mut known_workspace: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    if let Ok(output) = std::process::Command::new("git")
        .args(["ls-files", "-z", "--", "localisation"])
        .current_dir(repo)
        .output()
        && output.status.success()
    {
        let raw = String::from_utf8_lossy(&output.stdout);
        for rel in raw.split('\0') {
            if !eaw_core::constants::is_tracked_relative_path(rel) {
                continue;
            }
            let doc_id = format!("{workspace}:{rel}");
            let canon_id = hex::encode(Sha256::digest(
                json!([&canon_server, account, &doc_id]).to_string(),
            ));
            let target_name = format!("ws-{prefix}-{canon_id}.update");
            for srv in &server_candidates {
                let alt_id =
                    hex::encode(Sha256::digest(json!([srv, account, &doc_id]).to_string()));
                known_workspace.insert(format!("{prefix}-{alt_id}.update"), target_name.clone());
            }
        }
    }
    for (name, path) in legacy_files {
        if let Some(target_name) = known_workspace.get(&name) {
            let target = dir.join(target_name);
            if !target.exists() {
                let _ = fs::rename(&path, &target);
            }
        } else {
            eprintln!(
                "[agent] Unrecognized legacy native recovery file blocks Git Sync until opened or archived: {}",
                path.display()
            );
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SaveOutcome {
    Saved(LoadedSource),
    ChangedOnDisk,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClearOutcome {
    Cleared,
    ChangedOnDisk,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QuarantineOutcome {
    pub moved: Vec<PathBuf>,
    pub changed_on_disk: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LoadedSource {
    pub path: PathBuf,
    pub digest: [u8; 32],
}

pub(crate) struct LoadedPendingUpdates {
    pub updates: Vec<Vec<u8>>,
    pub sources: Vec<LoadedSource>,
}

#[derive(Debug)]
pub(crate) enum PersistError {
    Oversized(String),
    Io(String),
    MergedNeedResync(String),
}

impl std::fmt::Display for PersistError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Oversized(msg) | Self::Io(msg) | Self::MergedNeedResync(msg) => f.write_str(msg),
        }
    }
}

#[derive(Clone)]
pub(crate) struct PendingUpdate {
    native_path: PathBuf,
    extra_read_paths: Vec<PathBuf>,
}

impl PendingUpdate {
    pub(crate) fn new(
        state: &Path,
        repo: &Path,
        workspace: &str,
        server: &str,
        account: &str,
        document: &str,
    ) -> Self {
        let is_ticket = document.starts_with("ticket-");
        let prefix = workspace_prefix(repo, workspace);
        let native_dir = state.join(DIRECTORY);
        let canon_server = canonical_server_id(server);
        let canon_id = hex::encode(Sha256::digest(
            json!([&canon_server, account, document]).to_string(),
        ));
        // Ticket recovery lives under a dedicated `ticket-` prefix and workspace recovery
        // under `ws-{prefix}-` so a pending ticket update never blocks Git fast-forward sync.
        let native_path = if is_ticket {
            native_dir.join(format!("ticket-{canon_id}.update"))
        } else {
            native_dir.join(format!("ws-{prefix}-{canon_id}.update"))
        };
        let mut extra_read_paths = Vec::new();
        let mut push_extra = |candidate: PathBuf| {
            if candidate != native_path && !extra_read_paths.contains(&candidate) {
                extra_read_paths.push(candidate);
            }
        };
        for srv_cand in legacy_server_candidates(server) {
            let alt_id = hex::encode(Sha256::digest(
                json!([&srv_cand, account, document]).to_string(),
            ));
            if is_ticket {
                push_extra(native_dir.join(format!("ticket-{alt_id}.update")));
            } else {
                push_extra(native_dir.join(format!("ws-{prefix}-{alt_id}.update")));
            }
            push_extra(native_dir.join(format!("{prefix}-{alt_id}.update")));
        }
        let legacy_dir = state.join(LEGACY_DIRECTORY);
        for repo_cand in legacy_repo_candidates(repo) {
            for srv_cand in legacy_server_candidates(server) {
                push_extra(
                    legacy_dir.join(legacy_update_filename(&repo_cand, &srv_cand, document)),
                );
            }
        }
        Self {
            native_path,
            extra_read_paths,
        }
    }

    /// Reads ALL existing native (canonical + alternative URL spelling) and legacy
    /// pending CRDT updates so unconfirmed edits can be merged commutatively and each
    /// source records its exact SHA-256 content digest for safe confirmed deletion.
    pub(crate) async fn read_all(&self) -> Result<LoadedPendingUpdates, String> {
        let native_path = self.native_path.clone();
        let extra_read_paths = self.extra_read_paths.clone();
        tokio::task::spawn_blocking(move || {
            let mut updates = Vec::new();
            let mut sources = Vec::new();
            for path in std::iter::once(native_path).chain(extra_read_paths) {
                let file = match File::open(&path) {
                    Ok(file) => file,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.to_string()),
                };
                let mut bytes = Vec::new();
                file.take(MAX_MESSAGE_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|error| error.to_string())?;
                if bytes.len() > MAX_MESSAGE_BYTES {
                    return Err("Сохранённый CRDT-апдейт превышает лимит.".into());
                }
                let digest: [u8; 32] = Sha256::digest(&bytes).into();
                updates.push(bytes);
                sources.push(LoadedSource { path, digest });
            }
            Ok(LoadedPendingUpdates { updates, sources })
        })
        .await
        .map_err(|error| error.to_string())?
    }

    /// Saves a recovery update atomically ONLY if the on-disk file (when present) still
    /// matches the SHA-256 digest in `expected_sources`. If an external update replaced
    /// the file on disk since it was loaded or saved, returns `SaveOutcome::ChangedOnDisk`
    /// without overwriting so the caller can merge both updates first.
    pub(crate) async fn save_checked(
        &self,
        bytes: Vec<u8>,
        expected_sources: &[LoadedSource],
    ) -> Result<SaveOutcome, PersistError> {
        if bytes.len() > MAX_MESSAGE_BYTES {
            return Err(PersistError::Oversized(
                "CRDT-апдейт для восстановления превышает лимит (12 МиБ).".into(),
            ));
        }
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        let path = self.native_path.clone();
        let expected_digest = expected_sources
            .iter()
            .find(|src| src.path == path)
            .map(|src| src.digest);
        tokio::task::spawn_blocking(move || {
            match fs::read(&path) {
                Ok(current) => {
                    let current_digest: [u8; 32] = Sha256::digest(&current).into();
                    if expected_digest != Some(current_digest) {
                        return Ok(SaveOutcome::ChangedOnDisk);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(PersistError::Io(error.to_string())),
            }
            save_atomic(&path, &bytes).map_err(|error| PersistError::Io(error.to_string()))?;
            Ok(SaveOutcome::Saved(LoadedSource { path, digest }))
        })
        .await
        .map_err(|error| PersistError::Io(error.to_string()))?
    }

    /// Deletes ONLY confirmed recovery files whose on-disk contents still match the
    /// exact SHA-256 digest of the version that was loaded or persisted (matching JS
    /// `clearPendingDocumentUpdate` in `apps/agent/src/agent-hub.mjs`).
    /// Returns `ClearOutcome::ChangedOnDisk` if any file was replaced by a newer update.
    pub(crate) async fn clear_confirmed(
        &self,
        loaded_sources: &[LoadedSource],
    ) -> Result<ClearOutcome, String> {
        let sources = loaded_sources.to_vec();
        tokio::task::spawn_blocking(move || {
            let mut first_error = None;
            let mut changed_on_disk = false;
            for src in sources {
                let current = match fs::read(&src.path) {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(error.to_string());
                        }
                        continue;
                    }
                };
                let current_digest: [u8; 32] = Sha256::digest(&current).into();
                if current_digest != src.digest {
                    // File was replaced with a newer update since we loaded/saved it: preserve it.
                    changed_on_disk = true;
                    continue;
                }
                match fs::remove_file(&src.path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(error.to_string());
                        }
                    }
                }
            }
            match first_error {
                Some(err) => Err(err),
                None if changed_on_disk => Ok(ClearOutcome::ChangedOnDisk),
                None => Ok(ClearOutcome::Cleared),
            }
        })
        .await
        .map_err(|error| error.to_string())?
    }

    /// Moves recovery files aside (`.{tag}-*.bak`) while preserving raw bytes on disk.
    /// Verifies each file's SHA-256 digest before moving so externally replaced updates
    /// are never silently overwritten or hidden.
    pub(crate) async fn quarantine_with_tag(
        &self,
        loaded_sources: &[LoadedSource],
        tag: &str,
    ) -> Result<QuarantineOutcome, String> {
        let mut sources = loaded_sources.to_vec();
        if sources.is_empty() && self.native_path.is_file() {
            let bytes = fs::read(&self.native_path).map_err(|e| e.to_string())?;
            sources.push(LoadedSource {
                path: self.native_path.clone(),
                digest: Sha256::digest(&bytes).into(),
            });
        }
        let tag = tag.to_owned();
        tokio::task::spawn_blocking(move || {
            let mut moved = Vec::new();
            let mut changed_on_disk = false;
            for src in sources {
                let current = match fs::read(&src.path) {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(format!(
                            "Не удалось прочитать файл восстановления {}: {error}",
                            src.path.display()
                        ));
                    }
                };
                let current_digest: [u8; 32] = Sha256::digest(&current).into();
                if current_digest != src.digest {
                    changed_on_disk = true;
                    continue;
                }
                let backup = src
                    .path
                    .with_extension(format!("{tag}-{}.bak", Uuid::new_v4()));
                fs::rename(&src.path, &backup).map_err(|err| {
                    format!(
                        "Не удалось перенести файл восстановления {}: {err}",
                        src.path.display()
                    )
                })?;
                moved.push(backup);
            }
            Ok(QuarantineOutcome {
                moved,
                changed_on_disk,
            })
        })
        .await
        .map_err(|error| error.to_string())?
    }

    pub(crate) async fn quarantine_oversized(
        &self,
        loaded_sources: &[LoadedSource],
    ) -> Result<QuarantineOutcome, String> {
        self.quarantine_with_tag(loaded_sources, "oversized").await
    }
}

pub(crate) fn save_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}
