//! Three-way localisation merge, personal variant capture/projection, conflict
//! detection, and per-key local-file materialisation (`merge.mts`).

pub mod state;
pub mod wire;

use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};

use crate::localisation::{is_js_whitespace, trim_js};

pub use state::{merge_conflict_id, merge_state_revision};
pub use wire::{
    MergeTextPatch, MergeWireError, PatchEncoding, decode_merge_text, encode_merge_text,
};

pub const FILE_STRUCTURE_KEY: &str = "__file_structure__";
pub const DUPLICATE_KEYS_CONFLICT: &str = "__duplicate_keys__";

pub type LocalisationVariant = IndexMap<String, Option<String>>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalisationConflict {
    pub key: String,
    pub label: String,
    pub base_line: Option<String>,
    pub collaborative_line: Option<String>,
    pub external_line: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreeWayMergeResult {
    pub text: String,
    pub conflicts: Vec<LocalisationConflict>,
    pub changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthorVariantItem {
    pub author_id: String,
    pub author: String,
    pub line: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VariantConflict {
    pub key: String,
    pub base_line: Option<String>,
    pub variants: Vec<AuthorVariantItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SelectionState {
    Included,
    Excluded,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SelectionKind {
    Modified,
    Added,
    Deleted,
    LocalOnly,
    Structure,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectionChangeEntry {
    pub id: String,
    pub key: String,
    pub label: String,
    pub line_number: usize,
    pub git_line: Option<String>,
    pub shared_line: Option<String>,
    pub local_line: Option<String>,
    pub state: SelectionState,
    pub kind: SelectionKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectionChanges {
    pub entries: Vec<SelectionChangeEntry>,
    pub blocked_reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LineRecord {
    content: String,
    eol: String,
    key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StructureToken {
    Key(String, bool),
    Text(String, bool),
}

struct Analysis {
    records: Vec<LineRecord>,
    lines: IndexMap<String, String>,
    counts: IndexMap<String, usize>,
    order: Vec<String>,
    duplicates: IndexSet<String>,
    non_key_signature: Vec<StructureToken>,
}

fn is_bare_language_header(trimmed: &str) -> bool {
    let Some(rest) = trimmed
        .strip_prefix("l_")
        .or_else(|| trimmed.strip_prefix("L_"))
    else {
        return false;
    };
    let Some(name) = rest.strip_suffix(':') else {
        return false;
    };
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphabetic() || b == b'_')
}

/// Identity-only declaration key matcher (intentionally lenient for unfinished drafts).
pub fn declaration_key(content: &str) -> Option<String> {
    if is_bare_language_header(trim_js(content)) {
        return None;
    }
    let after_indent = content.trim_start_matches([' ', '\t']);
    let first = after_indent.chars().next()?;
    if first == '#' || is_js_whitespace(first) || first == ':' {
        return None;
    }
    let colon = after_indent.find(':')?;
    let raw_key = &after_indent[..colon];
    if raw_key.contains(['\r', '\n']) {
        return None;
    }
    let after_colon = &after_indent[colon + 1..];
    let after_digits = after_colon.trim_start_matches(|c: char| c.is_ascii_digit());
    if !after_digits.is_empty() && !after_digits.starts_with([' ', '\t']) {
        return None;
    }
    Some(trim_js(raw_key).to_owned())
}

fn split_lines(text: &str) -> Vec<LineRecord> {
    if text.is_empty() {
        return Vec::new();
    }
    text.split_inclusive('\n')
        .map(|raw| {
            let (content, eol) = if let Some(s) = raw.strip_suffix("\r\n") {
                (s, "\r\n")
            } else if let Some(s) = raw.strip_suffix('\n') {
                (s, "\n")
            } else {
                (raw, "")
            };
            LineRecord {
                key: declaration_key(content),
                content: content.to_owned(),
                eol: eol.to_owned(),
            }
        })
        .collect()
}

fn structure_signature(
    records: &[LineRecord],
    keys: Option<&IndexSet<String>>,
) -> Vec<StructureToken> {
    records
        .iter()
        .filter(|rec| match (&rec.key, keys) {
            (Some(key), Some(allowed)) => allowed.contains(key),
            _ => true,
        })
        .map(|rec| {
            let has_eol = !rec.eol.is_empty();
            match &rec.key {
                Some(key) => StructureToken::Key(key.clone(), has_eol),
                None => StructureToken::Text(rec.content.clone(), has_eol),
            }
        })
        .collect()
}

fn analyse(text: &str) -> Analysis {
    let records = split_lines(text);
    let mut lines: IndexMap<String, String> = IndexMap::new();
    let mut counts: IndexMap<String, usize> = IndexMap::new();
    let mut duplicates: IndexSet<String> = IndexSet::new();
    let mut order = Vec::new();
    for record in &records {
        let Some(key) = &record.key else {
            continue;
        };
        let count = counts.entry(key.clone()).or_insert(0);
        *count += 1;
        if *count > 1 {
            duplicates.insert(key.clone());
        } else {
            order.push(key.clone());
        }
        lines.insert(key.clone(), record.content.clone());
    }
    let non_key_signature = structure_signature(&records, None);
    Analysis {
        records,
        lines,
        counts,
        order,
        duplicates,
        non_key_signature,
    }
}

fn occurrence_aware(analysis: Analysis, duplicate_keys: &IndexSet<String>) -> Analysis {
    if duplicate_keys.is_empty() {
        return analysis;
    }
    let mut seen_counts: IndexMap<String, usize> = IndexMap::new();
    let records: Vec<LineRecord> = analysis
        .records
        .into_iter()
        .map(|mut record| {
            if let Some(key) = &record.key
                && duplicate_keys.contains(key)
            {
                let count = seen_counts.entry(key.clone()).or_insert(0);
                *count += 1;
                record.key = Some(format!("occ:{}:{key}", *count));
            }
            record
        })
        .collect();
    let mut lines: IndexMap<String, String> = IndexMap::new();
    let mut counts: IndexMap<String, usize> = IndexMap::new();
    let mut order = Vec::new();
    for record in &records {
        if let Some(key) = &record.key {
            *counts.entry(key.clone()).or_insert(0) += 1;
            lines.insert(key.clone(), record.content.clone());
            order.push(key.clone());
        }
    }
    let non_key_signature = structure_signature(&records, None);
    Analysis {
        records,
        lines,
        counts,
        order,
        duplicates: IndexSet::new(),
        non_key_signature,
    }
}

fn all_duplicate_keys(analyses: &[&Analysis]) -> IndexSet<String> {
    let mut set = IndexSet::new();
    for analysis in analyses {
        for key in &analysis.duplicates {
            set.insert(key.clone());
        }
    }
    set
}

fn duplicate_count(analysis: &Analysis, key: &str) -> usize {
    analysis.counts.get(key).copied().unwrap_or(0)
}

fn parse_occurrence_key(key: &str) -> Option<(usize, &str)> {
    let rest = key.strip_prefix("occ:")?;
    let colon = rest.find(':')?;
    let num_str = &rest[..colon];
    if num_str.is_empty()
        || num_str.starts_with('0')
        || !num_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let inner = &rest[colon + 1..];
    if inner.is_empty() || inner.contains(['\r', '\n']) {
        return None;
    }
    let num: usize = num_str.parse().ok()?;
    Some((num, inner))
}

fn conflict_label(key: &str) -> String {
    match parse_occurrence_key(key) {
        Some((num, inner)) => format!("{inner} · вхождение {num}"),
        None => key.to_owned(),
    }
}

fn source_key(key: &str) -> &str {
    parse_occurrence_key(key).map_or(key, |(_, inner)| inner)
}

fn region_declares_key(region: &str, key: &str) -> bool {
    region.split('\n').any(|raw| {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        declaration_key(line).as_deref() == Some(key)
    })
}

fn later_key_exists(text: &str, start: usize, key: &str) -> bool {
    if key.is_empty() || start >= text.len() {
        return false;
    }
    region_declares_key(&text[start..], key)
}

fn earlier_key_exists(text: &str, end: usize, key: &str) -> bool {
    if key.is_empty() || end == 0 {
        return false;
    }
    let slice_end = end.min(text.len());
    region_declares_key(&text[..slice_end], key)
}

fn single_line_variant(previous_text: &str, current_text: &str) -> Option<LocalisationVariant> {
    if previous_text == current_text {
        return Some(IndexMap::new());
    }
    let mut start = 0usize;
    for (a, b) in previous_text.chars().zip(current_text.chars()) {
        if a != b {
            break;
        }
        start += a.len_utf8();
    }
    let prev_tail = &previous_text[start..];
    let curr_tail = &current_text[start..];
    let mut suffix = 0usize;
    for (a, b) in prev_tail.chars().rev().zip(curr_tail.chars().rev()) {
        if a != b {
            break;
        }
        suffix += a.len_utf8();
    }
    let prev_end = previous_text.len() - suffix;
    let curr_end = current_text.len() - suffix;
    if previous_text[start..prev_end].contains(['\r', '\n'])
        || current_text[start..curr_end].contains(['\r', '\n'])
    {
        return None;
    }
    let prev_line_start = previous_text[..start].rfind('\n').map_or(0, |p| p + 1);
    let curr_line_start = current_text[..start].rfind('\n').map_or(0, |p| p + 1);
    let prev_line_end = previous_text[start..]
        .find('\n')
        .map_or(previous_text.len(), |p| start + p + 1);
    let curr_line_end = current_text[start..]
        .find('\n')
        .map_or(current_text.len(), |p| start + p + 1);
    if prev_line_start != curr_line_start || prev_end > prev_line_end || curr_end > curr_line_end {
        return None;
    }
    let prev_raw = &previous_text[prev_line_start..prev_line_end];
    let curr_raw = &current_text[curr_line_start..curr_line_end];
    let prev_eol = prev_raw.ends_with('\n');
    let curr_eol = curr_raw.ends_with('\n');
    let prev_line = prev_raw
        .strip_suffix("\r\n")
        .or_else(|| prev_raw.strip_suffix('\n'))
        .unwrap_or(prev_raw);
    let curr_line = curr_raw
        .strip_suffix("\r\n")
        .or_else(|| curr_raw.strip_suffix('\n'))
        .unwrap_or(curr_raw);
    let prev_key = declaration_key(prev_line)?;
    let curr_key = declaration_key(curr_line)?;
    if prev_key != curr_key
        || prev_eol != curr_eol
        || earlier_key_exists(previous_text, prev_line_start, &prev_key)
        || earlier_key_exists(current_text, curr_line_start, &curr_key)
        || later_key_exists(previous_text, prev_line_end, &prev_key)
        || later_key_exists(current_text, curr_line_end, &curr_key)
    {
        return None;
    }
    let mut map = IndexMap::new();
    if prev_line != curr_line {
        map.insert(curr_key, Some(curr_line.to_owned()));
    }
    Some(map)
}

fn dominant_record_eol(records: &[LineRecord]) -> &str {
    records
        .iter()
        .find(|rec| !rec.eol.is_empty())
        .map_or("\r\n", |rec| rec.eol.as_str())
}

struct LinkedNode {
    content: String,
    eol: String,
    previous: Option<usize>,
    next: Option<usize>,
}

fn render_with_choices(
    template_text: &str,
    choices: &IndexMap<String, Option<String>>,
    preferred_order: &[String],
    preserve_keys: &IndexSet<String>,
    duplicate_keys: &IndexSet<String>,
) -> String {
    let records = occurrence_aware(analyse(template_text), duplicate_keys).records;
    let eol = dominant_record_eol(&records).to_owned();

    let mut arena: Vec<LinkedNode> = Vec::with_capacity(records.len() + preferred_order.len());
    let mut first: Option<usize> = None;
    let mut last: Option<usize> = None;
    let mut first_by_key: IndexMap<String, usize> = IndexMap::new();

    let insert_before = |arena: &mut Vec<LinkedNode>,
                         first: &mut Option<usize>,
                         last: &mut Option<usize>,
                         content: String,
                         rec_eol: String,
                         next: Option<usize>,
                         added: bool|
     -> usize {
        let prev = match next {
            Some(next_idx) => arena[next_idx].previous,
            None => *last,
        };
        let idx = arena.len();
        arena.push(LinkedNode {
            content,
            eol: rec_eol,
            previous: prev,
            next,
        });
        if let Some(prev_idx) = prev {
            arena[prev_idx].next = Some(idx);
        } else {
            *first = Some(idx);
        }
        if let Some(next_idx) = next {
            arena[next_idx].previous = Some(idx);
        } else {
            *last = Some(idx);
        }
        if added
            && let Some(prev_idx) = prev
            && arena[prev_idx].eol.is_empty()
        {
            arena[prev_idx].eol = eol.clone();
        }
        idx
    };

    for record in records {
        let Some(key) = record.key else {
            insert_before(
                &mut arena,
                &mut first,
                &mut last,
                record.content,
                record.eol,
                None,
                false,
            );
            continue;
        };
        if preserve_keys.contains(&key) {
            let node = insert_before(
                &mut arena,
                &mut first,
                &mut last,
                record.content,
                record.eol,
                None,
                false,
            );
            first_by_key.entry(key).or_insert(node);
            continue;
        }
        let Some(Some(chosen)) = choices.get(&key) else {
            continue;
        };
        let node = insert_before(
            &mut arena,
            &mut first,
            &mut last,
            chosen.clone(),
            record.eol,
            None,
            false,
        );
        first_by_key.entry(key).or_insert(node);
    }

    let mut next_original: Vec<Option<usize>> = vec![None; preferred_order.len()];
    let mut following: Option<usize> = None;
    for index in (0..preferred_order.len()).rev() {
        next_original[index] = following;
        if let Some(&node) = first_by_key.get(&preferred_order[index]) {
            following = Some(node);
        }
    }

    let mut preceding: Option<usize> = None;
    for (index, key) in preferred_order.iter().enumerate() {
        let chosen = if preserve_keys.contains(key) {
            None
        } else {
            choices.get(key).and_then(|v| v.as_ref())
        };
        let Some(chosen) = chosen else {
            continue;
        };
        if let Some(&present) = first_by_key.get(key) {
            preceding = Some(present);
            continue;
        }
        let anchor = next_original[index].or_else(|| preceding.and_then(|p| arena[p].next));
        let node = insert_before(
            &mut arena,
            &mut first,
            &mut last,
            chosen.clone(),
            eol.clone(),
            anchor,
            true,
        );
        first_by_key.insert(key.clone(), node);
        preceding = Some(node);
    }

    let mut rendered = String::new();
    let mut cursor = first;
    while let Some(idx) = cursor {
        rendered.push_str(&arena[idx].content);
        rendered.push_str(&arena[idx].eol);
        cursor = arena[idx].next;
    }
    rendered
}

fn same_record(left: &LineRecord, right: &LineRecord) -> bool {
    left.content == right.content && left.eol.is_empty() == right.eol.is_empty()
}

fn same_records(left: &[LineRecord], right: &[LineRecord]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right.iter())
            .all(|(a, b)| same_record(a, b))
}

fn render_records(records: &[LineRecord]) -> String {
    let mut out = String::new();
    for rec in records {
        out.push_str(&rec.content);
        out.push_str(&rec.eol);
    }
    out
}

struct AnchorTables<'a> {
    git_pos: std::collections::HashMap<&'a str, usize>,
    template_pos: std::collections::HashMap<&'a str, usize>,
    prev_anchor: Vec<Option<&'a str>>,
    next_anchor: Vec<Option<&'a str>>,
}

impl<'a> AnchorTables<'a> {
    fn build(git: &'a Analysis, template: &'a Analysis, projected: &Analysis) -> Self {
        let mut git_pos = std::collections::HashMap::with_capacity(git.records.len());
        for (idx, rec) in git.records.iter().enumerate() {
            if let Some(k) = rec.key.as_deref() {
                git_pos.entry(k).or_insert(idx);
            }
        }
        let mut template_pos = std::collections::HashMap::with_capacity(template.records.len());
        for (idx, rec) in template.records.iter().enumerate() {
            if let Some(k) = rec.key.as_deref() {
                template_pos.entry(k).or_insert(idx);
            }
        }
        let is_anchor = |cand: &str| {
            !git.duplicates.contains(cand)
                && !template.duplicates.contains(cand)
                && !projected.duplicates.contains(cand)
                && template_pos.contains_key(cand)
                && projected.lines.contains_key(cand)
        };
        let n = git.records.len();
        let mut prev_anchor = vec![None; n];
        let mut current: Option<&'a str> = None;
        for (idx, rec) in git.records.iter().enumerate() {
            prev_anchor[idx] = current;
            if let Some(cand) = rec.key.as_deref()
                && is_anchor(cand)
            {
                current = Some(cand);
            }
        }
        let mut next_anchor = vec![None; n];
        current = None;
        for idx in (0..n).rev() {
            next_anchor[idx] = current;
            if let Some(cand) = git.records[idx].key.as_deref()
                && is_anchor(cand)
            {
                current = Some(cand);
            }
        }
        Self {
            git_pos,
            template_pos,
            prev_anchor,
            next_anchor,
        }
    }
}

fn find_single_extra_blank_index(
    template_non_keys: &[LineRecord],
    git_non_keys: &[LineRecord],
) -> Option<usize> {
    let n = git_non_keys.len();
    if template_non_keys.len() != n + 1 {
        return None;
    }
    let prefix = (0..n)
        .take_while(|&i| same_record(&template_non_keys[i], &git_non_keys[i]))
        .count();
    let suffix = (0..n)
        .take_while(|&i| same_record(&template_non_keys[n - i], &git_non_keys[n - 1 - i]))
        .count();
    let lo = n.saturating_sub(suffix);
    if lo > prefix {
        return None;
    }
    (lo..=prefix).find(|&idx| trim_js(&template_non_keys[idx].content).is_empty())
}

fn remove_restored_key_placeholder_in_place(
    git: &Analysis,
    template: &Analysis,
    projected: &mut Analysis,
    key: &str,
    handled_group_keys: &mut IndexSet<String>,
    is_bulk_projection: bool,
    tables: Option<&AnchorTables<'_>>,
) {
    if handled_group_keys.contains(key)
        || git.duplicates.contains(key)
        || template.duplicates.contains(key)
        || projected.duplicates.contains(key)
        || template.lines.contains_key(key)
    {
        return;
    }
    let Some(key_index) = tables
        .and_then(|t| t.git_pos.get(key).copied())
        .or_else(|| {
            git.records
                .iter()
                .position(|rec| rec.key.as_deref() == Some(key))
        })
    else {
        return;
    };
    let anchor_index = |candidate: &str, records: &[LineRecord]| {
        records
            .iter()
            .position(|rec| rec.key.as_deref() == Some(candidate))
    };

    let (before, after): (Option<&str>, Option<&str>) = if let Some(t) = tables {
        (t.prev_anchor[key_index], t.next_anchor[key_index])
    } else {
        let mut before = None;
        for index in (0..key_index).rev() {
            if let Some(candidate) = git.records[index].key.as_deref()
                && !git.duplicates.contains(candidate)
                && !template.duplicates.contains(candidate)
                && !projected.duplicates.contains(candidate)
                && template.lines.contains_key(candidate)
                && projected.lines.contains_key(candidate)
            {
                before = Some(candidate);
                break;
            }
        }
        let mut after = None;
        for index in (key_index + 1)..git.records.len() {
            if let Some(candidate) = git.records[index].key.as_deref()
                && !git.duplicates.contains(candidate)
                && !template.duplicates.contains(candidate)
                && !projected.duplicates.contains(candidate)
                && template.lines.contains_key(candidate)
                && projected.lines.contains_key(candidate)
            {
                after = Some(candidate);
                break;
            }
        }
        (before, after)
    };

    // If anchors were reordered relative to Git in either template or projected,
    // the interval is inverted and we must not splice or move records across it.
    let git_start = before
        .and_then(|b| {
            tables
                .and_then(|t| t.git_pos.get(b).copied())
                .or_else(|| anchor_index(b, &git.records))
        })
        .map_or(0, |p| p + 1);
    let git_end = after
        .and_then(|a| {
            tables
                .and_then(|t| t.git_pos.get(a).copied())
                .or_else(|| anchor_index(a, &git.records))
        })
        .unwrap_or(git.records.len());
    if git_start > git_end {
        return;
    }

    let template_start = before
        .and_then(|b| {
            tables
                .and_then(|t| t.template_pos.get(b).copied())
                .or_else(|| anchor_index(b, &template.records))
        })
        .map_or(0, |p| p + 1);
    let template_end = after
        .and_then(|a| {
            tables
                .and_then(|t| t.template_pos.get(a).copied())
                .or_else(|| anchor_index(a, &template.records))
        })
        .unwrap_or(template.records.len());
    if template_start > template_end {
        return;
    }

    let projected_start = before
        .and_then(|b| anchor_index(b, &projected.records))
        .map_or(0, |p| p + 1);
    let projected_end = after
        .and_then(|a| anchor_index(a, &projected.records))
        .unwrap_or(projected.records.len());
    if projected_start > projected_end {
        return;
    }

    let git_gap = &git.records[git_start..git_end];
    let template_gap = &template.records[template_start..template_end];
    let projected_gap = &projected.records[projected_start..projected_end];
    let git_non_keys: Vec<LineRecord> = git_gap
        .iter()
        .filter(|r| r.key.is_none())
        .cloned()
        .collect();
    let template_non_keys: Vec<LineRecord> = template_gap
        .iter()
        .filter(|r| r.key.is_none())
        .cloned()
        .collect();
    let projected_non_keys: Vec<LineRecord> = projected_gap
        .iter()
        .filter(|r| r.key.is_none())
        .cloned()
        .collect();

    let group_keys: Vec<String> = git_gap.iter().filter_map(|r| r.key.clone()).collect();
    let group_key_set: IndexSet<&str> = group_keys.iter().map(String::as_str).collect();

    // Check whether existing keys inside `projected_gap` already follow `git_gap` order
    // (always true for 0 or 1 keys, and guarantees single-key restoration never reorders
    // untouched local neighbour keys while still repairing proven deleted separators).
    let projected_keys_follow_git_order = || {
        let mut group_pos: std::collections::HashMap<&str, usize> =
            std::collections::HashMap::with_capacity(group_keys.len());
        for (idx, gk) in group_keys.iter().enumerate() {
            group_pos.entry(gk.as_str()).or_insert(idx);
        }
        let mut last_git_ord: Option<usize> = None;
        for rec in projected_gap {
            if let Some(k) = rec.key.as_deref() {
                let ord = group_pos.get(k).copied();
                if let (Some(prev), Some(curr)) = (last_git_ord, ord)
                    && curr < prev
                {
                    return false;
                }
                last_git_ord = ord;
            }
        }
        true
    };

    if !group_keys.is_empty()
        && group_keys.iter().all(|cand| {
            !template.lines.contains_key(cand)
                && !git.duplicates.contains(cand)
                && !projected.duplicates.contains(cand)
        })
        && template_gap.iter().all(|r| r.key.is_none())
        && projected_gap
            .iter()
            .all(|r| r.key.as_deref().is_none_or(|k| group_key_set.contains(k)))
        && (is_bulk_projection || projected_keys_follow_git_order())
    {
        let first_key = git_gap.iter().position(|r| r.key.is_some()).unwrap();
        let last_key = git_gap.iter().rposition(|r| r.key.is_some()).unwrap();
        let prefix = &git_gap[..first_key];
        let suffix = &git_gap[last_key + 1..];
        let untouched_edges = template_gap.len() >= prefix.len() + suffix.len()
            && same_records(&template_gap[..prefix.len()], prefix)
            && same_records(&template_gap[template_gap.len() - suffix.len()..], suffix);
        let only_deleted_spacing = git_gap[first_key..=last_key]
            .iter()
            .all(|r| r.key.is_some() || trim_js(&r.content).is_empty());
        if untouched_edges && only_deleted_spacing {
            let middle = &template_gap[prefix.len()..template_gap.len() - suffix.len()];
            if middle.len() <= 1
                && middle.iter().all(|r| trim_js(&r.content).is_empty())
                && (same_records(&projected_non_keys, &template_non_keys)
                    || same_records(&projected_non_keys, &git_non_keys))
            {
                let restored: IndexMap<String, LineRecord> = projected_gap
                    .iter()
                    .filter_map(|r| r.key.clone().map(|k| (k, r.clone())))
                    .collect();
                let replacement: Vec<LineRecord> = if !restored.is_empty() {
                    git_gap
                        .iter()
                        .filter_map(|r| match &r.key {
                            None => Some(r.clone()),
                            Some(k) => restored.get(k).cloned(),
                        })
                        .collect()
                } else {
                    prefix.iter().chain(suffix.iter()).cloned().collect()
                };
                projected
                    .records
                    .splice(projected_start..projected_end, replacement);
                for group_key in group_keys {
                    handled_group_keys.insert(group_key);
                }
                return;
            }
        }
    }

    if !projected.lines.contains_key(key) {
        return;
    }

    let spacing_matches_git = same_records(&projected_non_keys, &git_non_keys);
    let mut extra_index: Option<usize> = None;
    if !spacing_matches_git {
        if template_non_keys.len() != git_non_keys.len() + 1
            || !same_records(&projected_non_keys, &template_non_keys)
        {
            if is_bulk_projection {
                for group_key in group_keys {
                    handled_group_keys.insert(group_key);
                }
            }
            return;
        }
        extra_index = find_single_extra_blank_index(&template_non_keys, &git_non_keys);
        if extra_index.is_none() {
            if is_bulk_projection {
                for group_key in group_keys {
                    handled_group_keys.insert(group_key);
                }
            }
            return;
        }
    }

    let mut adjusted_projected_end = projected_end;
    if let Some(target_extra) = extra_index {
        let mut seen = 0usize;
        for index in projected_start..projected.records.len() {
            if projected.records[index].key.is_some() {
                continue;
            }
            if seen == target_extra {
                projected.records.remove(index);
                if index < adjusted_projected_end {
                    adjusted_projected_end -= 1;
                }
                break;
            }
            seen += 1;
        }
    }

    // Linear-time group restoration for bulk projection (`project_localisation_variant`),
    // including mixed groups where `template_gap` contains newly added keys alongside
    // restored Git keys and comments (e.g. `# split`). Never fires for single-key
    // `set_localisation_selection` so local ordering of untouched neighbour keys is preserved.
    if is_bulk_projection && !group_keys.is_empty() {
        let restorable_group_keys: IndexSet<&str> = group_keys
            .iter()
            .map(String::as_str)
            .filter(|cand| {
                !handled_group_keys.contains(*cand)
                    && !template.lines.contains_key(*cand)
                    && !git.duplicates.contains(*cand)
                    && !template.duplicates.contains(*cand)
                    && !projected.duplicates.contains(*cand)
                    && projected.lines.contains_key(*cand)
            })
            .collect();
        if !restorable_group_keys.is_empty() {
            let mut restored_records: std::collections::HashMap<String, LineRecord> =
                std::collections::HashMap::with_capacity(restorable_group_keys.len());
            let mut new_records = Vec::with_capacity(projected.records.len());
            let mut new_start: Option<usize> = None;
            let mut new_end: Option<usize> = None;
            let old_records = std::mem::take(&mut projected.records);
            for (idx, rec) in old_records.into_iter().enumerate() {
                if idx == projected_start {
                    new_start = Some(new_records.len());
                }
                if idx == adjusted_projected_end {
                    new_end = Some(new_records.len());
                }
                if let Some(ref k) = rec.key
                    && restorable_group_keys.contains(k.as_str())
                {
                    restored_records.insert(k.clone(), rec);
                    continue;
                }
                new_records.push(rec);
            }
            let new_start = new_start.unwrap_or(new_records.len());
            let new_end = new_end.unwrap_or(new_records.len());
            let gap_base = &new_records[new_start..new_end];
            let mut non_key_positions: Vec<usize> = Vec::new();
            let mut existing_key_positions: std::collections::HashMap<&str, Vec<usize>> =
                std::collections::HashMap::new();
            for (pos, rec) in gap_base.iter().enumerate() {
                if let Some(k) = rec.key.as_deref() {
                    existing_key_positions.entry(k).or_default().push(pos);
                } else {
                    non_key_positions.push(pos);
                }
            }
            let mut insert_before_all: Vec<LineRecord> = Vec::new();
            let mut insert_after_pos: Vec<Vec<LineRecord>> = vec![Vec::new(); gap_base.len()];
            let mut cursor: isize = -1;
            let mut non_key_ordinal = 0usize;
            let mut existing_key_ordinals: std::collections::HashMap<&str, usize> =
                std::collections::HashMap::new();
            for rec in git_gap {
                if let Some(rec_key) = rec.key.as_deref() {
                    if let Some(restored_rec) = restored_records.remove(rec_key) {
                        if cursor < 0 {
                            insert_before_all.push(restored_rec);
                        } else {
                            insert_after_pos[cursor as usize].push(restored_rec);
                        }
                    } else {
                        let ordinal = existing_key_ordinals.entry(rec_key).or_insert(0);
                        let idx = *ordinal;
                        *ordinal += 1;
                        if let Some(&pos) = existing_key_positions
                            .get(rec_key)
                            .and_then(|list| list.get(idx))
                        {
                            cursor = cursor.max(pos as isize);
                        }
                    }
                } else {
                    if let Some(&pos) = non_key_positions.get(non_key_ordinal) {
                        cursor = cursor.max(pos as isize);
                    }
                    non_key_ordinal += 1;
                }
            }
            let mut final_gap = Vec::with_capacity(gap_base.len() + restorable_group_keys.len());
            final_gap.extend(insert_before_all);
            for (pos, rec) in gap_base.iter().enumerate() {
                final_gap.push(rec.clone());
                final_gap.append(&mut insert_after_pos[pos]);
            }
            new_records.splice(new_start..new_end, final_gap);
            projected.records = new_records;
            for group_key in group_keys {
                handled_group_keys.insert(group_key);
            }
            return;
        }
    }

    let Some(restored_index) = projected
        .records
        .iter()
        .position(|rec| rec.key.as_deref() == Some(key))
    else {
        return;
    };
    let restored = projected.records.remove(restored_index);
    let git_key_index = git_gap
        .iter()
        .position(|rec| rec.key.as_deref() == Some(key))
        .unwrap_or(0);
    let projected_before: isize = before
        .and_then(|b| anchor_index(b, &projected.records))
        .map_or(-1, |p| p as isize);
    let projected_end = after
        .and_then(|a| anchor_index(a, &projected.records))
        .unwrap_or(projected.records.len());
    let mut non_key_positions: Vec<usize> = Vec::new();
    let mut key_positions: std::collections::HashMap<&str, Vec<usize>> =
        std::collections::HashMap::new();
    let scan_start = (projected_before + 1) as usize;
    for (pos, rec) in projected
        .records
        .iter()
        .enumerate()
        .take(projected_end)
        .skip(scan_start)
    {
        if let Some(rec_key) = rec.key.as_deref() {
            key_positions.entry(rec_key).or_default().push(pos);
        } else {
            non_key_positions.push(pos);
        }
    }

    let mut insertion_index = projected_before;
    let mut non_key_ordinal = 0usize;
    let mut key_ordinals: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for rec in &git_gap[..git_key_index] {
        if let Some(rec_key) = rec.key.as_deref() {
            let ordinal = key_ordinals.entry(rec_key).or_insert(0);
            let idx = *ordinal;
            *ordinal += 1;
            if let Some(&pos) = key_positions.get(rec_key).and_then(|list| list.get(idx)) {
                insertion_index = insertion_index.max(pos as isize);
            }
        } else {
            if let Some(&pos) = non_key_positions.get(non_key_ordinal) {
                insertion_index = insertion_index.max(pos as isize);
            }
            non_key_ordinal += 1;
        }
    }
    projected
        .records
        .insert((insertion_index + 1) as usize, restored);
}

fn remove_restored_key_placeholder(
    git_text: &str,
    template_text: &str,
    projected_text: &str,
    key: &str,
) -> String {
    let git = analyse(git_text);
    let template = analyse(template_text);
    let mut projected = analyse(projected_text);
    let mut handled = IndexSet::new();
    remove_restored_key_placeholder_in_place(
        &git,
        &template,
        &mut projected,
        key,
        &mut handled,
        false,
        None,
    );
    render_records(&projected.records)
}

pub fn merge_localisation_three_way(
    base_text: &str,
    collaborative_text: &str,
    external_text: &str,
    resolutions: &IndexMap<String, String>,
) -> ThreeWayMergeResult {
    if collaborative_text == external_text {
        return ThreeWayMergeResult {
            text: collaborative_text.to_owned(),
            conflicts: Vec::new(),
            changed: false,
        };
    }

    let base_raw = analyse(base_text);
    let collaborative_raw = analyse(collaborative_text);
    let external_raw = analyse(external_text);
    let mut conflicts = Vec::new();
    let duplicate_keys = all_duplicate_keys(&[&base_raw, &collaborative_raw, &external_raw]);

    let duplicate_count_changed = duplicate_keys.iter().any(|key| {
        duplicate_count(&base_raw, key) != duplicate_count(&collaborative_raw, key)
            || duplicate_count(&base_raw, key) != duplicate_count(&external_raw, key)
    });
    if duplicate_count_changed {
        match resolutions.get(DUPLICATE_KEYS_CONFLICT).map(String::as_str) {
            Some("external") => {
                return ThreeWayMergeResult {
                    text: external_text.to_owned(),
                    conflicts: Vec::new(),
                    changed: external_text != collaborative_text,
                };
            }
            Some("collaborative") => {
                return ThreeWayMergeResult {
                    text: collaborative_text.to_owned(),
                    conflicts: Vec::new(),
                    changed: false,
                };
            }
            _ => {
                let list: Vec<&str> = duplicate_keys.iter().map(String::as_str).collect();
                conflicts.push(LocalisationConflict {
                    key: DUPLICATE_KEYS_CONFLICT.into(),
                    label: format!(
                        "Изменилось количество вхождений ключей: {}",
                        list.join(", ")
                    ),
                    base_line: None,
                    collaborative_line: None,
                    external_line: None,
                });
            }
        }
    }

    let base = occurrence_aware(base_raw, &duplicate_keys);
    let collaborative = occurrence_aware(collaborative_raw, &duplicate_keys);
    let external = occurrence_aware(external_raw, &duplicate_keys);

    let common_keys: IndexSet<String> = base
        .order
        .iter()
        .filter(|k| collaborative.lines.contains_key(*k) && external.lines.contains_key(*k))
        .cloned()
        .collect();
    let base_structure = structure_signature(&base.records, Some(&common_keys));
    let collaborative_structure = structure_signature(&collaborative.records, Some(&common_keys));
    let external_structure = structure_signature(&external.records, Some(&common_keys));
    let collaborative_structure_changed = collaborative_structure != base_structure;
    let external_structure_changed = external_structure != base_structure;

    let mut template_text = collaborative_text;
    if external_structure_changed && !collaborative_structure_changed {
        template_text = external_text;
    } else if external_structure_changed
        && collaborative_structure_changed
        && external_structure != collaborative_structure
    {
        match resolutions.get(FILE_STRUCTURE_KEY).map(String::as_str) {
            Some("external") => template_text = external_text,
            Some(_) => {}
            None => {
                conflicts.push(LocalisationConflict {
                    key: FILE_STRUCTURE_KEY.into(),
                    label: "Структура файла и комментарии".into(),
                    base_line: None,
                    collaborative_line: None,
                    external_line: None,
                });
            }
        }
    }

    let mut all_keys: IndexSet<&str> = IndexSet::new();
    for k in base
        .lines
        .keys()
        .chain(collaborative.lines.keys())
        .chain(external.lines.keys())
    {
        all_keys.insert(k.as_str());
    }
    let mut choices: IndexMap<String, Option<String>> = IndexMap::new();
    for key in all_keys {
        let base_line = base.lines.get(key).cloned();
        let collaborative_line = collaborative.lines.get(key).cloned();
        let external_line = external.lines.get(key).cloned();
        let collaborative_changed = collaborative_line != base_line;
        let external_changed = external_line != base_line;
        let mut chosen = collaborative_line.clone();
        if !collaborative_changed && external_changed {
            chosen = external_line.clone();
        } else if collaborative_changed && !external_changed {
            chosen = collaborative_line.clone();
        } else if collaborative_changed && external_changed && collaborative_line != external_line {
            match resolutions.get(key).map(String::as_str) {
                Some("external") => chosen = external_line.clone(),
                Some("collaborative") => chosen = collaborative_line.clone(),
                _ => {
                    conflicts.push(LocalisationConflict {
                        key: key.to_owned(),
                        label: conflict_label(key),
                        base_line,
                        collaborative_line,
                        external_line,
                    });
                }
            }
        }
        choices.insert(key.to_owned(), chosen);
    }

    let preferred_order = if std::ptr::eq(template_text, external_text) {
        &collaborative.order
    } else {
        &external.order
    };
    let text = render_with_choices(
        template_text,
        &choices,
        preferred_order,
        &IndexSet::new(),
        &duplicate_keys,
    );
    let changed = text != collaborative_text;
    ThreeWayMergeResult {
        text,
        conflicts,
        changed,
    }
}

pub fn localisation_changed_keys(previous_text: &str, current_text: &str) -> IndexSet<String> {
    let previous_raw = analyse(previous_text);
    let current_raw = analyse(current_text);
    let duplicate_keys = all_duplicate_keys(&[&previous_raw, &current_raw]);
    let previous = occurrence_aware(previous_raw, &duplicate_keys);
    let current = occurrence_aware(current_raw, &duplicate_keys);
    let mut changed = IndexSet::new();
    for key in previous.lines.keys().chain(current.lines.keys()) {
        if previous.lines.get(key) != current.lines.get(key) {
            changed.insert(key.clone());
        }
    }
    if previous.non_key_signature != current.non_key_signature {
        changed.insert(FILE_STRUCTURE_KEY.into());
    }
    changed
}

pub fn capture_localisation_variant(
    previous_text: &str,
    current_text: &str,
) -> LocalisationVariant {
    if let Some(local) = single_line_variant(previous_text, current_text) {
        return local;
    }
    let previous_raw = analyse(previous_text);
    let current_raw = analyse(current_text);
    let duplicate_keys = all_duplicate_keys(&[&previous_raw, &current_raw]);
    let previous = occurrence_aware(previous_raw, &duplicate_keys);
    let current = occurrence_aware(current_raw, &duplicate_keys);
    let mut changed: LocalisationVariant = IndexMap::new();
    for key in previous.lines.keys().chain(current.lines.keys()) {
        if previous.lines.get(key) != current.lines.get(key) {
            changed.insert(key.clone(), current.lines.get(key).cloned());
        }
    }
    if previous.non_key_signature != current.non_key_signature {
        changed.insert(FILE_STRUCTURE_KEY.into(), Some(current_text.to_owned()));
    }
    changed
}

pub fn accumulate_localisation_variant(
    git_text: &str,
    variant: &LocalisationVariant,
    previous_text: &str,
    current_text: &str,
    explicit_changes: Option<&LocalisationVariant>,
) -> LocalisationVariant {
    let computed;
    let changes = match explicit_changes {
        Some(c) => c,
        None => {
            computed = capture_localisation_variant(previous_text, current_text);
            &computed
        }
    };
    let mut next = variant.clone();
    let touched: IndexSet<String> = changes
        .keys()
        .filter(|k| k.as_str() != FILE_STRUCTURE_KEY)
        .map(|k| source_key(k).to_owned())
        .collect();
    let occurrence_change = changes
        .keys()
        .chain(variant.keys())
        .any(|k| k.starts_with("occ:"));
    let git = analyse(git_text);
    if !changes.contains_key(FILE_STRUCTURE_KEY)
        && !occurrence_change
        && !touched.iter().any(|k| git.duplicates.contains(k))
    {
        for (key, line) in changes {
            next.insert(key.clone(), line.clone());
        }
        return next;
    }

    let current = analyse(current_text);
    let duplicate_keys = all_duplicate_keys(&[&git, &current]);
    for key in &touched {
        if duplicate_keys.contains(key) {
            if let Some(existing) = next.shift_remove(key) {
                let occ1 = format!("occ:1:{key}");
                next.entry(occ1).or_insert(existing);
            }
        } else {
            let occ1 = format!("occ:1:{key}");
            if !next.contains_key(key)
                && let Some(val) = next.get(&occ1).cloned()
            {
                next.insert(key.clone(), val);
            }
            let to_remove: Vec<String> = next
                .keys()
                .filter(|stored| stored.as_str() != key.as_str() && source_key(stored) == key)
                .cloned()
                .collect();
            for stored in to_remove {
                next.shift_remove(&stored);
            }
        }
        for (changed, line) in changes {
            if source_key(changed) != key {
                continue;
            }
            if !duplicate_keys.contains(key)
                && parse_occurrence_key(changed).is_some_and(|(num, _)| num >= 2)
            {
                continue;
            }
            let id = if duplicate_keys.contains(key) {
                if changed == key {
                    format!("occ:1:{key}")
                } else {
                    changed.clone()
                }
            } else {
                key.clone()
            };
            next.insert(id, line.clone());
        }
    }
    if let Some(structure) = changes.get(FILE_STRUCTURE_KEY) {
        next.insert(FILE_STRUCTURE_KEY.into(), structure.clone());
    }
    next
}

pub fn project_localisation_variant(
    git_text: &str,
    variant: Option<&LocalisationVariant>,
) -> String {
    let git_raw = analyse(git_text);
    let structure = variant
        .and_then(|v| v.get(FILE_STRUCTURE_KEY))
        .and_then(|v| v.as_deref());
    let template = structure.unwrap_or(git_text);
    let template_raw_owned = structure.map(analyse);
    let template_raw = template_raw_owned.as_ref().unwrap_or(&git_raw);

    let mut duplicate_keys = all_duplicate_keys(&[&git_raw, template_raw]);
    if let Some(var) = variant {
        for key in var.keys() {
            if let Some((_, inner)) = parse_occurrence_key(key) {
                duplicate_keys.insert(inner.to_owned());
            }
        }
    }

    let git_raw_order = git_raw.order.clone();
    let template_raw_keys: IndexSet<String> = template_raw.lines.keys().cloned().collect();
    let git = occurrence_aware(git_raw, &duplicate_keys);
    let mut choices: IndexMap<String, Option<String>> = git
        .lines
        .iter()
        .map(|(k, v)| (k.clone(), Some(v.clone())))
        .collect();
    if let Some(var) = variant {
        for (key, line) in var {
            if key == FILE_STRUCTURE_KEY {
                continue;
            }
            if duplicate_keys.contains(key) {
                let occ1 = format!("occ:1:{key}");
                if !var.contains_key(&occ1) {
                    choices.insert(occ1, line.clone());
                }
            } else {
                choices.insert(key.clone(), line.clone());
            }
        }
    }

    let variant_order = template_raw_owned
        .map(|raw| occurrence_aware(raw, &duplicate_keys).order)
        .unwrap_or_default();
    let mut order_set: IndexSet<String> = IndexSet::new();
    for k in &git.order {
        order_set.insert(k.clone());
    }
    for k in variant_order {
        if !git.lines.contains_key(&k) {
            order_set.insert(k);
        }
    }
    if let Some(var) = variant {
        for k in var.keys() {
            if k != FILE_STRUCTURE_KEY && !git.lines.contains_key(k) {
                order_set.insert(k.clone());
            }
        }
    }
    let order: Vec<String> = order_set.into_iter().collect();

    let projected = render_with_choices(
        template,
        &choices,
        &order,
        &IndexSet::new(),
        &duplicate_keys,
    );
    let restored_keys: Vec<&String> = git_raw_order
        .iter()
        .filter(|key| {
            !template_raw_keys.contains(*key)
                && choices.get(*key).and_then(|v| v.as_ref()).is_some()
        })
        .collect();
    if restored_keys.is_empty() {
        return projected;
    }
    let git_parsed = analyse(git_text);
    let template_parsed = analyse(template);
    let mut projected_parsed = analyse(&projected);
    restore_bulk_key_placeholders(
        &git_parsed,
        &template_parsed,
        &mut projected_parsed,
        &restored_keys,
    );
    render_records(&projected_parsed.records)
}

enum BulkGroupMode {
    OnlyDeletedSpacing {
        prefix_len: usize,
        suffix_start: usize,
    },
    General {
        extra_index: Option<usize>,
    },
}

struct BulkGroupPlan {
    git_start: usize,
    git_end: usize,
    projected_start: usize,
    projected_end: usize,
    keys: Vec<String>,
    mode: BulkGroupMode,
}

/// Restores all deleted Git keys across ANY number of disjoint anchor intervals in strict
/// `O(n)` total time (two linear passes over `projected.records` instead of per-group scans/splices).
/// Falls back to sequential restoration when reordered anchors produce overlapping intervals.
fn restore_bulk_key_placeholders(
    git: &Analysis,
    template: &Analysis,
    projected: &mut Analysis,
    restored_keys: &[&String],
) {
    let tables = AnchorTables::build(git, template, projected);
    let mut projected_pos: std::collections::HashMap<&str, usize> =
        std::collections::HashMap::with_capacity(projected.records.len());
    for (idx, rec) in projected.records.iter().enumerate() {
        if let Some(k) = rec.key.as_deref() {
            projected_pos.entry(k).or_insert(idx);
        }
    }

    let mut handled_group_keys: IndexSet<String> = IndexSet::new();
    let mut plans: Vec<BulkGroupPlan> = Vec::new();

    for key in restored_keys {
        let key = key.as_str();
        if handled_group_keys.contains(key)
            || git.duplicates.contains(key)
            || template.duplicates.contains(key)
            || projected.duplicates.contains(key)
            || template.lines.contains_key(key)
        {
            continue;
        }
        let Some(&key_index) = tables.git_pos.get(key) else {
            continue;
        };
        let before = tables.prev_anchor[key_index];
        let after = tables.next_anchor[key_index];

        let git_start = before
            .and_then(|b| tables.git_pos.get(b).copied())
            .map_or(0, |p| p + 1);
        let git_end = after
            .and_then(|a| tables.git_pos.get(a).copied())
            .unwrap_or(git.records.len());
        if git_start > git_end {
            continue;
        }
        let template_start = before
            .and_then(|b| tables.template_pos.get(b).copied())
            .map_or(0, |p| p + 1);
        let template_end = after
            .and_then(|a| tables.template_pos.get(a).copied())
            .unwrap_or(template.records.len());
        if template_start > template_end {
            continue;
        }
        let projected_start = before
            .and_then(|b| projected_pos.get(b).copied())
            .map_or(0, |p| p + 1);
        let projected_end = after
            .and_then(|a| projected_pos.get(a).copied())
            .unwrap_or(projected.records.len());
        if projected_start > projected_end {
            continue;
        }

        let git_gap = &git.records[git_start..git_end];
        let template_gap = &template.records[template_start..template_end];
        let projected_gap = &projected.records[projected_start..projected_end];
        let git_non_keys: Vec<LineRecord> = git_gap
            .iter()
            .filter(|r| r.key.is_none())
            .cloned()
            .collect();
        let template_non_keys: Vec<LineRecord> = template_gap
            .iter()
            .filter(|r| r.key.is_none())
            .cloned()
            .collect();
        let projected_non_keys: Vec<LineRecord> = projected_gap
            .iter()
            .filter(|r| r.key.is_none())
            .cloned()
            .collect();
        let group_keys: Vec<String> = git_gap.iter().filter_map(|r| r.key.clone()).collect();
        let group_key_set: IndexSet<&str> = group_keys.iter().map(String::as_str).collect();

        // Mark all keys of this anchor interval handled so each group is planned at most once.
        for gk in &group_keys {
            handled_group_keys.insert(gk.clone());
        }

        if !group_keys.is_empty()
            && group_keys.iter().all(|cand| {
                !template.lines.contains_key(cand)
                    && !git.duplicates.contains(cand)
                    && !projected.duplicates.contains(cand)
            })
            && template_gap.iter().all(|r| r.key.is_none())
            && projected_gap
                .iter()
                .all(|r| r.key.as_deref().is_none_or(|k| group_key_set.contains(k)))
        {
            let first_key = git_gap.iter().position(|r| r.key.is_some()).unwrap();
            let last_key = git_gap.iter().rposition(|r| r.key.is_some()).unwrap();
            let prefix = &git_gap[..first_key];
            let suffix = &git_gap[last_key + 1..];
            let untouched_edges = template_gap.len() >= prefix.len() + suffix.len()
                && same_records(&template_gap[..prefix.len()], prefix)
                && same_records(&template_gap[template_gap.len() - suffix.len()..], suffix);
            let only_deleted_spacing = git_gap[first_key..=last_key]
                .iter()
                .all(|r| r.key.is_some() || trim_js(&r.content).is_empty());
            if untouched_edges && only_deleted_spacing {
                let middle = &template_gap[prefix.len()..template_gap.len() - suffix.len()];
                if middle.len() <= 1
                    && middle.iter().all(|r| trim_js(&r.content).is_empty())
                    && (same_records(&projected_non_keys, &template_non_keys)
                        || same_records(&projected_non_keys, &git_non_keys))
                {
                    let gap_keys: Vec<String> =
                        projected_gap.iter().filter_map(|r| r.key.clone()).collect();
                    if !gap_keys.is_empty() {
                        plans.push(BulkGroupPlan {
                            git_start,
                            git_end,
                            projected_start,
                            projected_end,
                            keys: gap_keys,
                            mode: BulkGroupMode::OnlyDeletedSpacing {
                                prefix_len: first_key,
                                suffix_start: last_key + 1,
                            },
                        });
                        continue;
                    }
                    // When restored keys were appended outside `projected_gap` (e.g. at EOF by
                    // `render_with_choices`), fall through to `General` so they are pulled into
                    // the gap and placed cleanly relative to `git_gap`.
                }
            }
        }

        let restorable: Vec<&str> = group_keys
            .iter()
            .map(String::as_str)
            .filter(|cand| {
                !template.lines.contains_key(*cand)
                    && !git.duplicates.contains(*cand)
                    && !template.duplicates.contains(*cand)
                    && !projected.duplicates.contains(*cand)
                    && projected.lines.contains_key(*cand)
            })
            .collect();
        if restorable.is_empty() {
            continue;
        }

        let spacing_matches_git = same_records(&projected_non_keys, &git_non_keys);
        let mut extra_index: Option<usize> = None;
        if !spacing_matches_git {
            if template_non_keys.len() != git_non_keys.len() + 1
                || !same_records(&projected_non_keys, &template_non_keys)
            {
                continue;
            }
            extra_index = find_single_extra_blank_index(&template_non_keys, &git_non_keys);
            if extra_index.is_none() {
                continue;
            }
        }

        plans.push(BulkGroupPlan {
            git_start,
            git_end,
            projected_start,
            projected_end,
            keys: restorable.into_iter().map(str::to_owned).collect(),
            mode: BulkGroupMode::General { extra_index },
        });
    }

    if plans.is_empty() {
        return;
    }

    plans.sort_by_key(|p| (p.projected_start, p.projected_end));
    // Partition plans into strictly disjoint intervals (handled in strict O(n) by the 2-pass
    // rebuild below) and overlapping connected components (handled sequentially only for those
    // specific keys so one reordered anchor pair never degrades thousands of disjoint groups).
    let mut overlaps = vec![false; plans.len()];
    let mut max_end = 0usize;
    let mut max_end_idx = 0usize;
    for i in 0..plans.len() {
        if i > 0
            && (plans[i].projected_start < max_end
                || (plans[i].projected_start == plans[i - 1].projected_start
                    && plans[i].projected_end == plans[i - 1].projected_end))
        {
            overlaps[i] = true;
            overlaps[max_end_idx] = true;
            if plans[i].projected_start == plans[i - 1].projected_start
                && plans[i].projected_end == plans[i - 1].projected_end
            {
                overlaps[i - 1] = true;
            }
        }
        if i == 0 || plans[i].projected_end > max_end {
            max_end = plans[i].projected_end;
            max_end_idx = i;
        }
    }

    let mut disjoint_plans: Vec<BulkGroupPlan> = Vec::with_capacity(plans.len());
    let mut overlapping_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (idx, plan) in plans.into_iter().enumerate() {
        if overlaps[idx] {
            for k in plan.keys {
                overlapping_keys.insert(k);
            }
        } else {
            disjoint_plans.push(plan);
        }
    }

    let mut extracted_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    for plan in &disjoint_plans {
        for k in &plan.keys {
            extracted_keys.insert(k.clone());
        }
    }

    // Pass 1 (O(n)): extract all moved keys for strictly disjoint plans into a HashMap while
    // recording an index mapping from old `projected.records` offsets into `base_records`.
    if !disjoint_plans.is_empty() {
        let old_records = std::mem::take(&mut projected.records);
        let mut extracted_records: std::collections::HashMap<String, LineRecord> =
            std::collections::HashMap::with_capacity(extracted_keys.len());
        let mut base_records: Vec<LineRecord> = Vec::with_capacity(old_records.len());
        let mut old_to_base: Vec<usize> = Vec::with_capacity(old_records.len() + 1);
        for rec in old_records {
            old_to_base.push(base_records.len());
            if let Some(ref k) = rec.key
                && extracted_keys.contains(k)
            {
                extracted_records.insert(k.clone(), rec);
                continue;
            }
            base_records.push(rec);
        }
        old_to_base.push(base_records.len());

        // Pass 2 (O(n)): rebuild the final record list in one sequential pass.
        let mut out: Vec<LineRecord> =
            Vec::with_capacity(base_records.len() + extracted_records.len());
        let mut cursor = 0usize;
        for plan in disjoint_plans {
            let mapped_start = old_to_base[plan.projected_start];
            let mapped_end = old_to_base[plan.projected_end];
            if mapped_start > cursor {
                out.extend_from_slice(&base_records[cursor..mapped_start]);
            }
            let git_gap = &git.records[plan.git_start..plan.git_end];
            match plan.mode {
                BulkGroupMode::OnlyDeletedSpacing {
                    prefix_len,
                    suffix_start,
                } => {
                    let mut has_any = false;
                    let mut replacement = Vec::with_capacity(git_gap.len());
                    for rec in git_gap {
                        match &rec.key {
                            None => replacement.push(rec.clone()),
                            Some(k) => {
                                if let Some(restored_rec) = extracted_records.remove(k) {
                                    has_any = true;
                                    replacement.push(restored_rec);
                                }
                            }
                        }
                    }
                    if has_any {
                        out.extend(replacement);
                    } else {
                        out.extend_from_slice(&git_gap[..prefix_len]);
                        out.extend_from_slice(&git_gap[suffix_start..]);
                    }
                }
                BulkGroupMode::General { extra_index } => {
                    let raw_gap = &base_records[mapped_start..mapped_end];
                    let mut gap_base: Vec<LineRecord> = Vec::with_capacity(raw_gap.len());
                    let mut seen_non_key = 0usize;
                    for rec in raw_gap {
                        if rec.key.is_none() {
                            if extra_index == Some(seen_non_key) {
                                seen_non_key += 1;
                                continue;
                            }
                            seen_non_key += 1;
                        }
                        gap_base.push(rec.clone());
                    }
                    let mut non_key_positions: Vec<usize> = Vec::new();
                    let mut existing_key_positions: std::collections::HashMap<&str, Vec<usize>> =
                        std::collections::HashMap::new();
                    for (pos, rec) in gap_base.iter().enumerate() {
                        if let Some(k) = rec.key.as_deref() {
                            existing_key_positions.entry(k).or_default().push(pos);
                        } else {
                            non_key_positions.push(pos);
                        }
                    }
                    let mut insert_before_all: Vec<LineRecord> = Vec::new();
                    let mut insert_after_pos: Vec<Vec<LineRecord>> =
                        vec![Vec::new(); gap_base.len()];
                    let mut ins_cursor: isize = -1;
                    let mut non_key_ordinal = 0usize;
                    let mut existing_key_ordinals: std::collections::HashMap<&str, usize> =
                        std::collections::HashMap::new();
                    for rec in git_gap {
                        if let Some(rec_key) = rec.key.as_deref() {
                            if let Some(restored_rec) = extracted_records.remove(rec_key) {
                                if ins_cursor < 0 {
                                    insert_before_all.push(restored_rec);
                                } else {
                                    insert_after_pos[ins_cursor as usize].push(restored_rec);
                                }
                            } else {
                                let ordinal = existing_key_ordinals.entry(rec_key).or_insert(0);
                                let idx = *ordinal;
                                *ordinal += 1;
                                if let Some(&pos) = existing_key_positions
                                    .get(rec_key)
                                    .and_then(|list| list.get(idx))
                                {
                                    ins_cursor = ins_cursor.max(pos as isize);
                                }
                            }
                        } else {
                            if let Some(&pos) = non_key_positions.get(non_key_ordinal) {
                                ins_cursor = ins_cursor.max(pos as isize);
                            }
                            non_key_ordinal += 1;
                        }
                    }
                    out.extend(insert_before_all);
                    for (pos, rec) in gap_base.into_iter().enumerate() {
                        out.push(rec);
                        out.append(&mut insert_after_pos[pos]);
                    }
                }
            }
            cursor = mapped_end;
        }
        if cursor < base_records.len() {
            out.extend_from_slice(&base_records[cursor..]);
        }
        for (_, rec) in extracted_records {
            out.push(rec);
        }
        projected.records = out;
    }

    if !overlapping_keys.is_empty() {
        let mut seq_handled = IndexSet::new();
        for key in restored_keys {
            if overlapping_keys.contains(key.as_str()) {
                remove_restored_key_placeholder_in_place(
                    git,
                    template,
                    projected,
                    key,
                    &mut seq_handled,
                    false,
                    Some(&tables),
                );
            }
        }
    }
}

pub fn localisation_variant_conflicts(
    git_text: &str,
    variants: &[(String, LocalisationVariant)],
    owner_names: &IndexMap<String, String>,
) -> Vec<VariantConflict> {
    let git_raw = analyse(git_text);
    let mut duplicate_keys = git_raw.duplicates.clone();
    for (_, variant) in variants {
        for key in variant.keys() {
            if let Some((_, inner)) = parse_occurrence_key(key) {
                duplicate_keys.insert(inner.to_owned());
            }
        }
    }
    let git = occurrence_aware(git_raw, &duplicate_keys);
    let mut by_key: IndexMap<String, Vec<AuthorVariantItem>> = IndexMap::new();
    for (author_id, variant) in variants {
        for (stored, line) in variant {
            if stored == FILE_STRUCTURE_KEY {
                continue;
            }
            let key = if duplicate_keys.contains(stored) {
                format!("occ:1:{stored}")
            } else {
                stored.clone()
            };
            if key != *stored && variant.contains_key(&key) {
                continue;
            }
            if line.as_deref() == git.lines.get(&key).map(String::as_str) {
                continue;
            }
            let author = owner_names
                .get(author_id)
                .cloned()
                .unwrap_or_else(|| "Unknown".into());
            by_key.entry(key).or_default().push(AuthorVariantItem {
                author_id: author_id.clone(),
                author,
                line: line.clone(),
            });
        }
    }
    by_key
        .into_iter()
        .filter(|(_, items)| {
            let distinct: IndexSet<&Option<String>> = items.iter().map(|i| &i.line).collect();
            distinct.len() > 1
        })
        .map(|(key, items)| VariantConflict {
            base_line: git.lines.get(&key).cloned(),
            key,
            variants: items,
        })
        .collect()
}

pub fn project_localisation_ownership(
    git_text: &str,
    current_text: &str,
    ownership: &IndexMap<String, String>,
    user_id: &str,
) -> String {
    let git_raw = analyse(git_text);
    let current_raw = analyse(current_text);
    let duplicate_keys = all_duplicate_keys(&[&git_raw, &current_raw]);
    let git = occurrence_aware(git_raw, &duplicate_keys);
    let current = occurrence_aware(current_raw, &duplicate_keys);
    let mut choices: IndexMap<String, Option<String>> = IndexMap::new();
    for key in git.lines.keys().chain(current.lines.keys()) {
        let chosen = if ownership.get(key).map(String::as_str) == Some(user_id) {
            current.lines.get(key).cloned()
        } else {
            git.lines.get(key).cloned()
        };
        choices.insert(key.clone(), chosen);
    }
    let template = if ownership.get(FILE_STRUCTURE_KEY).map(String::as_str) == Some(user_id) {
        current_text
    } else {
        git_text
    };
    let mut order = git.order.clone();
    for key in &current.order {
        if !git.lines.contains_key(key) {
            order.push(key.clone());
        }
    }
    render_with_choices(
        template,
        &choices,
        &order,
        &IndexSet::new(),
        &duplicate_keys,
    )
}

#[derive(Clone)]
struct RecordEntry {
    line: String,
    line_number: usize,
}

fn keyed_records(analysis: &Analysis) -> IndexMap<String, RecordEntry> {
    let mut result = IndexMap::new();
    for (index, rec) in analysis.records.iter().enumerate() {
        if let Some(key) = &rec.key {
            result.entry(key.clone()).or_insert(RecordEntry {
                line: rec.content.clone(),
                line_number: index + 1,
            });
        }
    }
    result
}

fn occurrences(analysis: &Analysis) -> IndexMap<String, Vec<RecordEntry>> {
    let mut result: IndexMap<String, Vec<RecordEntry>> = IndexMap::new();
    for (index, rec) in analysis.records.iter().enumerate() {
        if let Some(key) = &rec.key {
            result.entry(key.clone()).or_default().push(RecordEntry {
                line: rec.content.clone(),
                line_number: index + 1,
            });
        }
    }
    result
}

pub fn localisation_has_duplicate_keys(texts: &[&str]) -> bool {
    texts
        .iter()
        .any(|value| !analyse(value).duplicates.is_empty())
}

pub fn localisation_selection_changes(
    git_text: &str,
    shared_text: &str,
    local_text: &str,
) -> SelectionChanges {
    let git = analyse(git_text);
    let shared = analyse(shared_text);
    let local = analyse(local_text);
    let duplicate_keys = all_duplicate_keys(&[&git, &shared, &local]);
    let git_records = keyed_records(&git);
    let shared_records = keyed_records(&shared);
    let local_records = keyed_records(&local);
    let git_occurrences = occurrences(&git);
    let shared_occurrences = occurrences(&shared);
    let local_occurrences = occurrences(&local);

    let structural_keys: IndexSet<String> = git
        .order
        .iter()
        .filter(|k| shared.lines.contains_key(*k))
        .cloned()
        .collect();
    let git_structure = structure_signature(&git.records, Some(&structural_keys));
    let shared_structure = structure_signature(&shared.records, Some(&structural_keys));
    let local_structure = structure_signature(&local.records, Some(&structural_keys));
    let maximum_line = shared.records.len().max(1);

    let mut all_keys: IndexSet<&str> = IndexSet::new();
    for k in git
        .lines
        .keys()
        .chain(shared.lines.keys())
        .chain(local.lines.keys())
    {
        all_keys.insert(k.as_str());
    }

    let mut entries = Vec::new();
    let mut ambiguous_keys: Vec<String> = Vec::new();

    for key in all_keys {
        if duplicate_keys.contains(key) {
            let git_items = git_occurrences.get(key).map(Vec::as_slice).unwrap_or(&[]);
            let shared_items = shared_occurrences
                .get(key)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let local_items = local_occurrences.get(key).map(Vec::as_slice).unwrap_or(&[]);
            if git_items.len() != shared_items.len() || git_items.len() != local_items.len() {
                ambiguous_keys.push(key.to_owned());
                continue;
            }
            for index in 0..git_items.len() {
                let git_line = &git_items[index].line;
                let shared_line = &shared_items[index].line;
                let local_line = &local_items[index].line;
                if git_line == shared_line && local_line == git_line {
                    continue;
                }
                let state = if local_line == shared_line {
                    SelectionState::Included
                } else if local_line == git_line {
                    SelectionState::Excluded
                } else {
                    SelectionState::Custom
                };
                let kind = if git_line == shared_line {
                    SelectionKind::LocalOnly
                } else {
                    SelectionKind::Modified
                };
                entries.push(SelectionChangeEntry {
                    id: format!("occ:{}:{key}", index + 1),
                    key: key.to_owned(),
                    label: format!("{key} · вхождение {}/{}", index + 1, git_items.len()),
                    line_number: shared_items[index].line_number.clamp(1, maximum_line),
                    git_line: Some(git_line.clone()),
                    shared_line: Some(shared_line.clone()),
                    local_line: Some(local_line.clone()),
                    state,
                    kind,
                });
            }
            continue;
        }

        let git_line = git.lines.get(key).cloned();
        let shared_line = shared.lines.get(key).cloned();
        let local_line = local.lines.get(key).cloned();
        if git_line == shared_line && local_line == git_line {
            continue;
        }
        let state = if local_line == shared_line {
            SelectionState::Included
        } else if local_line == git_line {
            SelectionState::Excluded
        } else {
            SelectionState::Custom
        };
        let source_line = shared_records
            .get(key)
            .or_else(|| git_records.get(key))
            .map_or(1, |r| r.line_number);
        let kind = if git_line == shared_line {
            SelectionKind::LocalOnly
        } else if git_line.is_none() {
            SelectionKind::Added
        } else if shared_line.is_none() {
            SelectionKind::Deleted
        } else {
            SelectionKind::Modified
        };
        entries.push(SelectionChangeEntry {
            id: format!("key:{key}"),
            key: key.to_owned(),
            label: key.to_owned(),
            line_number: source_line.clamp(1, maximum_line),
            git_line,
            shared_line,
            local_line: local_records
                .get(key)
                .map(|r| r.line.clone())
                .or(local_line),
            state,
            kind,
        });
    }

    entries.sort_by_key(|entry| entry.line_number);
    let duplicate_counts_match = duplicate_keys.iter().all(|key| {
        duplicate_count(&git, key) == duplicate_count(&shared, key)
            && duplicate_count(&git, key) == duplicate_count(&local, key)
    });
    let local_only_structure =
        git_structure == shared_structure && local_structure != git_structure;
    if (duplicate_keys.is_empty() && (git_structure != shared_structure || local_only_structure))
        || (local_only_structure && duplicate_counts_match)
    {
        let state = if local_only_structure {
            SelectionState::Custom
        } else if local_structure == shared_structure {
            SelectionState::Included
        } else if local_structure == git_structure {
            SelectionState::Excluded
        } else {
            SelectionState::Custom
        };
        entries.insert(
            0,
            SelectionChangeEntry {
                id: FILE_STRUCTURE_KEY.into(),
                key: FILE_STRUCTURE_KEY.into(),
                label: "Структура файла и отдельные комментарии".into(),
                line_number: 1,
                git_line: None,
                shared_line: None,
                local_line: None,
                state,
                kind: SelectionKind::Structure,
            },
        );
    }

    let blocked_reason = if !ambiguous_keys.is_empty() {
        format!(
            "Нельзя сопоставить вхождения ключей с разным количеством повторов: {}. Остальные изменения доступны.",
            ambiguous_keys.join(", ")
        )
    } else if !duplicate_keys.is_empty() && git_structure != shared_structure {
        "Структуру файла с повторяющимися ключами нельзя выбрать построчно; изменения ключей доступны.".into()
    } else {
        String::new()
    };

    SelectionChanges {
        entries,
        blocked_reason,
    }
}

pub fn set_localisation_selection(
    git_text: &str,
    shared_text: &str,
    local_text: &str,
    change_id: &str,
    include: bool,
) -> Result<String, String> {
    let git = analyse(git_text);
    let shared = analyse(shared_text);
    let mut local = analyse(local_text);
    let duplicate_keys = all_duplicate_keys(&[&git, &shared, &local]);

    if change_id.starts_with("occ:") {
        let Some((num, key)) = parse_occurrence_key(change_id) else {
            return Err("Unknown local-file occurrence".into());
        };
        let index = num - 1;
        if !duplicate_keys.contains(key) {
            return Err("The selected localisation key is not repeated".into());
        }
        let git_items = occurrences(&git);
        let shared_items = occurrences(&shared);
        let local_items = occurrences(&local);
        let git_list = git_items.get(key).map(Vec::as_slice).unwrap_or(&[]);
        let shared_list = shared_items.get(key).map(Vec::as_slice).unwrap_or(&[]);
        let local_list = local_items.get(key).map(Vec::as_slice).unwrap_or(&[]);
        if git_list.len() != shared_list.len()
            || git_list.len() != local_list.len()
            || index >= git_list.len()
        {
            return Err("Local-file occurrences cannot be matched".into());
        }
        if git_list[index].line == shared_list[index].line
            && local_list[index].line == git_list[index].line
        {
            return Err("The shared change is no longer current".into());
        }
        let position = local_list[index].line_number - 1;
        local.records[position].content = if include {
            shared_list[index].line.clone()
        } else {
            git_list[index].line.clone()
        };
        return Ok(render_records(&local.records));
    }

    if change_id == FILE_STRUCTURE_KEY {
        let structural_keys: IndexSet<String> = git
            .order
            .iter()
            .filter(|k| shared.lines.contains_key(*k))
            .cloned()
            .collect();
        let git_structure = structure_signature(&git.records, Some(&structural_keys));
        let shared_structure = structure_signature(&shared.records, Some(&structural_keys));
        let local_structure = structure_signature(&local.records, Some(&structural_keys));
        if git_structure == shared_structure {
            if local_structure == git_structure {
                return Err("The local structure already matches Git".into());
            }
            if duplicate_keys.iter().any(|key| {
                duplicate_count(&git, key) != duplicate_count(&shared, key)
                    || duplicate_count(&git, key) != duplicate_count(&local, key)
            }) {
                return Err(
                    "File structure is ambiguous because a localisation key is repeated".into(),
                );
            }
            let mut variant = capture_localisation_variant(git_text, local_text);
            variant.shift_remove(change_id);
            return Ok(project_localisation_variant(git_text, Some(&variant)));
        }
        if !duplicate_keys.is_empty() {
            return Err(
                "File structure is ambiguous because a localisation key is repeated".into(),
            );
        }
        let mut variant = capture_localisation_variant(git_text, local_text);
        if include {
            variant.insert(change_id.to_owned(), Some(shared_text.to_owned()));
        } else {
            variant.shift_remove(change_id);
        }
        return Ok(project_localisation_variant(git_text, Some(&variant)));
    }

    let Some(key) = change_id.strip_prefix("key:") else {
        return Err("Unknown local-file change".into());
    };
    if duplicate_keys.contains(key) {
        return Err("The selected localisation key is repeated".into());
    }
    if git.lines.get(key) == shared.lines.get(key) && local.lines.get(key) == git.lines.get(key) {
        return Err("The shared change is no longer current".into());
    }
    let mut choices: IndexMap<String, Option<String>> = local
        .lines
        .iter()
        .map(|(k, v)| (k.clone(), Some(v.clone())))
        .collect();
    let replacement = if include {
        shared.lines.get(key).cloned()
    } else {
        git.lines.get(key).cloned()
    };
    choices.insert(key.to_owned(), replacement);

    let mut preferred: IndexSet<String> = IndexSet::new();
    if include {
        for k in &shared.order {
            preferred.insert(k.clone());
        }
        for k in &git.order {
            preferred.insert(k.clone());
        }
    } else {
        for k in &git.order {
            preferred.insert(k.clone());
        }
        for k in &shared.order {
            preferred.insert(k.clone());
        }
    }
    for k in &local.order {
        preferred.insert(k.clone());
    }
    let preferred_vec: Vec<String> = preferred.into_iter().collect();

    let projected = render_with_choices(
        local_text,
        &choices,
        &preferred_vec,
        &duplicate_keys,
        &IndexSet::new(),
    );
    if git.lines.contains_key(key) && !shared.lines.contains_key(key) {
        Ok(remove_restored_key_placeholder(
            git_text,
            shared_text,
            &projected,
            key,
        ))
    } else {
        Ok(projected)
    }
}

#[cfg(test)]
mod stage3e2_perf_tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn restores_thousands_of_keys_with_internal_comments_in_linear_time() {
        let mut git_lines = vec![
            "l_russian:".to_owned(),
            " anchor_before:0 \"Before\"".to_owned(),
        ];
        for i in 0..1200 {
            git_lines.push(format!(" k_a_{i:04}:0 \"ValA {i}\""));
        }
        git_lines.push(" # split comment inside gap".to_owned());
        for i in 0..1200 {
            git_lines.push(format!(" k_b_{i:04}:0 \"ValB {i}\""));
        }
        git_lines.push(" anchor_after:0 \"After\"".to_owned());
        let git_text = git_lines.join("\n");

        // Template deleted all 2400 keys in the gap while keeping the internal `# split` comment.
        let template_text = [
            "l_russian:",
            " anchor_before:0 \"Before\"",
            " # split comment inside gap",
            " anchor_after:0 \"After\"",
        ]
        .join("\n");

        // Variant restores all 2400 keys via `apply_personal_variant` (empty variant keeps Git values).
        let mut variant = LocalisationVariant::new();
        variant.insert(FILE_STRUCTURE_KEY.to_owned(), Some(template_text));

        let started = Instant::now();
        let projected = project_localisation_variant(&git_text, Some(&variant));
        let elapsed = started.elapsed();

        assert_eq!(projected, git_text);
        assert!(
            elapsed.as_secs() < 5,
            "restoring 2400 keys with an internal comment must run in linear time, took {elapsed:?}"
        );
    }

    #[test]
    fn single_key_selection_preserves_local_neighbour_order() {
        let git_text = [
            "l_russian:",
            " P:0 \"P\"",
            " A:0 \"A\"",
            " # split",
            " B:0 \"B\"",
            " C:0 \"C\"",
            " Q:0 \"Q\"",
        ]
        .join("\n");
        let shared_text = ["l_russian:", " P:0 \"P\"", " # split", " Q:0 \"Q\""].join("\n");
        let local_text = [
            "l_russian:",
            " P:0 \"P\"",
            " # split",
            " C:0 \"C\"",
            " B:0 \"B\"",
            " Q:0 \"Q\"",
        ]
        .join("\n");

        // Excluding `key:A` restores `A` before `# split`, while preserving local `C, B` order.
        let next = set_localisation_selection(&git_text, &shared_text, &local_text, "key:A", false)
            .unwrap();
        let expected = [
            "l_russian:",
            " P:0 \"P\"",
            " A:0 \"A\"",
            " # split",
            " C:0 \"C\"",
            " B:0 \"B\"",
            " Q:0 \"Q\"",
        ]
        .join("\n");
        assert_eq!(
            next, expected,
            "single-key set_localisation_selection must not reorder untouched local neighbours C, B"
        );
    }

    #[test]
    fn restores_mixed_group_with_added_template_key_and_long_tail_in_linear_time() {
        let mut git_lines = vec![
            "l_russian:".to_owned(),
            " anchor_before:0 \"Before\"".to_owned(),
        ];
        for i in 0..1000 {
            git_lines.push(format!(" k_a_{i:04}:0 \"ValA {i}\""));
        }
        git_lines.push(" # split comment".to_owned());
        for i in 0..1000 {
            git_lines.push(format!(" k_b_{i:04}:0 \"ValB {i}\""));
        }
        git_lines.push(" anchor_after:0 \"After\"".to_owned());
        for i in 0..2500 {
            git_lines.push(format!(" tail_{i:04}:0 \"Tail {i}\""));
        }
        let git_text = git_lines.join("\n");

        // Template deletes all 2000 keys in the gap, keeps `# split comment`, AND adds a new key inside the gap.
        let mut template_lines = vec![
            "l_russian:".to_owned(),
            " anchor_before:0 \"Before\"".to_owned(),
            " # split comment".to_owned(),
            " added_in_gap:0 \"Added\"".to_owned(),
            " anchor_after:0 \"After\"".to_owned(),
        ];
        for i in 0..2500 {
            template_lines.push(format!(" tail_{i:04}:0 \"Tail {i}\""));
        }
        let template_text = template_lines.join("\n");

        let mut variant = LocalisationVariant::new();
        variant.insert(FILE_STRUCTURE_KEY.to_owned(), Some(template_text));
        variant.insert(
            "added_in_gap".to_owned(),
            Some(" added_in_gap:0 \"Added\"".to_owned()),
        );

        let started = Instant::now();
        let projected = project_localisation_variant(&git_text, Some(&variant));
        let elapsed = started.elapsed();

        assert!(
            elapsed.as_secs() < 3,
            "mixed group with added key and long tail must complete in linear time, took {elapsed:?}"
        );
        let pos_a0 = projected.find("k_a_0000").unwrap();
        let pos_a999 = projected.find("k_a_0999").unwrap();
        let pos_split = projected.find("# split comment").unwrap();
        let pos_b0 = projected.find("k_b_0000").unwrap();
        let pos_b999 = projected.find("k_b_0999").unwrap();
        let pos_added = projected.find("added_in_gap").unwrap();
        let pos_after = projected.find("anchor_after").unwrap();
        assert!(pos_a0 < pos_a999 && pos_a999 < pos_split);
        assert!(pos_split < pos_b0 && pos_b0 < pos_b999);
        assert!(pos_added < pos_after);
    }

    #[test]
    fn single_key_selection_restores_deleted_blank_separator_before_comment_section() {
        let git_text = [
            "l_russian:",
            " P:0 \"P\"",
            " A:0 \"A\"",
            "",
            " B:0 \"B\"",
            " # section",
            " Q:0 \"Q\"",
        ]
        .join("\n");
        let shared_text = ["l_russian:", " P:0 \"P\"", " # section", " Q:0 \"Q\""].join("\n");
        let local_text = shared_text.clone();

        // Excluding `key:A` must restore `A` and its separator BEFORE `# section`, matching `merge.mts:336-375`.
        let next = set_localisation_selection(&git_text, &shared_text, &local_text, "key:A", false)
            .unwrap();
        let pos_p = next.find("P:0").unwrap();
        let pos_a = next.find("A:0").unwrap();
        let pos_section = next.find("# section").unwrap();
        let pos_q = next.find("Q:0").unwrap();
        assert!(
            pos_p < pos_a && pos_a < pos_section && pos_section < pos_q,
            "restored key A must precede `# section`, got:\n{next}"
        );
    }

    #[test]
    fn restores_thousands_of_interleaved_groups_in_linear_time() {
        let mut git_lines = vec!["l_russian:".to_owned()];
        let mut template_lines = vec!["l_russian:".to_owned()];
        for i in 0..3000 {
            let anchor = format!(" anchor_{i:04}:0 \"Keep {i}\"");
            let deleted = format!(" del_{i:04}:0 \"Deleted {i}\"");
            git_lines.push(anchor.clone());
            git_lines.push(deleted);
            template_lines.push(anchor);
        }
        git_lines.push(" anchor_end:0 \"End\"".to_owned());
        template_lines.push(" anchor_end:0 \"End\"".to_owned());
        let git_text = git_lines.join("\n");
        let template_text = template_lines.join("\n");

        let mut variant = LocalisationVariant::new();
        variant.insert(FILE_STRUCTURE_KEY.to_owned(), Some(template_text));

        let started = Instant::now();
        let projected = project_localisation_variant(&git_text, Some(&variant));
        let elapsed = started.elapsed();

        assert_eq!(projected, git_text);
        assert!(
            elapsed.as_secs() < 3,
            "3000 interleaved groups must restore in linear time, took {elapsed:?}"
        );
    }

    #[test]
    fn restores_overlapping_reordered_groups_without_gluing_last_line() {
        // Regression #1: `P A Q R C S` in Git/local vs `P R Q S` in shared without trailing `\n`.
        let git_text =
            "l_russian:\n P:0 \"P\"\n A:0 \"A\"\n Q:0 \"Q\"\n R:0 \"R\"\n C:0 \"C\"\n S:0 \"S\"";
        let shared_text = "l_russian:\n P:0 \"P\"\n R:0 \"R\"\n Q:0 \"Q\"\n S:0 \"S\"";
        let next =
            set_localisation_selection(git_text, shared_text, git_text, FILE_STRUCTURE_KEY, true)
                .unwrap();
        assert!(
            !next.contains("S:0 \"S\" C:0") && !next.contains("\"S\" C:0"),
            "must never glue declarations onto the last line: {next:?}"
        );
        for key in ["P:0", "A:0", "Q:0", "R:0", "C:0", "S:0"] {
            assert!(next.contains(key), "missing {key} in:\n{next}");
        }
    }

    #[test]
    fn finds_extra_blank_after_thousands_of_blank_lines_in_linear_time() {
        // Regression #15: thousands of blank lines + comment + extra blank in template must be O(n).
        let mut git_lines = vec!["l_russian:".to_owned(), " P:0 \"P\"".to_owned()];
        let mut tpl_lines = vec!["l_russian:".to_owned(), " P:0 \"P\"".to_owned()];
        for _ in 0..4000 {
            git_lines.push(String::new());
            tpl_lines.push(String::new());
        }
        git_lines.push(" # comment".to_owned());
        git_lines.push(" A:0 \"A\"".to_owned());
        git_lines.push(" Q:0 \"Q\"".to_owned());
        tpl_lines.push(" # comment".to_owned());
        tpl_lines.push(String::new());
        tpl_lines.push(" Q:0 \"Q\"".to_owned());
        let git_text = git_lines.join("\n");
        let tpl_text = tpl_lines.join("\n");

        let mut variant = LocalisationVariant::new();
        variant.insert(FILE_STRUCTURE_KEY.to_owned(), Some(tpl_text));
        let started = Instant::now();
        let projected = project_localisation_variant(&git_text, Some(&variant));
        let elapsed = started.elapsed();

        assert!(projected.contains("A:0 \"A\""));
        assert!(
            elapsed.as_secs() < 2,
            "extra blank search must run in linear time, took {elapsed:?}"
        );
    }

    #[test]
    fn single_overlap_does_not_degrade_thousands_of_disjoint_groups_to_quadratic() {
        // Regression 3E-7 #11: `P A Q R C S` vs `P R Q S` overlap alongside 2500 disjoint groups.
        let mut git_lines = vec![
            "l_russian:".to_owned(),
            " P:0 \"P\"".to_owned(),
            " A:0 \"A\"".to_owned(),
            " Q:0 \"Q\"".to_owned(),
            " R:0 \"R\"".to_owned(),
            " C:0 \"C\"".to_owned(),
            " S:0 \"S\"".to_owned(),
        ];
        let mut tpl_lines = vec![
            "l_russian:".to_owned(),
            " P:0 \"P\"".to_owned(),
            " R:0 \"R\"".to_owned(),
            " Q:0 \"Q\"".to_owned(),
            " S:0 \"S\"".to_owned(),
        ];
        for i in 0..2500 {
            let anchor = format!(" anc_{i:04}:0 \"Keep {i}\"");
            let deleted = format!(" del_{i:04}:0 \"Del {i}\"");
            git_lines.push(anchor.clone());
            git_lines.push(deleted);
            tpl_lines.push(anchor);
        }
        git_lines.push(" anc_end:0 \"End\"".to_owned());
        tpl_lines.push(" anc_end:0 \"End\"".to_owned());
        let git_text = git_lines.join("\n");
        let tpl_text = tpl_lines.join("\n");

        let mut variant = LocalisationVariant::new();
        variant.insert(FILE_STRUCTURE_KEY.to_owned(), Some(tpl_text));
        let started = Instant::now();
        let projected = project_localisation_variant(&git_text, Some(&variant));
        let elapsed = started.elapsed();

        assert!(projected.contains("A:0 \"A\""));
        assert!(projected.contains("C:0 \"C\""));
        assert!(projected.contains("del_0000:0 \"Del 0\""));
        assert!(projected.contains("del_2499:0 \"Del 2499\""));
        assert!(
            elapsed.as_secs() < 3,
            "single overlap plus 2500 disjoint groups must stay linear, took {elapsed:?}"
        );
    }
}
