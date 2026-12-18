//! Cross-language differential tests comparing `eaw-core` (Rust) directly
//! against the live TypeScript implementations in `packages/shared/src/*.mts`.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use indexmap::IndexMap;
use serde_json::{Value, json};

use eaw_core::ai_localisation::{
    ProofreadingLanguage, ai_correction_range, ai_request, ai_sentence_at, ai_sentences_in_range,
    ai_suggestions,
};
use eaw_core::localisation::keys::parse_localisation_keys;
use eaw_core::localisation::language::{
    ReplacementLanguage, ReplacementLanguageProfile, ReplacementMode, replacement_language_profile,
};
use eaw_core::localisation::markup::{compare_technical_insertions, technical_insertions};
use eaw_core::localisation::records::{localisation_language, parse_localisation_records};
use eaw_core::localisation::replace::{
    KeyReplacementBatch, parse_key_replacement_batch, replace_localisation_values,
    scan_localisation_entries,
};
use eaw_core::merge::{
    LocalisationVariant, MergeTextPatch, accumulate_localisation_variant,
    capture_localisation_variant, decode_merge_text, encode_merge_text, localisation_changed_keys,
    localisation_selection_changes, localisation_variant_conflicts, merge_conflict_id,
    merge_localisation_three_way, merge_state_revision, project_localisation_ownership,
    project_localisation_variant, set_localisation_selection,
};
use eaw_core::permissions::{
    can_decide_suggestions, can_edit_document, document_control_allowed, is_english_document,
    is_mod_contributor_only,
};
use eaw_core::protocol::{validate_client_message, validate_server_message};
use eaw_core::text::{
    compute_single_replace, normalise_line_endings, preserve_line_endings,
    utf8_byte_offset_to_utf16_index, utf16_index_to_utf8_byte_offset,
};
use eaw_core::ui_language::{UiCatalog, UiLanguage, UiLanguagePreference, resolve_ui_language};

fn oracle(operation: &str, input: Value) -> Value {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut child = Command::new("node")
        .arg(root.join("tests/js_oracle.mjs"))
        .arg(operation)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Node.js 22+ is required for differential tests");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "JS oracle failed for {operation}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("JS oracle returned JSON")
}

#[test]
fn differential_merge_three_way_and_duplicates() {
    let scenarios = vec![
        (
            "l_russian:\n A:0 \"База\"\n B:0 \"Старое\"\n C:0 \"Общее\"\n",
            "l_russian:\n A:0 \"Совместное\"\n B:0 \"Старое\"\n C:0 \"Общее\"\n D:0 \"Новое\"\n",
            "l_russian:\n A:0 \"База\"\n B:0 \"Внешнее\"\n C:0 \"Общее\"\n E:0 \"Из Git\"\n",
            IndexMap::new(),
        ),
        (
            "l_russian:\n # Комментарий\n A:0 \"База\"\n B:0 \"База Б\"\n",
            "l_russian:\n # Комментарий A\n A:0 \"Правка 1\"\n B:0 \"База Б\"\n",
            "l_russian:\n # Комментарий B\n A:0 \"Правка 2\"\n B:0 \"База Б\"\n",
            IndexMap::new(),
        ),
        (
            "l_russian:\n DUP:0 \"Один\"\n DUP:0 \"Два\"\n",
            "l_russian:\n DUP:0 \"Один (прав)\"\n DUP:0 \"Два\"\n",
            "l_russian:\n DUP:0 \"Один\"\n DUP:0 \"Два (внеш)\"\n",
            IndexMap::new(),
        ),
        (
            "l_russian:\n DUP:0 \"Один\"\n DUP:0 \"Два\"\n",
            "l_russian:\n DUP:0 \"Один\"\n",
            "l_russian:\n DUP:0 \"Один\"\n DUP:0 \"Два (внеш)\"\n",
            IndexMap::new(),
        ),
        (
            "l_russian:\n A:0 \"База\"\n",
            "l_russian:\n A:0 \"Коллектив\"\n",
            "l_russian:\n A:0 \"Внешнее\"\n",
            IndexMap::from([("A".to_owned(), "external".to_owned())]),
        ),
    ];

    for (base, collaborative, external, resolutions) in scenarios {
        let rust = merge_localisation_three_way(base, collaborative, external, &resolutions);
        let js = oracle(
            "merge_three_way",
            json!({
                "base": base,
                "collaborative": collaborative,
                "external": external,
                "resolutions": resolutions,
            }),
        );
        assert_eq!(serde_json::to_value(&rust).unwrap(), js);
    }
}

#[test]
fn differential_variants_projection_ownership_and_selection() {
    let git = "l_russian:\n # Заголовок\n A:0 \"А0\"\n\n B:0 \"Б0\"\n C:0 \"В0\"\n";
    let step1 = "l_russian:\n # Заголовок\n A:0 \"А1\"\n\n B:0 \"Б0\"\n C:0 \"В0\"\n";
    let step2 = "l_russian:\n # Заголовок\n A:0 \"А1\"\n\n C:0 \"В2\"\n D:0 \"Г2\"\n";

    let rust_changed: Vec<String> = localisation_changed_keys(git, step2).into_iter().collect();
    let js_changed = oracle("changed_keys", json!({ "previous": git, "current": step2 }));
    assert_eq!(json!(rust_changed), js_changed);

    let var1 = capture_localisation_variant(git, step1);
    let js_var1 = oracle(
        "capture_variant",
        json!({ "previous": git, "current": step1 }),
    );
    assert_eq!(json!(var1.iter().collect::<Vec<_>>()), js_var1);

    let acc = accumulate_localisation_variant(git, &var1, step1, step2, None);
    let js_acc = oracle(
        "accumulate_variant",
        json!({
            "git": git,
            "variant": var1.iter().collect::<Vec<_>>(),
            "previous": step1,
            "current": step2,
        }),
    );
    assert_eq!(json!(acc.iter().collect::<Vec<_>>()), js_acc);

    let projected = project_localisation_variant(git, Some(&acc));
    let js_projected = oracle(
        "project_variant",
        json!({ "git": git, "variant": acc.iter().collect::<Vec<_>>() }),
    );
    assert_eq!(json!(projected), js_projected);

    let mut alice: LocalisationVariant = IndexMap::new();
    alice.insert("A".into(), Some(" A:0 \"Алиса\"".into()));
    let mut bob: LocalisationVariant = IndexMap::new();
    bob.insert("A".into(), Some(" A:0 \"Боб\"".into()));
    let owner_names = IndexMap::from([
        ("u1".to_owned(), "Алиса".to_owned()),
        ("u2".to_owned(), "Боб".to_owned()),
    ]);
    let conflicts = localisation_variant_conflicts(
        git,
        &[("u1".into(), alice.clone()), ("u2".into(), bob.clone())],
        &owner_names,
    );
    let js_conflicts = oracle(
        "variant_conflicts",
        json!({
            "git": git,
            "variants": [
                ["u1", alice.iter().collect::<Vec<_>>()],
                ["u2", bob.iter().collect::<Vec<_>>()],
            ],
            "ownerNames": owner_names.iter().collect::<Vec<_>>(),
        }),
    );
    assert_eq!(serde_json::to_value(&conflicts).unwrap(), js_conflicts);

    let ownership = IndexMap::from([
        ("A".to_owned(), "u1".to_owned()),
        ("C".to_owned(), "u2".to_owned()),
    ]);
    let own = project_localisation_ownership(git, step2, &ownership, "u1");
    let js_own = oracle(
        "project_ownership",
        json!({
            "git": git,
            "current": step2,
            "ownership": ownership.iter().collect::<Vec<_>>(),
            "userId": "u1",
        }),
    );
    assert_eq!(json!(own), js_own);

    let sel = localisation_selection_changes(git, step2, step1);
    let js_sel = oracle(
        "selection_changes",
        json!({ "git": git, "shared": step2, "local": step1 }),
    );
    assert_eq!(serde_json::to_value(&sel).unwrap(), js_sel);

    for (change_id, include) in [("key:B", false), ("key:C", true), ("key:D", true)] {
        let updated = set_localisation_selection(git, step2, step1, change_id, include).unwrap();
        let js_updated = oracle(
            "set_selection",
            json!({
                "git": git,
                "shared": step2,
                "local": step1,
                "changeId": change_id,
                "include": include,
            }),
        );
        assert_eq!(
            json!(updated),
            js_updated,
            "selection {change_id} include={include}"
        );
    }
}

#[test]
fn differential_merge_state_and_wire_bidirectional() {
    let rev = merge_state_revision(&["база", "общее", "личное"]);
    let cid = merge_conflict_id(&rev, "occ:1:MY_KEY");
    let js_state = oracle(
        "merge_state",
        json!({
            "texts": ["база", "общее", "личное"],
            "revision": rev,
            "key": "occ:1:MY_KEY",
        }),
    );
    assert_eq!(rev, js_state["revision"]);
    assert_eq!(cid, js_state["conflictId"]);

    // Small (UTF-8) and large (gzip) bidirectional round-trips between Rust and JS.
    let reference = "l_russian:\n A:0 \"Привет 🌍\"\n";
    let large_body = format!(
        "{reference}{}",
        " B:0 \"Длинная повторяющаяся строка локализации\"\n".repeat(80)
    );
    for target in ["l_russian:\n A:0 \"Пока 🚀\"\n", large_body.as_str()] {
        let rust_patch = encode_merge_text(reference, target).unwrap();
        let js_decoded = oracle(
            "decode_merge_text",
            json!({ "reference": reference, "patch": rust_patch }),
        );
        assert_eq!(js_decoded, json!(target));

        let js_patch_val = oracle(
            "encode_merge_text",
            json!({ "reference": reference, "text": target }),
        );
        let js_patch: MergeTextPatch = serde_json::from_value(js_patch_val).unwrap();
        let rust_decoded = decode_merge_text(reference, &js_patch).unwrap();
        assert_eq!(rust_decoded, target);
    }
}

#[test]
fn differential_localisation_replace_records_and_markup() {
    let batch_source = "\
# Оригинал:
 K_EN:0 \"English text with $REF$\"
# Перевод:
 K_RU:0 \"Русский текст с \\\"кавычками\\\"\" # коммент
 K_NEUT:0 \"12345 $TAG$\"
 K_AMB:0 \"Цвет \"#1\" лучший\" # комментарий
 K_RU:0 \"Дубликат\"
";
    for (mode, mode_str, lang, lang_str) in [
        (
            ReplacementMode::Classic,
            "classic",
            ReplacementLanguage::Russian,
            "russian",
        ),
        (
            ReplacementMode::LanguageFiltered,
            "language-filtered",
            ReplacementLanguage::Russian,
            "russian",
        ),
        (
            ReplacementMode::LanguageFiltered,
            "language-filtered",
            ReplacementLanguage::English,
            "english",
        ),
    ] {
        let rust = parse_key_replacement_batch(batch_source, mode, lang);
        let js = oracle(
            "parse_batch",
            json!({ "source": batch_source, "mode": mode_str, "language": lang_str }),
        );
        let js_parsed: KeyReplacementBatch = serde_json::from_value(js).unwrap();
        assert_eq!(rust, js_parsed, "{mode_str}/{lang_str}");
    }

    let doc = "\u{FEFF}l_russian:\r\n K1:0 \"Старое 1\"\r\n K2:0 \"Старое \\\"2\\\"\" # коммент\r\n K3:0 \"Цвет \"#1\" тест\"\r\n";
    let reps = IndexMap::from([
        ("K1".to_owned(), "Новое 1".to_owned()),
        ("K2".to_owned(), "Новое \\\"2\\\"".to_owned()),
    ]);
    let scanned = scan_localisation_entries(doc);
    let replaced = replace_localisation_values(doc, &reps).unwrap();
    let js_sr = oracle(
        "scan_and_replace",
        json!({ "text": doc, "replacements": reps.iter().collect::<Vec<_>>() }),
    );
    assert_eq!(replaced.text, js_sr["replaced"]["text"]);
    assert_eq!(
        scanned.ambiguous_entries.len(),
        js_sr["scanned"]["ambiguousEntries"]
            .as_array()
            .unwrap()
            .len()
    );
    assert_eq!(
        scanned.entries.len(),
        js_sr["scanned"]["entries"].as_array().unwrap().len()
    );

    let records = parse_localisation_records(doc);
    let lang = localisation_language("localisation\\russian\\test_l_russian.yml", doc);
    let keys = parse_localisation_keys(doc);
    let js_rl = oracle(
        "records_and_lang",
        json!({ "filePath": "localisation\\russian\\test_l_russian.yml", "text": doc }),
    );
    assert_eq!(lang, js_rl["language"]);
    assert_eq!(records.len(), js_rl["records"].as_array().unwrap().len());
    for (r, j) in records.iter().zip(js_rl["records"].as_array().unwrap()) {
        assert_eq!(r.key, j["key"]);
        assert_eq!(r.line_number, j["lineNumber"].as_u64().unwrap() as usize);
        assert_eq!(r.value, j["value"]);
    }
    assert_eq!(
        json!(
            keys.iter()
                .map(|k| json!({"key": k.key, "byteIndex": k.byte_index}))
                .collect::<Vec<_>>()
        ),
        js_rl["keys"]
    );

    let russian = "§YПривет§! $COUNTRY|+0$ [Root.GetName] [(GetFlag)] £army_experience£ \\n текст";
    let english = "§YHello§! $COUNTRY|+1$ [Root.GetName] £army_experience£ text";
    let insertions = technical_insertions(russian);
    let diff = compare_technical_insertions(russian, english, &IndexMap::new());
    let profile = replacement_language_profile(russian);
    let js_mp = oracle(
        "markup_and_profile",
        json!({ "russian": russian, "english": english }),
    );
    assert_eq!(
        json!(
            insertions
                .iter()
                .map(|t| json!({
                    "kind": t.kind,
                    "name": t.name,
                    "formatter": t.formatter,
                    "startByte": t.start,
                    "endByte": t.end,
                }))
                .collect::<Vec<_>>()
        ),
        js_mp["insertions"]
    );
    assert_eq!(serde_json::to_value(&diff).unwrap(), js_mp["diff"]);
    let js_profile: ReplacementLanguageProfile =
        serde_json::from_value(js_mp["profile"].clone()).unwrap();
    assert_eq!(profile, js_profile);

    // Fractional script percentages (1 Cyrillic + 2 Latin => 33.3% / 66.7%).
    let mixed = "А bc $IGNORED_LATIN$ §R";
    let js_mixed = oracle(
        "markup_and_profile",
        json!({ "russian": mixed, "english": "" }),
    );
    let js_mixed_profile: ReplacementLanguageProfile =
        serde_json::from_value(js_mixed["profile"].clone()).unwrap();
    assert_eq!(replacement_language_profile(mixed), js_mixed_profile);
}

#[test]
fn differential_restored_placeholder_and_duplicate_selection() {
    // Deleted key replaced by blank placeholder, then restored via set_localisation_selection.
    let git =
        "l_russian:\n A:0 \"Один\"\n\n B:0 \"Два\"\n C:0 \"Три\"\n # Подпись\n D:0 \"Четыре\"\n";
    let shared = "l_russian:\n A:0 \"Один\"\n\n\n # Подпись\n D:0 \"Четыре\"\n";
    let local = shared;
    let rust = set_localisation_selection(git, shared, local, "key:B", false).unwrap();
    let js = oracle(
        "set_selection",
        json!({
            "git": git,
            "shared": shared,
            "local": local,
            "changeId": "key:B",
            "include": false,
        }),
    );
    assert_eq!(json!(rust), js);

    // Overlapping reordered anchor intervals (`P A Q R C S` vs `P R Q S`, no trailing newline)
    // when enabling file structure selection must match `merge.mts` byte-for-byte.
    let ov_git =
        "l_russian:\n P:0 \"P\"\n A:0 \"A\"\n Q:0 \"Q\"\n R:0 \"R\"\n C:0 \"C\"\n S:0 \"S\"";
    let ov_shared = "l_russian:\n P:0 \"P\"\n R:0 \"R\"\n Q:0 \"Q\"\n S:0 \"S\"";
    let rust_ov =
        set_localisation_selection(ov_git, ov_shared, ov_git, "__file_structure__", true).unwrap();
    let js_ov = oracle(
        "set_selection",
        json!({
            "git": ov_git,
            "shared": ov_shared,
            "local": ov_git,
            "changeId": "__file_structure__",
            "include": true,
        }),
    );
    assert_eq!(json!(rust_ov), js_ov);

    // Regression 3E-8 #2: `P A Q R C S D` vs `X P R Q S` (no trailing newline) with
    // `Local: X P A Q R C S D` must match `merge.mts:364-376` byte-for-byte and never glue `S` and `D`.
    let ov_eol_git = "l_russian:\n P:0 \"P\"\n A:0 \"A\"\n Q:0 \"Q\"\n R:0 \"R\"\n C:0 \"C\"\n S:0 \"S\"\n D:0 \"D\"";
    let ov_eol_shared = "l_russian:\n X:0 \"X\"\n P:0 \"P\"\n R:0 \"R\"\n Q:0 \"Q\"\n S:0 \"S\"";
    let ov_eol_local = "l_russian:\n X:0 \"X\"\n P:0 \"P\"\n A:0 \"A\"\n Q:0 \"Q\"\n R:0 \"R\"\n C:0 \"C\"\n S:0 \"S\"\n D:0 \"D\"";
    let rust_ov_eol = set_localisation_selection(
        ov_eol_git,
        ov_eol_shared,
        ov_eol_local,
        "__file_structure__",
        true,
    )
    .unwrap();
    let js_ov_eol = oracle(
        "set_selection",
        json!({
            "git": ov_eol_git,
            "shared": ov_eol_shared,
            "local": ov_eol_local,
            "changeId": "__file_structure__",
            "include": true,
        }),
    );
    assert_eq!(json!(rust_ov_eol), js_ov_eol);
    assert!(!rust_ov_eol.contains("\"S\" D:0"));

    // Duplicate-key occurrence toggle (occ:2:DUP).
    let dup_git = "l_russian:\n DUP:0 \"Один\"\n DUP:0 \"Два\"\n";
    let dup_shared = "l_russian:\n DUP:0 \"Один (нов)\"\n DUP:0 \"Два (нов)\"\n";
    let dup_local = dup_git;
    let rust_sel = localisation_selection_changes(dup_git, dup_shared, dup_local);
    let js_sel = oracle(
        "selection_changes",
        json!({ "git": dup_git, "shared": dup_shared, "local": dup_local }),
    );
    assert_eq!(serde_json::to_value(&rust_sel).unwrap(), js_sel);

    let rust_occ =
        set_localisation_selection(dup_git, dup_shared, dup_local, "occ:2:DUP", true).unwrap();
    let js_occ = oracle(
        "set_selection",
        json!({
            "git": dup_git,
            "shared": dup_shared,
            "local": dup_local,
            "changeId": "occ:2:DUP",
            "include": true,
        }),
    );
    assert_eq!(json!(rust_occ), js_occ);

    // Reordered anchors in __file_structure__ (a, k, b in Git; b, a in template) must not panic.
    let reordered_git = "l_russian:\n a:0 \"A\"\n k:0 \"K\"\n b:0 \"B\"\n";
    let mut reordered_var: LocalisationVariant = IndexMap::new();
    reordered_var.insert(
        "__file_structure__".into(),
        Some("l_russian:\n b:0 \"B\"\n a:0 \"A\"\n".into()),
    );
    let rust_reordered = project_localisation_variant(reordered_git, Some(&reordered_var));
    let js_reordered = oracle(
        "project_variant",
        json!({
            "git": reordered_git,
            "variant": reordered_var.iter().collect::<Vec<_>>(),
        }),
    );
    assert_eq!(json!(rust_reordered), js_reordered);
}

#[test]
fn differential_ai_permissions_text_protocol_and_ui() {
    let first = "🦄 §YПервое§! предложение.";
    let second = "Граф [Root.GetName] решили устроить охоту.";
    let text = format!("{first}  {second}\\NПока ещё пишу");
    let start = text[..text.find("решили").unwrap()].encode_utf16().count();
    let end = start + "решили".encode_utf16().count();
    let req_val = json!({
        "mode": "review",
        "language": "russian",
        "entries": [{ "key": "K1", "text": second }]
    });
    let sugg_val = json!({
        "suggestions": [{
            "key": "K1",
            "text": second.replace("решили", "решил"),
            "reason": "Согласование."
        }]
    });
    let rust_req = ai_request(&req_val).unwrap();
    let rust_sugg = ai_suggestions(&sugg_val, &rust_req).unwrap();
    let rust_sents = ai_sentences_in_range(&text, start, end, ProofreadingLanguage::Russian);
    let rust_sent_at = ai_sentence_at(&text, start, end, ProofreadingLanguage::Russian);
    let rust_corr = ai_correction_range("Граф решили охоту", "Граф решил охоту");
    let js_ai = oracle(
        "ai_helpers",
        json!({
            "text": text,
            "start": start,
            "end": end,
            "language": "russian",
            "original": "Граф решили охоту",
            "corrected": "Граф решил охоту",
            "request": req_val,
            "suggestionsPayload": sugg_val,
        }),
    );
    assert_eq!(
        serde_json::to_value(&rust_sents).unwrap(),
        js_ai["sentences"]
    );
    assert_eq!(
        serde_json::to_value(&rust_sent_at).unwrap(),
        js_ai["sentenceAt"]
    );
    assert_eq!(
        serde_json::to_value(&rust_corr).unwrap(),
        js_ai["correction"]
    );
    assert_eq!(serde_json::to_value(&rust_req).unwrap(), js_ai["request"]);
    assert_eq!(
        serde_json::to_value(&rust_sugg).unwrap(),
        js_ai["suggestions"]
    );

    let perm_cases = [
        (
            vec!["mod-contributor".to_owned()],
            "main:localisation/english/a.yml",
            "suggestion-accept",
        ),
        (
            vec!["mod-contributor".to_owned()],
            "main:localisation/russian/a.yml",
            "comment-create",
        ),
        (
            vec!["mod-contributor".to_owned()],
            "main:localisation/russian/a.yml",
            "reservation-create",
        ),
        (
            vec!["mod-contributor".to_owned(), "translator".to_owned()],
            "main:localisation/russian/a.yml",
            "suggestion-accept",
        ),
        (
            vec!["mod-contributor".to_owned()],
            "localisation/english/../russian/a.yml",
            "reservation-create",
        ),
    ];
    let js_perm = oracle(
        "permissions",
        json!({
            "cases": perm_cases.iter().map(|(roles, doc, ctrl)| json!({
                "actor": { "roles": roles },
                "doc": doc,
                "control": ctrl,
            })).collect::<Vec<_>>()
        }),
    );
    for ((roles, doc, ctrl), j) in perm_cases.iter().zip(js_perm.as_array().unwrap()) {
        assert_eq!(is_mod_contributor_only(Some(roles)), j["modOnly"]);
        assert_eq!(is_english_document(doc), j["english"]);
        assert_eq!(can_edit_document(Some(roles), doc), j["canEdit"]);
        assert_eq!(can_decide_suggestions(Some(roles)), j["canDecide"]);
        assert_eq!(
            document_control_allowed(Some(roles), doc, ctrl),
            j["control"]
        );
    }

    let unicode = "А😀Б中";
    let byte_off = "А😀".len();
    let u16_idx = "А😀Б".encode_utf16().count();
    let js_text = oracle(
        "text_helpers",
        json!({
            "text": "a\r\nb\rc\n",
            "reference": "x\r\ny\r\n",
            "previous": "Привет 😀 мир",
            "next": "Привет 😁 мир",
            "unicode": unicode,
            "byteOffset": byte_off,
            "utf16Index": u16_idx,
        }),
    );
    assert_eq!(normalise_line_endings("a\r\nb\rc\n"), js_text["normalised"]);
    assert_eq!(
        preserve_line_endings("a\r\nb\rc\n", "x\r\ny\r\n", ""),
        js_text["preserved"]
    );
    assert_eq!(
        serde_json::to_value(compute_single_replace("Привет 😀 мир", "Привет 😁 мир")).unwrap(),
        js_text["singleReplace"]
    );
    assert_eq!(
        utf8_byte_offset_to_utf16_index(unicode, byte_off).unwrap(),
        js_text["utf16"]
    );
    assert_eq!(
        utf16_index_to_utf8_byte_offset(unicode, u16_idx).unwrap(),
        js_text["utf8"]
    );

    let client_msgs = vec![
        json!({ "type": "open", "path": "a.yml", "textBase64": "", "variants": "compact-v1" }),
        json!({ "type": "edit", "path": "a.yml", "positionByte": 1, "deleteBytes": 2, "insertBase64": "" }),
        json!({ "type": "close", "path": "a.yml", "extra": 1 }),
        json!({ "type": "personalFileSelectionSet", "path": "a.yml", "changeId": "key:A", "include": 1, "revision": "r1" }),
        json!({ "type": "personalFileSelectionSet", "path": "a.yml", "changeId": "key:A", "include": 2, "revision": "r1" }),
    ];
    let server_msgs = vec![
        json!({ "type": "tickets-changed", "revision": "r1" }),
        json!({ "type": "sync-flushed", "requestId": "req-1" }),
        json!({ "type": "unknown-msg" }),
        json!({
            "type": "personal-projection",
            "documentId": "main:localisation/russian/a.yml",
            "requestId": "req-1",
            "subjectAuthorId": "alice",
            "revision": "b".repeat(64),
            "baseRevision": "a".repeat(64),
            "sameAs": "git"
        }),
    ];
    let js_proto = oracle(
        "protocol",
        json!({ "client": client_msgs, "server": server_msgs }),
    );
    let rust_client_ok: Vec<bool> = client_msgs
        .iter()
        .map(|m| validate_client_message(m).is_ok())
        .collect();
    let rust_server_ok: Vec<bool> = server_msgs
        .iter()
        .map(|m| validate_server_message(m).is_ok())
        .collect();
    assert_eq!(json!(rust_client_ok), js_proto["clientOk"]);
    assert_eq!(json!(rust_server_ok), js_proto["serverOk"]);

    let catalog = UiCatalog::global();
    let sample_source = "Ошибка: {0}";
    let sample_diag = "Не удалось открыть файл: test.yml";
    let js_ui = oracle(
        "ui_language",
        json!({
            "language": "en",
            "preference": "auto",
            "culture": "ru-RU",
            "source": sample_source,
            "values": ["timeout"],
            "diagnostic": sample_diag,
        }),
    );
    assert_eq!(
        serde_json::to_value(resolve_ui_language(UiLanguagePreference::Auto, "ru-RU")).unwrap(),
        js_ui["resolved"]
    );
    assert_eq!(
        catalog.ui_text(UiLanguage::En, sample_source, &["timeout"]),
        js_ui["text"]
    );
    assert_eq!(
        catalog.ui_message(UiLanguage::En, sample_diag),
        js_ui["message"]
    );
}
