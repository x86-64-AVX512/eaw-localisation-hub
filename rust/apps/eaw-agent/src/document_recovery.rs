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
    fs::read_dir(state.join(DIRECTORY)).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".update"))
        })
    })
}

pub(crate) struct LoadedPendingUpdates {
    pub updates: Vec<Vec<u8>>,
    pub sources: Vec<PathBuf>,
}

#[derive(Debug)]
pub(crate) enum PersistError {
    Oversized(String),
    Io(String),
}

impl std::fmt::Display for PersistError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Oversized(msg) | Self::Io(msg) => f.write_str(msg),
        }
    }
}

#[derive(Clone)]
pub(crate) struct PendingUpdate {
    native_path: PathBuf,
    legacy_paths: Vec<PathBuf>,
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
        let prefix = workspace_prefix(repo, workspace);
        let id = hex::encode(Sha256::digest(
            json!([server, account, document]).to_string(),
        ));
        let native_path = state.join(DIRECTORY).join(format!("{prefix}-{id}.update"));
        let legacy_dir = state.join(LEGACY_DIRECTORY);
        let mut legacy_paths = Vec::new();
        for repo_cand in legacy_repo_candidates(repo) {
            for srv_cand in legacy_server_candidates(server) {
                let candidate =
                    legacy_dir.join(legacy_update_filename(&repo_cand, &srv_cand, document));
                if !legacy_paths.contains(&candidate) {
                    legacy_paths.push(candidate);
                }
            }
        }
        Self {
            native_path,
            legacy_paths,
        }
    }

    /// Reads ALL existing native and legacy pending CRDT updates so unconfirmed edits
    /// from both Rust and JS clients can be merged commutatively without losing either.
    pub(crate) async fn read_all(&self) -> Result<LoadedPendingUpdates, String> {
        let native_path = self.native_path.clone();
        let legacy_paths = self.legacy_paths.clone();
        tokio::task::spawn_blocking(move || {
            let mut updates = Vec::new();
            let mut sources = Vec::new();
            for path in std::iter::once(native_path).chain(legacy_paths) {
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
                updates.push(bytes);
                sources.push(path);
            }
            Ok(LoadedPendingUpdates { updates, sources })
        })
        .await
        .map_err(|error| error.to_string())?
    }

    pub(crate) async fn save(&self, bytes: Vec<u8>) -> Result<(), PersistError> {
        if bytes.len() > MAX_MESSAGE_BYTES {
            return Err(PersistError::Oversized(
                "CRDT-апдейт для восстановления превышает лимит (12 МиБ).".into(),
            ));
        }
        let path = self.native_path.clone();
        tokio::task::spawn_blocking(move || save_atomic(&path, &bytes))
            .await
            .map_err(|error| PersistError::Io(error.to_string()))?
            .map_err(|error| PersistError::Io(error.to_string()))
    }

    /// Deletes ONLY the native recovery file and the exact legacy paths that were
    /// actually loaded and confirmed by `sync-flushed`, preserving any untouched files.
    pub(crate) async fn clear_confirmed(&self, loaded_sources: &[PathBuf]) -> Result<(), String> {
        let mut to_remove = vec![self.native_path.clone()];
        for src in loaded_sources {
            if !to_remove.contains(src) {
                to_remove.push(src.clone());
            }
        }
        let mut first_error = None;
        for path in to_remove {
            match tokio::fs::remove_file(&path).await {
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
            None => Ok(()),
        }
    }

    /// Moves oversized recovery files aside (`.oversized-*.bak`) so the room does not
    /// enter an infinite reconnect loop while preserving the user's raw bytes on disk.
    /// Reports actual backup paths and fails if a file could not be moved aside.
    pub(crate) async fn quarantine_oversized(
        &self,
        loaded_sources: &[PathBuf],
    ) -> Result<Vec<PathBuf>, String> {
        let mut paths = vec![self.native_path.clone()];
        for src in loaded_sources {
            if !paths.contains(src) {
                paths.push(src.clone());
            }
        }
        tokio::task::spawn_blocking(move || {
            let mut moved = Vec::new();
            for path in paths {
                if !path.is_file() {
                    continue;
                }
                let backup = path.with_extension(format!("oversized-{}.bak", Uuid::new_v4()));
                fs::rename(&path, &backup).map_err(|err| {
                    format!(
                        "Не удалось перенести превышающий лимит файл {}: {err}",
                        path.display()
                    )
                })?;
                moved.push(backup);
            }
            Ok(moved)
        })
        .await
        .map_err(|error| error.to_string())?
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
