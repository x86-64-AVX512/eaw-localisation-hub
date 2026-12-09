use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use yrs::block::ClientID;
use yrs::branch::{Branch, BranchPtr};
use yrs::updates::{decoder::Decode, encoder::Encode};
use yrs::{
    Assoc, Doc, GetString, IndexedSequence, OffsetKind, Options, ReadTxn, StickyIndex, Text,
    TextRef, Transact, UndoManager, Update,
};

fn node(operation: &str, input: Value) -> Value {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut child = Command::new("node")
        .arg(root.join("tests/yjs.mjs"))
        .arg(operation)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Node.js is required for the Yjs interoperability tests");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "Node {operation}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("Node fixture returned JSON")
}

fn document(client: u64) -> (Doc, TextRef) {
    let mut options = Options::with_client_id(ClientID::new(client));
    options.offset_kind = OffsetKind::Utf16;
    let doc = Doc::with_options(options);
    let text = doc.get_or_insert_text("content");
    (doc, text)
}

fn bytes(value: &Value) -> Vec<u8> {
    serde_json::from_value(value.clone()).expect("wire bytes")
}

fn apply(doc: &Doc, update: &Value) {
    doc.transact_mut_with("remote")
        .apply_update(Update::decode_v1(&bytes(update)).unwrap())
        .unwrap();
}

fn assert_text(doc: &Doc, text: &TextRef, expected: &str) {
    let txn = doc.transact();
    assert_eq!(text.get_string(&txn), expected);
    assert_eq!(text.len(&txn) as usize, expected.encode_utf16().count());
}

#[test]
fn v1_updates_exchange_unicode_in_both_directions() {
    let seed = node("seed", Value::Null);
    let (doc, text) = document(21);
    apply(&doc, &seed["update"]);
    assert_text(&doc, &text, "А😀中éЯ");
    let before = doc.transact().state_vector();
    {
        let mut txn = doc.transact_mut();
        text.remove_range(&mut txn, 3, 1);
        text.insert(&mut txn, 3, "🚀Ж");
    }
    assert_text(&doc, &text, "А😀🚀ЖéЯ");
    let update = doc.transact().encode_state_as_update_v1(&before);

    let edited = node("edit", json!({"update": update}));
    assert_eq!(edited["before"], "А😀🚀ЖéЯ");
    assert_eq!(edited["text"], "😀漢🙂🚀ЖéЯ");
    apply(&doc, &edited["update"]);
    assert_text(&doc, &text, edited["text"].as_str().unwrap());

    let (doc, text) = document(21);
    apply(&doc, &seed["update"]);
    let before = doc.transact().state_vector();
    text.insert(&mut doc.transact_mut(), 2, "/");
    assert_text(&doc, &text, "А�/�中éЯ");
    let update = doc.transact().encode_state_as_update_v1(&before);
    let split = node("split", json!(update));
    assert_eq!(split["before"], "А�/�中éЯ");
    apply(&doc, &split["update"]);
    assert_text(&doc, &text, "А�/中éЯ");
}

fn decode_anchors(anchors: &Value) -> Vec<StickyIndex> {
    anchors
        .as_array()
        .unwrap()
        .iter()
        .map(|wire| StickyIndex::decode_v1(&bytes(wire)).unwrap())
        .collect()
}

fn encode_anchors(anchors: &[StickyIndex]) -> Vec<Vec<u8>> {
    anchors.iter().map(Encode::encode_v1).collect()
}

fn branch_ptr(text: &TextRef) -> BranchPtr {
    let branch: &Branch = text.as_ref();
    BranchPtr::from(branch)
}

fn offsets(doc: &Doc, expected_text: &TextRef, anchors: &[StickyIndex]) -> Vec<(u32, i8)> {
    let txn = doc.transact();
    let expected_branch = branch_ptr(expected_text);
    anchors
        .iter()
        .map(|anchor| {
            let offset = anchor
                .get_offset(&txn)
                .expect("resolved anchor for content");
            assert_eq!(
                offset.branch, expected_branch,
                "anchor must resolve to the target 'content' root, not another root type"
            );
            (offset.index, offset.assoc as i8)
        })
        .collect()
}

#[test]
fn relative_positions_round_trip_after_insertions_and_deletions() {
    let seed = node("seed", Value::Null);
    let (doc, text) = document(21);
    apply(&doc, &seed["update"]);
    let from_yjs = decode_anchors(&seed["anchors"]);
    let indices = [0, 2, 3, 5, 6];
    let mut from_yrs = Vec::new();
    {
        let txn = doc.transact();
        for index in indices {
            for assoc in [Assoc::Before, Assoc::After] {
                from_yrs.push(text.sticky_index(&txn, index, assoc).unwrap());
            }
        }
    }
    let initial: Vec<_> = indices
        .into_iter()
        .flat_map(|index| [(index, -1), (index, 0)])
        .collect();
    assert_eq!(offsets(&doc, &text, &from_yjs), initial);
    assert_eq!(offsets(&doc, &text, &from_yrs), initial);

    let before = doc.transact().state_vector();
    text.insert(&mut doc.transact_mut(), 3, "Ж🚀");
    let update = doc.transact().encode_state_as_update_v1(&before);
    let edited = node(
        "anchors",
        json!({
            "update": update,
            "yjsRoundTrip": encode_anchors(&from_yjs),
            "rustAnchors": encode_anchors(&from_yrs),
        }),
    );
    apply(&doc, &edited["update"]);
    assert_text(&doc, &text, "ЄА😀Ж🚀中Я終");
    let expected = [
        (0, -1),
        (1, 0),
        (3, -1),
        (3, 0),
        (4, -1),
        (7, 0),
        (8, -1),
        (8, 0),
        (9, -1),
        (10, 0),
    ];
    assert_eq!(edited["yjsOffsets"], json!(expected));
    assert_eq!(edited["rustOffsets"], json!(expected));
    assert_eq!(offsets(&doc, &text, &from_yjs), expected);
    assert_eq!(
        offsets(&doc, &text, &decode_anchors(&edited["rustRoundTrip"])),
        expected
    );
}

#[test]
fn branch_identity_distinguishes_roots_of_equal_length() {
    let (doc, content) = document(21);
    let other = doc.get_or_insert_text("other");
    {
        let mut txn = doc.transact_mut();
        content.insert(&mut txn, 0, "0123456");
        other.insert(&mut txn, 0, "abcdefg");
    }
    let (content_anchor, other_anchor) = {
        let txn = doc.transact();
        (
            content.sticky_index(&txn, 2, Assoc::Before).unwrap(),
            other.sticky_index(&txn, 2, Assoc::Before).unwrap(),
        )
    };
    let txn = doc.transact();
    let content_off = content_anchor.get_offset(&txn).unwrap();
    let other_off = other_anchor.get_offset(&txn).unwrap();
    assert_eq!(content_off.index, other_off.index);
    assert_eq!(content_off.branch, branch_ptr(&content));
    assert_eq!(other_off.branch, branch_ptr(&other));
    assert_ne!(content_off.branch, other_off.branch);

    let mut roots: Vec<&str> = txn.root_refs().map(|(name, _)| name).collect();
    roots.sort_unstable();
    assert_eq!(roots, ["content", "other"]);
}

#[test]
fn undo_tracks_local_edits_and_groups_only_within_500_ms() {
    let (doc, text) = document(21);
    let time = Arc::new(AtomicU64::new(1000));
    let clock = Arc::clone(&time);
    let mut undo = UndoManager::with_options(yrs::undo::Options {
        capture_timeout_millis: 500,
        tracked_origins: ["local".into()].into(),
        timestamp: Arc::new(move || clock.load(Ordering::Relaxed)),
        ..Default::default()
    });
    undo.expand_scope(&doc, &text);

    let yjs_updates = node("remote", Value::Null);
    apply(&doc, &yjs_updates[0]);
    for (timestamp, local, remote) in [
        (1000, "a", 0),
        (1200, "", 1),
        (1300, "b", 0),
        (1799, "", 2),
        (1800, "c", 0),
    ] {
        time.store(timestamp, Ordering::Relaxed);
        if remote > 0 {
            apply(&doc, &yjs_updates[remote]);
        } else {
            text.insert(&mut doc.transact_mut_with("local"), 0, local);
        }
    }
    let after_edits = text.get_string(&doc.transact());
    assert_eq!(undo.undo_stack().len(), 2);
    assert!(undo.undo_blocking());
    let undo_one = text.get_string(&doc.transact());
    assert!(undo.undo_blocking());
    let undo_two = text.get_string(&doc.transact());
    assert!(!undo.undo_blocking());
    assert!(undo.redo_blocking());
    let redo_one = text.get_string(&doc.transact());
    assert!(undo.redo_blocking());
    let redo_two = text.get_string(&doc.transact());
    assert!(!undo.redo_blocking());
    let trace = [after_edits, undo_one, undo_two, redo_one, redo_two];
    assert_eq!(trace, ["cba^RS", "ba^RS", "^RS", "ba^RS", "cba^RS"]);

    let (remote, remote_text) = document(17);
    let mut updates = Vec::new();
    for piece in ["^", "R", "S"] {
        let before = remote.transact().state_vector();
        let mut txn = remote.transact_mut();
        let end = remote_text.len(&txn);
        remote_text.insert(&mut txn, end, piece);
        drop(txn);
        updates.push(remote.transact().encode_state_as_update_v1(&before));
    }
    assert_eq!(node("undo", json!(updates)), json!(trace));
}
