//! RU/EN localisation pair structural & technical audit (`localisation-audit.mjs`).

use std::path::Path;

use eaw_core::localisation::markup::{TechnicalDifference, compare_technical_insertions};
use eaw_core::localisation::records::parse_localisation_records;
use eaw_core::text::without_utf8_bom;
use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::tracked_fs::{normalise_tracked_path, read_tracked_bytes_bounded};

const AUDIT_CACHE_VERSION: u32 = 3;
const MAX_AUDIT_FILE_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditOccurrence {
    pub key: String,
    pub text: String,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditSide {
    pub line: usize,
    pub text: String,
    pub count: usize,
    pub occurrences: Vec<AuditOccurrence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditDuplicate {
    pub key: String,
    pub count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineComment {
    pub line: usize,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditRow {
    pub key: String,
    pub status: String,
    pub russian: Option<AuditSide>,
    pub english: Option<AuditSide>,
    pub technical_issues: Vec<TechnicalDifference>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalisationAuditReport {
    pub current_path: String,
    pub pair_path: String,
    pub current_key_count: usize,
    pub pair_key_count: usize,
    pub current_line_count: usize,
    pub pair_line_count: usize,
    pub missing_in_pair: Vec<String>,
    pub missing_in_current: Vec<String>,
    pub duplicates_current: Vec<AuditDuplicate>,
    pub duplicates_pair: Vec<AuditDuplicate>,
    pub russian_path: String,
    pub english_path: String,
    pub russian_key_count: usize,
    pub english_key_count: usize,
    pub russian_line_count: usize,
    pub english_line_count: usize,
    pub structure_matches: bool,
    pub russian_structure_text: String,
    pub english_structure_text: String,
    pub russian_diff_text: String,
    pub english_diff_text: String,
    pub russian_inline_comments: Vec<InlineComment>,
    pub english_inline_comments: Vec<InlineComment>,
    pub rows: Vec<AuditRow>,
}

pub struct AuditPairBytes {
    pub source_path: String,
    pub other_path: String,
    pub source: Vec<u8>,
    pub other: Vec<u8>,
}

pub fn counterpart_path(relative_path: &str) -> Result<String, String> {
    let value = relative_path.replace('\\', "/");
    if value.contains("/russian/") {
        let swapped = value.replacen("/russian/", "/english/", 1);
        return Ok(replace_lang_suffix(&swapped, "_l_russian", "_l_english"));
    }
    if value.contains("/english/") {
        let swapped = value.replacen("/english/", "/russian/", 1);
        return Ok(replace_lang_suffix(&swapped, "_l_english", "_l_russian"));
    }
    Err("Сверка доступна только для русской и английской локализации.".into())
}

fn replace_lang_suffix(path: &str, from: &str, to: &str) -> String {
    let lower = path.to_ascii_lowercase();
    for ext in [".yml", ".yaml"] {
        let needle = format!("{from}{ext}");
        if lower.ends_with(&needle) {
            let ext_len = ext.len();
            let stem_end = path.len() - needle.len();
            let orig_ext = &path[path.len() - ext_len..];
            return format!("{}{to}{orig_ext}", &path[..stem_end]);
        }
    }
    path.to_owned()
}

fn comment_parts(line: &str) -> (&str, &str) {
    let mut quoted = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && quoted {
            escaped = true;
            continue;
        }
        if ch == '"' {
            quoted = !quoted;
            continue;
        }
        if ch == '#' && !quoted {
            return (&line[..idx], &line[idx..]);
        }
    }
    (line, "")
}

fn is_ru_en_header(content: &str) -> bool {
    let lower = content.trim().to_ascii_lowercase();
    let Some(rest) = lower
        .strip_prefix("l_russian")
        .or_else(|| lower.strip_prefix("l_english"))
    else {
        return false;
    };
    rest.trim() == ":"
}

fn leading_key(content: &str) -> Option<&str> {
    let trimmed = content.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let colon = trimmed.find(':')?;
    let key = trimmed[..colon].trim();
    if key.is_empty() { None } else { Some(key) }
}

pub fn localisation_structure(text: &str) -> Vec<String> {
    without_utf8_bom(text)
        .replace("\r\n", "\n")
        .split('\n')
        .map(|line| {
            let (raw_content, raw_comment) = comment_parts(line);
            let content = raw_content.trim();
            let comment = raw_comment.trim();
            if content.is_empty() && !comment.is_empty() {
                return format!("# КОММЕНТАРИЙ {comment}");
            }
            if content.is_empty() {
                return "␠ ПУСТАЯ СТРОКА".into();
            }
            let suffix = if comment.is_empty() {
                String::new()
            } else {
                format!(" {comment}")
            };
            if is_ru_en_header(content) {
                return format!("◆ ЗАГОЛОВОК ЛОКАЛИЗАЦИИ{suffix}");
            }
            if let Some(key) = leading_key(content) {
                return format!("КЛЮЧ {key}");
            }
            format!("⋯ СТРОКА БЕЗ КЛЮЧА{suffix}")
        })
        .collect()
}

pub fn localisation_diff_text(text: &str) -> String {
    without_utf8_bom(text)
        .replace("\r\n", "\n")
        .split('\n')
        .map(|line| {
            let (raw_content, raw_comment) = comment_parts(line);
            let content = raw_content.trim();
            let suffix = if raw_comment.is_empty() {
                String::new()
            } else if raw_content.trim_end().is_empty() {
                raw_comment.trim().to_owned()
            } else {
                format!(" {}", raw_comment.trim())
            };
            if content.is_empty() {
                return suffix;
            }
            if is_ru_en_header(content) {
                return format!("l_localisation:{suffix}");
            }
            if let Some(formatted) = canonical_diff_key_line(raw_content) {
                return formatted;
            }
            format!("{raw_content}{suffix}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn canonical_diff_key_line(raw_content: &str) -> Option<String> {
    let indent_len = raw_content
        .char_indices()
        .find(|(_, c)| !c.is_whitespace())
        .map_or(raw_content.len(), |(idx, _)| idx);
    let indent = &raw_content[..indent_len];
    let body = &raw_content[indent_len..];
    if body.is_empty() || body.starts_with('#') {
        return None;
    }
    let colon = body.find(':')?;
    let key = body[..colon].trim();
    if key.is_empty() {
        return None;
    }
    let after_colon = body[colon + 1..].trim_start();
    let after_digits = after_colon.trim_start_matches(|c: char| c.is_ascii_digit());
    let tail = after_digits.trim();
    let valid_tail =
        tail.is_empty() || (tail.len() >= 2 && tail.starts_with('"') && tail.ends_with('"'));
    valid_tail.then(|| format!("{indent}{key}: \"…\""))
}

pub fn localisation_inline_comments(text: &str) -> Vec<InlineComment> {
    without_utf8_bom(text)
        .replace("\r\n", "\n")
        .split('\n')
        .enumerate()
        .filter_map(|(idx, line)| {
            let (raw_content, raw_comment) = comment_parts(line);
            if raw_comment.is_empty() {
                return None;
            }
            let content = raw_content.trim();
            if is_ru_en_header(content) {
                return None;
            }
            leading_key(content).map(|_| InlineComment {
                line: idx + 1,
                text: raw_comment.trim().to_owned(),
            })
        })
        .collect()
}

pub fn read_audit_pair(repository: &Path, requested_path: &Path) -> Result<AuditPairBytes, String> {
    let abs_req = if requested_path.is_absolute() {
        requested_path.to_path_buf()
    } else {
        repository.join(requested_path)
    };
    let source_path = normalise_tracked_path(repository, &abs_req).map_err(|e| e.to_string())?;
    let other_path = counterpart_path(&source_path)?;
    let (_, source) = read_tracked_bytes_bounded(
        repository,
        &repository.join(&source_path),
        MAX_AUDIT_FILE_BYTES,
    )
    .map_err(|e| format!("Не удалось прочитать файл: {source_path}. {e}"))?;
    let (_, other) = read_tracked_bytes_bounded(
        repository,
        &repository.join(&other_path),
        MAX_AUDIT_FILE_BYTES,
    )
    .map_err(|e| format!("Не удалось найти парный файл: {other_path}. {e}"))?;
    Ok(AuditPairBytes {
        source_path,
        other_path,
        source,
        other,
    })
}

pub fn audit_cache_key(pair: &AuditPairBytes) -> String {
    let mut hash = Sha256::new();
    hash.update(pair.source_path.as_bytes());
    hash.update(b"\0");
    hash.update(&pair.source);
    hash.update(b"\0");
    hash.update(pair.other_path.as_bytes());
    hash.update(b"\0");
    hash.update(&pair.other);
    let digest = hex::encode(hash.finalize());
    serde_json::json!([
        AUDIT_CACHE_VERSION,
        pair.source_path,
        pair.other_path,
        digest
    ])
    .to_string()
}

pub fn audit_pair(pair: &AuditPairBytes) -> LocalisationAuditReport {
    let source = String::from_utf8_lossy(&pair.source);
    let other = String::from_utf8_lossy(&pair.other);

    let group = |text: &str| {
        let mut map: IndexMap<String, Vec<AuditOccurrence>> = IndexMap::new();
        for rec in parse_localisation_records(without_utf8_bom(text)) {
            if rec.fault.is_some() {
                continue;
            }
            map.entry(rec.key.clone())
                .or_default()
                .push(AuditOccurrence {
                    key: rec.key,
                    text: rec.value,
                    line: rec.line_number,
                });
        }
        map
    };

    let make_side = |items: Option<&Vec<AuditOccurrence>>| -> Option<AuditSide> {
        let list = items.filter(|v| !v.is_empty())?;
        Some(AuditSide {
            line: list[0].line,
            text: list[0].text.clone(),
            count: list.len(),
            occurrences: list.clone(),
        })
    };

    let source_keys = group(&source);
    let other_keys = group(&other);
    let missing_in_pair: Vec<String> = source_keys
        .keys()
        .filter(|k| !other_keys.contains_key(*k))
        .cloned()
        .collect();
    let missing_in_current: Vec<String> = other_keys
        .keys()
        .filter(|k| !source_keys.contains_key(*k))
        .cloned()
        .collect();
    let duplicates_current: Vec<AuditDuplicate> = source_keys
        .iter()
        .filter(|(_, v)| v.len() > 1)
        .map(|(k, v)| AuditDuplicate {
            key: k.clone(),
            count: v.len(),
        })
        .collect();
    let duplicates_pair: Vec<AuditDuplicate> = other_keys
        .iter()
        .filter(|(_, v)| v.len() > 1)
        .map(|(k, v)| AuditDuplicate {
            key: k.clone(),
            count: v.len(),
        })
        .collect();

    let source_is_russian = pair.source_path.contains("/russian/");
    let (russian_path, english_path) = if source_is_russian {
        (pair.source_path.clone(), pair.other_path.clone())
    } else {
        (pair.other_path.clone(), pair.source_path.clone())
    };
    let (russian_keys, english_keys) = if source_is_russian {
        (&source_keys, &other_keys)
    } else {
        (&other_keys, &source_keys)
    };
    let (russian_text, english_text) = if source_is_russian {
        (source.as_ref(), other.as_ref())
    } else {
        (other.as_ref(), source.as_ref())
    };

    let russian_structure = localisation_structure(russian_text);
    let english_structure = localisation_structure(english_text);
    let mut ordered_keys: IndexSet<&str> = IndexSet::new();
    for k in russian_keys.keys().chain(english_keys.keys()) {
        ordered_keys.insert(k.as_str());
    }
    let empty_equiv = IndexMap::new();
    let rows: Vec<AuditRow> = ordered_keys
        .into_iter()
        .map(|key| {
            let russian = make_side(russian_keys.get(key));
            let english = make_side(english_keys.get(key));
            let (status, technical_issues) = match (&russian, &english) {
                (None, _) => ("missing-russian", Vec::new()),
                (_, None) => ("missing-english", Vec::new()),
                (Some(ru), Some(en)) if ru.count > 1 || en.count > 1 => ("duplicate", Vec::new()),
                (Some(ru), Some(en)) => (
                    "ok",
                    compare_technical_insertions(&ru.text, &en.text, &empty_equiv),
                ),
            };
            AuditRow {
                key: key.to_owned(),
                status: status.to_owned(),
                russian,
                english,
                technical_issues,
            }
        })
        .collect();

    let line_count = |s: &str| without_utf8_bom(s).split('\n').count();
    LocalisationAuditReport {
        current_path: pair.source_path.clone(),
        pair_path: pair.other_path.clone(),
        current_key_count: source_keys.len(),
        pair_key_count: other_keys.len(),
        current_line_count: line_count(&source),
        pair_line_count: line_count(&other),
        missing_in_pair,
        missing_in_current,
        duplicates_current,
        duplicates_pair,
        russian_path,
        english_path,
        russian_key_count: russian_keys.len(),
        english_key_count: english_keys.len(),
        russian_line_count: line_count(russian_text),
        english_line_count: line_count(english_text),
        structure_matches: russian_structure == english_structure,
        russian_structure_text: russian_structure.join("\n"),
        english_structure_text: english_structure.join("\n"),
        russian_diff_text: localisation_diff_text(russian_text),
        english_diff_text: localisation_diff_text(english_text),
        russian_inline_comments: localisation_inline_comments(russian_text),
        english_inline_comments: localisation_inline_comments(english_text),
        rows,
    }
}

pub fn audit_localisation(
    repository: &Path,
    requested_path: &Path,
) -> Result<LocalisationAuditReport, String> {
    Ok(audit_pair(&read_audit_pair(repository, requested_path)?))
}
