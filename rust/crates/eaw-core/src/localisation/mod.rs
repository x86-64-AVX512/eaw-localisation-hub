//! Paradox/HOI4 localisation parsing, markup inspection, language profiling,
//! and key-based batch replacement.

pub mod keys;
pub mod language;
pub mod markup;
pub mod records;
pub mod replace;

use unicode_general_category::{GeneralCategory, get_general_category};

/// Matches ECMAScript `\s` (including U+FEFF BOM, excluding U+0085 NEL).
pub(crate) fn is_js_whitespace(c: char) -> bool {
    (c.is_whitespace() && c != '\u{0085}') || c == '\u{FEFF}'
}

/// Matches Unicode General Category `\p{L}` (Letter).
pub(crate) fn is_unicode_letter(c: char) -> bool {
    matches!(
        get_general_category(c),
        GeneralCategory::UppercaseLetter
            | GeneralCategory::LowercaseLetter
            | GeneralCategory::TitlecaseLetter
            | GeneralCategory::ModifierLetter
            | GeneralCategory::OtherLetter
    )
}

/// Matches Unicode General Category `\p{N}` (Number).
pub(crate) fn is_unicode_number(c: char) -> bool {
    matches!(
        get_general_category(c),
        GeneralCategory::DecimalNumber
            | GeneralCategory::LetterNumber
            | GeneralCategory::OtherNumber
    )
}

/// Matches Unicode General Category `\p{M}` (Mark).
pub(crate) fn is_unicode_mark(c: char) -> bool {
    matches!(
        get_general_category(c),
        GeneralCategory::NonspacingMark
            | GeneralCategory::SpacingMark
            | GeneralCategory::EnclosingMark
    )
}

/// Only structural checks supported by the researched formatter (`localisation-format.mts`).
/// Letters may be colour codes; unknown letters are not rejected by a guessed whitelist.
pub fn suspicious_localisation_format(format: &str) -> bool {
    let mut percent = false;
    let chars: Vec<char> = format.chars().collect();
    for (index, &ch) in chars.iter().enumerate() {
        if ch == '%' {
            if percent && index > 0 && chars[index - 1] != '%' {
                return true;
            }
            percent = true;
        }
        if ch == '.' && !chars.get(index + 1).is_some_and(char::is_ascii_digit) {
            return true;
        }
    }
    false
}

/// Returns true if the rest of the line contains only optional whitespace and an optional `#...` comment.
pub(crate) fn is_trailing_comment_or_whitespace(rest: &str) -> bool {
    let trimmed = rest.trim_start_matches(is_js_whitespace);
    trimmed.is_empty() || trimmed.starts_with('#')
}

/// Trim ECMAScript whitespace from both ends of a string slice.
pub(crate) fn trim_js(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// Trim ECMAScript whitespace from the start of a string slice.
pub(crate) fn trim_start_js(s: &str) -> &str {
    s.trim_start_matches(is_js_whitespace)
}

/// Trim ECMAScript whitespace from the end of a string slice.
pub(crate) fn trim_end_js(s: &str) -> &str {
    s.trim_end_matches(is_js_whitespace)
}
