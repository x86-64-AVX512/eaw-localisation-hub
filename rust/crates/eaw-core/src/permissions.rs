//! Additive account document permissions (`document-permissions.mts`).
//! Document contents never determine access.

const TRANSLATION_ROLES: &[&str] = &[
    "admin",
    "senior translator",
    "translator",
    "trainee-translator",
    "translation-editor",
];

const DISCUSSION_CONTROLS: &[&str] = &[
    "presence",
    "history-get",
    "personal-projection-get",
    "disk-merge-check",
    "sync-flush",
    "comment-create",
    "comment-reply",
    "suggestion-reply",
    "discussion-message-update",
    "discussion-message-delete",
];

const DECISION_CONTROLS: &[&str] = &[
    "suggestion-accept",
    "suggestion-reject",
    "suggestion-revert",
];

pub fn is_mod_contributor_only(roles: Option<&[String]>) -> bool {
    let Some(roles) = roles else {
        return false;
    };
    roles.iter().any(|r| r == "mod-contributor")
        && !roles
            .iter()
            .any(|r| TRANSLATION_ROLES.contains(&r.as_str()))
}

pub fn is_english_document(document_id_or_path: &str) -> bool {
    let value = document_id_or_path.replace('\\', "/");
    let relative = match value.find(':') {
        Some(idx) => &value[idx + 1..],
        None => value.as_str(),
    };
    if relative.contains(['\r', '\n']) {
        return false;
    }
    let lower = relative.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("localisation/") else {
        return false;
    };
    let rest = rest.strip_prefix("replace/").unwrap_or(rest);
    let Some(after_english) = rest.strip_prefix("english/") else {
        return false;
    };
    let has_valid_ext = after_english
        .strip_suffix(".yml")
        .or_else(|| after_english.strip_suffix(".yaml"))
        .is_some_and(|stem| !stem.is_empty());
    if !has_valid_ext {
        return false;
    }
    !relative
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
}

pub fn can_edit_document(roles: Option<&[String]>, document_id_or_path: &str) -> bool {
    !is_mod_contributor_only(roles) || is_english_document(document_id_or_path)
}

pub fn can_decide_suggestions(roles: Option<&[String]>) -> bool {
    !is_mod_contributor_only(roles)
}

pub fn document_control_allowed(
    roles: Option<&[String]>,
    document_id: &str,
    control_type: &str,
) -> bool {
    if !is_mod_contributor_only(roles) {
        return true;
    }
    if DISCUSSION_CONTROLS.contains(&control_type) {
        return true;
    }
    if DECISION_CONTROLS.contains(&control_type) {
        return false;
    }
    can_edit_document(roles, document_id)
}

pub fn require_document_edit(
    roles: Option<&[String]>,
    document_id: &str,
) -> Result<(), &'static str> {
    if can_edit_document(roles, document_id) {
        Ok(())
    } else {
        Err("Mod contributors may edit English localisation files only")
    }
}

pub fn require_document_control(
    roles: Option<&[String]>,
    document_id: &str,
    control_type: &str,
) -> Result<(), &'static str> {
    if document_control_allowed(roles, document_id, control_type) {
        Ok(())
    } else if DECISION_CONTROLS.contains(&control_type) {
        Err("A translation role is required to decide suggestions")
    } else {
        Err("Mod contributors may edit English localisation files only")
    }
}
