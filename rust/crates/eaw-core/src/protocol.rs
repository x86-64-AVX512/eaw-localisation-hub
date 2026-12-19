//! EHSP 21 client (Review -> Agent) and server (Server -> Agent) message
//! schema validation (`protocol-schema.mts`).

use serde_json::{Map, Value};

const MAX_SAFE_INTEGER: u64 = (1u64 << 53) - 1;
const MAX_POS_INT: u64 = 0x7fff_ffff;
const PATH_MAX: usize = 32 * 1024;
const ID_MAX: usize = 256;
const BASE64_MAX: usize = 12 * 1024 * 1024;
const LOCAL_REVIEW_UPDATE_BASE64_MAX: usize = 16 * 1024 * 1024;
// Local `open.textBase64` must fit a full 16 MiB tracked localisation file encoded as Base64 (~21.33 MiB).
const LOCAL_OPEN_BASE64_MAX: usize = 22 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
enum FieldSpec {
    Str { max_bytes: usize, required: bool },
    Int { max: u64, required: bool },
}

const fn text(max_bytes: usize) -> FieldSpec {
    FieldSpec::Str {
        max_bytes,
        required: true,
    }
}

const fn opt_text(max_bytes: usize) -> FieldSpec {
    FieldSpec::Str {
        max_bytes,
        required: false,
    }
}

const fn int(max: u64) -> FieldSpec {
    FieldSpec::Int {
        max,
        required: true,
    }
}

const fn opt_int(max: u64) -> FieldSpec {
    FieldSpec::Int {
        max,
        required: false,
    }
}

pub const CLIENT_MESSAGE_TYPES: &[&str] = &[
    "open",
    "activate",
    "deactivate",
    "close",
    "edit",
    "snapshot",
    "reviewUpdate",
    "cursor",
    "undo",
    "redo",
    "reservationCreate",
    "reservationDeleteAt",
    "reservationUpdate",
    "reservationDelete",
    "commentCreate",
    "commentReply",
    "discussionMessageUpdate",
    "discussionMessageDelete",
    "commentStatus",
    "commentDelete",
    "suggestionCreate",
    "suggestionUpdate",
    "suggestionReply",
    "suggestionAccept",
    "suggestionRevert",
    "suggestionReject",
    "suggestionDelete",
    "avatarSet",
    "avatarDelete",
    "recoveryIssue",
    "recoveryConfirm",
    "recoveryDiscard",
    "externalConflictResolve",
    "historyRequest",
    "historyRestore",
    "personalFileMaterialize",
    "personalFileSelectionSet",
    "personalConflictResolve",
    "documentVariantRequest",
    "documentVariantsRequest",
];

fn client_schema(msg_type: &str) -> Option<&'static [(&'static str, FieldSpec)]> {
    match msg_type {
        "open" => Some(
            const {
                &[
                    ("path", text(PATH_MAX)),
                    ("textBase64", text(LOCAL_OPEN_BASE64_MAX)),
                    ("ticketId", opt_text(64)),
                    ("crdt", opt_text(32)),
                    ("variants", opt_text(32)),
                ]
            },
        ),
        "activate" => Some(
            const {
                &[
                    ("path", text(PATH_MAX)),
                    ("positionByte", int(MAX_POS_INT)),
                    ("anchorByte", int(MAX_POS_INT)),
                ]
            },
        ),
        "deactivate" | "close" | "undo" | "redo" | "avatarDelete" | "documentVariantsRequest" => {
            Some(const { &[("path", text(PATH_MAX))] })
        }
        "edit" => Some(
            const {
                &[
                    ("path", text(PATH_MAX)),
                    ("positionByte", int(MAX_POS_INT)),
                    ("deleteBytes", int(MAX_POS_INT)),
                    ("insertBase64", text(BASE64_MAX)),
                ]
            },
        ),
        "snapshot" => Some(const { &[("path", text(PATH_MAX)), ("textBase64", text(BASE64_MAX))] }),
        "reviewUpdate" => Some(
            const {
                &[
                    ("path", text(PATH_MAX)),
                    ("documentId", text(1024)),
                    ("updateBase64", text(LOCAL_REVIEW_UPDATE_BASE64_MAX)),
                ]
            },
        ),
        "cursor" => Some(
            const {
                &[
                    ("path", text(PATH_MAX)),
                    ("positionByte", int(MAX_POS_INT)),
                    ("anchorByte", int(MAX_POS_INT)),
                ]
            },
        ),
        "reservationCreate" => Some(
            const {
                &[
                    ("path", text(PATH_MAX)),
                    ("startByte", int(MAX_POS_INT)),
                    ("endByte", int(MAX_POS_INT)),
                    ("assigneeId", opt_text(256)),
                    ("assignee", opt_text(256)),
                    ("assigneeColor", opt_text(32)),
                    ("comment", opt_text(2048)),
                ]
            },
        ),
        "reservationDeleteAt" => {
            Some(const { &[("path", text(PATH_MAX)), ("positionByte", int(MAX_POS_INT))] })
        }
        "reservationUpdate" => Some(
            const {
                &[
                    ("path", text(PATH_MAX)),
                    ("id", text(ID_MAX)),
                    ("requestId", text(ID_MAX)),
                    ("expectedRevision", int(MAX_SAFE_INTEGER)),
                    ("startByte", opt_int(MAX_POS_INT)),
                    ("endByte", opt_int(MAX_POS_INT)),
                    ("assigneeId", opt_text(256)),
                    ("assignee", opt_text(256)),
                    ("assigneeColor", opt_text(32)),
                    ("comment", opt_text(2048)),
                ]
            },
        ),
        "reservationDelete" | "commentDelete" | "suggestionAccept" | "suggestionRevert"
        | "suggestionReject" | "suggestionDelete" | "historyRequest" => {
            Some(const { &[("path", text(PATH_MAX)), ("id", text(ID_MAX))] })
        }
        "commentCreate" => Some(
            const {
                &[
                    ("path", text(PATH_MAX)),
                    ("startByte", int(MAX_POS_INT)),
                    ("endByte", int(MAX_POS_INT)),
                    ("bodyBase64", text(BASE64_MAX)),
                    ("id", opt_text(128)),
                    ("messageId", opt_text(128)),
                    ("requestId", opt_text(128)),
                ]
            },
        ),
        "commentReply" | "suggestionReply" => Some(
            const {
                &[
                    ("path", text(PATH_MAX)),
                    ("id", text(ID_MAX)),
                    ("bodyBase64", text(BASE64_MAX)),
                    ("messageId", opt_text(128)),
                    ("requestId", opt_text(128)),
                ]
            },
        ),
        "discussionMessageUpdate" => Some(
            const {
                &[
                    ("path", text(PATH_MAX)),
                    ("id", text(ID_MAX)),
                    ("messageId", text(128)),
                    ("requestId", text(128)),
                    ("target", text(16)),
                    ("expectedRevision", int(MAX_SAFE_INTEGER)),
                    ("bodyBase64", text(4096)),
                ]
            },
        ),
        "discussionMessageDelete" => Some(
            const {
                &[
                    ("path", text(PATH_MAX)),
                    ("id", text(ID_MAX)),
                    ("messageId", text(128)),
                    ("requestId", text(128)),
                    ("target", text(16)),
                    ("expectedRevision", int(MAX_SAFE_INTEGER)),
                ]
            },
        ),
        "commentStatus" => Some(
            const {
                &[
                    ("path", text(PATH_MAX)),
                    ("id", text(ID_MAX)),
                    ("status", text(32)),
                ]
            },
        ),
        "suggestionCreate" => Some(
            const {
                &[
                    ("path", text(PATH_MAX)),
                    ("startByte", int(MAX_POS_INT)),
                    ("endByte", int(MAX_POS_INT)),
                    ("replacementBase64", text(BASE64_MAX)),
                    ("suggestionId", opt_text(256)),
                    ("traceJson", opt_text(64 * 1024)),
                ]
            },
        ),
        "suggestionUpdate" => Some(
            const {
                &[
                    ("path", text(PATH_MAX)),
                    ("startByte", int(MAX_POS_INT)),
                    ("endByte", int(MAX_POS_INT)),
                    ("replacementBase64", text(BASE64_MAX)),
                    ("suggestionId", text(ID_MAX)),
                    ("traceJson", opt_text(64 * 1024)),
                ]
            },
        ),
        "avatarSet" => {
            Some(const { &[("path", text(PATH_MAX)), ("avatarBase64", text(24 * 1024))] })
        }
        "recoveryIssue" | "recoveryDiscard" => Some(&[]),
        "recoveryConfirm" => Some(const { &[("recoveryCode", text(256))] }),
        "externalConflictResolve" => Some(
            const {
                &[
                    ("path", text(PATH_MAX)),
                    ("key", text(4096)),
                    ("choice", text(32)),
                    ("source", opt_text(32)),
                    ("conflictId", text(ID_MAX)),
                ]
            },
        ),
        "historyRestore" => Some(
            const {
                &[
                    ("path", text(PATH_MAX)),
                    ("id", text(ID_MAX)),
                    ("headId", text(ID_MAX)),
                ]
            },
        ),
        "personalFileMaterialize" => {
            Some(const { &[("path", text(PATH_MAX)), ("mode", text(32))] })
        }
        "personalFileSelectionSet" => Some(
            const {
                &[
                    ("path", text(PATH_MAX)),
                    ("changeId", text(4096)),
                    ("include", int(1)),
                    ("revision", text(ID_MAX)),
                ]
            },
        ),
        "personalConflictResolve" => Some(
            const {
                &[
                    ("path", text(PATH_MAX)),
                    ("key", text(4096)),
                    ("choice", text(32)),
                    ("conflictId", text(ID_MAX)),
                ]
            },
        ),
        "documentVariantRequest" => Some(
            const {
                &[
                    ("path", text(PATH_MAX)),
                    ("authorId", text(ID_MAX)),
                    ("variantEpoch", opt_text(64)),
                ]
            },
        ),
        _ => None,
    }
}

pub fn json_safe_nonneg_int(value: &Value) -> Option<u64> {
    let num = value.as_number()?;
    if let Some(u) = num.as_u64() {
        return (u <= MAX_SAFE_INTEGER).then_some(u);
    }
    if let Some(f) = num.as_f64()
        && f.is_finite()
        && f >= 0.0
        && f.fract() == 0.0
        && f <= MAX_SAFE_INTEGER as f64
    {
        return Some(f as u64);
    }
    None
}

fn validate_field(obj: &Map<String, Value>, name: &str, spec: FieldSpec) -> Result<(), String> {
    let Some(value) = obj.get(name) else {
        let required = match spec {
            FieldSpec::Str { required, .. } | FieldSpec::Int { required, .. } => required,
        };
        if required {
            return Err(format!("Protocol field '{name}' is required"));
        }
        return Ok(());
    };
    match spec {
        FieldSpec::Str { max_bytes, .. } => {
            let Some(s) = value.as_str() else {
                return Err(format!("Protocol field '{name}' must be a string"));
            };
            if s.len() > max_bytes {
                return Err(format!("Protocol field '{name}' exceeds its byte limit"));
            }
            Ok(())
        }
        FieldSpec::Int { max, .. } => {
            let Some(n) = json_safe_nonneg_int(value) else {
                return Err(format!(
                    "Protocol field '{name}' must be an integer in the accepted range"
                ));
            };
            if n > max {
                return Err(format!(
                    "Protocol field '{name}' must be an integer in the accepted range"
                ));
            }
            Ok(())
        }
    }
}

pub fn validate_client_message(message: &Value) -> Result<(), String> {
    let Some(obj) = message.as_object() else {
        return Err("Review client message must be a JSON object".into());
    };
    let Some(msg_type) = obj.get("type").and_then(Value::as_str) else {
        return Err("Protocol field 'type' must be a short non-empty string".into());
    };
    if msg_type.is_empty() || msg_type.len() > 64 {
        return Err("Protocol field 'type' must be a short non-empty string".into());
    }
    let Some(schema) = client_schema(msg_type) else {
        return Err(format!("Unknown client message type: {msg_type}"));
    };
    let allow_anchors = msg_type != "edit"
        && schema
            .iter()
            .any(|(k, _)| matches!(*k, "startByte" | "endByte" | "positionByte" | "anchorByte"));

    for key in obj.keys() {
        if key == "type" {
            continue;
        }
        if allow_anchors && key == "reviewAnchors" {
            continue;
        }
        if !schema.iter().any(|(name, _)| *name == key.as_str()) {
            return Err(format!("Unknown protocol field: {key}"));
        }
    }

    for &(name, spec) in schema {
        validate_field(obj, name, spec)?;
    }
    if allow_anchors {
        validate_field(obj, "reviewAnchors", opt_text(64 * 1024))?;
    }
    Ok(())
}

fn server_record<'a>(value: &'a Value, label: &str) -> Result<&'a Map<String, Value>, String> {
    value
        .as_object()
        .ok_or_else(|| format!("{label} must be an object"))
}

fn server_string<'a>(
    value: Option<&'a Value>,
    label: &str,
    max_bytes: usize,
    optional: bool,
) -> Result<&'a str, String> {
    match value {
        None | Some(Value::Null) if optional => Ok(""),
        Some(Value::String(s)) if s.len() <= max_bytes => Ok(s.as_str()),
        _ => Err(format!("{label} must be a bounded string")),
    }
}

fn server_default_string<'a>(
    obj: &'a Map<String, Value>,
    field: &str,
    label: &str,
    max_bytes: usize,
) -> Result<&'a str, String> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(""),
        Some(Value::String(s)) if s.len() <= max_bytes => Ok(s.as_str()),
        _ => Err(format!("{label} must be a bounded string")),
    }
}

fn server_integer(value: Option<&Value>, label: &str, max: u64) -> Result<u64, String> {
    let Some(v) = value else {
        return Err(format!("{label} must be a bounded integer"));
    };
    let Some(n) = json_safe_nonneg_int(v) else {
        return Err(format!("{label} must be a bounded integer"));
    };
    if n > max {
        return Err(format!("{label} must be a bounded integer"));
    }
    Ok(n)
}

fn server_array<'a>(
    value: Option<&'a Value>,
    label: &str,
    max_items: usize,
) -> Result<&'a [Value], String> {
    let Some(arr) = value.and_then(Value::as_array) else {
        return Err(format!("{label} must be a bounded array"));
    };
    if arr.len() > max_items {
        return Err(format!("{label} must be a bounded array"));
    }
    Ok(arr.as_slice())
}

fn server_default_array<'a>(
    obj: &'a Map<String, Value>,
    field: &str,
    label: &str,
    max_items: usize,
) -> Result<&'a [Value], String> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(&[]),
        other => server_array(other, label, max_items),
    }
}

fn is_lower_hex_64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn validate_directory_user(value: &Value) -> Result<(), String> {
    let user = server_record(value, "Directory user")?;
    server_string(user.get("id"), "Directory user id", 256, false)?;
    server_string(
        user.get("displayName"),
        "Directory display name",
        256,
        false,
    )?;
    server_string(user.get("color"), "Directory color", 32, false)?;
    server_default_string(user, "avatarBase64", "Directory avatar", 24 * 1024)?;
    if let Some(roles) = user.get("roles") {
        for role in server_array(Some(roles), "Directory roles", 8)? {
            server_string(Some(role), "Directory role", 64, false)?;
        }
    }
    Ok(())
}

fn validate_identity(value: &Value) -> Result<(), String> {
    let identity = server_record(value, "Identity")?;
    server_string(identity.get("id"), "Identity id", 256, false)?;
    server_string(
        identity.get("displayName"),
        "Identity display name",
        256,
        true,
    )?;
    server_default_string(identity, "avatarBase64", "Identity avatar", 24 * 1024)?;
    for role in server_default_array(identity, "roles", "Identity roles", 8)? {
        server_string(Some(role), "Identity role", 64, false)?;
    }
    Ok(())
}

fn validate_presence(value: &Value) -> Result<(), String> {
    let presence = server_record(value, "Presence")?;
    server_string(presence.get("clientId"), "Presence client id", 256, false)?;
    server_string(presence.get("user"), "Presence user", 256, false)?;
    server_string(presence.get("color"), "Presence color", 32, false)?;
    server_string(presence.get("caretRelative"), "Presence caret", 4096, false)?;
    server_string(
        presence.get("anchorRelative"),
        "Presence anchor",
        4096,
        false,
    )?;
    Ok(())
}

fn validate_reservation(value: &Value) -> Result<(), String> {
    let reservation = server_record(value, "Reservation")?;
    server_string(reservation.get("id"), "Reservation id", 256, false)?;
    if let Some(rev) = reservation.get("revision") {
        server_integer(Some(rev), "Reservation revision", MAX_SAFE_INTEGER)?;
    }
    server_string(
        reservation.get("assignee"),
        "Reservation assignee",
        256,
        false,
    )?;
    server_string(reservation.get("color"), "Reservation color", 32, false)?;
    server_string(
        reservation.get("startRelative"),
        "Reservation start",
        4096,
        false,
    )?;
    server_string(
        reservation.get("endRelative"),
        "Reservation end",
        4096,
        false,
    )?;
    for key in server_default_array(reservation, "initialKeys", "Reservation keys", 1000)? {
        server_string(Some(key), "Reservation key", 4096, false)?;
    }
    Ok(())
}

fn validate_discussion_message(value: &Value) -> Result<(), String> {
    let message = server_record(value, "Discussion message")?;
    server_string(message.get("author"), "Discussion author", 256, false)?;
    server_string(message.get("color"), "Discussion color", 32, false)?;
    server_string(message.get("body"), "Discussion body", 2048, false)?;
    if let Some(rev) = message.get("revision") {
        server_integer(Some(rev), "Discussion revision", MAX_SAFE_INTEGER)?;
    }
    if let Some(del) = message.get("deleted")
        && !del.is_boolean()
    {
        return Err("Invalid discussion deletion".into());
    }
    if let Some(mc) = message.get("mergeConflict")
        && !mc.is_boolean()
    {
        return Err("Invalid discussion conflict marker".into());
    }
    if let Some(edited) = message.get("editedAt") {
        server_string(Some(edited), "Discussion edit date", 64, false)?;
    }
    if let Some(base_val) = message.get("branchMergeBase") {
        let base = server_record(base_val, "Discussion merge base")?;
        for field in ["origin", "source", "target"] {
            let fp = server_string(base.get(field), "Discussion merge fingerprint", 64, false)?;
            if !is_lower_hex_64(fp) {
                return Err("Invalid discussion merge fingerprint".into());
            }
        }
    }
    server_default_string(message, "createdAt", "Discussion date", 64)?;
    Ok(())
}

fn validate_review_item(value: &Value, kind: &str) -> Result<(), String> {
    let item = server_record(value, kind)?;
    server_string(item.get("id"), &format!("{kind} id"), 256, false)?;
    server_string(item.get("author"), &format!("{kind} author"), 256, false)?;
    server_string(item.get("color"), &format!("{kind} color"), 32, false)?;
    server_string(item.get("status"), &format!("{kind} status"), 32, false)?;
    server_default_string(item, "createdAt", &format!("{kind} date"), 64)?;
    server_string(
        item.get("startRelative"),
        &format!("{kind} start"),
        4096,
        false,
    )?;
    server_string(item.get("endRelative"), &format!("{kind} end"), 4096, false)?;
    for msg in server_default_array(item, "messages", &format!("{kind} messages"), 100)? {
        validate_discussion_message(msg)?;
    }
    if let Some(deleted_ids) = item.get("deletedMessageIds") {
        for id in server_array(Some(deleted_ids), &format!("{kind} deletion history"), 4096)? {
            server_string(Some(id), "Deleted message id", 128, false)?;
        }
    }
    if let Some(flag) = item.get("deletionHistoryBlocked")
        && !flag.is_boolean()
    {
        return Err("Invalid discussion history flag".into());
    }
    if let Some(overflow_ids) = item.get("mergeOverflowIds") {
        for id in server_array(
            Some(overflow_ids),
            &format!("{kind} overflow history"),
            4096,
        )? {
            server_string(Some(id), "Overflow message id", 128, false)?;
        }
    }
    if let Some(flag) = item.get("mergeOverflowBlocked")
        && !flag.is_boolean()
    {
        return Err("Invalid discussion overflow flag".into());
    }
    if kind == "Suggestion" {
        server_string(
            item.get("originalText"),
            "Suggestion original text",
            16 * 1024,
            false,
        )?;
        server_string(
            item.get("replacementText"),
            "Suggestion replacement text",
            16 * 1024,
            false,
        )?;
        server_default_string(item, "traceJson", "Suggestion trace", 64 * 1024)?;
    }
    Ok(())
}

fn validate_history_entry(value: &Value) -> Result<(), String> {
    let entry = server_record(value, "History entry")?;
    server_string(entry.get("id"), "History id", 256, false)?;
    server_string(entry.get("author"), "History author", 256, false)?;
    server_string(entry.get("color"), "History color", 32, false)?;
    server_string(entry.get("reason"), "History reason", 32, false)?;
    server_string(entry.get("createdAt"), "History creation date", 64, false)?;
    server_string(entry.get("updatedAt"), "History update date", 64, false)?;
    if let Some(sugg_author) = entry.get("suggestionAuthor") {
        server_string(Some(sugg_author), "Suggestion author", 256, false)?;
        server_default_string(entry, "suggestionAuthorId", "Suggestion author id", 256)?;
        server_default_string(entry, "suggestionColor", "Suggestion author color", 32)?;
        server_default_string(entry, "suggestionId", "Suggestion id", 256)?;
    }
    Ok(())
}

pub fn validate_server_message(message: &Value) -> Result<(), String> {
    let obj = server_record(message, "Server message")?;
    let msg_type = server_string(obj.get("type"), "Server message type", 64, false)?;
    match msg_type {
        "tickets-changed" => {
            server_string(obj.get("revision"), "Ticket catalog revision", 64, false)?;
            Ok(())
        }
        "synced" => {
            if let Some(v) = obj.get("discussionUpdates")
                && !v.is_boolean()
            {
                return Err("Invalid discussion capability".into());
            }
            if let Some(v) = obj.get("reservationUpdates")
                && !v.is_boolean()
            {
                return Err("Reservation update capability must be boolean".into());
            }
            server_integer(obj.get("protocol"), "Server protocol version", 1000)
                .map_err(|_| "Server protocol version must be an integer".to_owned())?;
            server_string(obj.get("version"), "Server version", 64, false)?;
            server_string(obj.get("documentId"), "Server document id", 1024, false)?;
            if !obj.get("canSeed").is_some_and(Value::is_boolean) {
                return Err("Server canSeed must be boolean".into());
            }
            for item in server_array(obj.get("reservations"), "Server reservations", 500)? {
                validate_reservation(item)?;
            }
            for item in server_array(obj.get("commentThreads"), "Server comments", 500)? {
                validate_review_item(item, "Comment")?;
            }
            for item in server_array(obj.get("suggestions"), "Server suggestions", 500)? {
                validate_review_item(item, "Suggestion")?;
            }
            for item in server_default_array(obj, "history", "Server history", 100)? {
                validate_history_entry(item)?;
            }
            server_default_string(obj, "historyHeadId", "History head id", 256)?;
            for item in server_array(obj.get("presences"), "Server presences", 256)? {
                validate_presence(item)?;
            }
            for item in server_array(obj.get("directory"), "Server directory", 256)? {
                validate_directory_user(item)?;
            }
            match obj.get("identity") {
                Some(Value::Null) => {}
                Some(id) => validate_identity(id)?,
                None => return Err("Identity must be an object".into()),
            }
            if let Some(git_val) = obj.get("git")
                && !git_val.is_null()
            {
                let git = server_record(git_val, "Server Git state")?;
                server_string(git.get("status"), "Git status", 32, false)?;
                server_string(git.get("branch"), "Git branch", 256, false)?;
                server_default_string(git, "localHead", "Local Git head", 128)?;
                server_string(git.get("remoteHead"), "Remote Git head", 128, false)?;
                server_default_string(git, "localBlob", "Local Git blob", 128)?;
                server_default_string(git, "remoteBlob", "Remote Git blob", 128)?;
                server_default_string(git, "reason", "Git status reason", 64)?;
                for file in server_default_array(git, "changedFiles", "Changed Git files", 500)? {
                    server_string(Some(file), "Changed Git file", 1024, false)?;
                }
                server_integer(git.get("checkedAt"), "Git check date", MAX_SAFE_INTEGER)
                    .map_err(|_| "Git check date must be an integer".to_owned())?;
            }
            Ok(())
        }
        "git-status" => {
            server_string(obj.get("status"), "Git status", 32, false)?;
            server_string(obj.get("branch"), "Git branch", 256, false)?;
            server_default_string(obj, "localHead", "Local Git head", 128)?;
            server_string(obj.get("remoteHead"), "Remote Git head", 128, false)?;
            server_default_string(obj, "localBlob", "Local Git blob", 128)?;
            server_default_string(obj, "remoteBlob", "Remote Git blob", 128)?;
            server_default_string(obj, "reason", "Git status reason", 64)?;
            for file in server_default_array(obj, "changedFiles", "Changed Git files", 500)? {
                server_string(Some(file), "Changed Git file", 1024, false)?;
            }
            for val in server_default_array(obj, "conflicts", "Git conflicts", 1000)? {
                let c = server_record(val, "Git conflict")?;
                server_string(c.get("conflictId"), "Git conflict id", 256, false)?;
                server_string(c.get("key"), "Git conflict key", 512, false)?;
                server_string(c.get("label"), "Git conflict label", 1024, false)?;
                server_string(c.get("detail"), "Git conflict detail", 4096, false)?;
                server_default_string(c, "baseLine", "Git conflict base line", 64 * 1024)?;
                server_default_string(
                    c,
                    "collaborativeLine",
                    "Git conflict collaborative line",
                    64 * 1024,
                )?;
                server_default_string(c, "externalLine", "Git conflict external line", 64 * 1024)?;
            }
            server_default_string(obj, "message", "Git status message", 4096)?;
            Ok(())
        }
        "disk-merge-result" => {
            server_string(obj.get("requestId"), "Disk merge request id", 128, false)?;
            server_string(obj.get("sharedHash"), "Disk merge shared hash", 64, false)?;
            let Some(stale) = obj.get("stale").and_then(Value::as_bool) else {
                return Err("Disk merge stale flag must be boolean".into());
            };
            let err_str = server_default_string(obj, "error", "Disk merge error", 4096)?;
            let disk_conflicts = server_array(obj.get("conflicts"), "Disk merge conflicts", 1000)?;
            for val in disk_conflicts {
                let c = server_record(val, "Disk merge conflict")?;
                server_string(c.get("conflictId"), "Disk merge conflict id", 256, false)?;
                server_string(c.get("key"), "Disk merge conflict key", 4096, false)?;
                server_string(c.get("label"), "Disk merge conflict label", 4096, false)?;
                for field in ["baseLine", "collaborativeLine", "externalLine"] {
                    server_default_string(c, field, "Disk merge conflict text", 64 * 1024)?;
                }
            }
            if !stale && disk_conflicts.is_empty() && err_str.is_empty() {
                let patches = server_record(
                    obj.get("textPatches").unwrap_or(&Value::Null),
                    "Disk merge patches",
                )?;
                for field in ["sharedText", "personalText"] {
                    let patch = server_record(
                        patches.get(field).unwrap_or(&Value::Null),
                        "Disk merge patch",
                    )?;
                    server_integer(
                        patch.get("positionByte"),
                        "Disk patch position",
                        MAX_POS_INT,
                    )?;
                    server_integer(patch.get("deleteBytes"), "Disk patch deletion", MAX_POS_INT)?;
                    server_string(
                        patch.get("insertBase64"),
                        "Disk patch insertion",
                        16 * 1024 * 1024,
                        false,
                    )?;
                    if !matches!(
                        patch.get("encoding").and_then(Value::as_str),
                        Some("utf8" | "gzip")
                    ) {
                        return Err("Invalid disk patch encoding".into());
                    }
                }
            }
            if !stale && err_str.is_empty() {
                server_string(obj.get("mergeRevision"), "Disk merge revision", 64, false)?;
            }
            Ok(())
        }
        "reservation-update-result" => {
            server_string(obj.get("requestId"), "Reservation request id", 256, false)?;
            server_string(obj.get("id"), "Reservation id", 256, false)?;
            let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
            if !matches!(status, "saved" | "stale" | "deleted" | "error") {
                return Err("Invalid reservation update status".into());
            }
            if status == "saved" {
                server_integer(
                    obj.get("revision"),
                    "Reservation revision",
                    MAX_SAFE_INTEGER,
                )?;
            }
            server_string(obj.get("message"), "Reservation update error", 2048, true)?;
            Ok(())
        }
        "reservations" => {
            server_string(obj.get("documentId"), "Server document id", 1024, false)?;
            for item in server_array(obj.get("reservations"), "Server reservations", 500)? {
                validate_reservation(item)?;
            }
            Ok(())
        }
        "discussion-result" => {
            server_string(obj.get("requestId"), "Discussion request id", 128, false)?;
            server_string(obj.get("id"), "Discussion id", 256, false)?;
            let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
            if !matches!(status, "saved" | "stale" | "deleted" | "error") {
                return Err("Invalid discussion result".into());
            }
            if let Some(rev) = obj.get("revision") {
                server_integer(Some(rev), "Discussion revision", MAX_SAFE_INTEGER)?;
            }
            server_default_string(obj, "message", "Discussion error", 2048)?;
            server_string(obj.get("code"), "Discussion error code", 128, true)?;
            Ok(())
        }
        "review" => {
            server_string(obj.get("documentId"), "Server document id", 1024, false)?;
            for item in server_array(obj.get("commentThreads"), "Server comments", 500)? {
                validate_review_item(item, "Comment")?;
            }
            for item in server_array(obj.get("suggestions"), "Server suggestions", 500)? {
                validate_review_item(item, "Suggestion")?;
            }
            Ok(())
        }
        "directory" => {
            for item in server_array(obj.get("users"), "Server directory", 256)? {
                validate_directory_user(item)?;
            }
            Ok(())
        }
        "presence" => validate_presence(message),
        "presence-left" => {
            server_string(obj.get("clientId"), "Presence client id", 256, false)?;
            Ok(())
        }
        "history" => {
            server_string(obj.get("documentId"), "Server document id", 1024, false)?;
            server_string(obj.get("headId"), "History head id", 256, false)?;
            for item in server_array(obj.get("entries"), "Server history", 100)? {
                validate_history_entry(item)?;
            }
            Ok(())
        }
        "history-version" => {
            server_string(obj.get("documentId"), "Server document id", 1024, false)?;
            server_string(obj.get("id"), "History id", 256, false)?;
            server_string(obj.get("textBase64"), "History text", BASE64_MAX, false)?;
            Ok(())
        }
        "personal-projection" => {
            server_string(obj.get("documentId"), "Server document id", 1024, false)?;
            server_string(obj.get("requestId"), "Projection request id", 128, false)?;
            server_string(
                obj.get("subjectAuthorId"),
                "Projection author id",
                256,
                false,
            )?;
            let revision = server_default_string(obj, "revision", "Projection revision", 128)?;
            let base_revision =
                server_default_string(obj, "baseRevision", "Projection base revision", 128)?;
            let same_as = obj.get("sameAs");
            let base_source = obj.get("baseSource");
            let is_base_source = |v: &Value| matches!(v.as_str(), Some("shared" | "git"));
            if same_as.is_some() || base_source.is_some() {
                let valid = is_lower_hex_64(base_revision)
                    && is_lower_hex_64(revision)
                    && obj.get("textBase64").is_none()
                    && match same_as {
                        Some(sa) => {
                            is_base_source(sa)
                                && obj.get("patch").is_none()
                                && base_source.is_none()
                        }
                        None => {
                            base_source.is_some_and(is_base_source) && obj.get("patch").is_some()
                        }
                    };
                if !valid {
                    return Err("Invalid compact projection".into());
                }
            }
            if let Some(patch_val) = obj.get("patch") {
                let patch = server_record(patch_val, "Projection patch")?;
                server_integer(
                    patch.get("positionByte"),
                    "Projection patch position",
                    MAX_POS_INT,
                )?;
                server_integer(
                    patch.get("deleteBytes"),
                    "Projection patch deletion",
                    MAX_POS_INT,
                )?;
                server_default_string(
                    patch,
                    "insertBase64",
                    "Projection patch insertion",
                    BASE64_MAX,
                )?;
            } else if same_as.is_none() {
                server_string(obj.get("textBase64"), "Projection text", BASE64_MAX, false)?;
            }
            for val in server_default_array(obj, "gitConflicts", "Personal Git conflicts", 1000)? {
                let c = server_record(val, "Personal Git conflict")?;
                server_string(c.get("id"), "Personal Git conflict id", 256, false)?;
                server_string(c.get("key"), "Personal Git conflict key", 4096, false)?;
                server_string(c.get("label"), "Personal Git conflict label", 4096, false)?;
                for field in ["baseLine", "collaborativeLine", "externalLine"] {
                    server_default_string(c, field, "Personal Git conflict text", 64 * 1024)?;
                }
            }
            for val in server_default_array(obj, "contributors", "Projection contributors", 256)? {
                let c = server_record(val, "Projection contributor")?;
                server_string(c.get("id"), "Projection contributor id", 256, false)?;
                server_string(
                    c.get("displayName"),
                    "Projection contributor name",
                    256,
                    false,
                )?;
            }
            for val in server_default_array(obj, "conflicts", "Projection conflicts", 1000)? {
                let c = server_record(val, "Projection conflict")?;
                server_string(c.get("key"), "Projection conflict key", 4096, false)?;
                server_default_string(c, "baseLine", "Projection conflict base", 64 * 1024)?;
                for var in server_default_array(c, "variants", "Projection conflict variants", 64)?
                {
                    let item = server_record(var, "Projection conflict variant")?;
                    server_string(
                        item.get("authorId"),
                        "Projection conflict author id",
                        256,
                        false,
                    )?;
                    server_string(item.get("author"), "Projection conflict author", 256, false)?;
                    server_default_string(item, "line", "Projection conflict line", 64 * 1024)?;
                }
            }
            Ok(())
        }
        "error" => {
            server_default_string(obj, "message", "Server error", 64 * 1024)?;
            server_string(obj.get("code"), "Server error code", 128, true)?;
            Ok(())
        }
        "sync-flushed" => {
            server_string(obj.get("requestId"), "Sync flush request id", 128, false)?;
            Ok(())
        }
        other => Err(format!("Unknown server message type: {other}")),
    }
}
