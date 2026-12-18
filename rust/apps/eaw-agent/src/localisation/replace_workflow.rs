//! Transactional key-replacement preview and atomic apply with rollback
//! (`key-replacement-workflow.mjs`).

use std::fs;
use std::path::{Path, PathBuf};

use eaw_core::localisation::language::{
    IgnoredReplacementEntry, ReplacementLanguage, ReplacementMode,
};
use eaw_core::localisation::replace::{
    AMBIGUOUS_QUOTE_MESSAGE, KeyReplacementEntry, LocalisationEntry, parse_key_replacement_batch,
    replace_localisation_values, scan_localisation_entries,
};
use eaw_core::permissions::require_document_edit;
use eaw_core::text::{normalise_line_endings, with_utf8_bom, without_utf8_bom};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::tracked_fs::{
    MAX_TRACKED_TEXT_BYTES, TrackedFsError, WrittenReceipt, assert_canonical_containment,
    read_tracked_bytes_bounded, restore_tracked_raw_bytes, write_tracked_text_file_checked,
};

const MAX_BATCH_ENTRIES: usize = 500;
const MAX_WALK_DEPTH: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowErrorItem {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub line: usize,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyMatchLocation {
    pub file: String,
    pub line: usize,
    pub old_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateKeyMatches {
    pub key: String,
    pub matches: Vec<KeyMatchLocation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedChange {
    pub key: String,
    pub file: String,
    pub old_text: String,
    pub new_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedFileHash {
    pub path: String,
    pub hash: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyReplacementPreview {
    pub entries: Vec<KeyReplacementEntry>,
    pub errors: Vec<WorkflowErrorItem>,
    pub duplicate_keys: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ignored_entries: Option<Vec<IgnoredReplacementEntry>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ignored_comments: Option<usize>,
    pub missing_keys: Vec<String>,
    pub duplicate_matches: Vec<DuplicateKeyMatches>,
    pub changes: Vec<PlannedChange>,
    pub files: Vec<ExpectedFileHash>,
    pub language: ReplacementLanguage,
    pub mode: ReplacementMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyReplacementApplyResult {
    pub changed_keys: usize,
    pub changed_files: usize,
}

fn sha256_hex(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

fn replacement_roots(repo: &Path, language: ReplacementLanguage) -> [PathBuf; 2] {
    let sub = match language {
        ReplacementLanguage::English => "english",
        ReplacementLanguage::Russian => "russian",
    };
    [
        repo.join("localisation").join(sub),
        repo.join("localisation").join("replace").join(sub),
    ]
}

fn collect_localisation_files(
    repo: &Path,
    language: ReplacementLanguage,
) -> std::io::Result<Vec<PathBuf>> {
    let canonical_repo = fs::canonicalize(repo)?;
    let mut files = Vec::new();
    for base in replacement_roots(&canonical_repo, language) {
        let canonical_base = match fs::canonicalize(&base) {
            Ok(p) => p,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        if assert_canonical_containment(&canonical_repo, &canonical_base, &base).is_err() {
            continue;
        }
        let mut stack = vec![(canonical_base, 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            if depth > MAX_WALK_DEPTH {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Localisation directory nesting exceeds maximum allowed depth",
                ));
            }
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                let ftype = entry.file_type()?;
                if ftype.is_symlink() {
                    continue;
                }
                let path = entry.path();
                if ftype.is_dir() {
                    stack.push((path, depth + 1));
                } else if ftype.is_file() {
                    let lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
                    if lower.ends_with(".yml") || lower.ends_with(".yaml") {
                        files.push(path);
                    }
                }
            }
        }
    }
    files.sort();
    Ok(files)
}

struct FileSnapshot {
    path: String,
    hash: String,
    text: String,
    matches: Vec<LocalisationEntry>,
}

pub fn preview_key_replacements(
    repo: &Path,
    input: &str,
    language: ReplacementLanguage,
    mode: ReplacementMode,
) -> Result<KeyReplacementPreview, String> {
    let parsed = parse_key_replacement_batch(input, mode, language);
    let mut errors: Vec<WorkflowErrorItem> = parsed
        .errors
        .into_iter()
        .map(|e| WorkflowErrorItem {
            file: None,
            key: None,
            line: e.line,
            message: e.message,
        })
        .collect();
    if parsed.entries.len() > MAX_BATCH_ENTRIES {
        errors.push(WorkflowErrorItem {
            file: None,
            key: None,
            line: 0,
            message: format!("За один раз допускается не более {MAX_BATCH_ENTRIES} ключей."),
        });
    }
    if !errors.is_empty() || !parsed.duplicate_keys.is_empty() || parsed.entries.is_empty() {
        return Ok(KeyReplacementPreview {
            entries: parsed.entries,
            errors,
            duplicate_keys: parsed.duplicate_keys,
            ignored_entries: parsed.ignored_entries,
            ignored_comments: parsed.ignored_comments,
            missing_keys: Vec::new(),
            duplicate_matches: Vec::new(),
            changes: Vec::new(),
            files: Vec::new(),
            language,
            mode,
        });
    }

    let wanted: IndexMap<String, String> = parsed
        .entries
        .iter()
        .map(|e| (e.key.clone(), e.text.clone()))
        .collect();
    let mut found: IndexMap<String, Vec<KeyMatchLocation>> = parsed
        .entries
        .iter()
        .map(|e| (e.key.clone(), Vec::new()))
        .collect();
    let mut file_values = Vec::new();
    let mut source_errors = Vec::new();

    for absolute_path in collect_localisation_files(repo, language).map_err(|e| e.to_string())? {
        let (relative, raw_bytes) =
            read_tracked_bytes_bounded(repo, &absolute_path, MAX_TRACKED_TEXT_BYTES)
                .map_err(|e| e.to_string())?;
        let raw = match String::from_utf8(raw_bytes) {
            Ok(text) => text,
            Err(utf8_err) => {
                // Only fail preview if this non-UTF-8 file actually holds one of the requested keys;
                // never silently decode lossy UTF-8 into a write candidate.
                let lossy = String::from_utf8_lossy(utf8_err.as_bytes());
                let scanned = scan_localisation_entries(without_utf8_bom(&lossy));
                let matched_key = scanned
                    .entries
                    .iter()
                    .find(|e| wanted.contains_key(&e.key))
                    .map(|e| (e.key.clone(), e.line))
                    .or_else(|| {
                        scanned
                            .ambiguous_entries
                            .iter()
                            .find(|e| wanted.contains_key(&e.key))
                            .map(|e| (e.key.clone(), e.line))
                    });
                if let Some((key, line)) = matched_key {
                    source_errors.push(WorkflowErrorItem {
                        file: Some(relative),
                        key: Some(key),
                        line,
                        message: "Файл содержит некорректные байты UTF-8; пакетная замена невозможна без потери символов.".into(),
                    });
                }
                continue;
            }
        };
        let text = without_utf8_bom(&raw).to_owned();
        let scanned = scan_localisation_entries(&text);
        for amb in scanned.ambiguous_entries {
            if wanted.contains_key(&amb.key) {
                source_errors.push(WorkflowErrorItem {
                    file: Some(relative.clone()),
                    key: Some(amb.key),
                    line: amb.line,
                    message: AMBIGUOUS_QUOTE_MESSAGE.into(),
                });
            }
        }
        let matches: Vec<LocalisationEntry> = scanned
            .entries
            .into_iter()
            .filter(|e| wanted.contains_key(&e.key))
            .collect();
        if matches.is_empty() {
            continue;
        }
        for m in &matches {
            if let Some(slot) = found.get_mut(&m.key) {
                slot.push(KeyMatchLocation {
                    file: relative.clone(),
                    line: m.line,
                    old_text: m.text.clone(),
                });
            }
        }
        file_values.push(FileSnapshot {
            path: relative,
            hash: sha256_hex(&text),
            text,
            matches,
        });
    }

    if !source_errors.is_empty() {
        return Ok(KeyReplacementPreview {
            entries: parsed.entries,
            errors: source_errors,
            duplicate_keys: parsed.duplicate_keys,
            ignored_entries: parsed.ignored_entries,
            ignored_comments: parsed.ignored_comments,
            missing_keys: Vec::new(),
            duplicate_matches: Vec::new(),
            changes: Vec::new(),
            files: Vec::new(),
            language,
            mode,
        });
    }

    let missing_keys: Vec<String> = found
        .iter()
        .filter(|(_, list)| list.is_empty())
        .map(|(k, _)| k.clone())
        .collect();
    let duplicate_matches: Vec<DuplicateKeyMatches> = found
        .iter()
        .filter(|(_, list)| list.len() > 1)
        .map(|(k, list)| DuplicateKeyMatches {
            key: k.clone(),
            matches: list.clone(),
        })
        .collect();
    let changes: Vec<PlannedChange> = found
        .iter()
        .filter(|(_, list)| list.len() == 1)
        .map(|(k, list)| PlannedChange {
            key: k.clone(),
            file: list[0].file.clone(),
            old_text: list[0].old_text.clone(),
            new_text: wanted[k].clone(),
        })
        .collect();

    let safe_wanted: IndexMap<String, String> = changes
        .iter()
        .map(|c| (c.key.clone(), c.new_text.clone()))
        .collect();
    let mut files = Vec::new();
    for snap in file_values {
        if snap
            .matches
            .iter()
            .any(|m| safe_wanted.contains_key(&m.key))
            && let Ok(replaced) = replace_localisation_values(&snap.text, &safe_wanted)
            && replaced.text != snap.text
        {
            files.push(ExpectedFileHash {
                path: snap.path,
                hash: snap.hash,
            });
        }
    }

    Ok(KeyReplacementPreview {
        entries: parsed.entries,
        errors,
        duplicate_keys: parsed.duplicate_keys,
        ignored_entries: parsed.ignored_entries,
        ignored_comments: parsed.ignored_comments,
        missing_keys,
        duplicate_matches,
        changes,
        files,
        language,
        mode,
    })
}

/// Applies a verified batch replacement atomically per file, rolling back
/// previously written files on any hash mismatch or write failure.
///
/// Requires explicit `actor_roles` (authenticated session identity).
pub fn apply_key_replacements(
    repo: &Path,
    actor_roles: &[String],
    input: &str,
    expected_files: &[ExpectedFileHash],
    language: ReplacementLanguage,
    mode: ReplacementMode,
) -> Result<KeyReplacementApplyResult, String> {
    apply_key_replacements_checked(
        repo,
        actor_roles,
        input,
        expected_files,
        language,
        mode,
        |_| Ok(()),
        |_| Ok(()),
    )
}

/// Binds a file's raw content hash to a `(branch, head)` checkout pair so a preview
/// computed on branch A cannot be confirmed onto branch B even at the same commit SHA.
pub fn bind_preview_file_hash(branch: &str, head: &str, content_hash: &str) -> String {
    let payload = serde_json::json!(["eaw-preview-v1", branch, head, content_hash]).to_string();
    sha256_hex(&payload)
}

/// Applies key replacements while invoking:
/// - `verify_checkout`: slower checkout/HEAD check run BEFORE the final target
///   handle identity verification (so concurrent edits while Git runs are caught);
/// - `authorize_commit`: fast in-memory role/session check run AFTER the final
///   handle identity verification immediately before `fs::rename`.
#[allow(clippy::too_many_arguments)]
pub fn apply_key_replacements_checked<C, F>(
    repo: &Path,
    actor_roles: &[String],
    input: &str,
    expected_files: &[ExpectedFileHash],
    language: ReplacementLanguage,
    mode: ReplacementMode,
    verify_checkout: C,
    authorize_commit: F,
) -> Result<KeyReplacementApplyResult, String>
where
    C: Fn(&str) -> Result<(), String>,
    F: Fn(&str) -> Result<(), String>,
{
    apply_key_replacements_bound(
        repo,
        actor_roles,
        input,
        expected_files,
        language,
        mode,
        None,
        verify_checkout,
        authorize_commit,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn apply_key_replacements_bound<C, F>(
    repo: &Path,
    actor_roles: &[String],
    input: &str,
    expected_files: &[ExpectedFileHash],
    language: ReplacementLanguage,
    mode: ReplacementMode,
    checkout_binding: Option<(&str, &str)>,
    verify_checkout: C,
    authorize_commit: F,
) -> Result<KeyReplacementApplyResult, String>
where
    C: Fn(&str) -> Result<(), String>,
    F: Fn(&str) -> Result<(), String>,
{
    let lang_dir = match language {
        ReplacementLanguage::English => "english",
        ReplacementLanguage::Russian => "russian",
    };
    require_document_edit(
        Some(actor_roles),
        &format!("localisation/{lang_dir}/batch.yml"),
    )?;

    let preview = preview_key_replacements(repo, input, language, mode)?;
    if !preview.errors.is_empty()
        || !preview.duplicate_keys.is_empty()
        || !preview.missing_keys.is_empty()
        || !preview.duplicate_matches.is_empty()
    {
        return Err("Предпросмотр содержит ошибки; применение остановлено.".into());
    }

    let expected_map: IndexMap<&str, &str> = expected_files
        .iter()
        .map(|f| (f.path.as_str(), f.hash.as_str()))
        .collect();
    if expected_files.len() != preview.files.len()
        || expected_map.len() != preview.files.len()
        || preview.files.iter().any(|f| {
            let wanted_hash = match checkout_binding {
                Some((branch, head)) => bind_preview_file_hash(branch, head, &f.hash),
                None => f.hash.clone(),
            };
            expected_map.get(f.path.as_str()).copied() != Some(wanted_hash.as_str())
        })
    {
        return Err(
            "Файлы изменились после предпросмотра. Обновите предпросмотр и повторите операцию."
                .into(),
        );
    }

    let wanted: IndexMap<String, String> = preview
        .entries
        .iter()
        .map(|e| (e.key.clone(), e.text.clone()))
        .collect();
    for file in &preview.files {
        require_document_edit(Some(actor_roles), &file.path)?;
        authorize_commit(&file.path)?;
        verify_checkout(&file.path)?;
    }

    struct RollbackEntry {
        path: String,
        absolute_path: PathBuf,
        original_bytes: Vec<u8>,
        receipt: WrittenReceipt,
    }
    let mut written_originals: Vec<RollbackEntry> = Vec::new();

    let result: Result<(), String> = (|| {
        for file in &preview.files {
            let absolute_path = repo.join(&file.path);
            let (canonical_rel, original_bytes) =
                read_tracked_bytes_bounded(repo, &absolute_path, MAX_TRACKED_TEXT_BYTES)
                    .map_err(|e| e.to_string())?;
            if canonical_rel != file.path {
                return Err(format!(
                    "Канонический путь файла изменился: {} -> {canonical_rel}",
                    file.path
                ));
            }
            require_document_edit(Some(actor_roles), &canonical_rel)?;
            let original_file = String::from_utf8(original_bytes.clone()).map_err(|_| {
                format!(
                    "Файл {} содержит некорректные байты UTF-8; запись отменена.",
                    file.path
                )
            })?;
            let original = without_utf8_bom(&original_file).to_owned();
            if sha256_hex(&original) != file.hash {
                return Err(format!("Файл {} изменился во время применения.", file.path));
            }
            let next = replace_localisation_values(&original, &wanted)?.text;
            let expected_before = normalise_line_endings(&original);
            let receipt = write_tracked_text_file_checked(
                repo,
                &absolute_path,
                &with_utf8_bom(&next),
                Some(&expected_before),
                |actual_rel| {
                    if actual_rel != file.path {
                        return Err(TrackedFsError::OutsideScope(format!(
                            "Канонический путь файла изменился перед записью: {} -> {actual_rel}",
                            file.path
                        )));
                    }
                    require_document_edit(Some(actor_roles), actual_rel)
                        .map_err(|msg| TrackedFsError::OutsideScope(msg.to_owned()))?;
                    authorize_commit(actual_rel).map_err(TrackedFsError::OutsideScope)
                },
                |canonical_rel| {
                    verify_checkout(canonical_rel).map_err(TrackedFsError::OutsideScope)?;
                    Ok(true)
                },
                |latest_rel| {
                    if latest_rel != file.path {
                        return Err(TrackedFsError::OutsideScope(format!(
                            "Канонический путь файла изменился перед записью: {} -> {latest_rel}",
                            file.path
                        )));
                    }
                    require_document_edit(Some(actor_roles), latest_rel)
                        .map_err(|msg| TrackedFsError::OutsideScope(msg.to_owned()))?;
                    authorize_commit(latest_rel).map_err(TrackedFsError::OutsideScope)?;
                    Ok(true)
                },
            )
            .map_err(|err| match err {
                TrackedFsError::ExternalChange(_) => {
                    format!("Файл {} изменился во время применения.", file.path)
                }
                other => other.to_string(),
            })?;
            if let Some(receipt) = receipt {
                written_originals.push(RollbackEntry {
                    path: file.path.clone(),
                    absolute_path,
                    original_bytes,
                    receipt,
                });
            }
        }
        Ok(())
    })();

    if let Err(err) = result {
        let mut rollback_failures = Vec::new();
        for item in written_originals.into_iter().rev() {
            if let Err(rb_err) = restore_tracked_raw_bytes(
                repo,
                &item.absolute_path,
                &item.original_bytes,
                &item.receipt,
            ) {
                rollback_failures.push(format!("{} ({rb_err})", item.path));
            }
        }
        if !rollback_failures.is_empty() {
            return Err(format!(
                "{err} Не удалось откатить файлы: {}",
                rollback_failures.join(", ")
            ));
        }
        return Err(err);
    }

    Ok(KeyReplacementApplyResult {
        changed_keys: preview.changes.len(),
        changed_files: preview.files.len(),
    })
}
