//! Language script heuristic for experimental key replacement (`key-replacement-language.mts`).

use serde::{Deserialize, Serialize};
use unicode_script::{Script, UnicodeScript};

use super::markup::technical_insertions;
use super::{is_unicode_letter, trim_js};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReplacementLanguage {
    Russian,
    English,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReplacementMode {
    Classic,
    LanguageFiltered,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DetectedLanguage {
    Russian,
    English,
    Neutral,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplacementLanguageProfile {
    pub language: DetectedLanguage,
    pub cyrillic_percent: f64,
    pub latin_percent: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IgnoreReason {
    Language,
    OriginalSection,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IgnoredReplacementEntry {
    pub key: String,
    pub line: usize,
    pub reason: IgnoreReason,
    #[serde(flatten)]
    pub profile: ReplacementLanguageProfile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewSection {
    Original,
    Translation,
}

/// Strips `§[^\r\n]` and `\\.` (where `.` does not match JS line terminators).
fn strip_colour_and_escape_codes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '§' {
            if let Some(&next) = chars.peek()
                && !matches!(next, '\r' | '\n')
            {
                let _ = chars.next();
                continue;
            }
        } else if ch == '\\'
            && let Some(&next) = chars.peek()
            && !matches!(next, '\r' | '\n' | '\u{2028}' | '\u{2029}')
        {
            let _ = chars.next();
            continue;
        }
        out.push(ch);
    }
    out
}

/// Exact ECMAScript `Math.round(x)` for non-negative finite `x`.
fn js_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

/// Count visible letters, not identifiers in references, getters, icons or colour
/// codes. This is a script heuristic, not a dictionary or a language guarantee.
pub fn replacement_language_profile(value: &str) -> ReplacementLanguageProfile {
    let mut visible = String::with_capacity(value.len());
    let mut offset = 0usize;
    for token in technical_insertions(value) {
        visible.push_str(&value[offset..token.start]);
        offset = token.end;
    }
    visible.push_str(&value[offset..]);
    let visible = strip_colour_and_escape_codes(&visible);

    let mut cyrillic = 0usize;
    let mut latin = 0usize;
    for ch in visible.chars() {
        if !is_unicode_letter(ch) {
            continue;
        }
        match ch.script() {
            Script::Cyrillic => cyrillic += 1,
            Script::Latin => latin += 1,
            _ => {}
        }
    }
    let total = cyrillic + latin;
    let cyrillic_percent = if total > 0 {
        js_round((cyrillic as f64 / total as f64) * 1000.0) / 10.0
    } else {
        0.0
    };
    let latin_percent = if total > 0 {
        js_round((100.0 - cyrillic_percent) * 10.0) / 10.0
    } else {
        0.0
    };
    let language = match cyrillic.cmp(&latin) {
        std::cmp::Ordering::Equal => DetectedLanguage::Neutral,
        std::cmp::Ordering::Greater => DetectedLanguage::Russian,
        std::cmp::Ordering::Less => DetectedLanguage::English,
    };
    ReplacementLanguageProfile {
        language,
        cyrillic_percent,
        latin_percent,
    }
}

/// Recognises `#Оригинал:` / `#Original:` and `#Перевод:` / `#Translation:` headings.
pub fn russian_review_section(line: &str) -> Option<ReviewSection> {
    let trimmed = trim_js(line);
    let after_hash = trimmed.strip_prefix('#')?;
    let body = trim_js(after_hash);
    let body = trim_js(body.strip_suffix(':').unwrap_or(body));
    let lower = body.to_lowercase();
    match lower.as_str() {
        "оригинал" | "original" => Some(ReviewSection::Original),
        "перевод" | "translation" => Some(ReviewSection::Translation),
        _ => None,
    }
}
