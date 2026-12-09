//! Paradox technical markup tokeniser and RU/EN comparison (`localisation-markup.mts`).

use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};

use super::{is_js_whitespace, is_unicode_letter, is_unicode_number, trim_js};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InsertionKind {
    Reference,
    Getter,
    Variable,
    ScriptedGui,
    Conditional,
    Icon,
}

impl InsertionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reference => "reference",
            Self::Getter => "getter",
            Self::Variable => "variable",
            Self::ScriptedGui => "scripted-gui",
            Self::Conditional => "conditional",
            Self::Icon => "icon",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TechnicalInsertion {
    pub kind: InsertionKind,
    pub name: String,
    pub formatter: String,
    /// UTF-8 byte offsets in the source text.
    pub start: usize,
    pub end: usize,
}

/// Finds the matching `]` for a balanced `[...]` expression starting at `start` (UTF-8 byte offset).
pub fn dynamic_expression_end(text: &str, start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut chars = text[start..].char_indices().peekable();
    while let Some((rel, ch)) = chars.next() {
        let pos = start + rel;
        if ch == '\\' {
            let _ = chars.next();
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            continue;
        }
        if ch == '[' {
            depth += 1;
        } else if ch == ']' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(pos);
            }
        }
    }
    None
}

fn make_insertion(kind: InsertionKind, body: &str, start: usize, end: usize) -> TechnicalInsertion {
    match body.find('|') {
        Some(sep) => TechnicalInsertion {
            kind,
            name: trim_js(&body[..sep]).to_owned(),
            formatter: body[sep + 1..].to_owned(),
            start,
            end,
        },
        None => TechnicalInsertion {
            kind,
            name: trim_js(body).to_owned(),
            formatter: String::new(),
            start,
            end,
        },
    }
}

fn compact_expression(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut quote: Option<char> = None;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            result.push(ch);
            if let Some(next) = chars.next() {
                result.push(next);
            }
            continue;
        }
        if let Some(q) = quote {
            result.push(ch);
            if ch == q {
                quote = None;
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
            result.push(ch);
        } else if !is_js_whitespace(ch) {
            result.push(ch);
        }
    }
    result
}

fn is_valid_reference_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().all(|c| {
            is_unicode_letter(c) || is_unicode_number(c) || matches!(c, '_' | '.' | ':' | '-')
        })
}

fn is_dynamic_getter_or_var(body: &str) -> bool {
    let Some(first) = body.as_bytes().first().copied() else {
        return false;
    };
    if first == b'?' || first == b'!' || body.starts_with("Get") {
        return true;
    }
    let ident_len = body
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count();
    ident_len > 0 && body.as_bytes().get(ident_len) == Some(&b'.')
}

/// Scans dynamic icon `$...$£` or literal icon `[\p{L}\p{N}_]+£?` right after `£`.
fn scan_icon_body(after_pound: &str) -> Option<&str> {
    if let Some(after_dollar) = after_pound.strip_prefix('$') {
        // ^\$[^$\r\n]+\$£
        let mut end = None;
        for (idx, ch) in after_dollar.char_indices() {
            if ch == '\r' || ch == '\n' {
                break;
            }
            if ch == '$' {
                if idx > 0 && after_dollar[idx + 1..].starts_with('£') {
                    end = Some(1 + idx + 1 + '£'.len_utf8());
                }
                break;
            }
        }
        if let Some(len) = end {
            return Some(&after_pound[..len]);
        }
    }

    // ^[\p{L}\p{N}_]+£?
    let mut len = 0usize;
    for (idx, ch) in after_pound.char_indices() {
        if is_unicode_letter(ch) || is_unicode_number(ch) || ch == '_' {
            len = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    if len == 0 {
        return None;
    }
    if after_pound[len..].starts_with('£') {
        len += '£'.len_utf8();
    }
    Some(&after_pound[..len])
}

/// Scans for the matching `]` of a `[` at `start`, populating `memo` for all
/// nested `[` encountered when no quotes were entered (preventing O(n²) on
/// long runs of unclosed `[` brackets while preserving exact quote semantics).
fn dynamic_expression_end_memo(
    text: &str,
    start: usize,
    memo: &mut IndexMap<usize, Option<usize>>,
) -> Option<usize> {
    if let Some(&cached) = memo.get(&start) {
        return cached;
    }
    let mut stack: Vec<usize> = Vec::new();
    let mut quote: Option<char> = None;
    let mut saw_quote = false;
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    let mut chars = text[start..].char_indices().peekable();
    while let Some((rel, ch)) = chars.next() {
        let pos = start + rel;
        if ch == '\\' {
            let _ = chars.next();
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            saw_quote = true;
            quote = Some(ch);
            continue;
        }
        if ch == '[' {
            stack.push(pos);
        } else if ch == ']'
            && let Some(open_pos) = stack.pop()
        {
            if !saw_quote {
                pairs.push((open_pos, pos));
            }
            if stack.is_empty() {
                if !saw_quote {
                    for (open, close) in pairs {
                        memo.insert(open, Some(close));
                    }
                }
                return Some(pos);
            }
        }
    }
    if !saw_quote {
        for (open, close) in pairs {
            memo.insert(open, Some(close));
        }
        for unclosed in stack {
            memo.insert(unclosed, None);
        }
    } else {
        memo.insert(start, None);
    }
    None
}

/// Extracts Paradox technical insertions (`$KEY$`, `[...]`, `£icon£`) from a value.
pub fn technical_insertions(text: &str) -> Vec<TechnicalInsertion> {
    let mut tokens = Vec::new();
    let mut bracket_memo: IndexMap<usize, Option<usize>> = IndexMap::new();
    let mut cursor = 0usize;
    while cursor < text.len() {
        let ch = text[cursor..].chars().next().unwrap();
        let ch_len = ch.len_utf8();
        if ch == '\\' {
            cursor += ch_len;
            if let Some(escaped) = text[cursor..].chars().next() {
                cursor += escaped.len_utf8();
            }
            continue;
        }
        if ch == '$' {
            if let Some(rel_end) = text[cursor + 1..].find('$') {
                let end = cursor + 1 + rel_end;
                let token = make_insertion(
                    InsertionKind::Reference,
                    &text[cursor + 1..end],
                    cursor,
                    end + 1,
                );
                if is_valid_reference_name(&token.name) {
                    tokens.push(token);
                }
                cursor = end + 1;
                continue;
            }
        } else if ch == '[' {
            if let Some(end) = dynamic_expression_end_memo(text, cursor, &mut bracket_memo) {
                let body = &text[cursor + 1..end];
                if body.starts_with('(') {
                    tokens.push(TechnicalInsertion {
                        kind: InsertionKind::Conditional,
                        name: compact_expression(body),
                        formatter: String::new(),
                        start: cursor,
                        end: end + 1,
                    });
                } else if is_dynamic_getter_or_var(body) {
                    let kind = match body.as_bytes()[0] {
                        b'?' => InsertionKind::Variable,
                        b'!' => InsertionKind::ScriptedGui,
                        _ => InsertionKind::Getter,
                    };
                    tokens.push(make_insertion(kind, body, cursor, end + 1));
                }
                cursor = end + 1;
                continue;
            }
        } else if ch == '£'
            && let Some(body) = scan_icon_body(&text[cursor + ch_len..])
        {
            let end = cursor + ch_len + body.len();
            let name = body.strip_suffix('£').unwrap_or(body).to_owned();
            tokens.push(TechnicalInsertion {
                kind: InsertionKind::Icon,
                name,
                formatter: String::new(),
                start: cursor,
                end,
            });
            cursor = end;
            continue;
        }
        cursor += ch_len;
    }
    tokens
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DifferenceKind {
    Missing,
    Extra,
    Formatter,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TechnicalDifference {
    pub kind: DifferenceKind,
    pub token: String,
    pub detail: String,
}

pub fn compare_technical_insertions(
    russian: &str,
    english: &str,
    getter_equivalences: &IndexMap<String, String>,
) -> Vec<TechnicalDifference> {
    let group = |text: &str| {
        let mut result: IndexMap<String, Vec<TechnicalInsertion>> = IndexMap::new();
        for token in technical_insertions(text) {
            let name = if token.kind == InsertionKind::Getter {
                getter_equivalences
                    .get(&token.name)
                    .map(String::as_str)
                    .unwrap_or(&token.name)
            } else {
                &token.name
            };
            let key = format!("{}:{name}", token.kind.as_str());
            result.entry(key).or_default().push(token);
        }
        result
    };

    let ru = group(russian);
    let en = group(english);
    let mut keys: IndexSet<&str> = IndexSet::new();
    for k in en.keys() {
        keys.insert(k.as_str());
    }
    for k in ru.keys() {
        keys.insert(k.as_str());
    }

    let mut issues = Vec::new();
    for key in keys {
        let left = ru.get(key).map(Vec::as_slice).unwrap_or(&[]);
        let right = en.get(key).map(Vec::as_slice).unwrap_or(&[]);
        if left.len() != right.len() {
            issues.push(TechnicalDifference {
                kind: if left.len() < right.len() {
                    DifferenceKind::Missing
                } else {
                    DifferenceKind::Extra
                },
                token: key.to_owned(),
                detail: format!("RU: {}; EN: {}", left.len(), right.len()),
            });
        } else {
            let mut left_fmt: Vec<&str> = left.iter().map(|t| t.formatter.as_str()).collect();
            let mut right_fmt: Vec<&str> = right.iter().map(|t| t.formatter.as_str()).collect();
            left_fmt.sort_unstable();
            right_fmt.sort_unstable();
            if left_fmt != right_fmt {
                let left_raw: Vec<&str> = left.iter().map(|t| t.formatter.as_str()).collect();
                let right_raw: Vec<&str> = right.iter().map(|t| t.formatter.as_str()).collect();
                issues.push(TechnicalDifference {
                    kind: DifferenceKind::Formatter,
                    token: key.to_owned(),
                    detail: format!("RU: {}; EN: {}", left_raw.join(", "), right_raw.join(", ")),
                });
            }
        }
    }
    issues
}
