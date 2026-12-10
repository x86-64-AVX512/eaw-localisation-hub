//! Parallel repository localisation key indexer (`localisation-key-index-worker.mjs`).
//!
//! Uses `rayon` to parse newly modified `.yml` files in parallel while reusing
//! cached parse results for unchanged files based on `(size, mtime_ns, ctime_ns)`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use eaw_core::localisation::records::{localisation_language, parse_localisation_records};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::tracked_fs::assert_canonical_containment;

use super::scripted::{
    CachedScriptFile, ScriptedLocalisationResult, collect_scripted_localisation,
    documented_getter_names, documented_getter_stamp, system_time_nanos,
};

const MAX_FILES: usize = 10_000;
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
const MAX_WALK_DEPTH: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanguageKeySet {
    pub complete: bool,
    pub keys: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalisationKeyIndex {
    pub complete: bool,
    pub files: usize,
    pub languages: BTreeMap<String, LanguageKeySet>,
    pub scripted: ScriptedLocalisationResult,
    pub documented_getters: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CachedKeyFile {
    pub size: u64,
    pub mtime_ns: u128,
    pub ctime_ns: u128,
    pub keys: Vec<String>,
    pub language: String,
}

#[derive(Default)]
pub struct KeyIndexState {
    pub file_cache: HashMap<PathBuf, CachedKeyFile>,
    pub script_cache: HashMap<PathBuf, CachedScriptFile>,
    pub last_signature: String,
    pub last_index: Option<LocalisationKeyIndex>,
}

struct DiscoveredFile {
    canonical: PathBuf,
    relative: String,
    size: u64,
    mtime_ns: u128,
    ctime_ns: u128,
}

impl KeyIndexState {
    /// Refreshes the repository index. Returns `(index, changed)` where `changed == false`
    /// allows HTTP endpoints to respond with `304 Not Modified` without re-serialising.
    pub fn refresh(&mut self, repository: &Path) -> std::io::Result<(LocalisationKeyIndex, bool)> {
        let index =
            collect_localisation_keys(repository, &mut self.file_cache, &mut self.script_cache)?;
        let sig = key_index_input_signature(&index, &self.file_cache, &self.script_cache);
        let changed = sig != self.last_signature || self.last_index.is_none();
        self.last_signature = sig;
        self.last_index = Some(index.clone());
        Ok((index, changed))
    }
}

pub fn collect_localisation_keys(
    repository: &Path,
    file_cache: &mut HashMap<PathBuf, CachedKeyFile>,
    script_cache: &mut HashMap<PathBuf, CachedScriptFile>,
) -> std::io::Result<LocalisationKeyIndex> {
    let canonical_repo = fs::canonicalize(repository)?;
    let scripted = collect_scripted_localisation(&canonical_repo, script_cache)?;
    let documented_getters = documented_getter_names();

    let loc_root = canonical_repo.join("localisation");
    let canonical_root = match fs::canonicalize(&loc_root) {
        Ok(p) => p,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            file_cache.clear();
            return Ok(LocalisationKeyIndex {
                complete: true,
                files: 0,
                languages: BTreeMap::new(),
                scripted,
                documented_getters,
            });
        }
        Err(err) => return Err(err),
    };
    if assert_canonical_containment(&canonical_repo, &canonical_root, &loc_root).is_err() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Localisation directory is outside the repository",
        ));
    }

    let mut discovered = Vec::new();
    let mut dirs = vec![(canonical_root, 0usize)];
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut complete = true;

    while let Some((dir, depth)) = dirs.pop() {
        if !complete {
            break;
        }
        if depth > MAX_WALK_DEPTH {
            complete = false;
            break;
        }
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let ftype = entry.file_type()?;
            if ftype.is_symlink() {
                continue;
            }
            let location = entry.path();
            if ftype.is_dir() {
                dirs.push((location, depth + 1));
                continue;
            }
            if !ftype.is_file() {
                continue;
            }
            let lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if !(lower.ends_with(".yml") || lower.ends_with(".yaml")) {
                continue;
            }
            let Ok(canonical) = fs::canonicalize(&location) else {
                complete = false;
                continue;
            };
            let Ok(relative) = assert_canonical_containment(&canonical_repo, &canonical, &location)
            else {
                continue;
            };
            let meta = fs::metadata(&canonical)?;
            files += 1;
            bytes = bytes.saturating_add(meta.len());
            if files > MAX_FILES || meta.len() > MAX_FILE_BYTES || bytes > MAX_TOTAL_BYTES {
                complete = false;
                break;
            }
            discovered.push(DiscoveredFile {
                canonical,
                relative,
                size: meta.len(),
                mtime_ns: system_time_nanos(meta.modified()),
                ctime_ns: system_time_nanos(meta.created()),
            });
        }
    }

    let seen: BTreeSet<PathBuf> = discovered.iter().map(|d| d.canonical.clone()).collect();
    file_cache.retain(|k, _| seen.contains(k));

    // Partition into cache hits vs files needing parallel parsing.
    let mut to_parse = Vec::new();
    let mut language_keys: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for item in discovered {
        if let Some(cached) = file_cache.get(&item.canonical)
            && cached.size == item.size
            && cached.mtime_ns == item.mtime_ns
            && cached.ctime_ns == item.ctime_ns
        {
            if !cached.language.is_empty() {
                let target = language_keys.entry(cached.language.clone()).or_default();
                for key in &cached.keys {
                    target.insert(key.clone());
                }
            }
        } else {
            to_parse.push(item);
        }
    }

    let newly_parsed: Vec<Option<(PathBuf, CachedKeyFile)>> = to_parse
        .into_par_iter()
        .map(|item| {
            let mut file = File::open(&item.canonical).ok()?;
            #[cfg(windows)]
            {
                let handle_path = eaw_win::file_identity::final_path_by_handle(&file).ok()?;
                assert_canonical_containment(&canonical_repo, &handle_path, &item.canonical)
                    .ok()?;
            }
            let mut raw = Vec::with_capacity((item.size as usize).min(MAX_FILE_BYTES as usize));
            (&mut file)
                .take(MAX_FILE_BYTES + 1)
                .read_to_end(&mut raw)
                .ok()?;
            if raw.len() as u64 > MAX_FILE_BYTES {
                return None;
            }
            let body = String::from_utf8_lossy(&raw);
            let keys: Vec<String> = parse_localisation_records(&body)
                .into_iter()
                .filter(|r| r.fault.is_none())
                .map(|r| r.key)
                .collect();
            let language = localisation_language(&item.relative, &body);
            Some((
                item.canonical,
                CachedKeyFile {
                    size: item.size,
                    mtime_ns: item.mtime_ns,
                    ctime_ns: item.ctime_ns,
                    keys,
                    language,
                },
            ))
        })
        .collect();

    for parsed in newly_parsed {
        let Some((path, entry)) = parsed else {
            complete = false;
            continue;
        };
        if !entry.language.is_empty() {
            let target = language_keys.entry(entry.language.clone()).or_default();
            for key in &entry.keys {
                target.insert(key.clone());
            }
        }
        file_cache.insert(path, entry);
    }

    let languages = language_keys
        .into_iter()
        .map(|(lang, set)| {
            let keys = if complete {
                set.into_iter().collect()
            } else {
                Vec::new()
            };
            (lang, LanguageKeySet { complete, keys })
        })
        .collect();

    Ok(LocalisationKeyIndex {
        complete,
        files,
        languages,
        scripted,
        documented_getters,
    })
}

pub fn key_index_input_signature(
    result: &LocalisationKeyIndex,
    file_cache: &HashMap<PathBuf, CachedKeyFile>,
    script_cache: &HashMap<PathBuf, CachedScriptFile>,
) -> String {
    let mut hash = Sha256::new();
    let header = serde_json::json!([
        result.complete,
        result.files,
        result.scripted.complete,
        documented_getter_stamp()
    ])
    .to_string();
    hash.update(header.as_bytes());

    let mut key_entries: Vec<(&PathBuf, &CachedKeyFile)> = file_cache.iter().collect();
    key_entries.sort_by_key(|(a, _)| *a);
    for (file, entry) in key_entries {
        let row = serde_json::json!([
            file.to_string_lossy(),
            entry.size.to_string(),
            entry.mtime_ns.to_string(),
            entry.ctime_ns.to_string(),
        ])
        .to_string();
        hash.update(row.as_bytes());
    }
    hash.update(b"|");

    let mut script_entries: Vec<(&PathBuf, &CachedScriptFile)> = script_cache.iter().collect();
    script_entries.sort_by_key(|(a, _)| *a);
    for (file, entry) in script_entries {
        let row = serde_json::json!([
            file.to_string_lossy(),
            entry.size.to_string(),
            entry.mtime_ns.to_string(),
            entry.ctime_ns.to_string(),
        ])
        .to_string();
        hash.update(row.as_bytes());
    }
    hash.update(b"|");
    hex::encode(hash.finalize())
}
