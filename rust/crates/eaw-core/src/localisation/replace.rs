//! Key-based batch replacement parser and value replacer (`localisation-replace.mts`).

use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};

use super::language::{
    DetectedLanguage, IgnoreReason, IgnoredReplacementEntry, ReplacementLanguage, ReplacementMode,
    ReviewSection, replacement_language_profile, russian_review_section,
};
use super::{is_js_whitespace, is_trailing_comment_or_whitespace, trim_js, trim_start_js};

pub const AMBIGUOUS_QUOTE_MESSAGE: &str = "Неоднозначные кавычки перед комментарием. Экранируйте внутренние кавычки или уберите кавычки из комментария.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalisationEntry {
    pub key: String,
    pub text: String,
    pub line: usize,
    /// UTF-8 byte offsets of the value inside the quotes.
    pub start_byte: usize,
    pub end_byte: usize,
}

impl LocalisationEntry {
    /// Converts the entry's UTF-8 byte bounds to UTF-16 code unit offsets (for Review/Monaco).
    pub fn utf16_range(&self, full_text: &str) -> Option<(usize, usize)> {
        let start =
            crate::text::utf8_byte_offset_to_utf16_index(full_text, self.start_byte).ok()?;
        let end = crate::text::utf8_byte_offset_to_utf16_index(full_text, self.end_byte).ok()?;
        Some((start, end))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmbiguousEntry {
    pub key: String,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScannedLocalisationEntries {
    pub entries: Vec<LocalisationEntry>,
    pub ambiguous_entries: Vec<AmbiguousEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyReplacementEntry {
    pub key: String,
    pub text: String,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchParseError {
    pub line: usize,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyReplacementBatch {
    pub entries: Vec<KeyReplacementEntry>,
    pub errors: Vec<BatchParseError>,
    pub duplicate_keys: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ignored_entries: Option<Vec<IgnoredReplacementEntry>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ignored_comments: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaceResult {
    pub text: String,
    pub matches: Vec<LocalisationEntry>,
}

/// Shared by pasted input and repository values. Stops at the second candidate.
fn localisation_value_end(content: &str, value_start: usize) -> (Option<usize>, bool) {
    let mut closing: Option<usize> = None;
    let mut chars = content[value_start..].char_indices().peekable();
    while let Some((rel, ch)) = chars.next() {
        let index = value_start + rel;
        if ch == '\\' {
            let _ = chars.next();
            continue;
        }
        if ch != '"' {
            continue;
        }
        if !is_trailing_comment_or_whitespace(&content[index + 1..]) {
            continue;
        }
        if closing.is_some() {
            return (closing, true);
        }
        closing = Some(index);
    }
    (closing, false)
}

struct ParsedSourceLine<'a> {
    key: &'a str,
    text: &'a str,
    value_start: usize,
    value_end: usize,
    ambiguous: bool,
}

/// Matches `^(\s*)([^#\s][^:]*?)(:(?:\d+)?)(\s+")` and locates the closing quote.
fn parse_localisation_source_line(content: &str) -> Option<ParsedSourceLine<'_>> {
    let after_leading = trim_start_js(content);
    let first = after_leading.chars().next()?;
    if first == '#' || first == ':' {
        return None;
    }
    let colon = after_leading.find(':')?;
    let raw_key = &after_leading[..colon];
    let after_colon = &after_leading[colon + 1..];
    let after_digits = after_colon.trim_start_matches(|c: char| c.is_ascii_digit());
    let after_spaces = trim_start_js(after_digits);
    if after_spaces.len() == after_digits.len() {
        // Must have at least one whitespace character before `"`.
        return None;
    }
    if !after_spaces.starts_with('"') {
        return None;
    }
    let quote_offset = content.len() - after_spaces.len();
    let value_start = quote_offset + 1;
    let (closing, ambiguous) = localisation_value_end(content, value_start);
    let value_end = closing?;
    Some(ParsedSourceLine {
        key: trim_js(raw_key),
        text: if ambiguous {
            ""
        } else {
            &content[value_start..value_end]
        },
        value_start,
        value_end,
        ambiguous,
    })
}

fn escape_unescaped_ascii_quotes(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    let mut consecutive_slashes = 0usize;
    for ch in value.chars() {
        if ch == '\\' {
            consecutive_slashes += 1;
            result.push(ch);
            continue;
        }
        if ch == '"' && consecutive_slashes.is_multiple_of(2) {
            result.push('\\');
        }
        result.push(ch);
        consecutive_slashes = 0;
    }
    result
}

struct ParsedReplacementLine<'a> {
    key: &'a str,
    value: &'a str,
    comment: bool,
    ambiguous: bool,
}

fn parse_replacement_line(raw: &str, allow_comments: bool) -> Option<ParsedReplacementLine<'_>> {
    let line = trim_js(raw);
    let colon = line.find(':')?;
    if colon < 1 {
        return None;
    }
    let key = trim_js(&line[..colon]);
    if key.is_empty()
        || key
            .chars()
            .any(|c| is_js_whitespace(c) || matches!(c, ':' | '#' | '"'))
    {
        return None;
    }
    let mut remainder = trim_start_js(&line[colon + 1..]);
    let digits = remainder.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 {
        remainder = trim_start_js(&remainder[digits..]);
    }
    if remainder.len() < 2 || !remainder.starts_with('"') {
        return None;
    }
    if !allow_comments {
        if !remainder.ends_with('"') {
            return None;
        }
        let inner = &remainder[1..remainder.len() - 1];
        let trailing_slashes = inner.bytes().rev().take_while(|&b| b == b'\\').count();
        if !trailing_slashes.is_multiple_of(2) {
            return None;
        }
        return Some(ParsedReplacementLine {
            key,
            value: inner,
            comment: false,
            ambiguous: false,
        });
    }
    let (closing, ambiguous) = localisation_value_end(remainder, 1);
    if ambiguous {
        return Some(ParsedReplacementLine {
            key,
            value: "",
            comment: false,
            ambiguous: true,
        });
    }
    let closing = closing?;
    Some(ParsedReplacementLine {
        key,
        value: &remainder[1..closing],
        comment: remainder[closing + 1..].contains('#'),
        ambiguous: false,
    })
}

pub fn parse_key_replacement_batch(
    source: &str,
    mode: ReplacementMode,
    language: ReplacementLanguage,
) -> KeyReplacementBatch {
    let mut entries = Vec::new();
    let mut errors = Vec::new();
    let mut duplicate_keys: IndexSet<String> = IndexSet::new();
    let mut seen: IndexSet<String> = IndexSet::new();
    let mut ignored_entries = Vec::new();
    let mut ignored_comments = 0usize;
    let mut section: Option<ReviewSection> = None;

    for (index, raw_line) in source.split('\n').enumerate() {
        let raw = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if trim_js(raw).is_empty() {
            continue;
        }
        if mode == ReplacementMode::LanguageFiltered && trim_start_js(raw).starts_with('#') {
            ignored_comments += 1;
            if language == ReplacementLanguage::Russian
                && let Some(next_section) = russian_review_section(raw)
            {
                section = Some(next_section);
            }
            continue;
        }
        let Some(parsed) = parse_replacement_line(raw, mode == ReplacementMode::LanguageFiltered)
        else {
            errors.push(BatchParseError {
                line: index + 1,
                message: "Ожидается запись вида key:0 \"текст\" или key: \"текст\".".into(),
            });
            continue;
        };
        if parsed.ambiguous {
            errors.push(BatchParseError {
                line: index + 1,
                message: AMBIGUOUS_QUOTE_MESSAGE.into(),
            });
            continue;
        }
        let key = parsed.key;
        if mode == ReplacementMode::LanguageFiltered {
            if parsed.comment {
                ignored_comments += 1;
            }
            let profile = replacement_language_profile(parsed.value);
            let target_lang = match language {
                ReplacementLanguage::Russian => DetectedLanguage::Russian,
                ReplacementLanguage::English => DetectedLanguage::English,
            };
            let original = language == ReplacementLanguage::Russian
                && section == Some(ReviewSection::Original)
                && profile.language == DetectedLanguage::English;
            if original
                || (profile.language != DetectedLanguage::Neutral
                    && profile.language != target_lang)
            {
                ignored_entries.push(IgnoredReplacementEntry {
                    key: key.to_owned(),
                    line: index + 1,
                    reason: if original {
                        IgnoreReason::OriginalSection
                    } else {
                        IgnoreReason::Language
                    },
                    profile,
                });
                continue;
            }
        }
        let text = escape_unescaped_ascii_quotes(parsed.value);
        let assembled = format!("{key}:0 \"{text}\"");
        let round_trip_ok = parse_replacement_line(&assembled, false)
            .is_some_and(|rt| !rt.ambiguous && escape_unescaped_ascii_quotes(rt.value) == text);
        if !round_trip_ok {
            errors.push(BatchParseError {
                line: index + 1,
                message: "Значение не удалось безопасно разобрать и собрать обратно.".into(),
            });
            continue;
        }
        if !seen.insert(key.to_owned()) {
            duplicate_keys.insert(key.to_owned());
        }
        entries.push(KeyReplacementEntry {
            key: key.to_owned(),
            text,
            line: index + 1,
        });
    }

    let duplicate_keys: Vec<String> = duplicate_keys.into_iter().collect();
    if mode == ReplacementMode::LanguageFiltered {
        KeyReplacementBatch {
            entries,
            errors,
            duplicate_keys,
            ignored_entries: Some(ignored_entries),
            ignored_comments: Some(ignored_comments),
        }
    } else {
        KeyReplacementBatch {
            entries,
            errors,
            duplicate_keys,
            ignored_entries: None,
            ignored_comments: None,
        }
    }
}

pub fn scan_localisation_entries(text: &str) -> ScannedLocalisationEntries {
    let mut entries = Vec::new();
    let mut ambiguous_entries = Vec::new();
    let mut offset = 0usize;

    for (idx, line) in text.split_inclusive('\n').enumerate() {
        let line_number = idx + 1;
        let content = match line.strip_suffix('\n') {
            Some(without_lf) => without_lf.strip_suffix('\r').unwrap_or(without_lf),
            None => line,
        };
        if let Some(parsed) = parse_localisation_source_line(content) {
            if parsed.ambiguous {
                ambiguous_entries.push(AmbiguousEntry {
                    key: parsed.key.to_owned(),
                    line: line_number,
                });
            } else {
                entries.push(LocalisationEntry {
                    key: parsed.key.to_owned(),
                    text: parsed.text.to_owned(),
                    line: line_number,
                    start_byte: offset + parsed.value_start,
                    end_byte: offset + parsed.value_end,
                });
            }
        }
        offset += line.len();
    }

    ScannedLocalisationEntries {
        entries,
        ambiguous_entries,
    }
}

pub fn localisation_entries(text: &str) -> Vec<LocalisationEntry> {
    scan_localisation_entries(text).entries
}

pub fn replace_localisation_values(
    text: &str,
    replacements: &IndexMap<String, String>,
) -> Result<ReplaceResult, String> {
    let scanned = scan_localisation_entries(text);
    if let Some(ambiguous) = scanned
        .ambiguous_entries
        .iter()
        .find(|entry| replacements.contains_key(&entry.key))
    {
        return Err(format!(
            "Неоднозначные кавычки в целевом значении ключа {}, строка {}.",
            ambiguous.key, ambiguous.line
        ));
    }
    let matches: Vec<LocalisationEntry> = scanned
        .entries
        .into_iter()
        .filter(|entry| replacements.contains_key(&entry.key))
        .collect();
    let mut seen: IndexSet<&str> = IndexSet::new();
    for entry in &matches {
        if !seen.insert(entry.key.as_str()) {
            return Err(format!(
                "Ключ {} встречается в файле несколько раз; замена по имени запрещена.",
                entry.key
            ));
        }
    }
    let mut result = text.to_owned();
    for entry in matches.iter().rev() {
        let replacement = &replacements[&entry.key];
        result.replace_range(entry.start_byte..entry.end_byte, replacement);
    }
    Ok(ReplaceResult {
        text: result,
        matches,
    })
}
