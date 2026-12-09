//! UI localisation catalog backed by `packages/shared/locales/en.json`
//! (`ui-language.mts`).

use std::sync::OnceLock;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

const EN_CATALOG_JSON: &str = include_str!("../../../../packages/shared/locales/en.json");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UiLanguage {
    Ru,
    En,
}

impl UiLanguage {
    pub fn locale(self) -> &'static str {
        match self {
            Self::Ru => "ru-RU",
            Self::En => "en-GB",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UiLanguagePreference {
    Auto,
    Ru,
    En,
}

pub fn resolve_ui_language(
    preference: UiLanguagePreference,
    windows_ui_culture: &str,
) -> UiLanguage {
    match preference {
        UiLanguagePreference::Ru => UiLanguage::Ru,
        UiLanguagePreference::En => UiLanguage::En,
        UiLanguagePreference::Auto => {
            let lower = windows_ui_culture.to_ascii_lowercase();
            if lower == "ru" || lower.starts_with("ru-") {
                UiLanguage::Ru
            } else {
                UiLanguage::En
            }
        }
    }
}

struct TemplatePattern {
    /// Static literal segments between `{n}` placeholders (always `indices.len() + 1` elements).
    literals: Vec<String>,
    indices: Vec<usize>,
    translation: String,
    static_len: usize,
}

pub struct UiCatalog {
    messages: IndexMap<String, String>,
    patterns: Vec<TemplatePattern>,
}

fn parse_template_parts(source: &str) -> Option<(Vec<String>, Vec<usize>)> {
    let mut literals = Vec::new();
    let mut indices = Vec::new();
    let mut cursor = 0usize;
    let bytes = source.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let start_digits = i + 1;
            let mut end_digits = start_digits;
            while end_digits < bytes.len() && bytes[end_digits].is_ascii_digit() {
                end_digits += 1;
            }
            if end_digits > start_digits && bytes.get(end_digits) == Some(&b'}') {
                let idx: usize = source[start_digits..end_digits].parse().ok()?;
                literals.push(source[cursor..i].to_owned());
                indices.push(idx);
                cursor = end_digits + 1;
                i = cursor;
                continue;
            }
        }
        i += 1;
    }
    if indices.is_empty() {
        return None;
    }
    literals.push(source[cursor..].to_owned());
    Some((literals, indices))
}

fn substitute_placeholders<'a>(
    template: &str,
    lookup: impl Fn(usize) -> Option<&'a str>,
) -> String {
    let mut out = String::with_capacity(template.len());
    let bytes = template.as_bytes();
    let mut cursor = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let start_digits = i + 1;
            let mut end_digits = start_digits;
            while end_digits < bytes.len() && bytes[end_digits].is_ascii_digit() {
                end_digits += 1;
            }
            if end_digits > start_digits && bytes.get(end_digits) == Some(&b'}') {
                out.push_str(&template[cursor..i]);
                if let Ok(idx) = template[start_digits..end_digits].parse::<usize>()
                    && let Some(val) = lookup(idx)
                {
                    out.push_str(val);
                } else {
                    out.push_str(&template[i..=end_digits]);
                }
                cursor = end_digits + 1;
                i = cursor;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&template[cursor..]);
    out
}

/// Linear-time non-greedy match of `literals[0] (.*?) literals[1] (.*?) ... literals[n]`.
/// Because captures are unconstrained wildcards, taking the earliest occurrence of
/// each interior literal after fixing prefix and suffix preserves exact lazy semantics
/// in O(n) without combinatorial backtracking.
fn match_template<'a>(literals: &[String], message: &'a str) -> Option<Vec<&'a str>> {
    let prefix = &literals[0];
    let rest = message.strip_prefix(prefix.as_str())?;
    let suffix = literals.last()?;
    let mut middle = rest.strip_suffix(suffix.as_str())?;
    let inner_literals = &literals[1..literals.len() - 1];
    let mut captures = Vec::with_capacity(literals.len() - 1);
    for lit in inner_literals {
        let pos = middle.find(lit.as_str())?;
        captures.push(&middle[..pos]);
        middle = &middle[pos + lit.len()..];
    }
    captures.push(middle);
    Some(captures)
}

impl UiCatalog {
    pub fn global() -> &'static Self {
        static INSTANCE: OnceLock<UiCatalog> = OnceLock::new();
        INSTANCE.get_or_init(|| {
            let messages: IndexMap<String, String> =
                serde_json::from_str(EN_CATALOG_JSON).expect("valid embedded en.json catalog");
            let mut patterns: Vec<TemplatePattern> = messages
                .iter()
                .filter_map(|(source, translation)| {
                    let (literals, indices) = parse_template_parts(source)?;
                    let static_len: usize = literals.iter().map(|s| s.encode_utf16().count()).sum();
                    Some(TemplatePattern {
                        literals,
                        indices,
                        translation: translation.clone(),
                        static_len,
                    })
                })
                .collect();
            patterns.sort_by_key(|a| std::cmp::Reverse(a.static_len));
            Self { messages, patterns }
        })
    }

    pub fn has_english_message(&self, source: &str) -> bool {
        self.messages.contains_key(source)
    }

    pub fn ui_text(&self, language: UiLanguage, source: &str, values: &[&str]) -> String {
        let text = match language {
            UiLanguage::En => self
                .messages
                .get(source)
                .map(String::as_str)
                .unwrap_or(source),
            UiLanguage::Ru => source,
        };
        substitute_placeholders(text, |idx| values.get(idx).copied())
    }

    /// Legacy Agent diagnostics translator (reverse template lookup).
    pub fn ui_message(&self, language: UiLanguage, message: &str) -> String {
        if language != UiLanguage::En {
            return message.to_owned();
        }
        if let Some(exact) = self.messages.get(message) {
            return exact.clone();
        }
        for pattern in &self.patterns {
            if let Some(captures) = match_template(&pattern.literals, message) {
                let mut by_index: IndexMap<usize, &str> = IndexMap::new();
                for (&index, &captured) in pattern.indices.iter().zip(captures.iter()) {
                    by_index.insert(index, captured);
                }
                return substitute_placeholders(&pattern.translation, |idx| {
                    by_index.get(&idx).copied()
                });
            }
        }
        message.to_owned()
    }
}
