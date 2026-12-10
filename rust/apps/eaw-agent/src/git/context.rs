//! Local Git commit/blob queries and English original lookup (`git-ticket-context.mts`).

use std::path::Path;
use std::time::Duration;

use eaw_core::localisation::records::read_localisation_line;
use serde::{Deserialize, Serialize};

use super::history::{is_valid_commit_sha, supported_relative_path};
use super::{run_git_async, run_git_sync};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnglishOriginalMatch {
    pub file: String,
    pub line: usize,
    pub key: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnglishOriginalResult {
    pub key: String,
    pub commit: String,
    pub matches: Vec<EnglishOriginalMatch>,
}

pub fn current_git_commit(repository: &Path) -> Result<String, String> {
    let out = run_git_sync(&["rev-parse", "HEAD"], repository)
        .map_err(|_| "Не удалось определить текущий Git-коммит.".to_owned())?;
    let sha = out.stdout.trim();
    if out.status != 0 || !is_valid_commit_sha(sha) {
        return Err("Не удалось определить текущий Git-коммит.".into());
    }
    Ok(sha.to_ascii_lowercase())
}

pub async fn current_git_commit_async(repository: &Path) -> Result<String, String> {
    let out = run_git_async(
        &["rev-parse", "HEAD"],
        repository,
        Duration::from_secs(10),
        4096,
    )
    .await
    .map_err(|_| "Не удалось определить текущий Git-коммит.".to_owned())?;
    let sha = out.stdout.trim();
    if out.status != 0 || !is_valid_commit_sha(sha) {
        return Err("Не удалось определить текущий Git-коммит.".into());
    }
    Ok(sha.to_ascii_lowercase())
}

fn checked_git_file_path(relative_path: &str) -> Result<String, String> {
    supported_relative_path(relative_path)
}

pub fn current_git_file_blob(repository: &Path, relative_path: &str) -> Result<String, String> {
    let normalised = checked_git_file_path(relative_path)?;
    let spec = format!("HEAD:{normalised}");
    let out = run_git_sync(&["rev-parse", &spec], repository).map_err(|_| {
        "Не удалось определить Git-версию файла. Обновите репозиторий через GitHub Desktop."
            .to_owned()
    })?;
    let sha = out.stdout.trim();
    if out.status != 0 || !is_valid_commit_sha(sha) {
        return Err(
            "Не удалось определить Git-версию файла. Обновите репозиторий через GitHub Desktop."
                .into(),
        );
    }
    Ok(sha.to_ascii_lowercase())
}

pub async fn current_git_file_blob_async(
    repository: &Path,
    relative_path: &str,
) -> Result<String, String> {
    let normalised = checked_git_file_path(relative_path)?;
    let spec = format!("HEAD:{normalised}");
    let out = run_git_async(
        &["rev-parse", &spec],
        repository,
        Duration::from_secs(10),
        4096,
    )
    .await
    .map_err(|_| {
        "Не удалось определить Git-версию файла. Обновите репозиторий через GitHub Desktop."
            .to_owned()
    })?;
    let sha = out.stdout.trim();
    if out.status != 0 || !is_valid_commit_sha(sha) {
        return Err(
            "Не удалось определить Git-версию файла. Обновите репозиторий через GitHub Desktop."
                .into(),
        );
    }
    Ok(sha.to_ascii_lowercase())
}

/// Searches English localisation files at `commit` (or `HEAD`) for exact declarations of `key`.
pub async fn english_original_at_commit(
    repository: &Path,
    key: &str,
    commit: &str,
) -> Result<EnglishOriginalResult, String> {
    let localisation_key = key.trim();
    if localisation_key.is_empty()
        || localisation_key.len() > 512
        || localisation_key
            .chars()
            .any(|c| c <= ' ' || c == '\u{007f}' || c == ':')
    {
        return Err("Не удалось определить ключ локализации под курсором.".into());
    }
    if !is_valid_commit_sha(commit) {
        return Err("Не удалось определить базовый коммит тикета.".into());
    }
    let needle = format!("{localisation_key}:");
    let searched = run_git_async(
        &[
            "-c",
            "core.quotepath=false",
            "grep",
            "-n",
            "-F",
            "-e",
            &needle,
            commit,
            "--",
            "localisation/english",
            "localisation/replace/english",
        ],
        repository,
        Duration::from_secs(8),
        8 * 1024 * 1024,
    )
    .await
    .map_err(|_| "Не удалось прочитать английскую локализацию из Git.".to_owned())?;

    if searched.status != 0 && searched.status != 1 {
        return Err("Не удалось прочитать английскую локализацию из Git.".into());
    }

    let prefix = format!("{commit}:");
    let mut matches = Vec::new();
    for raw_line in searched.stdout.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let value = line.strip_prefix(&prefix).unwrap_or(line);
        let Some((file, rest)) = value.split_once(':') else {
            continue;
        };
        if !(file.starts_with("localisation/english/")
            || file.starts_with("localisation/replace/english/"))
        {
            continue;
        }
        let Some((line_num_str, content)) = rest.split_once(':') else {
            continue;
        };
        let Ok(line_number) = line_num_str.parse::<usize>() else {
            continue;
        };
        let Some(record) = read_localisation_line(content, line_number) else {
            continue;
        };
        if record.key != localisation_key || record.fault.is_some() {
            continue;
        }
        matches.push(EnglishOriginalMatch {
            file: file.to_owned(),
            line: line_number,
            key: localisation_key.to_owned(),
            text: record.value,
        });
        if matches.len() >= 20 {
            break;
        }
    }

    Ok(EnglishOriginalResult {
        key: localisation_key.to_owned(),
        commit: commit.to_owned(),
        matches,
    })
}
