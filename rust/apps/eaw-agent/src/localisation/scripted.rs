//! Structural lexer for `common/scripted_localisation/*.txt` and optional HOI4
//! getter documentation reader (`scripted-localisation-index.mjs`).

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::tracked_fs::assert_canonical_containment;

const MAX_SCRIPT_FILES: usize = 5_000;
const MAX_SCRIPT_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SCRIPT_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_WALK_DEPTH: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptedDefinition {
    pub name: String,
    pub path: String,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptedLocalisationResult {
    pub definitions: Vec<ScriptedDefinition>,
    pub complete: bool,
}

#[derive(Debug, Clone)]
pub struct CachedScriptFile {
    pub size: u64,
    pub mtime_ns: u128,
    pub ctime_ns: u128,
    pub parsed: ScriptedLocalisationResult,
}

struct Token {
    value: String,
    line: usize,
    quoted: bool,
}

/// Structural lexer for HOI4 `defined_text = { name = Foo ... }` blocks.
pub fn scripted_localisation_definitions(
    text: &str,
    relative_path: &str,
) -> ScriptedLocalisationResult {
    let mut tokens: Vec<Token> = Vec::new();
    let mut line = 1usize;
    let mut chars = text.chars().peekable();

    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() || ch == '\u{FEFF}' {
            if ch == '\n' {
                line += 1;
            }
            chars.next();
            continue;
        }
        if ch == '#' {
            for c in chars.by_ref() {
                if c == '\n' {
                    line += 1;
                    break;
                }
            }
            continue;
        }
        if matches!(ch, '=' | '{' | '}') {
            tokens.push(Token {
                value: ch.to_string(),
                line,
                quoted: false,
            });
            chars.next();
            continue;
        }
        let start_line = line;
        if ch == '"' {
            chars.next();
            let mut value = String::new();
            let mut closed = false;
            while let Some(c) = chars.next() {
                if c == '"' {
                    closed = true;
                    break;
                }
                if c == '\n' {
                    line += 1;
                }
                if c == '\\' {
                    if let Some(escaped) = chars.next() {
                        if escaped == '\n' {
                            line += 1;
                        }
                        value.push(escaped);
                    }
                    continue;
                }
                value.push(c);
            }
            if !closed {
                return ScriptedLocalisationResult {
                    definitions: Vec::new(),
                    complete: false,
                };
            }
            tokens.push(Token {
                value,
                line: start_line,
                quoted: true,
            });
        } else {
            let mut word = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() || matches!(c, '=' | '{' | '}' | '#' | '"') {
                    break;
                }
                word.push(c);
                chars.next();
            }
            tokens.push(Token {
                value: word,
                line: start_line,
                quoted: false,
            });
        }
    }

    let mut definitions = Vec::new();
    let mut stack: Vec<Option<(Option<String>, usize)>> = Vec::new();
    let mut candidate: Option<(Option<String>, usize)> = None;

    for index in 0..tokens.len() {
        let token = &tokens[index];
        if stack.is_empty()
            && token.value == "defined_text"
            && !token.quoted
            && tokens.get(index + 1).is_some_and(|t| t.value == "=")
            && tokens.get(index + 2).is_some_and(|t| t.value == "{")
        {
            candidate = Some((None, 0));
        }
        if token.value == "{" && !token.quoted {
            stack.push(candidate.take());
        } else if token.value == "}" && !token.quoted {
            let Some(block) = stack.pop() else {
                return ScriptedLocalisationResult {
                    definitions: Vec::new(),
                    complete: false,
                };
            };
            if stack.is_empty()
                && let Some((Some(name), def_line)) = block
            {
                definitions.push(ScriptedDefinition {
                    name,
                    path: relative_path.to_owned(),
                    line: def_line,
                });
            }
        } else if stack.len() == 1
            && stack[0].is_some()
            && token.value == "name"
            && !token.quoted
            && tokens.get(index + 1).is_some_and(|t| t.value == "=")
            && let Some(val) = tokens.get(index + 2)
            && !val.value.is_empty()
            && val
                .value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            stack[0] = Some((Some(val.value.clone()), val.line));
        }
    }

    if !stack.is_empty() {
        ScriptedLocalisationResult {
            definitions: Vec::new(),
            complete: false,
        }
    } else {
        ScriptedLocalisationResult {
            definitions,
            complete: true,
        }
    }
}

pub(crate) fn system_time_nanos(t: std::io::Result<SystemTime>) -> u128 {
    t.ok()
        .and_then(|st| st.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

pub fn collect_scripted_localisation(
    repository: &Path,
    file_cache: &mut HashMap<PathBuf, CachedScriptFile>,
) -> std::io::Result<ScriptedLocalisationResult> {
    let canonical_repo = fs::canonicalize(repository)?;
    let scripted_root = canonical_repo.join("common").join("scripted_localisation");
    let canonical = match fs::canonicalize(&scripted_root) {
        Ok(p) => p,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            file_cache.clear();
            return Ok(ScriptedLocalisationResult {
                definitions: Vec::new(),
                complete: true,
            });
        }
        Err(err) => return Err(err),
    };
    if assert_canonical_containment(&canonical_repo, &canonical, &scripted_root).is_err() {
        return Ok(ScriptedLocalisationResult {
            definitions: Vec::new(),
            complete: false,
        });
    }

    let mut definitions = Vec::new();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let mut complete = true;
    let mut files = 0usize;
    let mut bytes = 0u64;

    let mut stack = vec![(canonical, 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if !complete {
            break;
        }
        if depth > MAX_WALK_DEPTH {
            complete = false;
            break;
        }
        for entry in fs::read_dir(&dir)? {
            if !complete {
                break;
            }
            let entry = entry?;
            let ftype = entry.file_type()?;
            if ftype.is_symlink() {
                continue;
            }
            let location = entry.path();
            if ftype.is_dir() {
                stack.push((location, depth + 1));
                continue;
            }
            if !ftype.is_file() {
                continue;
            }
            let name = entry.file_name();
            if !name
                .to_string_lossy()
                .to_ascii_lowercase()
                .ends_with(".txt")
            {
                continue;
            }
            let resolved = match fs::canonicalize(&location) {
                Ok(p) => p,
                Err(_) => {
                    complete = false;
                    continue;
                }
            };
            let Ok(rel_path) = assert_canonical_containment(&canonical_repo, &resolved, &location)
            else {
                continue;
            };
            let meta = fs::metadata(&resolved)?;
            files += 1;
            bytes = bytes.saturating_add(meta.len());
            if files > MAX_SCRIPT_FILES
                || meta.len() > MAX_SCRIPT_FILE_BYTES
                || bytes > MAX_SCRIPT_TOTAL_BYTES
            {
                complete = false;
                break;
            }
            let mtime_ns = system_time_nanos(meta.modified());
            let ctime_ns = system_time_nanos(meta.created());
            seen.insert(resolved.clone());

            let parsed = if let Some(cached) = file_cache.get(&resolved)
                && cached.size == meta.len()
                && cached.mtime_ns == mtime_ns
                && cached.ctime_ns == ctime_ns
            {
                cached.parsed.clone()
            } else {
                let Some(raw) =
                    read_contained_lossy(&canonical_repo, &resolved, MAX_SCRIPT_FILE_BYTES)
                else {
                    complete = false;
                    break;
                };
                let parsed = scripted_localisation_definitions(&raw, &rel_path);
                file_cache.insert(
                    resolved,
                    CachedScriptFile {
                        size: meta.len(),
                        mtime_ns,
                        ctime_ns,
                        parsed: parsed.clone(),
                    },
                );
                parsed
            };
            if !parsed.complete {
                complete = false;
            }
            definitions.extend(parsed.definitions);
        }
    }

    file_cache.retain(|k, _| seen.contains(k));
    definitions.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.line.cmp(&b.line))
    });
    Ok(ScriptedLocalisationResult {
        definitions,
        complete,
    })
}

struct DocumentedCache {
    stamp: String,
    names: Vec<String>,
}

fn doc_cache() -> &'static Mutex<DocumentedCache> {
    static CACHE: OnceLock<Mutex<DocumentedCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(DocumentedCache {
            stamp: String::new(),
            names: Vec::new(),
        })
    })
}

pub fn documented_getter_stamp() -> String {
    doc_cache()
        .lock()
        .map(|g| g.stamp.clone())
        .unwrap_or_default()
}

/// Scans optional local HOI4 `documentation/loc_objects_documentation.md` for `Get...` identifiers.
pub fn documented_getter_names() -> Vec<String> {
    let game_dir = std::env::var("EAW_HOI4_DIRECTORY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let pf86 = std::env::var("ProgramFiles(x86)")
                .unwrap_or_else(|_| r"C:\Program Files (x86)".to_owned());
            PathBuf::from(pf86)
                .join("Steam")
                .join("steamapps")
                .join("common")
                .join("Hearts of Iron IV")
        });
    let file = game_dir
        .join("documentation")
        .join("loc_objects_documentation.md");
    let Ok(meta) = fs::metadata(&file) else {
        if let Ok(mut guard) = doc_cache().lock() {
            guard.stamp.clear();
            guard.names.clear();
        }
        return Vec::new();
    };
    if meta.len() > 4 * 1024 * 1024 {
        if let Ok(mut guard) = doc_cache().lock() {
            guard.stamp.clear();
            guard.names.clear();
        }
        return Vec::new();
    }
    let mtime_ns = system_time_nanos(meta.modified());
    let stamp = format!("{}\n{}\n{mtime_ns}", file.display(), meta.len());

    if let Ok(guard) = doc_cache().lock()
        && guard.stamp == stamp
    {
        return guard.names.clone();
    }

    let Ok(mut doc_file) = File::open(&file) else {
        if let Ok(mut guard) = doc_cache().lock() {
            guard.stamp.clear();
            guard.names.clear();
        }
        return Vec::new();
    };
    let mut doc_bytes = Vec::new();
    if (&mut doc_file)
        .take(4 * 1024 * 1024 + 1)
        .read_to_end(&mut doc_bytes)
        .is_err()
        || doc_bytes.len() > 4 * 1024 * 1024
    {
        if let Ok(mut guard) = doc_cache().lock() {
            guard.stamp.clear();
            guard.names.clear();
        }
        return Vec::new();
    }
    let source = String::from_utf8_lossy(&doc_bytes);

    let names = extract_get_identifiers(&source);
    if let Ok(mut guard) = doc_cache().lock() {
        guard.stamp = stamp;
        guard.names = names.clone();
    }
    names
}

fn read_contained_lossy(canonical_repo: &Path, path: &Path, max_bytes: u64) -> Option<String> {
    let mut file = File::open(path).ok()?;
    #[cfg(windows)]
    {
        let handle_path = eaw_win::file_identity::final_path_by_handle(&file).ok()?;
        assert_canonical_containment(canonical_repo, &handle_path, path).ok()?;
    }
    let mut raw = Vec::new();
    (&mut file)
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() as u64 > max_bytes {
        return None;
    }
    Some(String::from_utf8_lossy(&raw).into_owned())
}

fn extract_get_identifiers(source: &str) -> Vec<String> {
    let mut set = BTreeSet::new();
    let bytes = source.as_bytes();
    let mut i = 0usize;
    while i + 4 <= bytes.len() {
        let word_start = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if word_start && &bytes[i..i + 3] == b"Get" {
            let mut end = i + 3;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            if end > i + 3 {
                set.insert(source[i..end].to_owned());
                i = end;
                continue;
            }
        }
        i += 1;
    }
    set.into_iter().collect()
}
