use base64::{Engine, engine::general_purpose::STANDARD};
use eaw_core::text::{utf8_byte_offset_to_utf16_index, utf16_index_to_utf8_byte_offset};
use serde_json::{Value, json};
use uuid::Uuid;
use yrs::branch::{Branch, BranchPtr};
use yrs::encoding::read::{Cursor, Read};
use yrs::updates::{decoder::Decode, encoder::Encode};
use yrs::{Assoc, IndexedSequence, ReadTxn, StickyIndex, TextRef};

fn decode_anchor(encoded: &str) -> Option<StickyIndex> {
    if encoded.len() > 256 {
        return None;
    }
    let bytes = STANDARD.decode(encoded).ok()?;
    let mut cursor = Cursor::new(&bytes);
    match cursor.read_var::<u8>().ok()? {
        0 => {
            if cursor.read_var::<u64>().ok()? >= (1 << 53) {
                return None;
            }
            cursor.read_var::<u32>().ok()?;
        }
        1 if cursor.read_string().ok()? == "content" => {}
        _ => return None,
    }
    cursor.read_var::<i8>().ok()?;
    (cursor.next == bytes.len())
        .then(|| StickyIndex::decode_v1(&bytes).ok())
        .flatten()
}

pub(crate) struct Utf16ByteIndex {
    utf16_to_byte: Vec<Option<usize>>,
}

impl Utf16ByteIndex {
    pub(crate) fn new(source: &str) -> Self {
        let mut utf16_to_byte = Vec::with_capacity(source.len().saturating_add(1));
        for (byte_offset, ch) in source.char_indices() {
            utf16_to_byte.push(Some(byte_offset));
            if ch.len_utf16() == 2 {
                // High/low surrogate boundary is not a valid UTF-8 offset.
                utf16_to_byte.push(None);
            }
        }
        utf16_to_byte.push(Some(source.len()));
        Self { utf16_to_byte }
    }

    pub(crate) fn utf8_offset(&self, utf16_index: usize) -> Option<usize> {
        self.utf16_to_byte.get(utf16_index).copied().flatten()
    }
}

pub(crate) fn resolve_anchor_str_indexed<T: ReadTxn>(
    text: &TextRef,
    txn: &T,
    index: &Utf16ByteIndex,
    encoded: &str,
) -> Option<usize> {
    let anchor = decode_anchor(encoded)?;
    let offset = anchor.get_offset(txn)?;
    let branch: &Branch = text.as_ref();
    if offset.branch != BranchPtr::from(branch) {
        return None;
    }
    index.utf8_offset(offset.index as usize)
}

pub(crate) fn resolve_anchor_indexed<T: ReadTxn>(
    text: &TextRef,
    txn: &T,
    index: &Utf16ByteIndex,
    value: &Value,
) -> Option<usize> {
    resolve_anchor_str_indexed(text, txn, index, value.as_str()?)
}

pub(crate) fn resolve_anchor<T: ReadTxn>(
    text: &TextRef,
    txn: &T,
    source: &str,
    value: &Value,
) -> Option<usize> {
    let anchor = decode_anchor(value.as_str()?)?;
    let offset = anchor.get_offset(txn)?;
    let branch: &Branch = text.as_ref();
    if offset.branch != BranchPtr::from(branch) {
        return None;
    }
    utf16_index_to_utf8_byte_offset(source, offset.index as usize).ok()
}

pub(crate) fn resolve_review_anchors<T: ReadTxn>(
    text: &TextRef,
    txn: &T,
    source: &str,
    document: &str,
    message: &mut Value,
) -> Result<(), String> {
    let Some(raw) = message["reviewAnchors"].as_str() else {
        return Ok(());
    };
    let anchors: Value = serde_json::from_str(raw).map_err(|error| error.to_string())?;
    if anchors["documentId"] != document {
        return Err("Выделение относится к другому документу.".into());
    }
    let positions = anchors["positions"]
        .as_object()
        .ok_or("Некорректные якоря Review.")?;
    for (field, position) in positions {
        if !matches!(
            field.as_str(),
            "startByte" | "endByte" | "positionByte" | "anchorByte"
        ) || !message[field].is_number()
        {
            return Err("Некорректное поле якоря Review.".into());
        }
        let byte = resolve_anchor(text, txn, source, position).ok_or("Выделение устарело.")?;
        message[field] = json!(byte);
    }
    if let Some(expected) = anchors["expectedText"].as_str()
        && (positions.get("startByte").is_none()
            || positions.get("endByte").is_none()
            || range(message, source).and_then(|(start, end)| source.get(start..end))
                != Some(expected))
    {
        return Err("Текст выделения изменился.".into());
    }
    Ok(())
}

fn range(message: &Value, source: &str) -> Option<(usize, usize)> {
    let start = usize::try_from(eaw_core::protocol::json_safe_nonneg_int(
        &message["startByte"],
    )?)
    .ok()?;
    let end = usize::try_from(eaw_core::protocol::json_safe_nonneg_int(
        &message["endByte"],
    )?)
    .ok()?;
    let ordered = (start.min(end), start.max(end));
    source.get(ordered.0..ordered.1)?;
    Some(ordered)
}

fn decoded_text(value: &Value, limit: usize) -> Result<String, String> {
    let encoded = value.as_str().ok_or("Отсутствует текст.")?;
    if encoded.len() > limit.div_ceil(3) * 4 {
        return Err("Текст превышает лимит.".into());
    }
    let decoded = STANDARD
        .decode(encoded)
        .map_err(|error| error.to_string())?;
    if decoded.len() > limit {
        return Err("Текст превышает лимит.".into());
    }
    String::from_utf8(decoded).map_err(|error| error.to_string())
}

pub(crate) fn anchor_at<T: ReadTxn>(
    text: &TextRef,
    txn: &T,
    source: &str,
    byte: usize,
    assoc: Assoc,
) -> Result<String, String> {
    let index = utf8_byte_offset_to_utf16_index(source, byte).map_err(|error| error.to_string())?;
    text.sticky_index(txn, index as u32, assoc)
        .map(|anchor| STANDARD.encode(anchor.encode_v1()))
        .ok_or_else(|| "Выделение устарело.".into())
}

pub(crate) fn control<T: ReadTxn>(
    text: &TextRef,
    txn: &T,
    source: &str,
    message: &Value,
    author: &str,
    color: &str,
) -> Result<Option<Value>, String> {
    let field_or_id = |name| {
        message[name]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| Uuid::new_v4().to_string())
    };
    let body = || -> Result<String, String> {
        let body = decoded_text(&message["bodyBase64"], 2048)?;
        if body.trim().is_empty() {
            return Err("Сообщение пустое.".into());
        }
        Ok(body)
    };
    let anchors = || -> Result<_, String> {
        let (start, end) = range(message, source).ok_or("Выделение устарело.")?;
        Ok((
            start,
            end,
            anchor_at(text, txn, source, start, Assoc::Before)?,
            anchor_at(text, txn, source, end, Assoc::After)?,
        ))
    };
    let mut output = match message["type"].as_str() {
        Some("historyRequest") => json!({"type":"history-get", "id":message["id"]}),
        Some("historyRestore") => {
            json!({"type":"history-restore", "id":message["id"], "headId":message["headId"], "author":author, "color":color})
        }
        Some("commentCreate") => {
            let (_, _, start, end) = anchors()?;
            json!({"type":"comment-create", "id":field_or_id("id"), "messageId":field_or_id("messageId"),
                "body":body()?, "author":author, "color":color, "startRelative":start, "endRelative":end})
        }
        Some(kind @ ("commentReply" | "suggestionReply")) => {
            json!({"type":if kind == "commentReply" {"comment-reply"} else {"suggestion-reply"},
                "id":message["id"], "messageId":field_or_id("messageId"), "body":body()?,
                "author":author, "color":color})
        }
        Some(kind @ ("discussionMessageUpdate" | "discussionMessageDelete")) => {
            let deleting = kind == "discussionMessageDelete";
            let mut action = json!({
                "type":if deleting {"discussion-message-delete"} else {"discussion-message-update"},
                "id":message["id"], "messageId":message["messageId"],
                "target":message["target"], "expectedRevision":message["expectedRevision"],
            });
            if !deleting {
                action["body"] = json!(body()?);
            }
            action
        }
        Some("commentStatus") => {
            json!({"type":"comment-status","id":message["id"],"status":message["status"]})
        }
        Some("commentDelete") => json!({"type":"comment-delete","id":message["id"]}),
        Some("suggestionDelete") => json!({"type":"suggestion-delete","id":message["id"]}),
        Some("reservationDelete") => json!({"type":"reservation-delete","id":message["id"]}),
        Some("reservationUpdate") => {
            let mut action = json!({"type":"reservation-update","id":message["id"],
                "expectedRevision":message["expectedRevision"]});
            for field in ["comment", "assigneeId", "assignee", "assigneeColor"] {
                if let Some(value) = message.get(field) {
                    action[field] = value.clone();
                }
            }
            if message.get("startByte").is_some() || message.get("endByte").is_some() {
                let (start, end, start_relative, end_relative) = anchors()?;
                let keys = eaw_core::localisation::keys::keys_inside_byte_range(source, start, end);
                if keys.is_empty() || keys.len() > 1000 {
                    return Err("Выделение должно содержать от 1 до 1000 ключей.".into());
                }
                action["startRelative"] = json!(start_relative);
                action["endRelative"] = json!(end_relative);
            }
            action
        }
        Some("personalConflictResolve") => json!({"type":"personal-projection-resolve",
            "key":message["key"],"choice":message["choice"],"conflictId":message["conflictId"],
            "author":author,"color":color}),
        Some("externalConflictResolve") => json!({"type":"git-conflict-resolve",
            "key":message["key"],"choice":message["choice"],"conflictId":message["conflictId"]}),
        Some(kind @ ("suggestionAccept" | "suggestionReject" | "suggestionRevert")) => {
            let operation = match kind {
                "suggestionAccept" => "suggestion-accept",
                "suggestionReject" => "suggestion-reject",
                _ => "suggestion-revert",
            };
            json!({"type":operation,"id":message["id"],"author":author})
        }
        Some(kind @ ("suggestionCreate" | "suggestionUpdate")) => {
            let (start, end) = range(message, source).ok_or("Выделение устарело.")?;
            let original = &source[start..end];
            let replacement = decoded_text(&message["replacementBase64"], 16 * 1024)?;
            if original.len() > 16 * 1024 || original == replacement {
                return Err("Недопустимый размер или текст предложения.".into());
            }
            let create = kind == "suggestionCreate";
            let id = if create {
                field_or_id("suggestionId")
            } else {
                message["suggestionId"]
                    .as_str()
                    .ok_or("Не указан ID предложения.")?
                    .into()
            };
            json!({"type":if create {"suggestion-create"} else {"suggestion-update"},
                "id":id,"originalText":original,"replacementText":replacement,
                "author":author,"color":color,"traceJson":message["traceJson"].as_str().unwrap_or(""),
                "startRelative":anchor_at(text,txn,source,start,Assoc::After)?,
                "endRelative":anchor_at(text,txn,source,end,Assoc::Before)?})
        }
        Some("reservationCreate") => {
            let (start, end, start_relative, end_relative) = anchors()?;
            let keys = eaw_core::localisation::keys::keys_inside_byte_range(source, start, end);
            if keys.is_empty() {
                return Err("В выделении не найдено ключей локализации.".into());
            }
            json!({"type":"reservation-create","id":Uuid::new_v4().to_string(),
                "assigneeId":message["assigneeId"].as_str().unwrap_or(""),
                "assignee":message["assignee"].as_str().unwrap_or(author),
                "assigneeColor":message["assigneeColor"].as_str().unwrap_or(color),
                "comment":message["comment"].as_str().unwrap_or(""),"color":color,
                "startRelative":start_relative,"endRelative":end_relative,"initialKeys":keys})
        }
        _ => return Ok(None),
    };
    if let Some(id) = message["requestId"].as_str().filter(|id| !id.is_empty()) {
        output["requestId"] = json!(id);
    }
    Ok(Some(output))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_accepts_integral_json_floats_and_rejects_fractional_or_negative() {
        let source = "l_russian:\n k1:0 \"Hi\"\n";
        assert_eq!(
            range(&json!({ "startByte": 1.0, "endByte": 5.0 }), source),
            Some((1, 5))
        );
        assert_eq!(
            range(&json!({ "startByte": 1.5, "endByte": 5 }), source),
            None
        );
        assert_eq!(
            range(&json!({ "startByte": -1.0, "endByte": 5 }), source),
            None
        );
    }
}
