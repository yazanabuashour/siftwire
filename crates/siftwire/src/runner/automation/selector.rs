use std::collections::HashSet;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::state::{
    is_regular_file_no_follow, open_private_write, parse_single_json, write_atomic,
    write_json_atomic,
};
use super::{AutomationError, now_utc_z, scrub_child_env};

const SELECTION_RECEIPT_SCHEMA: &str = "siftwire-selection-receipt/v1";
const EDITORIAL_ITEM_KEYS: &[&str] = &[
    "title",
    "summary",
    "url",
    "source_key",
    "source_label",
    "kind",
    "section",
    "threshold",
    "priority_rank",
    "published_at",
    "outlet",
];
const PROJECTION_KEYS: &[&str] = &[
    "runner_protocol",
    "capabilities",
    "run_id",
    "candidate_slots",
    "must_include",
    "candidates",
    "sports_updates",
    "previous_briefs",
    "recent_sent",
    "health_footnote",
    "reader_priorities",
];
const SPORTS_UPDATE_KEYS: &[&str] = &[
    "source_key",
    "source_label",
    "status",
    "title",
    "competition",
    "starts_at",
];
const RECENT_SENT_KEYS: &[&str] = &["title", "url", "sent_at"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectionFile {
    candidate_indexes: Vec<usize>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum SelectionMode {
    Scheduled,
    Replay,
}

impl SelectionMode {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::Replay => "replay",
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum SelectionOrigin {
    Agent,
    Resumed,
    NoCandidates,
    NoCapacity,
}

impl SelectionOrigin {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Resumed => "resumed",
            Self::NoCandidates => "no_candidates",
            Self::NoCapacity => "no_capacity",
        }
    }
}

pub(super) fn build_editorial_projection(brief: &Map<String, Value>) -> Value {
    let mut projection = Map::new();
    for &key in PROJECTION_KEYS {
        if let Some(value) = brief.get(key) {
            projection.insert(key.to_owned(), value.clone());
        }
    }
    projection.insert(
        "input_kind".to_owned(),
        Value::String("editorial_projection".to_owned()),
    );
    if let Some(Value::Array(items)) = projection.get_mut("must_include") {
        *items = items.iter().map(project_editorial_item).collect();
    }
    if let Some(Value::Array(items)) = projection.get_mut("candidates") {
        *items = items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let mut projected = project_editorial_item(item);
                if let Some(object) = projected.as_object_mut() {
                    object.insert("candidate_index".to_owned(), json!(index));
                }
                projected
            })
            .collect();
    }
    if let Some(Value::Array(updates)) = projection.get_mut("sports_updates") {
        *updates = updates
            .iter()
            .map(|entry| filter_object_keys(entry, SPORTS_UPDATE_KEYS))
            .collect();
    }
    if let Some(Value::Array(recent)) = projection.get_mut("recent_sent") {
        *recent = recent
            .iter()
            .map(|entry| filter_object_keys(entry, RECENT_SENT_KEYS))
            .collect();
    }
    Value::Object(projection)
}

fn project_editorial_item(item: &Value) -> Value {
    let mut projected = filter_object_keys(item, EDITORIAL_ITEM_KEYS);
    if let Some(object) = projected.as_object_mut()
        && object
            .get("summary")
            .and_then(Value::as_str)
            .is_some_and(|summary| summary.contains("news.google.com/rss/articles/"))
    {
        object.remove("summary");
    }
    projected
}

fn filter_object_keys(value: &Value, allowed: &[&str]) -> Value {
    let Some(object) = value.as_object() else {
        return value.clone();
    };
    let mut filtered = Map::new();
    for (key, entry) in object {
        if allowed.contains(&key.as_str()) {
            filtered.insert(key.clone(), entry.clone());
        }
    }
    Value::Object(filtered)
}

pub(super) fn validate_candidate_indexes(
    indexes: &[usize],
    candidate_count: usize,
    candidate_slots: usize,
) -> bool {
    if indexes.len() > candidate_slots {
        return false;
    }
    let mut seen = HashSet::with_capacity(indexes.len());
    indexes
        .iter()
        .all(|&index| index < candidate_count && seen.insert(index))
}

pub(super) fn validate_selection_bytes(
    bytes: &[u8],
    candidate_count: usize,
    candidate_slots: usize,
) -> Option<Vec<usize>> {
    let selection = parse_single_json::<SelectionFile>(bytes).ok()?;
    validate_candidate_indexes(
        &selection.candidate_indexes,
        candidate_count,
        candidate_slots,
    )
    .then_some(selection.candidate_indexes)
}

pub(super) struct SelectContext<'a> {
    pub agent_run_bin: &'a Path,
    pub render_prompt_dir: &'a Path,
    pub prompt_snapshot: &'a Path,
    pub run_dir: &'a Path,
    pub brief: &'a Map<String, Value>,
    pub mode: SelectionMode,
    pub resumed_indexes: Option<&'a [usize]>,
}

pub(super) fn select_candidates(
    context: &SelectContext<'_>,
) -> Result<(Vec<usize>, SelectionOrigin), AutomationError> {
    let selection_path = context.run_dir.join("selection.json");
    let candidate_count = brief_candidates_len(context.brief);
    let candidate_slots = brief_candidate_slots(context.brief);

    if context.mode == SelectionMode::Scheduled
        && let Some(resumed) = context.resumed_indexes
    {
        if !validate_candidate_indexes(resumed, candidate_count, candidate_slots) {
            return Err(AutomationError::software(format!(
                "invalid persisted candidate selection; evidence: {}",
                context.run_dir.display()
            )));
        }
        write_json_atomic(&selection_path, &json!({ "candidate_indexes": resumed })).map_err(
            |error| AutomationError::fail(format!("write resumed selection: {error:#}")),
        )?;
        return Ok((resumed.to_vec(), SelectionOrigin::Resumed));
    }

    if candidate_count == 0 || candidate_slots == 0 {
        let origin = if candidate_count == 0 {
            SelectionOrigin::NoCandidates
        } else {
            SelectionOrigin::NoCapacity
        };
        write_atomic(&selection_path, b"{\"candidate_indexes\":[]}\n")
            .map_err(|error| AutomationError::fail(format!("write selection: {error:#}")))?;
        return Ok((Vec::new(), origin));
    }

    let indexes = run_selector_agent(context, &selection_path, candidate_count, candidate_slots)?;
    Ok((indexes, SelectionOrigin::Agent))
}

fn run_selector_agent(
    context: &SelectContext<'_>,
    selection_path: &Path,
    candidate_count: usize,
    candidate_slots: usize,
) -> Result<Vec<usize>, AutomationError> {
    let selector_input = context.run_dir.join("selector-input.json");
    let projection = build_editorial_projection(context.brief);
    write_json_atomic(&selector_input, &projection)
        .map_err(|error| AutomationError::fail(format!("write selector input: {error:#}")))?;

    // Model output shape is not deterministic, so retry invalid selections and
    // keep every raw attempt for diagnostics.
    for attempt in 1..=3_u8 {
        let attempt_file = context.run_dir.join(format!("selection.{attempt}.json"));
        let log_path = context.run_dir.join(format!("selector.{attempt}.log"));
        let stderr_path = context.run_dir.join(format!("selector.{attempt}.stderr"));
        let log_file = open_private_write(&log_path)
            .map_err(|error| AutomationError::fail(format!("open selector log: {error:#}")))?;
        let stderr_file = open_private_write(&stderr_path)
            .map_err(|error| AutomationError::fail(format!("open selector stderr: {error:#}")))?;
        let prompt = format!(
            "Read and follow {}. Read the editorial projection at {}. Write the selection JSON to {}.",
            context.prompt_snapshot.display(),
            selector_input.display(),
            attempt_file.display(),
        );
        let mut command = Command::new(context.agent_run_bin);
        command
            .arg(&prompt)
            .current_dir(context.render_prompt_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(stderr_file));
        scrub_child_env(&mut command);

        // The foreground child must exit before its output can authorize work.
        let status = command.status().map_err(|error| {
            AutomationError::fail(format!(
                "selector failed ({error}); logs: {}",
                context.run_dir.display()
            ))
        })?;
        restrict_attempt_permissions(&attempt_file);
        if !status.success() {
            return Err(AutomationError::fail(format!(
                "selector failed; logs: {}",
                context.run_dir.display()
            )));
        }
        if fs::metadata(&stderr_path).is_ok_and(|metadata| metadata.len() > 0) {
            eprintln!(
                "siftwire automation: selector emitted diagnostics; logs: {}",
                context.run_dir.display()
            );
        }
        if let Ok(raw) = fs::read(&attempt_file)
            && let Some(indexes) = validate_selection_bytes(&raw, candidate_count, candidate_slots)
        {
            write_atomic(selection_path, &raw).map_err(|error| {
                AutomationError::fail(format!("save validated selection: {error:#}"))
            })?;
            return Ok(indexes);
        }
        eprintln!(
            "siftwire automation: selector wrote an invalid candidate selection on attempt {attempt}"
        );
    }
    Err(AutomationError::fail(format!(
        "selector wrote an invalid candidate selection after 3 attempts; logs: {}",
        context.run_dir.display()
    )))
}

#[cfg(unix)]
fn restrict_attempt_permissions(path: &Path) {
    if is_regular_file_no_follow(path) {
        let _restricted = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
}

#[cfg(not(unix))]
fn restrict_attempt_permissions(_path: &Path) {}

pub(super) fn record_selection_receipt(
    run_dir: &Path,
    brief: &Map<String, Value>,
    selected_count: usize,
    mode: SelectionMode,
    origin: SelectionOrigin,
) {
    let automation_run_id = run_dir
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let siftwire_run_id = brief
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let candidate_count = brief_candidates_len(brief);
    let candidate_slots = brief_candidate_slots(brief);
    let required_count = brief
        .get("must_include")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let sports_update_count = brief
        .get("sports_updates")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let empty_selection_with_candidates =
        candidate_count > 0 && candidate_slots > 0 && selected_count == 0;
    let receipt = json!({
        "schema_version": SELECTION_RECEIPT_SCHEMA,
        "observed_at": now_utc_z(),
        "automation_run_id": automation_run_id,
        "siftwire_run_id": siftwire_run_id,
        "mode": mode.as_str(),
        "selection_origin": origin.as_str(),
        "candidate_count": candidate_count,
        "candidate_slots": candidate_slots,
        "selected_candidate_count": selected_count,
        "required_count": required_count,
        "sports_update_count": sports_update_count,
        "empty_selection_with_candidates": empty_selection_with_candidates,
    });
    if write_json_atomic(&run_dir.join("selection-receipt.json"), &receipt).is_err() {
        eprintln!(
            "siftwire automation: selection receipt recording failed; evidence: {}",
            run_dir.display()
        );
        return;
    }
    if empty_selection_with_candidates {
        eprintln!(
            "siftwire automation: no news selected from {candidate_count} candidates with {candidate_slots} slots; evidence: {}",
            run_dir.display()
        );
    }
}

pub(super) fn brief_candidates_len(brief: &Map<String, Value>) -> usize {
    brief
        .get("candidates")
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

pub(super) fn brief_candidate_slots(brief: &Map<String, Value>) -> usize {
    brief
        .get("candidate_slots")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, json};

    use super::{build_editorial_projection, validate_selection_bytes};

    #[test]
    fn editorial_projection_strips_transport_and_google_rss_summaries() {
        let mut brief = Map::new();
        brief.insert("runner_protocol".to_owned(), json!("siftwire-runner/v6"));
        brief.insert(
            "capabilities".to_owned(),
            json!(["prepared-delivery/v1", "current-news/v1"]),
        );
        brief.insert("run_id".to_owned(), json!("brief-run-1"));
        brief.insert("candidate_slots".to_owned(), json!(1));
        brief.insert(
            "must_include".to_owned(),
            json!([{
                "title": "Required",
                "url": "https://example.com/required",
                "summary": "https://news.google.com/rss/articles/OPAQUE",
                "id": "drop-me"
            }]),
        );
        brief.insert(
            "candidates".to_owned(),
            json!([{
                "title": "Selected",
                "url": "https://example.com/story",
                "candidate_index": 999,
                "id": "candidate-id",
                "aliases": ["https://example.com/alias"],
                "summary": "Substantive development"
            }]),
        );
        brief.insert(
            "sports_updates".to_owned(),
            json!([{
                "source_key": "sport",
                "source_label": "Sport",
                "status": "final",
                "title": "A 2-1 B",
                "competition": "League",
                "starts_at": "2026-09-08T09:00:00Z",
                "url": "https://example.com/match",
                "images": [{"url": "https://a.espncdn.com/logo.png", "alt": "A"}]
            }]),
        );
        brief.insert(
            "recent_sent".to_owned(),
            json!([{
                "title": "Earlier",
                "url": "https://example.com/prior",
                "sent_at": "2026-09-08T07:00:00Z",
                "extra": "dropped"
            }]),
        );
        brief.insert("health_footnote".to_owned(), json!(""));
        brief.insert("previous_briefs".to_owned(), json!([]));
        brief.insert("paths".to_owned(), json!({"database_path": "/private/db"}));
        brief.insert("summary".to_owned(), json!("runner diagnostics"));
        brief.insert("html".to_owned(), json!("<p>drop</p>"));

        let projected = build_editorial_projection(&brief);
        assert_eq!(
            projected.get("input_kind"),
            Some(&json!("editorial_projection")),
            "projection kind missing"
        );
        assert!(projected.get("paths").is_none(), "paths leaked");
        assert!(projected.get("html").is_none(), "html leaked");
        assert!(
            projected.get("reader_priorities").is_none(),
            "absent reader_priorities should stay omitted"
        );
        assert!(
            projected.pointer("/must_include/0/summary").is_none(),
            "Google News RSS summary was not stripped"
        );
        assert_eq!(
            projected.pointer("/candidates/0/candidate_index"),
            Some(&json!(0)),
            "candidate_index was not assigned"
        );
        assert!(
            projected.pointer("/candidates/0/aliases").is_none(),
            "aliases leaked"
        );
        assert!(
            projected.pointer("/sports_updates/0/url").is_none(),
            "sports_updates url leaked"
        );
        assert!(
            projected.pointer("/sports_updates/0/images").is_none(),
            "sports_updates images leaked"
        );
        assert!(
            projected.pointer("/recent_sent/0/extra").is_none(),
            "recent_sent extra field leaked"
        );
    }

    #[test]
    fn selection_validator_rejects_malformed_shapes_and_bounds() {
        assert_eq!(
            validate_selection_bytes(br#"{"candidate_indexes":[0]}"#, 2, 1),
            Some(vec![0]),
            "valid single selection rejected"
        );
        assert_eq!(
            validate_selection_bytes(br#"{"candidate_indexes":[]}"#, 2, 1),
            Some(vec![]),
            "valid empty selection rejected"
        );
        for invalid in [
            br#"{"candidate_indexes":[0,1]}"#.as_slice(),
            br#"{"candidate_indexes":[0,0]}"#.as_slice(),
            br#"{"candidate_indexes":[-1]}"#.as_slice(),
            br#"{"candidate_indexes":[0.5]}"#.as_slice(),
            br#"{"candidate_indexes":[true]}"#.as_slice(),
            br#"{"candidate_indexes":[2]}"#.as_slice(),
            br#"{"candidate_indexes":[0],"send":true}"#.as_slice(),
            br#"{"candidate_indexes":[0]} {"candidate_indexes":[]}"#.as_slice(),
            br"not JSON".as_slice(),
        ] {
            assert!(
                validate_selection_bytes(invalid, 2, 1).is_none(),
                "accepted invalid selection: {}",
                String::from_utf8_lossy(invalid)
            );
        }
    }
}
