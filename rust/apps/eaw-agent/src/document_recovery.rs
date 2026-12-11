use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use eaw_core::constants::MAX_MESSAGE_BYTES;
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

const DIRECTORY: &str = "native-pending-document-updates";

fn workspace_prefix(repo: &Path, workspace: &str) -> String {
    hex::encode(Sha256::digest(json!([repo, workspace]).to_string()))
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

#[derive(Clone)]
pub(crate) struct PendingUpdate(PathBuf);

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
        Self(state.join(DIRECTORY).join(format!("{prefix}-{id}.update")))
    }

    pub(crate) async fn read(&self) -> Result<Option<Vec<u8>>, String> {
        let path = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let file = match File::open(path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.to_string()),
            };
            let mut bytes = Vec::new();
            file.take(MAX_MESSAGE_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(|error| error.to_string())?;
            if bytes.len() > MAX_MESSAGE_BYTES {
                return Err("Сохранённый CRDT-апдейт превышает лимит.".into());
            }
            Ok(Some(bytes))
        })
        .await
        .map_err(|error| error.to_string())?
    }

    pub(crate) async fn save(&self, bytes: Vec<u8>) -> Result<(), String> {
        if bytes.len() > MAX_MESSAGE_BYTES {
            return Err("CRDT-апдейт для восстановления превышает лимит.".into());
        }
        let path = self.0.clone();
        tokio::task::spawn_blocking(move || save_atomic(&path, &bytes))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())
    }

    pub(crate) async fn clear(&self) -> Result<(), String> {
        match tokio::fs::remove_file(&self.0).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        }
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
