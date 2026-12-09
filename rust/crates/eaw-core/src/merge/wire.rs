//! Bounded UTF-8 / gzip wire patch codec for EHSP 21 disk-merge messages (`merge-wire.mts`).

use std::fmt;
use std::io::{Read, Write};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use flate2::Compression;
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use serde::{Deserialize, Deserializer, Serialize, de};

use crate::constants::MAX_ROOM_STATE_BYTES;
use crate::text::{apply_utf8_byte_edit, compute_single_replace};

const MAX_PATCH_BASE64_BYTES: usize = 16 * 1024 * 1024;
const MAX_PATCH_OFFSET: u64 = 0x7fff_ffff;
const COMPRESS_THRESHOLD_BYTES: usize = 1024;

fn deserialize_bounded_patch_int<'de, D>(deserializer: D) -> Result<usize, D::Error>
where
    D: Deserializer<'de>,
{
    struct Visitor;
    impl de::Visitor<'_> for Visitor {
        type Value = usize;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "a non-negative integer <= {MAX_PATCH_OFFSET}")
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<usize, E> {
            if v <= MAX_PATCH_OFFSET {
                usize::try_from(v).map_err(|_| E::custom("integer out of range"))
            } else {
                Err(E::custom("integer exceeds patch offset limit"))
            }
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<usize, E> {
            if v >= 0 {
                self.visit_u64(v as u64)
            } else {
                Err(E::custom("integer must not be negative"))
            }
        }

        fn visit_f64<E: de::Error>(self, v: f64) -> Result<usize, E> {
            if v.is_finite() && v >= 0.0 && v.fract() == 0.0 && v <= MAX_PATCH_OFFSET as f64 {
                self.visit_u64(v as u64)
            } else {
                Err(E::custom("expected a non-negative integer"))
            }
        }
    }
    deserializer.deserialize_any(Visitor)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PatchEncoding {
    Utf8,
    Gzip,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeTextPatch {
    #[serde(deserialize_with = "deserialize_bounded_patch_int")]
    pub position_byte: usize,
    #[serde(deserialize_with = "deserialize_bounded_patch_int")]
    pub delete_bytes: usize,
    pub insert_base64: String,
    pub encoding: PatchEncoding,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeWireError {
    MergeLimit(String),
    InvalidPatch(String),
}

impl MergeWireError {
    pub fn code(&self) -> Option<&'static str> {
        match self {
            Self::MergeLimit(_) => Some("EAW_MERGE_LIMIT"),
            Self::InvalidPatch(_) => None,
        }
    }
}

impl fmt::Display for MergeWireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MergeLimit(msg) | Self::InvalidPatch(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for MergeWireError {}

pub fn encode_merge_text(reference: &str, text: &str) -> Result<MergeTextPatch, MergeWireError> {
    if text.len() > MAX_ROOM_STATE_BYTES {
        return Err(MergeWireError::MergeLimit(
            "Текст файла превышает лимит документа для проверки слияния.".into(),
        ));
    }
    let edit = compute_single_replace(reference, text);
    let insert_bytes = edit
        .as_ref()
        .map(|e| e.insert_text.as_bytes())
        .unwrap_or(&[]);

    let (payload, encoding) = if insert_bytes.len() > COMPRESS_THRESHOLD_BYTES {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(insert_bytes)
            .and_then(|()| encoder.finish())
            .map_err(|_| MergeWireError::InvalidPatch("Failed to gzip merge patch".into()))
            .map(|compressed| {
                if compressed.len() < insert_bytes.len() {
                    (compressed, PatchEncoding::Gzip)
                } else {
                    (insert_bytes.to_vec(), PatchEncoding::Utf8)
                }
            })?
    } else {
        (insert_bytes.to_vec(), PatchEncoding::Utf8)
    };

    Ok(MergeTextPatch {
        position_byte: edit.as_ref().map_or(0, |e| e.position_byte),
        delete_bytes: edit.as_ref().map_or(0, |e| e.delete_bytes),
        insert_base64: STANDARD.encode(payload),
        encoding,
    })
}

pub fn decode_merge_text(
    reference: &str,
    patch: &MergeTextPatch,
) -> Result<String, MergeWireError> {
    if patch.insert_base64.len() > MAX_PATCH_BASE64_BYTES
        || !patch.insert_base64.len().is_multiple_of(4)
        || !patch
            .insert_base64
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    {
        return Err(MergeWireError::InvalidPatch(
            "Invalid merge patch fields".into(),
        ));
    }
    let packed = STANDARD
        .decode(&patch.insert_base64)
        .map_err(|_| MergeWireError::InvalidPatch("Invalid merge patch base64".into()))?;
    if STANDARD.encode(&packed) != patch.insert_base64 {
        return Err(MergeWireError::InvalidPatch(
            "Invalid merge patch base64".into(),
        ));
    }

    let bytes = match patch.encoding {
        PatchEncoding::Utf8 => packed,
        PatchEncoding::Gzip => {
            let mut decoder = MultiGzDecoder::new(packed.as_slice());
            let mut limited = (&mut decoder).take((MAX_ROOM_STATE_BYTES + 1) as u64);
            let mut out = Vec::new();
            limited
                .read_to_end(&mut out)
                .map_err(|_| MergeWireError::InvalidPatch("Invalid gzip merge patch".into()))?;
            if out.len() > MAX_ROOM_STATE_BYTES {
                return Err(MergeWireError::MergeLimit(
                    "Merge insertion exceeds document limit".into(),
                ));
            }
            out
        }
    };

    if bytes.len() > MAX_ROOM_STATE_BYTES {
        return Err(MergeWireError::MergeLimit(
            "Merge insertion exceeds document limit".into(),
        ));
    }
    let inserted = String::from_utf8(bytes)
        .map_err(|_| MergeWireError::InvalidPatch("Invalid UTF-8 in merge patch".into()))?;
    let result = apply_utf8_byte_edit(
        reference,
        patch.position_byte,
        patch.delete_bytes,
        &inserted,
    )
    .map_err(|e| MergeWireError::InvalidPatch(e.to_string()))?;
    if result.len() > MAX_ROOM_STATE_BYTES {
        return Err(MergeWireError::MergeLimit(
            "Merge text exceeds document limit".into(),
        ));
    }
    Ok(result)
}
