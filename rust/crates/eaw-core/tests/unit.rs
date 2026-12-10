//! Pure-Rust unit tests for `eaw-core` security limits and edge cases.

use std::io::Write;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use flate2::Compression;
use flate2::write::GzEncoder;
use indexmap::IndexMap;
use serde_json::json;

use eaw_core::ai_localisation::{
    ProofreadingLanguage, ai_request, ai_sentence_at, ai_sentences_in_range, ai_suggestions,
};
use eaw_core::constants::MAX_ROOM_STATE_BYTES;
use eaw_core::localisation::language::{ReplacementLanguage, ReplacementMode};
use eaw_core::localisation::markup::technical_insertions;
use eaw_core::localisation::replace::{parse_key_replacement_batch, scan_localisation_entries};
use eaw_core::localisation::suspicious_localisation_format;
use eaw_core::merge::{
    FILE_STRUCTURE_KEY, LocalisationVariant, MergeTextPatch, PatchEncoding,
    accumulate_localisation_variant, capture_localisation_variant, decode_merge_text,
    encode_merge_text, project_localisation_variant,
};
use eaw_core::protocol::{CLIENT_MESSAGE_TYPES, validate_client_message};
use eaw_core::text::{
    TextError, apply_utf8_byte_edit, utf8_byte_offset_to_utf16_index,
    utf16_index_to_utf8_byte_offset, with_utf8_bom, without_utf8_bom,
};
use eaw_core::ui_language::{UiCatalog, UiLanguage, UiLanguagePreference, resolve_ui_language};

#[test]
fn merge_wire_rejects_gzip_bomb_without_unbounded_allocation() {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    let chunk = vec![b'A'; 64 * 1024];
    let mut written = 0usize;
    while written <= MAX_ROOM_STATE_BYTES {
        encoder.write_all(&chunk).unwrap();
        written += chunk.len();
    }
    let bomb = encoder.finish().unwrap();
    assert!(bomb.len() < 128 * 1024, "gzip bomb should compress tightly");

    let patch = MergeTextPatch {
        position_byte: 0,
        delete_bytes: 0,
        insert_base64: STANDARD.encode(&bomb),
        encoding: PatchEncoding::Gzip,
    };
    let err = decode_merge_text("", &patch).unwrap_err();
    assert_eq!(err.code(), Some("EAW_MERGE_LIMIT"));
}

#[test]
fn merge_wire_rejects_non_canonical_base64_and_invalid_utf8() {
    let invalid_utf8 = MergeTextPatch {
        position_byte: 0,
        delete_bytes: 0,
        insert_base64: STANDARD.encode([0xC3u8, 0x28]),
        encoding: PatchEncoding::Utf8,
    };
    assert!(decode_merge_text("abc", &invalid_utf8).is_err());

    // Non-canonical trailing bits in base64 ("AB==" vs "AA==")
    let non_canonical = MergeTextPatch {
        position_byte: 0,
        delete_bytes: 0,
        insert_base64: "AB==".into(),
        encoding: PatchEncoding::Utf8,
    };
    assert!(decode_merge_text("abc", &non_canonical).is_err());

    let encoded = encode_merge_text("hello", "hello world").unwrap();
    assert_eq!(decode_merge_text("hello", &encoded).unwrap(), "hello world");
}

#[test]
fn text_offsets_detect_surrogate_and_codepoint_splits() {
    let s = "А😀Б";
    assert_eq!(utf8_byte_offset_to_utf16_index(s, 0), Ok(0));
    assert_eq!(utf8_byte_offset_to_utf16_index(s, 2), Ok(1));
    assert_eq!(utf8_byte_offset_to_utf16_index(s, 6), Ok(3));
    assert!(matches!(
        utf8_byte_offset_to_utf16_index(s, 3),
        Err(TextError::SplitsCodePoint { byte_offset: 3 })
    ));
    assert!(matches!(
        utf16_index_to_utf8_byte_offset(s, 2),
        Err(TextError::SplitsSurrogatePair { utf16_index: 2 })
    ));
    assert_eq!(apply_utf8_byte_edit(s, 2, 4, "Я").unwrap(), "АЯБ");
    assert_eq!(without_utf8_bom(&with_utf8_bom("abc")), "abc");
}

#[test]
fn protocol_rejects_unknown_fields_even_when_optional_omitted() {
    assert_eq!(CLIENT_MESSAGE_TYPES.len(), 40);
    // `open` has optional fields `ticketId`, `crdt`, `variants`, so omitting them
    // must still reject an unexpected `evil` property.
    assert!(
        validate_client_message(&json!({
            "type": "open",
            "path": "a.yml",
            "textBase64": "",
            "evil": "injected"
        }))
        .is_err()
    );
    // `edit` must NOT accept `reviewAnchors`, while `commentCreate` DOES.
    assert!(
        validate_client_message(&json!({
            "type": "edit",
            "path": "a.yml",
            "positionByte": 0,
            "deleteBytes": 0,
            "insertBase64": "",
            "reviewAnchors": "{}"
        }))
        .is_err()
    );
    assert!(
        validate_client_message(&json!({
            "type": "commentCreate",
            "path": "a.yml",
            "startByte": 0,
            "endByte": 1,
            "bodyBase64": "",
            "reviewAnchors": "{}"
        }))
        .is_ok()
    );
}

#[test]
fn ai_proofreading_rejects_markup_tampering_and_multi_sentence_auto() {
    let text = "§Y$COUNTRY$§! [Root.GetName] £army_experience \\n Граф решили.";
    let req = ai_request(&json!({
        "mode": "review",
        "entries": [{ "key": "K", "text": text }]
    }))
    .unwrap();
    let tampered = text.replace("§Y", "§R");
    assert!(
        ai_suggestions(
            &json!({ "suggestions": [{ "key": "K", "text": tampered, "reason": "bad" }] }),
            &req
        )
        .is_err()
    );

    // Automatic mode requires single sentence in target language.
    assert!(
        ai_request(&json!({
            "mode": "review",
            "automatic": true,
            "entries": [{ "key": "K", "text": "Раз. Два." }]
        }))
        .is_err()
    );
    let quoted = "Она сказала: \\\"Готово!\\\"";
    let sent = ai_sentence_at(quoted, 16, 20, ProofreadingLanguage::Russian).unwrap();
    assert_eq!(sent.start, 0);
    assert_eq!(sent.text, quoted);
}

#[test]
fn localisation_format_and_ui_catalog_sanity() {
    assert!(!suspicious_localisation_format("+=2%"));
    assert!(!suspicious_localisation_format("%%"));
    assert!(suspicious_localisation_format("%0%"));
    assert!(suspicious_localisation_format("+.%"));

    let catalog = UiCatalog::global();
    assert_eq!(
        resolve_ui_language(UiLanguagePreference::Auto, "en-US"),
        UiLanguage::En
    );
    assert_eq!(
        resolve_ui_language(UiLanguagePreference::Auto, "ru-RU"),
        UiLanguage::Ru
    );
    assert!(catalog.has_english_message("Словарь ещё не загружен"));
    assert_eq!(
        catalog.ui_text(UiLanguage::Ru, "Строка {0} из {1}", &["1", "5"]),
        "Строка 1 из 5"
    );
}

fn gzip_bytes(data: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::best());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

#[test]
fn merge_wire_supports_multi_member_gzip_and_bounds_combined_size() {
    let mut combined = gzip_bytes(b"Hello, ");
    combined.extend_from_slice(&gzip_bytes(b"world!"));
    let patch = MergeTextPatch {
        position_byte: 0,
        delete_bytes: 0,
        insert_base64: STANDARD.encode(&combined),
        encoding: PatchEncoding::Gzip,
    };
    assert_eq!(decode_merge_text("", &patch).unwrap(), "Hello, world!");

    let half = vec![b'x'; MAX_ROOM_STATE_BYTES / 2 + 1024];
    let mut over = gzip_bytes(&half);
    over.extend_from_slice(&gzip_bytes(&half));
    let over_patch = MergeTextPatch {
        position_byte: 0,
        delete_bytes: 0,
        insert_base64: STANDARD.encode(&over),
        encoding: PatchEncoding::Gzip,
    };
    assert_eq!(
        decode_merge_text("", &over_patch).unwrap_err().code(),
        Some("EAW_MERGE_LIMIT")
    );
}

#[test]
fn merge_wire_deserializes_integer_floats_and_rejects_invalid_numbers() {
    let ok: MergeTextPatch = serde_json::from_str(
        r#"{"positionByte": 0.0, "deleteBytes": 0e0, "insertBase64": "", "encoding": "utf8"}"#,
    )
    .unwrap();
    assert_eq!(ok.position_byte, 0);
    assert_eq!(ok.delete_bytes, 0);

    for bad in [
        r#"{"positionByte": 1.5, "deleteBytes": 0, "insertBase64": "", "encoding": "utf8"}"#,
        r#"{"positionByte": -1, "deleteBytes": 0, "insertBase64": "", "encoding": "utf8"}"#,
        r#"{"positionByte": 2147483648, "deleteBytes": 0, "insertBase64": "", "encoding": "utf8"}"#,
        r#"{"positionByte": 999999999999999940e-9, "deleteBytes": 0, "insertBase64": "", "encoding": "utf8"}"#,
    ] {
        assert!(
            serde_json::from_str::<MergeTextPatch>(bad).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn merge_handles_reordered_anchors_without_panicking_and_preserves_spaced_duplicates() {
    let git = "l_russian:\n a:0 \"A\"\n k:0 \"K\"\n b:0 \"B\"\n";
    let mut variant: LocalisationVariant = IndexMap::new();
    variant.insert(
        FILE_STRUCTURE_KEY.into(),
        Some("l_russian:\n b:0 \"B\"\n a:0 \"A\"\n".into()),
    );
    let projected = project_localisation_variant(git, Some(&variant));
    assert!(projected.contains("k:0 \"K\""));
    assert!(projected.contains("a:0 \"A\""));
    assert!(projected.contains("b:0 \"B\""));

    let dup_git = "l_russian:\n k : \"первое\"\n k: \"второе\"\n";
    let dup_edited = "l_russian:\n k : \"первое\"\n k: \"второе (прав)\"\n";
    let captured = capture_localisation_variant(dup_git, dup_edited);
    assert!(captured.contains_key("occ:2:k"));
    assert!(!captured.contains_key("k"));
    let acc = accumulate_localisation_variant(dup_git, &IndexMap::new(), dup_git, dup_edited, None);
    let projected_dup = project_localisation_variant(dup_git, Some(&acc));
    assert_eq!(projected_dup, dup_edited);
}

#[test]
fn linear_time_on_pathological_brackets_and_ui_templates() {
    let brackets = format!("{}[Root.GetName]", "[".repeat(50_000));
    let tokens = technical_insertions(&brackets);
    assert_eq!(tokens.len(), 1);
    assert_eq!(tokens[0].name, "Root.GetName");

    // 50k unclosed '[' followed by a single quote must also stay linear.
    let quoted_brackets = format!("{}'", "[".repeat(50_000));
    assert!(technical_insertions(&quoted_brackets).is_empty());

    // Empty __file_structure__ restoring hundreds of keys runs one group pass, not O(n²).
    let mut big_git = String::from("l_russian:\n");
    for i in 0..500 {
        big_git.push_str(&format!(" K{i}:0 \"Значение {i}\"\n"));
    }
    let mut empty_struct: LocalisationVariant = IndexMap::new();
    empty_struct.insert(FILE_STRUCTURE_KEY.into(), Some(String::new()));
    let restored = project_localisation_variant(&big_git, Some(&empty_struct));
    assert!(restored.contains("K499:0 \"Значение 499\""));

    let catalog = UiCatalog::global();
    let nasty = format!("Заменить {0} и {0} или {0} ({0}) — {0}", " — ".repeat(200));
    let _ = catalog.ui_message(UiLanguage::En, &nasty);

    // Split surrogate in selection is not treated as whitespace-only.
    let surrogate_sel =
        ai_sentences_in_range("One.\u{2028} 😀", 4, 7, ProofreadingLanguage::English);
    assert!(surrogate_sel.is_empty());
}

#[test]
fn classic_batch_rejects_escaped_closing_quote_and_utf16_range_converts_offsets() {
    let bad = parse_key_replacement_batch(
        "K: \"abc\\\"",
        ReplacementMode::Classic,
        ReplacementLanguage::Russian,
    );
    assert_eq!(bad.entries.len(), 0);
    assert_eq!(bad.errors.len(), 1);

    let ok = parse_key_replacement_batch(
        "K: \"abc\\\\\"",
        ReplacementMode::Classic,
        ReplacementLanguage::Russian,
    );
    assert_eq!(ok.errors.len(), 0);
    assert_eq!(ok.entries.len(), 1);
    assert_eq!(ok.entries[0].text, "abc\\\\");

    let doc = "a: \"Я😀\"\r\nb: \"Б\"\r\n";
    let entries = scan_localisation_entries(doc).entries;
    assert_eq!(entries.len(), 2);
    let (start_u16, end_u16) = entries[1].utf16_range(doc).unwrap();
    let expected_start = doc[..doc.find('Б').unwrap()].encode_utf16().count();
    assert_eq!((start_u16, end_u16), (expected_start, expected_start + 1));

    // Non-UTF-8 boundary or non-'[' offset returns None without panicking.
    assert_eq!(
        eaw_core::localisation::markup::dynamic_expression_end("Я[x]", 1),
        None
    );
    assert_eq!(
        eaw_core::localisation::markup::dynamic_expression_end("Я[x]", 2),
        Some(4)
    );

    // Trailing space before ':' in '# Оригинал :' still marks original-section.
    let spaced_orig = parse_key_replacement_batch(
        "# Оригинал :\nA: \"Hello\"\n# Перевод :\nB: \"Привет\"\n",
        ReplacementMode::LanguageFiltered,
        ReplacementLanguage::Russian,
    );
    assert_eq!(spaced_orig.entries.len(), 1);
    assert_eq!(spaced_orig.entries[0].key, "B");
    let ignored = spaced_orig.ignored_entries.unwrap();
    assert_eq!(ignored.len(), 1);
    assert_eq!(
        ignored[0].reason,
        eaw_core::localisation::language::IgnoreReason::OriginalSection
    );
}
