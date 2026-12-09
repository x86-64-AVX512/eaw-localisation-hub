//! Pure text helpers: BOM handling, line endings, UTF-8/UTF-16 offsets,
//! byte edits, single-replace diffing, and tracked path validation (`text.mts`).

use std::fmt;

use serde::{Deserialize, Serialize};

pub use crate::localisation::keys::{keys_inside_byte_range, parse_localisation_keys};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextError {
    OutOfBounds {
        offset: usize,
        total: usize,
        kind: &'static str,
    },
    SplitsCodePoint {
        byte_offset: usize,
    },
    SplitsSurrogatePair {
        utf16_index: usize,
    },
}

impl fmt::Display for TextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfBounds {
                offset,
                total,
                kind,
            } => write!(f, "{kind} {offset} is outside 0..{total}"),
            Self::SplitsCodePoint { byte_offset } => {
                write!(f, "UTF-8 byte offset {byte_offset} splits a code point")
            }
            Self::SplitsSurrogatePair { utf16_index } => {
                write!(f, "UTF-16 index {utf16_index} splits a surrogate pair")
            }
        }
    }
}

impl std::error::Error for TextError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SingleReplace {
    pub position_byte: usize,
    pub delete_bytes: usize,
    pub insert_text: String,
}

pub fn without_utf8_bom(text: &str) -> &str {
    text.strip_prefix('\u{FEFF}').unwrap_or(text)
}

pub fn with_utf8_bom(text: &str) -> String {
    let body = without_utf8_bom(text);
    let mut out = String::with_capacity('\u{FEFF}'.len_utf8() + body.len());
    out.push('\u{FEFF}');
    out.push_str(body);
    out
}

pub fn normalise_line_endings(text: &str) -> String {
    if !text.contains('\r') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn dominant_line_ending(text: &str) -> &'static str {
    let mut crlf = 0usize;
    let mut lf = 0usize;
    let mut cr = 0usize;
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'\r' {
            if bytes.get(index + 1) == Some(&b'\n') {
                crlf += 1;
                index += 2;
                continue;
            }
            cr += 1;
        } else if bytes[index] == b'\n' {
            lf += 1;
        }
        index += 1;
    }
    if crlf == 0 && lf == 0 && cr == 0 {
        return "";
    }
    if crlf >= lf && crlf >= cr {
        return "\r\n";
    }
    if cr > lf {
        return "\r";
    }
    "\n"
}

pub fn preserve_line_endings(text: &str, reference_text: &str, preferred_ending: &str) -> String {
    let ending = if !preferred_ending.is_empty() {
        preferred_ending
    } else {
        dominant_line_ending(reference_text)
    };
    if ending.is_empty() {
        return text.to_owned();
    }
    let normalised = normalise_line_endings(text);
    if ending == "\n" {
        normalised
    } else {
        normalised.replace('\n', ending)
    }
}

pub fn utf8_byte_offset_to_utf16_index(text: &str, byte_offset: usize) -> Result<usize, TextError> {
    if byte_offset > text.len() {
        return Err(TextError::OutOfBounds {
            offset: byte_offset,
            total: text.len(),
            kind: "UTF-8 byte offset",
        });
    }
    if !text.is_char_boundary(byte_offset) {
        return Err(TextError::SplitsCodePoint { byte_offset });
    }
    Ok(text[..byte_offset].encode_utf16().count())
}

pub fn utf16_index_to_utf8_byte_offset(text: &str, utf16_index: usize) -> Result<usize, TextError> {
    let total_utf16 = text.encode_utf16().count();
    if utf16_index > total_utf16 {
        return Err(TextError::OutOfBounds {
            offset: utf16_index,
            total: total_utf16,
            kind: "UTF-16 index",
        });
    }
    let mut u16_seen = 0usize;
    for (byte_pos, ch) in text.char_indices() {
        if u16_seen == utf16_index {
            return Ok(byte_pos);
        }
        let next = u16_seen + ch.len_utf16();
        if next > utf16_index {
            return Err(TextError::SplitsSurrogatePair { utf16_index });
        }
        u16_seen = next;
    }
    Ok(text.len())
}

pub fn apply_utf8_byte_edit(
    text: &str,
    position_byte: usize,
    delete_bytes: usize,
    inserted_text: &str,
) -> Result<String, TextError> {
    if position_byte > text.len() {
        return Err(TextError::OutOfBounds {
            offset: position_byte,
            total: text.len(),
            kind: "UTF-8 byte offset",
        });
    }
    if !text.is_char_boundary(position_byte) {
        return Err(TextError::SplitsCodePoint {
            byte_offset: position_byte,
        });
    }
    let end = position_byte
        .checked_add(delete_bytes)
        .ok_or(TextError::OutOfBounds {
            offset: usize::MAX,
            total: text.len(),
            kind: "UTF-8 byte offset",
        })?;
    if end > text.len() {
        return Err(TextError::OutOfBounds {
            offset: end,
            total: text.len(),
            kind: "UTF-8 byte offset",
        });
    }
    if !text.is_char_boundary(end) {
        return Err(TextError::SplitsCodePoint { byte_offset: end });
    }
    let mut out = String::with_capacity(text.len() - delete_bytes + inserted_text.len());
    out.push_str(&text[..position_byte]);
    out.push_str(inserted_text);
    out.push_str(&text[end..]);
    Ok(out)
}

pub fn compute_single_replace(previous: &str, next: &str) -> Option<SingleReplace> {
    if previous == next {
        return None;
    }

    // Compute longest common prefix on Unicode scalar value boundaries.
    let mut prefix_bytes = 0usize;
    for (a, b) in previous.chars().zip(next.chars()) {
        if a != b {
            break;
        }
        prefix_bytes += a.len_utf8();
    }

    // Compute longest common suffix on Unicode scalar value boundaries without overlapping prefix.
    let prev_tail = &previous[prefix_bytes..];
    let next_tail = &next[prefix_bytes..];
    let mut suffix_bytes = 0usize;
    for (a, b) in prev_tail.chars().rev().zip(next_tail.chars().rev()) {
        if a != b {
            break;
        }
        suffix_bytes += a.len_utf8();
    }

    let prev_end = previous.len() - suffix_bytes;
    let next_end = next.len() - suffix_bytes;
    Some(SingleReplace {
        position_byte: prefix_bytes,
        delete_bytes: prev_end - prefix_bytes,
        insert_text: next[prefix_bytes..next_end].to_owned(),
    })
}
