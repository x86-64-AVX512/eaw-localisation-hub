//! AI proofreading request/suggestion validation and sentence segmentation
//! (`ai-localisation.mts`).

use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use unicode_script::{Script, UnicodeScript};
use unicode_segmentation::UnicodeSegmentation;

use crate::localisation::language::{ReplacementLanguage, ReplacementMode};
use crate::localisation::markup::technical_insertions;
use crate::localisation::replace::parse_key_replacement_batch;
use crate::localisation::{
    is_js_whitespace, is_unicode_letter, is_unicode_mark, is_unicode_number, trim_end_js,
    trim_start_js,
};

pub const LOCALISATION_AI_MODEL: &str = "gpt-6-luna";
pub const MAX_AI_ENTRIES: usize = 8;
pub const MAX_AI_AUTOMATIC_ENTRIES: usize = 64;
pub const MAX_AI_REQUEST_CHARS: usize = 12_000;
pub const AI_AUTO_INTERVAL_MS: u64 = 15_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProofreadingProvider {
    Codex,
    Deepseek,
    Kimi,
}

impl ProofreadingProvider {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "codex" => Some(Self::Codex),
            "deepseek" => Some(Self::Deepseek),
            "kimi" => Some(Self::Kimi),
            _ => None,
        }
    }

    pub fn model_id(self) -> &'static str {
        match self {
            Self::Codex => LOCALISATION_AI_MODEL,
            Self::Deepseek => "deepseek-flash",
            Self::Kimi => "kimi-k3.1-pro",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Codex => "GPT-6 Luna",
            Self::Deepseek => "DeepSeek Flash",
            Self::Kimi => "Kimi K3.1 Pro",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProofreadingLanguage {
    Russian,
    English,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiEntry {
    pub key: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiRequest {
    pub mode: String,
    pub language: ProofreadingLanguage,
    pub entries: Vec<AiEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub automatic: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiSuggestion {
    pub key: String,
    pub text: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiSentence {
    /// UTF-16 code unit offset in the original value (matching Monaco / JS).
    pub start: usize,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiCorrectionRange {
    /// UTF-16 code unit start offset.
    pub start: usize,
    /// UTF-16 code unit end offset.
    pub end: usize,
    pub text: String,
}

pub fn ai_output_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["suggestions"],
        "properties": {
            "suggestions": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["key", "text", "reason"],
                    "properties": {
                        "key": { "type": "string" },
                        "text": { "type": "string" },
                        "reason": { "type": "string" }
                    }
                }
            }
        }
    })
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Maps a UTF-16 code unit offset to a UTF-8 byte offset within `s` (clamped at `s.len()`).
/// If an offset falls inside a surrogate pair, snaps to the start of that scalar value.
fn utf16_to_byte(s: &str, target_utf16: usize) -> usize {
    let mut u16_pos = 0usize;
    for (byte_pos, ch) in s.char_indices() {
        if u16_pos >= target_utf16 {
            return byte_pos;
        }
        let next = u16_pos + ch.len_utf16();
        if next > target_utf16 {
            return byte_pos;
        }
        u16_pos = next;
    }
    s.len()
}

fn slice_utf16(s: &str, start_u16: usize, end_u16: usize) -> &str {
    let start_b = utf16_to_byte(s, start_u16);
    let end_b = utf16_to_byte(s, end_u16);
    if start_b <= end_b {
        &s[start_b..end_b]
    } else {
        ""
    }
}

fn mask_for_segmentation(text: &str) -> String {
    let mut stage1 = String::with_capacity(text.len());
    let mut offset = 0usize;
    for token in technical_insertions(text) {
        stage1.push_str(&text[offset..token.start]);
        for _ in 0..utf16_len(&text[token.start..token.end]) {
            stage1.push('0');
        }
        offset = token.end;
    }
    stage1.push_str(&text[offset..]);

    let mut visible = String::with_capacity(stage1.len());
    let mut chars = stage1.chars().peekable();
    while let Some(ch) = chars.next() {
        if (ch == '§' || ch == '\\')
            && let Some(&next) = chars.peek()
            && !matches!(next, '\r' | '\n')
        {
            let _ = chars.next();
            if ch == '\\' && matches!(next, 'n' | 'N') {
                visible.push_str("\n\n");
            } else if ch == '\\' && matches!(next, 't' | 'T') {
                visible.push_str("  ");
            } else if ch == '\\' && next == '"' {
                visible.push('\u{2060}');
                visible.push('"');
            } else {
                for _ in 0..(1 + next.len_utf16()) {
                    visible.push('\u{2060}');
                }
            }
            continue;
        }
        visible.push(ch);
    }
    visible
}

fn has_language_letter(text: &str, language: ProofreadingLanguage) -> bool {
    let target = match language {
        ProofreadingLanguage::Russian => Script::Cyrillic,
        ProofreadingLanguage::English => Script::Latin,
    };
    text.chars().any(|ch| ch.script() == target)
}

fn is_inline_whitespace(ch: char) -> bool {
    is_js_whitespace(ch) && !matches!(ch, '\r' | '\n')
}

struct MonotonicUtf16Cursor<'a> {
    text: &'a str,
    byte_pos: usize,
    u16_pos: usize,
}

impl<'a> MonotonicUtf16Cursor<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            byte_pos: 0,
            u16_pos: 0,
        }
    }

    fn advance_to(&mut self, target_utf16: usize) -> usize {
        debug_assert!(target_utf16 >= self.u16_pos);
        while self.u16_pos < target_utf16 && self.byte_pos < self.text.len() {
            let ch = self.text[self.byte_pos..].chars().next().unwrap();
            let next_u16 = self.u16_pos + ch.len_utf16();
            if next_u16 > target_utf16 {
                return self.byte_pos;
            }
            self.byte_pos += ch.len_utf8();
            self.u16_pos = next_u16;
        }
        self.byte_pos
    }
}

/// Returns true iff `visible`'s UTF-16 slice `start..end` is non-empty and consists
/// exclusively of inline JS whitespace (so a split surrogate unit is NOT treated as whitespace).
fn utf16_slice_is_inline_whitespace(visible: &str, start: usize, end: usize) -> bool {
    if start >= end {
        return false;
    }
    let mut seen = false;
    for unit in visible.encode_utf16().skip(start).take(end - start) {
        seen = true;
        let Some(ch) = char::from_u32(u32::from(unit)) else {
            return false;
        };
        if !is_inline_whitespace(ch) {
            return false;
        }
    }
    seen
}

/// Captures sentences intersecting `[start_utf16, end_utf16]` with offsets aligned to `text`.
pub fn ai_sentences_in_range(
    text: &str,
    mut start: usize,
    mut end: usize,
    language: ProofreadingLanguage,
) -> Vec<AiSentence> {
    let visible = mask_for_segmentation(text);
    if utf16_slice_is_inline_whitespace(&visible, start, end) {
        let prefix = slice_utf16(&visible, 0, start);
        let trimmed = prefix.trim_end_matches(is_inline_whitespace);
        start = utf16_len(trimmed);
        end = start;
    }

    let mut result = Vec::new();
    let mut seg_u16_index = 0usize;
    let mut text_cursor = MonotonicUtf16Cursor::new(text);

    for (seg_byte_start, segment) in visible.split_sentence_bound_indices() {
        let seg_u16_len = utf16_len(segment);
        let leading_trimmed = trim_start_js(segment);
        let trailing_trimmed = trim_end_js(segment);
        let leading_bytes = segment.len() - leading_trimmed.len();
        let trailing_bytes = trailing_trimmed.len();

        let from_u16 = seg_u16_index + (seg_u16_len - utf16_len(leading_trimmed));
        let to_u16 = seg_u16_index + utf16_len(trailing_trimmed);
        seg_u16_index += seg_u16_len;

        if from_u16 >= end && from_u16 > start {
            break;
        }
        if from_u16 >= to_u16 || leading_bytes >= trailing_bytes {
            continue;
        }
        if to_u16 < start || (start != end && to_u16 == start) {
            continue;
        }

        let candidate = &visible[seg_byte_start + leading_bytes..seg_byte_start + trailing_bytes];
        if has_language_letter(candidate, language) {
            let orig_start = text_cursor.advance_to(from_u16);
            let orig_end = text_cursor.advance_to(to_u16);
            result.push(AiSentence {
                start: from_u16,
                text: text[orig_start..orig_end].to_owned(),
            });
        }
    }
    result
}

pub fn ai_sentence_at(
    text: &str,
    start: usize,
    end: usize,
    language: ProofreadingLanguage,
) -> Option<AiSentence> {
    ai_sentences_in_range(text, start, end, language).pop()
}

pub fn ai_request(value: &Value) -> Result<AiRequest, String> {
    let input = value
        .as_object()
        .ok_or_else(|| "Доступна только проверка орфографии и грамматики.".to_owned())?;
    if input.get("mode").and_then(Value::as_str) != Some("review") {
        return Err("Доступна только проверка орфографии и грамматики.".into());
    }
    let language = match input.get("language") {
        None => ProofreadingLanguage::Russian,
        Some(v) => match v.as_str() {
            Some("russian") => ProofreadingLanguage::Russian,
            Some("english") => ProofreadingLanguage::English,
            _ => {
                return Err("Проверка ИИ доступна для русской и английской локализации.".into());
            }
        },
    };
    let automatic = input.get("automatic").and_then(Value::as_bool) == Some(true);
    let maximum = if automatic {
        MAX_AI_AUTOMATIC_ENTRIES
    } else {
        MAX_AI_ENTRIES
    };
    let raw_entries = input
        .get("entries")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty() && arr.len() <= maximum)
        .ok_or_else(|| {
            if automatic {
                "Фоновая проверка принимает до 64 фрагментов.".to_owned()
            } else {
                "Выберите от 1 до 8 ключей локализации.".to_owned()
            }
        })?;

    let mut keys: IndexSet<&str> = IndexSet::new();
    let mut size = 0usize;
    let mut entries = Vec::with_capacity(raw_entries.len());
    for raw in raw_entries {
        let Some(obj) = raw.as_object() else {
            return Err("Для ИИ нужны однозначные ключи и однострочные значения.".into());
        };
        let Some(key) = obj.get("key").and_then(Value::as_str) else {
            return Err("Для ИИ нужны однозначные ключи и однострочные значения.".into());
        };
        let Some(text) = obj.get("text").and_then(Value::as_str) else {
            return Err("Для ИИ нужны однозначные ключи и однострочные значения.".into());
        };
        let key_chars = key.chars().count();
        let key_valid = (1..=512).contains(&key_chars)
            && !key
                .chars()
                .any(|c| is_js_whitespace(c) || matches!(c, ':' | '#' | '"'));
        let text_valid = !text.contains(['\r', '\n', '\0']);
        if !key_valid || !text_valid || !keys.insert(key) {
            return Err("Для ИИ нужны однозначные ключи и однострочные значения.".into());
        }
        size += utf16_len(key) + utf16_len(text);
        if size > MAX_AI_REQUEST_CHARS {
            return Err("Для теста ИИ выберите не более 12 000 символов.".into());
        }
        entries.push(AiEntry {
            key: key.to_owned(),
            text: text.to_owned(),
        });
    }

    if automatic
        && entries.iter().any(|entry| {
            ai_sentence_at(&entry.text, 0, utf16_len(&entry.text), language)
                .map(|s| s.text)
                .as_deref()
                != Some(entry.text.as_str())
        })
    {
        return Err(
            "В каждом элементе фоновой проверки должен быть один фрагмент на выбранном языке."
                .into(),
        );
    }

    Ok(AiRequest {
        mode: "review".into(),
        language,
        entries,
        automatic: automatic.then_some(true),
    })
}

fn protected_parts(text: &str) -> (Vec<String>, Vec<String>) {
    let mut insertions: Vec<String> = technical_insertions(text)
        .into_iter()
        .map(|token| text[token.start..token.end].to_owned())
        .collect();
    insertions.sort();

    let mut formatting = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if (ch == '§' || ch == '\\')
            && let Some(&next) = chars.peek()
            && !matches!(next, '\r' | '\n')
        {
            let _ = chars.next();
            let mut token = String::with_capacity(ch.len_utf8() + next.len_utf8());
            token.push(ch);
            token.push(next);
            formatting.push(token);
        }
    }
    (insertions, formatting)
}

pub fn ai_suggestions(value: &Value, request: &AiRequest) -> Result<Vec<AiSuggestion>, String> {
    let suggestions = value
        .as_object()
        .and_then(|obj| obj.get("suggestions"))
        .and_then(Value::as_array)
        .filter(|arr| arr.len() <= request.entries.len())
        .ok_or_else(|| "ИИ вернул некорректный список предложений.".to_owned())?;

    let entries: IndexMap<&str, &AiEntry> = request
        .entries
        .iter()
        .map(|entry| (entry.key.as_str(), entry))
        .collect();
    let mut seen: IndexSet<&str> = IndexSet::new();
    let mut result = Vec::new();

    for item in suggestions {
        let Some(obj) = item.as_object() else {
            return Err("ИИ вернул некорректное предложение.".into());
        };
        let Some(key) = obj.get("key").and_then(Value::as_str) else {
            return Err("ИИ вернул некорректное предложение.".into());
        };
        let Some(original) = entries.get(key) else {
            return Err("ИИ вернул некорректное предложение.".into());
        };
        let Some(raw_text) = obj.get("text").and_then(Value::as_str) else {
            return Err("ИИ вернул некорректное предложение.".into());
        };
        let Some(reason) = obj.get("reason").and_then(Value::as_str) else {
            return Err("ИИ вернул некорректное предложение.".into());
        };
        if !seen.insert(key)
            || utf16_len(raw_text) > 16_000
            || raw_text.contains(['\r', '\n', '\0'])
            || utf16_len(reason) > 2_000
        {
            return Err("ИИ вернул некорректное предложение.".into());
        }

        let synthetic = format!("{key}:0 \"{raw_text}\"");
        let parsed = parse_key_replacement_batch(
            &synthetic,
            ReplacementMode::Classic,
            ReplacementLanguage::Russian,
        );
        if !parsed.errors.is_empty() || parsed.entries.len() != 1 {
            return Err("Не удалось проверить текст предложения ИИ.".into());
        }
        let text = &parsed.entries[0].text;
        if protected_parts(text) != protected_parts(&original.text) {
            return Err("Предложение ИИ изменяет технические вставки или форматирование.".into());
        }
        if text != &original.text {
            result.push(AiSuggestion {
                key: key.to_owned(),
                text: text.clone(),
                reason: reason.to_owned(),
            });
        }
    }
    Ok(result)
}

/// Compare Unicode scalar values and return UTF-16 offsets, expanding inflection
/// changes to the surrounding word.
pub fn ai_correction_range(original: &str, corrected: &str) -> Option<AiCorrectionRange> {
    if original == corrected {
        return None;
    }
    let before: Vec<char> = original.chars().collect();
    let after: Vec<char> = corrected.chars().collect();
    let mut start = 0usize;
    while start < before.len() && start < after.len() && before[start] == after[start] {
        start += 1;
    }
    let mut end = before.len();
    let mut after_end = after.len();
    while end > start && after_end > start && before[end - 1] == after[after_end - 1] {
        end -= 1;
        after_end -= 1;
    }
    let is_word = |ch: char| {
        is_unicode_letter(ch) || is_unicode_number(ch) || is_unicode_mark(ch) || ch == '_'
    };
    while start > 0 && is_word(before[start - 1]) {
        start -= 1;
    }
    while end < before.len()
        && after_end < after.len()
        && is_word(before[end])
        && before[end] == after[after_end]
    {
        end += 1;
        after_end += 1;
    }
    let start_u16: usize = before[..start].iter().map(|c| c.len_utf16()).sum();
    let end_u16: usize = before[..end].iter().map(|c| c.len_utf16()).sum();
    let text: String = after[start..after_end].iter().collect();
    Some(AiCorrectionRange {
        start: start_u16,
        end: end_u16,
        text,
    })
}
