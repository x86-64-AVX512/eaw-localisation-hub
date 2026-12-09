//! Revision and conflict hashing (`merge-state.mts`).

use sha2::{Digest, Sha256};

/// Hashes length-prefixed UTF-8 texts: `<byte_len>:<text>...` as lowercase hex SHA-256.
pub fn merge_state_revision(texts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for text in texts {
        hash.update(format!("{}:", text.len()).as_bytes());
        hash.update(text.as_bytes());
    }
    hex::encode(hash.finalize())
}

pub fn merge_conflict_id(revision: &str, key: &str) -> String {
    merge_state_revision(&[revision, key])
}
