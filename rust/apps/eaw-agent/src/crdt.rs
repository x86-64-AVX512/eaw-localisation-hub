//! Preflight for EHSP's lib0 v1 updates to Y.Text("content").

use eaw_core::constants::MAX_MESSAGE_BYTES;
use yrs::block::{
    BLOCK_GC_REF_NUMBER, BLOCK_ITEM_ANY_REF_NUMBER, BLOCK_ITEM_DELETED_REF_NUMBER,
    BLOCK_ITEM_EMBED_REF_NUMBER, BLOCK_ITEM_FORMAT_REF_NUMBER, BLOCK_ITEM_STRING_REF_NUMBER,
    BLOCK_SKIP_REF_NUMBER, HAS_ORIGIN, HAS_PARENT_SUB, HAS_RIGHT_ORIGIN,
};
use yrs::encoding::read::{Cursor, Error, Read};
use yrs::updates::decoder::Decode;
use yrs::{Doc, OffsetKind, Options, TextRef, Update};

const ROOT: &str = "content";
const MAX_STRUCTS: u32 = 250_000;
const MAX_ANY_ELEMENTS: u32 = 65_536;
const MAX_ANY_DEPTH: usize = 32;
const MAX_CLIENT_ID: u64 = (1 << 53) - 1;

pub fn text_document() -> (Doc, TextRef) {
    let doc = Doc::with_options(Options {
        offset_kind: OffsetKind::Utf16,
        ..Options::default()
    });
    let text = doc.get_or_insert_text(ROOT);
    (doc, text)
}

/// Check the wire representation before Yrs reserves memory or decodes content.
/// Only text items, formatting, embeds, GC/skip and delete records are accepted.
pub fn decode_text_update(bytes: &[u8]) -> Result<Update, Error> {
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(Error::UnexpectedValue);
    }
    let mut input = Cursor::new(bytes);
    let mut structs = MAX_STRUCTS;
    let mut any_elements = MAX_ANY_ELEMENTS;
    let clients = count(&mut input, &mut structs)?;
    for _ in 0..clients {
        let blocks = count(&mut input, &mut structs)?;
        client(&mut input)?;
        let mut clock: u32 = input.read_var()?;
        for _ in 0..blocks {
            let info = input.read_u8()?;
            let len = match info {
                BLOCK_GC_REF_NUMBER | BLOCK_SKIP_REF_NUMBER => {
                    let len = input.read_var()?;
                    if len == 0 {
                        return Err(Error::UnexpectedValue);
                    }
                    len
                }
                _ => text_item(&mut input, info, &mut any_elements)?,
            };
            clock = clock.checked_add(len).ok_or(Error::UnexpectedValue)?;
        }
    }
    let clients = count(&mut input, &mut structs)?;
    for _ in 0..clients {
        client(&mut input)?;
        let ranges = count(&mut input, &mut structs)?;
        let mut end = 0;
        for _ in 0..ranges {
            let start: u32 = input.read_var()?;
            let len: u32 = input.read_var()?;
            if start < end || len == 0 {
                return Err(Error::UnexpectedValue);
            }
            end = start.checked_add(len).ok_or(Error::UnexpectedValue)?;
        }
    }
    if input.next != bytes.len() {
        return Err(Error::UnexpectedValue);
    }
    Update::decode_v1(bytes)
}

fn count(input: &mut Cursor<'_>, budget: &mut u32) -> Result<u32, Error> {
    let count = input.read_var()?;
    *budget = budget.checked_sub(count).ok_or(Error::UnexpectedValue)?;
    Ok(count)
}

fn client(input: &mut Cursor<'_>) -> Result<(), Error> {
    if input.read_var::<u64>()? > MAX_CLIENT_ID {
        return Err(Error::UnexpectedValue);
    }
    Ok(())
}

fn item_id(input: &mut Cursor<'_>) -> Result<(), Error> {
    client(input)?;
    input.read_var::<u32>()?;
    Ok(())
}

fn text_item(input: &mut Cursor<'_>, info: u8, any_elements: &mut u32) -> Result<u32, Error> {
    let origins = info & (HAS_ORIGIN | HAS_RIGHT_ORIGIN);
    if info & HAS_ORIGIN != 0 {
        item_id(input)?;
    }
    if info & HAS_RIGHT_ORIGIN != 0 {
        item_id(input)?;
    }
    if info & HAS_PARENT_SUB != 0
        || (origins == 0 && (input.read_var::<u32>()? != 1 || input.read_string()? != ROOT))
    {
        return Err(Error::UnexpectedValue);
    }
    Ok(match info & 0x0f {
        BLOCK_ITEM_DELETED_REF_NUMBER => input.read_var()?,
        BLOCK_ITEM_STRING_REF_NUMBER => input.read_string()?.encode_utf16().count() as u32,
        BLOCK_ITEM_EMBED_REF_NUMBER | BLOCK_ITEM_FORMAT_REF_NUMBER => {
            if info & 0x0f == BLOCK_ITEM_FORMAT_REF_NUMBER {
                input.read_string()?;
            }
            // Legacy v1 embeds use JSON. Parse with serde_json's depth limit.
            serde_json::from_str::<serde_json::Value>(input.read_string()?)?;
            1
        }
        BLOCK_ITEM_ANY_REF_NUMBER => {
            let len: u32 = input.read_var()?;
            if len > *any_elements {
                return Err(Error::UnexpectedValue);
            }
            for _ in 0..len {
                scan_any(input, any_elements, 0)?;
            }
            // ContentAny items belong to shared containers, not Y.Text.
            return Err(Error::UnexpectedValue);
        }
        _ => return Err(Error::UnexpectedValue),
    })
}

fn scan_any(input: &mut Cursor<'_>, budget: &mut u32, depth: usize) -> Result<(), Error> {
    if depth >= MAX_ANY_DEPTH {
        return Err(Error::UnexpectedValue);
    }
    *budget = budget.checked_sub(1).ok_or(Error::UnexpectedValue)?;
    match input.read_u8()? {
        120 | 121 | 126 | 127 => {}
        125 => {
            input.read_var::<i64>()?;
        }
        124 => {
            input.read_exact(4)?;
        }
        122 | 123 => {
            input.read_exact(8)?;
        }
        119 => {
            input.read_string()?;
        }
        tag @ (117 | 118) => {
            let len: u32 = input.read_var()?;
            if len > *budget {
                return Err(Error::UnexpectedValue);
            }
            for _ in 0..len {
                if tag == 118 {
                    input.read_string()?;
                }
                scan_any(input, budget, depth + 1)?;
            }
        }
        116 => {
            input.read_buf()?;
        }
        _ => return Err(Error::UnexpectedValue),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use yrs::{GetString, ReadTxn, StateVector, Text, Transact};

    #[test]
    fn text_update_round_trips_utf16_positions() {
        let (source, text) = text_document();
        let mut txn = source.transact_mut();
        text.insert(&mut txn, 0, "А😀Б");
        text.insert(&mut txn, 3, "!");
        let bytes = txn.encode_state_as_update_v1(&StateVector::default());
        let (target, copy) = text_document();
        target
            .transact_mut()
            .apply_update(decode_text_update(&bytes).unwrap())
            .unwrap();
        assert_eq!(copy.get_string(&target.transact()), "А😀!Б");
    }

    #[test]
    fn rejects_other_roots() {
        let doc = Doc::new();
        let text = doc.get_or_insert_text("other");
        let mut txn = doc.transact_mut();
        text.insert(&mut txn, 0, "text");
        assert!(
            decode_text_update(&txn.encode_state_as_update_v1(&StateVector::default())).is_err()
        );
    }

    #[test]
    fn preflight_accepts_a_yjs_13_6_27_fixture() {
        // Generated by the existing yrs-compat Yjs seed operation.
        let wire = b"\x01\x01\x11\x00\x04\x01\x07content\x0d\xd0\x90\xf0\x9f\x98\x80\xe4\xb8\xad\xc3\xa9\xd0\xaf\0";
        let (doc, text) = text_document();
        doc.transact_mut()
            .apply_update(decode_text_update(wire).unwrap())
            .unwrap();
        assert_eq!(text.get_string(&doc.transact()), "А😀中éЯ");
    }

    #[test]
    fn any_budget_bounds_both_nesting_and_element_counts() {
        let depth = [117, 1].repeat(MAX_ANY_DEPTH);
        let mut budget = MAX_ANY_ELEMENTS;
        assert!(scan_any(&mut Cursor::new(&depth), &mut budget, 0).is_err());
        assert!(scan_any(&mut Cursor::new(&[117, 3, 126, 126, 126]), &mut 3, 0).is_err());
        assert!(scan_any(&mut Cursor::new(&[118, 1, 1, b'k', 126]), &mut 2, 0).is_ok());
    }
}
