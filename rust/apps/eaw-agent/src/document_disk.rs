use std::path::{Path, PathBuf};

use base64::{Engine, engine::general_purpose::STANDARD};
use eaw_core::text::{normalise_line_endings, without_utf8_bom};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::sync::watch;

use crate::checkout_gate::CheckoutGate;
use crate::config::AgentOptions;
use crate::document_recovery::save_atomic;
use crate::tracked_fs::{
    MAX_TRACKED_TEXT_BYTES, TrackedFsError, read_tracked_bytes_bounded,
    write_tracked_text_file_checked,
};

#[derive(Debug)]
pub(crate) enum MaterialiseError {
    ExternalChange(String),
    Other(String),
}

impl std::fmt::Display for MaterialiseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ExternalChange(msg) | Self::Other(msg) => f.write_str(msg),
        }
    }
}

pub(crate) struct SavedBase {
    pub text: String,
    pub head: Option<String>,
}

#[derive(Clone)]
pub(crate) struct DocumentDisk {
    repo: PathBuf,
    path: PathBuf,
    relative: String,
    gate: CheckoutGate,
    snapshot_path: PathBuf,
    mode_path: PathBuf,
    workspace: String,
}

impl DocumentDisk {
    pub(crate) fn new(
        options: &AgentOptions,
        workspace: &str,
        relative: String,
        gate: CheckoutGate,
    ) -> Self {
        let identity = options.repo.to_string_lossy();
        let identity = if cfg!(windows) {
            identity.to_lowercase()
        } else {
            identity.into_owned()
        };
        let repo_hash = hex::encode(Sha256::digest(identity));
        let workspace_hash = hex::encode(Sha256::digest(workspace));
        let file_hash = hex::encode(Sha256::digest(&relative));
        let location = Path::new(&repo_hash[..20])
            .join(&workspace_hash[..16])
            .join(format!("{file_hash}.json"));
        Self {
            repo: options.repo.clone(),
            path: options.repo.join(&relative),
            relative,
            gate,
            snapshot_path: options.state.join("merge-bases").join(&location),
            mode_path: options.state.join("personal-modes").join(location),
            workspace: workspace.into(),
        }
    }

    pub(crate) async fn saved_base(&self) -> Option<SavedBase> {
        let value = self
            .read_metadata(
                &self.snapshot_path,
                MAX_TRACKED_TEXT_BYTES.div_ceil(3) * 4 + 4096,
            )
            .await?;
        if value["schema"] != 1 || value["relativePath"] != self.relative {
            return None;
        }
        let text = STANDARD.decode(value["textBase64"].as_str()?).ok()?;
        if text.len() as u64 > MAX_TRACKED_TEXT_BYTES {
            return None;
        }
        let head = value["head"]
            .as_str()
            .filter(|h| !h.is_empty())
            .map(str::to_owned);
        Some(SavedBase {
            text: normalise_line_endings(without_utf8_bom(std::str::from_utf8(&text).ok()?)),
            head,
        })
    }

    pub(crate) async fn git_mode(&self) -> bool {
        self.read_metadata(&self.mode_path, 4096)
            .await
            .is_some_and(|value| value["relativePath"] == self.relative && value["mode"] == "git")
    }

    pub(crate) async fn save_mode(&self, git_mode: bool) -> Result<(), String> {
        let path = self.mode_path.clone();
        let data = json!({"schema":1,"relativePath":self.relative,"mode":if git_mode {"git"} else {"mine"}});
        tokio::task::spawn_blocking(move || save_atomic(&path, data.to_string().as_bytes()))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())
    }

    async fn read_metadata(&self, path: &Path, limit: u64) -> Option<Value> {
        let file = tokio::fs::File::open(path).await.ok()?;
        let mut data = Vec::new();
        file.take(limit + 1).read_to_end(&mut data).await.ok()?;
        if data.len() as u64 > limit {
            return None;
        }
        serde_json::from_slice(&data).ok()
    }

    pub(crate) async fn read(&self) -> Result<String, String> {
        let repo = self.repo.clone();
        let path = self.path.clone();
        let relative = self.relative.clone();
        tokio::task::spawn_blocking(move || {
            let (actual, bytes) = read_tracked_bytes_bounded(&repo, &path, MAX_TRACKED_TEXT_BYTES)
                .map_err(|error| error.to_string())?;
            if actual != relative {
                return Err("Канонический путь документа изменился.".into());
            }
            let text = std::str::from_utf8(&bytes).map_err(|error| error.to_string())?;
            Ok(normalise_line_endings(without_utf8_bom(text)))
        })
        .await
        .map_err(|error| error.to_string())?
    }

    pub(crate) async fn save_base_snapshot(
        &self,
        text: String,
        head: String,
    ) -> Result<(), String> {
        let repo = self.repo.clone();
        let relative = self.relative.clone();
        let snapshot_path = self.snapshot_path.clone();
        let workspace = self.workspace.clone();
        tokio::task::spawn_blocking(move || {
            let snapshot = json!({
                "schema": 1,
                "repository": repo,
                "workspace": workspace,
                "head": head,
                "relativePath": relative,
                "savedAt": crate::format_utc_iso(std::time::SystemTime::now()),
                "textBase64": STANDARD.encode(text),
            });
            save_atomic(&snapshot_path, snapshot.to_string().as_bytes())
                .map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| error.to_string())?
    }

    /// Writes only over the verified disk baseline. The permit lives in the
    /// blocking task so cancelling the room cannot release it during rename.
    pub(crate) async fn materialise(
        &self,
        expected: String,
        text: String,
        head: String,
        is_current: impl Fn() -> bool + Send + 'static,
    ) -> Result<(), MaterialiseError> {
        let permit = self
            .gate
            .document_write()
            .await
            .ok_or_else(|| MaterialiseError::Other("Desktop Agent останавливается.".into()))?;
        let repo = self.repo.clone();
        let path = self.path.clone();
        let relative = self.relative.clone();
        let snapshot_path = self.snapshot_path.clone();
        let workspace = self.workspace.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let verify_path = |actual: &str| {
                if actual == relative {
                    Ok(())
                } else {
                    Err(TrackedFsError::OutsideScope(
                        "Канонический путь документа изменился.".into(),
                    ))
                }
            };
            let current = || {
                if is_current() {
                    Ok(true)
                } else {
                    Err(TrackedFsError::OutsideScope(
                        "Сессия или checkout изменились.".into(),
                    ))
                }
            };
            current().map_err(|error| MaterialiseError::Other(error.to_string()))?;
            let checkout_repo = repo.clone();
            let checkout_workspace = workspace.clone();
            let checkout_head = head.clone();
            write_tracked_text_file_checked(
                &repo,
                &path,
                &format!("\u{feff}{text}"),
                Some(&expected),
                verify_path,
                |_| {
                    let snapshot = crate::repo_sync::repository_snapshot(&checkout_repo)
                        .map_err(TrackedFsError::Io)?;
                    if snapshot.branch != checkout_workspace || snapshot.head != checkout_head {
                        return Err(TrackedFsError::OutsideScope(
                            "Локальный Git checkout изменился.".into(),
                        ));
                    }
                    Ok(true)
                },
                |actual| {
                    verify_path(actual)?;
                    current()
                },
            )
            .map_err(|error| match error {
                TrackedFsError::ExternalChange(msg) => MaterialiseError::ExternalChange(msg),
                other => MaterialiseError::Other(other.to_string()),
            })?;
            let snapshot = json!({
                "schema": 1,
                "repository": repo,
                "workspace": workspace,
                "head": checkout_head,
                "relativePath": relative,
                "savedAt": crate::format_utc_iso(std::time::SystemTime::now()),
                "textBase64": STANDARD.encode(text),
            });
            save_atomic(&snapshot_path, snapshot.to_string().as_bytes())
                .map_err(|error| MaterialiseError::Other(error.to_string()))
        })
        .await
        .map_err(|error| MaterialiseError::Other(error.to_string()))?
    }

    /// Watch the containing directory so editor atomic-replace saves do not
    /// detach the watcher from the file. The revision coalesces event bursts.
    pub(crate) fn watch(&self) -> notify::Result<(RecommendedWatcher, watch::Receiver<u64>)> {
        let (changed, receiver) = watch::channel(0u64);
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                if event.is_err() || event.is_ok_and(|event| !event.kind.is_access()) {
                    changed.send_modify(|rev| *rev = rev.wrapping_add(1));
                }
            })?;
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        watcher.watch(parent, RecursiveMode::NonRecursive)?;
        Ok((watcher, receiver))
    }
}
