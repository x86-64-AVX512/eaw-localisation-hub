//! Bounded gzip JSON disk cache with atomic writes and LRU pruning (`diff-cache.mjs`).

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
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
    maintenance: Mutex<()>,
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
            maintenance: Mutex::new(()),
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

    fn initialise_sync(&self) -> std::io::Result<()> {
        fs::create_dir_all(&self.directory)
    }

    pub fn get(&self, namespace: &str, key: &str) -> Option<Value> {
        let target = self.target(namespace, key);
        let file = match File::open(&target) {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
            Err(_) => {
                let _ = fs::remove_file(&target);
                return None;
            }
        };
        let mut decoder = MultiGzDecoder::new(file);
        let mut limited = (&mut decoder).take((self.maximum_entry_bytes + 1) as u64);
        let mut raw = Vec::new();
        if limited.read_to_end(&mut raw).is_err() || raw.len() > self.maximum_entry_bytes {
            let _ = fs::remove_file(&target);
            return None;
        }
        let Ok(envelope) = serde_json::from_slice::<CacheEnvelope>(&raw) else {
            let _ = fs::remove_file(&target);
            return None;
        };
        if envelope.schema != CACHE_SCHEMA || envelope.namespace != namespace || envelope.key != key
        {
            let _ = fs::remove_file(&target);
            return None;
        }
        if let Ok(f) = OpenOptions::new().write(true).open(&target) {
            let _ = f.set_modified(SystemTime::now());
        }
        Some(envelope.value)
    }

    pub async fn set(&self, namespace: &str, key: &str, value: &Value) -> std::io::Result<bool> {
        let envelope = CacheEnvelope {
            schema: CACHE_SCHEMA,
            namespace: namespace.to_owned(),
            key: key.to_owned(),
            value: value.clone(),
        };
        let source = serde_json::to_vec(&envelope)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if source.len() > self.maximum_entry_bytes {
            return Ok(false);
        }
        let mut encoder = GzEncoder::new(Vec::new(), Compression::new(6));
        encoder.write_all(&source)?;
        let compressed = encoder.finish()?;

        let _guard = self.maintenance.lock().await;
        let target = self.target(namespace, key);
        if target.exists() {
            if let Ok(f) = OpenOptions::new().write(true).open(&target) {
                let _ = f.set_modified(SystemTime::now());
            }
            self.prune_sync()?;
            return Ok(true);
        }

        self.initialise_sync()?;
        let temp = self.directory.join(format!(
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
        self.prune_sync()?;
        Ok(true)
    }

    fn list_files_sync(&self) -> std::io::Result<Vec<CacheFileMeta>> {
        self.initialise_sync()?;
        let mut entries = Vec::new();
        for entry in fs::read_dir(&self.directory)?.flatten() {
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

    pub fn stats(&self) -> std::io::Result<DiffCacheStats> {
        let files = self.list_files_sync()?;
        let bytes = files.iter().map(|f| f.bytes).sum();
        Ok(DiffCacheStats {
            entries: files.len(),
            bytes,
            maximum_bytes: self.maximum_bytes,
            maximum_entries: self.maximum_entries,
        })
    }

    fn prune_sync(&self) -> std::io::Result<()> {
        let mut files = self.list_files_sync()?;
        files.sort_by_key(|f| f.modified);
        let mut total_bytes: u64 = files.iter().map(|f| f.bytes).sum();
        let mut count = files.len();
        for entry in files {
            if total_bytes <= self.maximum_bytes && count <= self.maximum_entries {
                break;
            }
            let _ = fs::remove_file(&entry.path);
            total_bytes = total_bytes.saturating_sub(entry.bytes);
            count = count.saturating_sub(1);
        }
        Ok(())
    }

    pub async fn clear(&self) -> std::io::Result<DiffCacheStats> {
        let _guard = self.maintenance.lock().await;
        let before = self.stats()?;
        if self.directory.exists() {
            fs::remove_dir_all(&self.directory)?;
        }
        fs::create_dir_all(&self.directory)?;
        Ok(before)
    }
}
