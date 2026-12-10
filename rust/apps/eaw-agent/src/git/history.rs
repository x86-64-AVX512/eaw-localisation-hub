//! Paginated local Git file history and ancestor-checked diff (`git-file-history.mts`).

use std::path::Path;

use eaw_core::text::without_utf8_bom;
use serde::{Deserialize, Serialize};

use super::run_git_sync;

const COMMIT_PREFIX: &str = "__EAW_HUB_COMMIT__";
const FIELD_SEPARATOR: char = '\x1f';
pub const MAXIMUM_HISTORY_OFFSET: usize = 50_000;
pub const MAXIMUM_PAGE_SIZE: usize = 100;
const MAX_SHOW_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileHistoryEntry {
    pub commit: String,
    pub short_commit: String,
    pub author: String,
    pub date: String,
    pub subject: String,
    pub historical_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileHistoryPage {
    pub entries: Vec<FileHistoryEntry>,
    pub offset: usize,
    pub next_offset: usize,
    pub has_more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileHistoryDiff {
    pub commit: String,
    pub head: String,
    pub from_commit: String,
    pub to_commit: String,
    pub base_text: String,
    pub head_text: String,
    pub historical_path: String,
    pub target_path: String,
    pub current_path: String,
}

pub fn is_valid_commit_sha(value: &str) -> bool {
    (40..=64).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn supported_relative_path(value: &str) -> Result<String, String> {
    let relative = value.replace('\\', "/");
    if relative.is_empty() || relative.starts_with('/') || relative.contains(['\0', '\r', '\n']) {
        return Err("Некорректный путь файла Git.".into());
    }
    if relative
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err("Файл находится вне репозитория.".into());
    }
    let lower = relative.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("localisation/") else {
        return Err("Файл не входит в поддерживаемую локализацию.".into());
    };
    let Some(after_scope) = rest
        .strip_prefix("russian/")
        .or_else(|| rest.strip_prefix("english/"))
        .or_else(|| rest.strip_prefix("replace/"))
    else {
        return Err("Файл не входит в поддерживаемую локализацию.".into());
    };
    if !(after_scope.ends_with(".yml") || after_scope.ends_with(".yaml")) {
        return Err("Файл не входит в поддерживаемую локализацию.".into());
    }
    Ok(relative)
}

fn run_git_checked(repository: &Path, args: &[&str], max_bytes: usize) -> Result<String, String> {
    let out = run_git_sync(args, repository).map_err(|e| e.to_string())?;
    if out.status != 0 {
        let detail = out.stderr.trim();
        return Err(if detail.is_empty() {
            "Git command failed".into()
        } else {
            detail.to_owned()
        });
    }
    if out.stdout.len() > max_bytes {
        return Err("Git output exceeds maximum allowed size".into());
    }
    Ok(out.stdout)
}

fn parse_history(output: &str, current_path: &str) -> Result<Vec<FileHistoryEntry>, String> {
    let mut entries = Vec::new();
    let mut historical_path = current_path.to_owned();
    for block in output.split(COMMIT_PREFIX).skip(1) {
        let body = block
            .strip_prefix("\r\n")
            .or_else(|| block.strip_prefix('\n'))
            .unwrap_or(block);
        let mut lines = body.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l));
        let header = lines.next().unwrap_or("");
        let mut fields = header.split(FIELD_SEPARATOR);
        let commit = fields.next().unwrap_or("");
        let short_commit = fields.next().unwrap_or("");
        let author = fields.next().unwrap_or("");
        let date = fields.next().unwrap_or("");
        let subject_rest: Vec<&str> = fields.collect();
        if !is_valid_commit_sha(commit) {
            continue;
        }
        let path_at_commit = historical_path.clone();
        for line in lines {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() >= 3 && parts[0].starts_with('R') {
                let prev_path = parts[1].replace('\\', "/");
                let next_path = parts[2].replace('\\', "/");
                if next_path == historical_path {
                    historical_path = prev_path;
                }
            }
        }
        let subject = subject_rest.join(&FIELD_SEPARATOR.to_string());
        entries.push(FileHistoryEntry {
            commit: commit.to_owned(),
            short_commit: if short_commit.is_empty() {
                commit[..commit.len().min(10)].to_owned()
            } else {
                short_commit.to_owned()
            },
            author: if author.is_empty() {
                "Git".into()
            } else {
                author.to_owned()
            },
            date: date.to_owned(),
            subject: if subject.is_empty() {
                "(без сообщения)".into()
            } else {
                subject
            },
            historical_path: supported_relative_path(&path_at_commit)?,
        });
    }
    Ok(entries)
}

pub fn list_file_history(
    repository: &Path,
    relative_path: &str,
    head_commit: Option<&str>,
    offset: usize,
    limit: usize,
) -> Result<FileHistoryPage, String> {
    let tracked = supported_relative_path(relative_path)?;
    let revision = head_commit.unwrap_or("HEAD");
    if revision != "HEAD" && !is_valid_commit_sha(revision) {
        return Err("Некорректный Git HEAD для истории файла.".into());
    }
    let offset = offset.min(MAXIMUM_HISTORY_OFFSET);
    let limit = limit.clamp(1, MAXIMUM_PAGE_SIZE);
    let needed = offset + limit + 1;
    let max_count = format!("--max-count={needed}");
    let format_arg = format!(
        "--format={COMMIT_PREFIX}%H{FIELD_SEPARATOR}%h{FIELD_SEPARATOR}%an{FIELD_SEPARATOR}%aI{FIELD_SEPARATOR}%s"
    );
    let output = run_git_checked(
        repository,
        &[
            "log",
            revision,
            "--follow",
            "--find-renames",
            &max_count,
            &format_arg,
            "--name-status",
            "--",
            &tracked,
        ],
        32 * 1024 * 1024,
    )?;
    let all = parse_history(&output, &tracked)?;
    let slice_start = offset.min(all.len());
    let slice_end = (offset + limit).min(all.len());
    let entries = all[slice_start..slice_end].to_vec();
    let has_more = all.len() > offset + limit;
    let next_offset = offset + entries.len();
    Ok(FileHistoryPage {
        entries,
        offset,
        next_offset,
        has_more,
    })
}

fn show_file(repository: &Path, revision: &str, relative_path: &str) -> Result<String, String> {
    let path = supported_relative_path(relative_path)?;
    let spec = format!("{revision}:{path}");
    let shown = run_git_checked(repository, &["show", &spec], MAX_SHOW_BYTES)?;
    Ok(without_utf8_bom(&shown).to_owned())
}

fn validated_revision(repository: &Path, revision: &str, label: &str) -> Result<String, String> {
    if revision != "HEAD" && !is_valid_commit_sha(revision) {
        return Err(format!("Некорректный Git commit ({label})."));
    }
    let spec = format!("{revision}^{{commit}}");
    let resolved = run_git_checked(repository, &["rev-parse", &spec], 4096)?
        .trim()
        .to_owned();
    let ancestor = run_git_sync(
        &["merge-base", "--is-ancestor", &resolved, "HEAD"],
        repository,
    )
    .map_err(|e| e.to_string())?;
    if ancestor.status != 0 {
        return Err(format!(
            "Commit ({label}) не входит в историю текущей ветки."
        ));
    }
    Ok(resolved)
}

pub fn file_history_diff(
    repository: &Path,
    relative_path: &str,
    from_commit: &str,
    from_historical_path: Option<&str>,
    to_commit: Option<&str>,
    to_historical_path: Option<&str>,
) -> Result<FileHistoryDiff, String> {
    let current_path = supported_relative_path(relative_path)?;
    let from_path = supported_relative_path(from_historical_path.unwrap_or(relative_path))?;
    let to_path = supported_relative_path(to_historical_path.unwrap_or(relative_path))?;
    let from = validated_revision(repository, from_commit, "слева")?;
    let to = validated_revision(repository, to_commit.unwrap_or("HEAD"), "справа")?;
    Ok(FileHistoryDiff {
        base_text: show_file(repository, &from, &from_path)?,
        head_text: show_file(repository, &to, &to_path)?,
        commit: from.clone(),
        head: to.clone(),
        from_commit: from,
        to_commit: to,
        historical_path: from_path,
        target_path: to_path,
        current_path,
    })
}
