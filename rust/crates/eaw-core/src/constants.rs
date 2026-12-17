//! Shared version, protocol, and resource budget constants.

pub const DISPLAY_VERSION: &str = "0.8.9-beta.7-rs";
pub const SEMVER_VERSION: &str = "0.8.9-beta.7-rs";
pub const PROTOCOL_VERSION: u32 = 21;
pub const PROTOCOL_NAME: &str = "EaW Hub Sync Protocol";
pub const PROTOCOL_ABBREVIATION: &str = "EHSP";

// Transport and CRDT budgets are intentionally separate. A full localisation
// seed is larger than an ordinary edit, while the in-memory Yjs state must stay
// comfortably below the 384 MiB container limit even when several rooms exist.
pub const MAX_MESSAGE_BYTES: usize = 12 * 1024 * 1024;
/// Total UTF-8 JSON body, including source text and preview file metadata.
pub const MAX_KEY_REPLACEMENT_REQUEST_BYTES: usize = 1024 * 1024;
pub const MAX_CRDT_UPDATE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_ROOM_STATE_BYTES: usize = 12 * 1024 * 1024;
pub const MAX_TOTAL_ROOM_STATE_BYTES: usize = 48 * 1024 * 1024;
pub const MAX_SOCKET_BUFFERED_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_LOADED_ROOMS: usize = 64;
pub const MAX_PERSISTED_ROOMS: usize = 2048;
pub const MAX_PERSISTED_DOCUMENT_BYTES: usize = 512 * 1024 * 1024;
pub const MAX_CLIENTS_PER_ROOM: usize = 64;
pub const MAX_PRESENCES_PER_CONNECTION: usize = 8;
pub const MAX_CONNECTIONS_PER_USER: usize = 32;
pub const MAX_CONNECTIONS_TOTAL: usize = 256;
pub const ROOM_IDLE_MILLISECONDS: u64 = 60 * 1000;
pub const PRESENCE_HEARTBEAT_MILLISECONDS: u64 = 10 * 1000;
pub const PRESENCE_TTL_MILLISECONDS: u64 = 45 * 1000;
pub const PRESENCE_SWEEP_MILLISECONDS: u64 = 5 * 1000;

/// Matches a clean relative localisation path under `localisation/{russian,english,replace}/.../*.yml`
/// (ASCII case-insensitive), rejecting path traversal (`.`, `..`), empty segments, and backslashes.
///
/// NOTE: This is a syntactic classification predicate only. Any filesystem read/write
/// MUST additionally open the handle and verify canonical containment + file identity
/// inside the repository root (closing junction/symlink races).
pub fn is_tracked_relative_path(relative: &str) -> bool {
    if relative.contains(['\r', '\n', '\\']) {
        return false;
    }
    if relative
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return false;
    }
    let lower = relative.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("localisation/") else {
        return false;
    };
    let Some(after_scope) = rest
        .strip_prefix("russian/")
        .or_else(|| rest.strip_prefix("english/"))
        .or_else(|| rest.strip_prefix("replace/"))
    else {
        return false;
    };
    after_scope.ends_with(".yml")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracked_path_matching() {
        assert!(is_tracked_relative_path(
            "localisation/russian/foo_l_russian.yml"
        ));
        assert!(is_tracked_relative_path(
            "Localisation/English/nested/bar_l_english.YML"
        ));
        assert!(is_tracked_relative_path("localisation/replace/a.yml"));
        assert!(!is_tracked_relative_path("localisation/german/a.yml"));
        assert!(!is_tracked_relative_path("localisation/russian/a.yaml"));
        assert!(!is_tracked_relative_path("localisation/russian/a.yml\n"));
        assert!(!is_tracked_relative_path("other/russian/a.yml"));
        assert!(!is_tracked_relative_path(
            "localisation/english/../../outside.yml"
        ));
        assert!(!is_tracked_relative_path("localisation/english/./a.yml"));
        assert!(!is_tracked_relative_path("localisation/english//a.yml"));
        assert!(!is_tracked_relative_path("localisation\\english\\a.yml"));
    }
}
