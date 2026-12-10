//! Bounded gzip JSON disk cache with atomic writes and LRU pruning (`diff-cache.mjs`).

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use flate2::Compression;
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use uuid::Uuid;

const CACHE_SCHEMA: u32 = 1;
pub const DEFAULT_MAXIMUM_BYTES: u64 = 256 * 1024 * 1024;
pub const DEFAULT_MAXIMUM_ENTRIES: usize = 512;
pub const DEFAULT_MAXIMUM_ENTRY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheEnvelope {
    schema: u32,
    namespace: String,
    key: String,
    value: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffCacheStats {
    pub entries: usize,
    pub bytes: u64,
    pub maximum_bytes: u64,
    pub maximum_entries: usize,
}

struct CacheFileMeta {
    path: PathBuf,
    bytes: u64,
    modified: SystemTime,
}

pub struct DiffCache {
    directory: PathBuf,
    maximum_bytes: u64,
    maximum_entries: usize,
    maximum_entry_bytes: usize,
    maintenance: Arc<Mutex<()>>,
}

fn is_cache_file_name(name: &str) -> bool {
    let Some(hex_part) = name.strip_suffix(".json.gz") else {
        return false;
    };
    hex_part.len() == 64
        && hex_part
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl DiffCache {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self::with_limits(
            directory,
            DEFAULT_MAXIMUM_BYTES,
            DEFAULT_MAXIMUM_ENTRIES,
            DEFAULT_MAXIMUM_ENTRY_BYTES,
        )
    }

    pub fn with_limits(
        directory: impl Into<PathBuf>,
        maximum_bytes: u64,
        maximum_entries: usize,
        maximum_entry_bytes: usize,
    ) -> Self {
        Self {
            directory: directory.into(),
            maximum_bytes,
            maximum_entries,
            maximum_entry_bytes,
            maintenance: Arc::new(Mutex::new(())),
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn target(&self, namespace: &str, key: &str) -> PathBuf {
        let mut hasher = Sha256::new();
        hasher.update(namespace.as_bytes());
        hasher.update(b"\0");
        hasher.update(key.as_bytes());
        let digest = hex::encode(hasher.finalize());
        self.directory.join(format!("{digest}.json.gz"))
    }

    pub fn get(&self, namespace: &str, key: &str) -> Option<Value> {
        read_cache_entry(
            &self.target(namespace, key),
            namespace,
            key,
            self.maximum_entry_bytes,
        )
    }

    /// Async-safe cache read offloaded to `spawn_blocking` so gzip decompression
    /// never blocks Tokio worker threads.
    pub async fn get_async(&self, namespace: &str, key: &str) -> Option<Value> {
        let target = self.target(namespace, key);
        let ns = namespace.to_owned();
        let k = key.to_owned();
        let max_bytes = self.maximum_entry_bytes;
        tokio::task::spawn_blocking(move || read_cache_entry(&target, &ns, &k, max_bytes))
            .await
            .ok()
            .flatten()
    }

    pub async fn set(&self, namespace: &str, key: &str, value: &Value) -> std::io::Result<bool> {
        let envelope = CacheEnvelope {
            schema: CACHE_SCHEMA,
            namespace: namespace.to_owned(),
            key: key.to_owned(),
            value: value.clone(),
        };
        let max_entry = self.maximum_entry_bytes;
        let compressed =
            tokio::task::spawn_blocking(move || -> std::io::Result<Option<Vec<u8>>> {
                let source = serde_json::to_vec(&envelope)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                if source.len() > max_entry {
                    return Ok(None);
                }
                let mut encoder = GzEncoder::new(Vec::new(), Compression::new(6));
                encoder.write_all(&source)?;
                Ok(Some(encoder.finish()?))
            })
            .await
            .map_err(|e| {
                std::io::Error::other(format!("DiffCache compression task failed: {e}"))
            })??;
        let Some(compressed) = compressed else {
            return Ok(false);
        };

        let guard = Arc::clone(&self.maintenance).lock_owned().await;
        let directory = self.directory.clone();
        let target = self.target(namespace, key);
        let max_bytes = self.maximum_bytes;
        let max_entries = self.maximum_entries;
        tokio::task::spawn_blocking(move || -> std::io::Result<bool> {
            let _guard = guard;
            match OpenOptions::new().write(true).open(&target) {
                Ok(f) => {
                    let _ = f.set_modified(SystemTime::now());
                    prune_dir(&directory, max_bytes, max_entries)?;
                    return Ok(true);
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }

            fs::create_dir_all(&directory)?;
            let temp = directory.join(format!(
                "{}.{}.{}.tmp",
                target.file_name().unwrap().to_string_lossy(),
                std::process::id(),
                Uuid::new_v4()
            ));
            {
                let mut f = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&temp)?;
                f.write_all(&compressed)?;
            }
            if let Err(err) = fs::rename(&temp, &target) {
                let _ = fs::remove_file(&temp);
                if !target.exists() {
                    return Err(err);
                }
            }
            prune_dir(&directory, max_bytes, max_entries)?;
            Ok(true)
        })
        .await
        .map_err(|e| std::io::Error::other(format!("DiffCache write task failed: {e}")))?
    }

    pub fn stats(&self) -> std::io::Result<DiffCacheStats> {
        let files = list_cache_files(&self.directory)?;
        let bytes = files.iter().map(|f| f.bytes).sum();
        Ok(DiffCacheStats {
            entries: files.len(),
            bytes,
            maximum_bytes: self.maximum_bytes,
            maximum_entries: self.maximum_entries,
        })
    }

    pub async fn stats_async(&self) -> std::io::Result<DiffCacheStats> {
        let directory = self.directory.clone();
        let max_bytes = self.maximum_bytes;
        let max_entries = self.maximum_entries;
        tokio::task::spawn_blocking(move || -> std::io::Result<DiffCacheStats> {
            let files = list_cache_files(&directory)?;
            Ok(DiffCacheStats {
                entries: files.len(),
                bytes: files.iter().map(|f| f.bytes).sum(),
                maximum_bytes: max_bytes,
                maximum_entries: max_entries,
            })
        })
        .await
        .map_err(|e| std::io::Error::other(format!("DiffCache stats task failed: {e}")))?
    }

    pub async fn clear(&self) -> std::io::Result<DiffCacheStats> {
        let guard = Arc::clone(&self.maintenance).lock_owned().await;
        let directory = self.directory.clone();
        let max_bytes = self.maximum_bytes;
        let max_entries = self.maximum_entries;
        tokio::task::spawn_blocking(move || -> std::io::Result<DiffCacheStats> {
            let _guard = guard;
            let files = list_cache_files(&directory)?;
            let before = DiffCacheStats {
                entries: files.len(),
                bytes: files.iter().map(|f| f.bytes).sum(),
                maximum_bytes: max_bytes,
                maximum_entries: max_entries,
            };
            if directory.exists() {
                fs::remove_dir_all(&directory)?;
            }
            fs::create_dir_all(&directory)?;
            Ok(before)
        })
        .await
        .map_err(|e| std::io::Error::other(format!("DiffCache clear task failed: {e}")))?
    }
}

fn list_cache_files(directory: &Path) -> std::io::Result<Vec<CacheFileMeta>> {
    fs::create_dir_all(directory)?;
    let mut entries = Vec::new();
    for entry in fs::read_dir(directory)?.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !is_cache_file_name(name_str) {
            continue;
        }
        let path = entry.path();
        if let Ok(meta) = fs::metadata(&path) {
            entries.push(CacheFileMeta {
                path,
                bytes: meta.len(),
                modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            });
        }
    }
    Ok(entries)
}

fn read_cache_entry(
    target: &Path,
    namespace: &str,
    key: &str,
    maximum_entry_bytes: usize,
) -> Option<Value> {
    let file = match File::open(target) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => {
            let _ = fs::remove_file(target);
            return None;
        }
    };
    let mut decoder = MultiGzDecoder::new(file);
    let mut limited = (&mut decoder).take((maximum_entry_bytes + 1) as u64);
    let mut raw = Vec::new();
    if limited.read_to_end(&mut raw).is_err() || raw.len() > maximum_entry_bytes {
        let _ = fs::remove_file(target);
        return None;
    }
    let Ok(envelope) = serde_json::from_slice::<CacheEnvelope>(&raw) else {
        let _ = fs::remove_file(target);
        return None;
    };
    if envelope.schema != CACHE_SCHEMA || envelope.namespace != namespace || envelope.key != key {
        let _ = fs::remove_file(target);
        return None;
    }
    if let Ok(f) = OpenOptions::new().write(true).open(target) {
        let _ = f.set_modified(SystemTime::now());
    }
    Some(envelope.value)
}

fn prune_dir(directory: &Path, maximum_bytes: u64, maximum_entries: usize) -> std::io::Result<()> {
    let mut files = list_cache_files(directory)?;
    files.sort_by_key(|f| f.modified);
    let mut total_bytes: u64 = files.iter().map(|f| f.bytes).sum();
    let mut count = files.len();
    for entry in files {
        if total_bytes <= maximum_bytes && count <= maximum_entries {
            break;
        }
        match fs::remove_file(&entry.path) {
            Ok(()) => {
                total_bytes = total_bytes.saturating_sub(entry.bytes);
                count = count.saturating_sub(1);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                total_bytes = total_bytes.saturating_sub(entry.bytes);
                count = count.saturating_sub(1);
            }
            Err(_) => {
                // Keep searching older entries; do not count locked files as evicted.
            }
        }
    }
    Ok(())
}
