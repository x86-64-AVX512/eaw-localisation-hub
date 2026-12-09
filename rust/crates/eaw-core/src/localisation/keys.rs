//! Reservation-compatible localisation key scanner (`localisation-keys.mts`).

use serde::{Deserialize, Serialize};

use super::{is_js_whitespace, trim_js};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalisationKeyOffset {
    pub key: String,
    /// UTF-8 byte offset of the line start (`^`) in the source text.
    pub byte_index: usize,
}

/// Scans localisation key declarations matching:
/// `/^[ \t]*([^#\s][^:\r\n]*):(?:\d+)?[ \t]+(?=\S)/gm`
pub fn parse_localisation_keys(text: &str) -> Vec<LocalisationKeyOffset> {
    let mut entries = Vec::new();
    let bytes = text.as_bytes();
    let mut line_start = 0usize;

    while line_start <= bytes.len() {
        // Find end of line: in JS `/m`, line terminators are \n, \r, \u2028, \u2029.
        let rest = &text[line_start..];
        let (line, next_start) = match rest.find(['\n', '\r', '\u{2028}', '\u{2029}']) {
            Some(pos) => {
                let ch = rest[pos..].chars().next().unwrap();
                (&rest[..pos], line_start + pos + ch.len_utf8())
            }
            None => (rest, bytes.len() + 1),
        };

        if let Some(key) = match_key_on_line(line) {
            entries.push(LocalisationKeyOffset {
                key: key.to_owned(),
                byte_index: line_start,
            });
        }

        if next_start > bytes.len() {
            break;
        }
        line_start = next_start;
    }

    entries
}

fn match_key_on_line(line: &str) -> Option<&str> {
    let after_indent = line.trim_start_matches([' ', '\t']);
    let first = after_indent.chars().next()?;
    if first == '#' || is_js_whitespace(first) || first == ':' {
        return None;
    }
    let colon = after_indent.find(':')?;
    let raw_key = &after_indent[..colon];
    let after_colon = &after_indent[colon + 1..];
    let after_digits = after_colon.trim_start_matches(|c: char| c.is_ascii_digit());
    let after_spaces = after_digits.trim_start_matches([' ', '\t']);
    if after_spaces.len() == after_digits.len() {
        // Must have at least one space or tab after `:(digits)?`.
        return None;
    }
    let next_char = after_spaces.chars().next()?;
    if is_js_whitespace(next_char) {
        return None;
    }
    Some(trim_js(raw_key))
}

/// Returns keys whose line start lies in `start_byte..end_byte`.
pub fn keys_inside_byte_range(text: &str, start_byte: usize, end_byte: usize) -> Vec<String> {
    parse_localisation_keys(text)
        .into_iter()
        .filter(|entry| entry.byte_index >= start_byte && entry.byte_index < end_byte)
        .map(|entry| entry.key)
        .collect()
}
