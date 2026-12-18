//! Read-only localisation record parser (`localisation-records.mts`).

use serde::{Deserialize, Serialize};

use super::{is_js_whitespace, is_trailing_comment_or_whitespace, trim_end_js, trim_start_js};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RecordFault {
    MissingColon,
    InvalidKey,
    MissingOpeningQuote,
    UnclosedQuote,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalisationRecord {
    pub key: String,
    pub line_number: usize,
    /// UTF-8 byte offsets within the line.
    pub key_start_byte: usize,
    pub key_end_byte: usize,
    pub colon_byte: Option<usize>,
    pub opening_byte: Option<usize>,
    pub closing_byte: Option<usize>,
    pub value: String,
    pub fault: Option<RecordFault>,
}

fn is_language_header(body: &str) -> bool {
    let Some(rest) = body.strip_prefix("l_").or_else(|| body.strip_prefix("L_")) else {
        return false;
    };
    let name_len = rest
        .bytes()
        .take_while(|b| b.is_ascii_alphabetic() || *b == b'_')
        .count();
    if name_len == 0 {
        return false;
    }
    let after_name = trim_start_js(&rest[name_len..]);
    let after_colon = after_name.strip_prefix(':').unwrap_or(after_name);
    is_trailing_comment_or_whitespace(after_colon)
}

pub fn is_valid_record_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'\''))
}

/// Parses a single localisation line (1-based `line_number`) for read-only analysis
/// and key indexing. Mirrors `readLocalisationLine` in `localisation-records.mts`.
pub fn read_localisation_line(line: &str, line_number: usize) -> Option<LocalisationRecord> {
    let mut start = if line_number == 1 && line.starts_with('\u{FEFF}') {
        '\u{FEFF}'.len_utf8()
    } else {
        0
    };
    while let Some(b' ' | b'\t') = line.as_bytes().get(start) {
        start += 1;
    }
    let body = &line[start..];
    if body.is_empty() || body.starts_with('#') || is_language_header(body) {
        return None;
    }

    let colon = body.find(':').map(|pos| start + pos);
    let raw_key = match colon {
        Some(c) => &line[start..c],
        None => body.split(is_js_whitespace).next().unwrap_or(""),
    };
    let key = trim_end_js(raw_key).to_owned();
    let key_end = start + key.len();

    let mut record = LocalisationRecord {
        key,
        line_number,
        key_start_byte: start,
        key_end_byte: key_end,
        colon_byte: colon,
        opening_byte: None,
        closing_byte: None,
        value: String::new(),
        fault: None,
    };

    let Some(colon_pos) = colon else {
        record.fault = Some(RecordFault::MissingColon);
        return Some(record);
    };
    if !is_valid_record_key(&record.key) {
        record.fault = Some(RecordFault::InvalidKey);
        return Some(record);
    }

    let bytes = line.as_bytes();
    let mut cursor = colon_pos + 1;
    while matches!(bytes.get(cursor), Some(b' ' | b'\t')) {
        cursor += 1;
    }
    while bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
        cursor += 1;
    }
    while matches!(bytes.get(cursor), Some(b' ' | b'\t')) {
        cursor += 1;
    }
    record.opening_byte = Some(cursor);
    if bytes.get(cursor) != Some(&b'"') {
        record.fault = Some(RecordFault::MissingOpeningQuote);
        return Some(record);
    }

    // Legacy localisation is not strict YAML: internal unescaped quotes exist.
    // A terminator before an inline comment ends the value, including when the
    // comment itself contains quotes.
    let mut chars = line[cursor + 1..].char_indices().peekable();
    while let Some((rel, ch)) = chars.next() {
        let pos = cursor + 1 + rel;
        if ch == '\\' {
            let _ = chars.next();
            continue;
        }
        if ch == '"' && is_trailing_comment_or_whitespace(&line[pos + 1..]) {
            record.closing_byte = Some(pos);
            break;
        }
    }

    if record.closing_byte.is_none() {
        record.fault = Some(RecordFault::UnclosedQuote);
    }
    let value_end = record.closing_byte.unwrap_or(line.len());
    record.value = line[cursor + 1..value_end].to_owned();
    Some(record)
}

/// Parses all localisation records from a file body.
pub fn parse_localisation_records(source: &str) -> Vec<LocalisationRecord> {
    source
        .split('\n')
        .enumerate()
        .filter_map(|(index, raw)| {
            let line = raw.strip_suffix('\r').unwrap_or(raw);
            read_localisation_line(line, index + 1)
        })
        .collect()
}

/// Determines the HOI4 localisation language from filename suffix `_l_<lang>.yml`,
/// folder path `localisation/(replace/)?<lang>/`, or leading header `l_<lang>:`.
pub fn localisation_language(file_path: &str, text: &str) -> String {
    let normalised = file_path.replace('\\', "/");

    // 1. /_l_([a-z_]+)\.ya?ml$/iu
    let lower = normalised.to_ascii_lowercase();
    if let Some(stem) = lower
        .strip_suffix(".yml")
        .or_else(|| lower.strip_suffix(".yaml"))
        && let Some(idx) = stem.rfind("_l_")
    {
        let lang = &stem[idx + 3..];
        if !lang.is_empty() && lang.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
            return lang.to_owned();
        }
    }

    // 2. /(?:^|\/)localisation\/(?:replace\/)?([a-z_]+)\//iu
    let mut search = lower.as_str();
    while let Some(pos) = search.find("localisation/") {
        let at_boundary = pos == 0 || search.as_bytes()[pos - 1] == b'/';
        let after = &search[pos + "localisation/".len()..];
        if at_boundary {
            let after_replace = after.strip_prefix("replace/").unwrap_or(after);
            if let Some(slash) = after_replace.find('/') {
                let lang = &after_replace[..slash];
                if !lang.is_empty() && lang.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
                    return lang.to_owned();
                }
            }
        }
        search = after;
    }

    // 3. /^\uFEFF?\s*l_([a-z_]+):/iu
    let trimmed = trim_start_js(text.strip_prefix('\u{FEFF}').unwrap_or(text));
    if trimmed.len() >= 3
        && trimmed.as_bytes()[0].eq_ignore_ascii_case(&b'l')
        && trimmed.as_bytes()[1] == b'_'
    {
        let after_l = &trimmed[2..];
        let lang_len = after_l
            .bytes()
            .take_while(|b| b.is_ascii_alphabetic() || *b == b'_')
            .count();
        if lang_len > 0 && after_l.as_bytes().get(lang_len) == Some(&b':') {
            return after_l[..lang_len].to_ascii_lowercase();
        }
    }

    String::new()
}
