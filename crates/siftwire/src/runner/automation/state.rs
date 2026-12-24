use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write as _};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use fs2::FileExt as _;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::contract::{
    CAPABILITY_CURRENT_NEWS, CAPABILITY_PREPARED_DELIVERY, Paths, RUNNER_PROTOCOL,
};
use crate::engine::is_deliverable_link;
use crate::storage::Store;

use super::{AutomationError, EXIT_TEMPFAIL, outbox, selector};

pub(super) const ACTIVE_JOB_SCHEMA: &str = "siftwire-active-job/v2";
/// Names an unfinished atomic write.
pub(super) const TEMP_PREFIX: &str = ".tmp.";
pub(super) const ATTEMPT_SCHEMA: &str = "siftwire-run-attempt/v1";

pub(super) struct StatePaths {
    pub state_root: PathBuf,
    pub run_root: PathBuf,
    pub pending_dir: PathBuf,
    pub sent_dir: PathBuf,
    pub active_job: PathBuf,
    pub attempt_marker: PathBuf,
    pub attempt_result: PathBuf,
    pub attempt_stderr: PathBuf,
    pub lock_file: PathBuf,
}

impl StatePaths {
    pub(super) fn new(state_root: PathBuf, run_root: PathBuf) -> Self {
        let outbox_dir = state_root.join("outbox");
        let pending_dir = outbox_dir.join("pending");
        let sent_dir = outbox_dir.join("sent");
        let active_job = state_root.join("active-job.json");
        let attempt_marker = state_root.join("run-brief-attempt.json");
        let attempt_result = state_root.join("run-brief-result.json");
        let attempt_stderr = state_root.join("run-brief.stderr");
        let lock_file = state_root.join("run.lock");
        Self {
            state_root,
            run_root,
            pending_dir,
            sent_dir,
            active_job,
            attempt_marker,
            attempt_result,
            attempt_stderr,
            lock_file,
        }
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct ActiveJob {
    pub schema_version: String,
    pub brief: Map<String, Value>,
    pub candidate_indexes: Option<Vec<usize>>,
}

#[derive(Deserialize)]
struct AttemptMarker {
    schema_version: String,
    state: String,
    attempted_at: String,
    /// Absent in attempts from before collection committed in one transaction.
    #[serde(default)]
    run_id: Option<String>,
}

#[derive(Deserialize)]
struct RejectedBrief {
    rejected: bool,
    #[serde(default)]
    rejection_reason: String,
}

pub(super) fn create_private_dir_all(path: &Path) -> Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder
        .create(path)
        .with_context(|| format!("create directory {}", path.display()))
}

pub(super) fn create_private_dir_new(path: &Path) -> Result<()> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder
        .create(path)
        .with_context(|| format!("create directory {}", path.display()))
}

pub(super) fn create_unique_run_dir(run_root: &Path) -> Result<PathBuf> {
    for _attempt in 0..32_u8 {
        let suffix = random_hex::<4>()?;
        let candidate = run_root.join(format!("run.{suffix}"));
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        match builder.create(&candidate) {
            Ok(()) => {
                return fs::canonicalize(&candidate)
                    .with_context(|| format!("resolve {}", candidate.display()));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("create run directory {}", candidate.display()));
            }
        }
    }
    bail!(
        "exhausted unique run directory names under {}",
        run_root.display()
    );
}

pub(super) fn open_private_write(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    options
        .open(path)
        .with_context(|| format!("open {}", path.display()))
}

pub(super) fn write_atomic(path: &Path, content: &[u8]) -> Result<()> {
    write_atomic_via(parent_dir(path), path, content)
}

/// Replaces `path` through a temporary file in `staging`, a directory on the same filesystem.
pub(super) fn write_atomic_via(staging: &Path, path: &Path, content: &[u8]) -> Result<()> {
    let parent = parent_dir(path);
    create_private_dir_all(parent)?;
    create_private_dir_all(staging)?;
    let (temp_path, mut file) = create_temp_private_file(staging)?;
    let write_result = (|| -> Result<()> {
        file.write_all(content)
            .with_context(|| format!("write {}", temp_path.display()))?;
        file.sync_data()
            .with_context(|| format!("sync {}", temp_path.display()))?;
        drop(file);
        fs::rename(&temp_path, path).with_context(|| format!("replace {}", path.display()))?;
        sync_dir(parent)?;
        if staging != parent {
            sync_dir(staging)?;
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _removed = fs::remove_file(&temp_path);
    }
    write_result
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

pub(super) fn write_json_atomic<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    write_json_atomic_via(parent_dir(path), path, value)
}

pub(super) fn write_json_atomic_via<T: Serialize + ?Sized>(
    staging: &Path,
    path: &Path,
    value: &T,
) -> Result<()> {
    let mut encoded = serde_json::to_vec(value).context("encode JSON")?;
    encoded.push(b'\n');
    write_atomic_via(staging, path, &encoded)
}

fn random_hex<const N: usize>() -> Result<String> {
    let mut raw = [0_u8; N];
    getrandom::fill(&mut raw).context("generate random bytes")?;
    let mut hex = String::with_capacity(N.saturating_mul(2));
    for byte in raw {
        let _write = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

fn create_temp_private_file(parent: &Path) -> Result<(PathBuf, File)> {
    for _attempt in 0..32_u8 {
        let suffix = random_hex::<8>()?;
        let candidate = parent.join(format!("{TEMP_PREFIX}{suffix}"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        match options.open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("create temp file {}", candidate.display()));
            }
        }
    }
    bail!("exhausted temp filenames under {}", parent.display());
}

#[cfg(unix)]
pub(super) fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)
        .and_then(|directory| directory.sync_all())
        .with_context(|| format!("sync directory {}", dir.display()))
}

#[cfg(not(unix))]
pub(super) fn sync_dir(_dir: &Path) -> Result<()> {
    Ok(())
}

pub(super) fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
    }
}

pub(super) fn is_regular_file_no_follow(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
}

pub(super) fn is_dir_no_follow(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

pub(super) fn path_exists_or_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

#[cfg(target_os = "linux")]
pub(super) fn current_uid(_state_root: &Path) -> Result<u32> {
    Ok(fs::metadata("/proc/self")
        .context("inspect process UID")?
        .uid())
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(super) fn current_uid(state_root: &Path) -> Result<u32> {
    let (probe_path, file) = create_temp_private_file(state_root)?;
    let uid = file
        .metadata()
        .context("inspect probe file UID")
        .map(|metadata| metadata.uid());
    drop(file);
    let _removed = fs::remove_file(&probe_path);
    uid
}

#[cfg(not(unix))]
pub(super) fn current_uid(_state_root: &Path) -> Result<u32> {
    Ok(0)
}

#[cfg(unix)]
pub(super) fn is_private_owned_file(path: &Path, expected_uid: u32) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.is_file()
            && metadata.uid() == expected_uid
            && (metadata.permissions().mode() & 0o7777) == 0o600
    })
}

#[cfg(not(unix))]
pub(super) fn is_private_owned_file(path: &Path, _expected_uid: u32) -> bool {
    is_regular_file_no_follow(path)
}

pub(super) fn acquire_run_lock(lock_path: &Path) -> Result<File, AutomationError> {
    if fs::symlink_metadata(lock_path).is_ok_and(|metadata| !metadata.is_file()) {
        return Err(AutomationError::fail(format!(
            "refusing non-regular lock file: {}",
            lock_path.display()
        )));
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    options.mode(0o600);
    let file = options.open(lock_path).map_err(|error| {
        AutomationError::fail(format!("open lock {}: {error}", lock_path.display()))
    })?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(file),
        Err(error)
            if error.kind() == io::ErrorKind::WouldBlock
                || error.kind() == fs2::lock_contended_error().kind() =>
        {
            Err(AutomationError::message(
                EXIT_TEMPFAIL,
                format!("another run holds {}", lock_path.display()),
            ))
        }
        Err(error) => Err(AutomationError::fail(format!(
            "lock {}: {error}",
            lock_path.display()
        ))),
    }
}

pub(super) fn parse_single_json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let value = T::deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(value)
}

pub(super) fn validate_brief_bytes(bytes: &[u8]) -> Result<Map<String, Value>, String> {
    let object = parse_single_json::<Map<String, Value>>(bytes)
        .map_err(|_error| "result is not one JSON object".to_owned())?;
    validate_brief_object(&object)?;
    Ok(object)
}

pub(super) fn validate_brief_object(object: &Map<String, Value>) -> Result<(), String> {
    if object.get("runner_protocol").and_then(Value::as_str) != Some(RUNNER_PROTOCOL) {
        return Err("runner protocol is missing or incompatible".to_owned());
    }
    let Some(capabilities) = object.get("capabilities").and_then(Value::as_array) else {
        return Err("capabilities is not an array".to_owned());
    };
    if !has_capability(capabilities, CAPABILITY_PREPARED_DELIVERY) {
        return Err("prepared-delivery/v1 capability is missing".to_owned());
    }
    if !has_capability(capabilities, CAPABILITY_CURRENT_NEWS) {
        return Err("current-news/v1 capability is missing".to_owned());
    }
    if object.get("rejected").and_then(Value::as_bool) != Some(false) {
        return Err("result was rejected or omitted rejected=false".to_owned());
    }
    if object
        .get("run_id")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err("run_id is missing or invalid".to_owned());
    }
    validate_brief_items_and_limits(object)
}

fn validate_brief_items_and_limits(object: &Map<String, Value>) -> Result<(), String> {
    let must_include =
        optional_array_field(object, "must_include", "must_include is not an array")?;
    if let Some(index) = first_invalid_item_index(must_include) {
        return Err(format!("invalid must_include item at index {index}"));
    }
    let candidates = optional_array_field(object, "candidates", "candidates is not an array")?;
    if let Some(index) = first_invalid_item_index(candidates) {
        return Err(format!("invalid candidate item at index {index}"));
    }
    if has_duplicate_candidate_url(candidates) {
        return Err("duplicate candidate URL".to_owned());
    }
    let Some(max_items) = object
        .get("max_delivery_items")
        .and_then(Value::as_u64)
        .filter(|&value| value >= 1)
    else {
        return Err("max_delivery_items is missing or invalid".to_owned());
    };
    if object
        .get("candidate_slots")
        .and_then(Value::as_u64)
        .is_none_or(|slots| slots > max_items)
    {
        return Err("candidate_slots is missing or invalid".to_owned());
    }
    validate_optional_string(object, "health_footnote", "health_footnote is not a string")?;
    validate_optional_string(
        object,
        "reader_priorities",
        "reader_priorities is not a string",
    )?;
    Ok(())
}

fn has_capability(capabilities: &[Value], expected: &str) -> bool {
    capabilities
        .iter()
        .any(|entry| entry.as_str() == Some(expected))
}

fn optional_array_field<'a>(
    object: &'a Map<String, Value>,
    key: &str,
    diagnostic: &str,
) -> Result<&'a [Value], String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(items)) => Ok(items.as_slice()),
        Some(_) => Err(diagnostic.to_owned()),
    }
}

fn validate_optional_string(
    object: &Map<String, Value>,
    key: &str,
    diagnostic: &str,
) -> Result<(), String> {
    match object.get(key) {
        None | Some(Value::Null | Value::String(_)) => Ok(()),
        Some(_) => Err(diagnostic.to_owned()),
    }
}

fn first_invalid_item_index(items: &[Value]) -> Option<usize> {
    items.iter().position(|item| !is_representable_item(item))
}

fn is_representable_item(item: &Value) -> bool {
    let Some(object) = item.as_object() else {
        return false;
    };
    let valid_title = object
        .get("title")
        .and_then(Value::as_str)
        .is_some_and(|title| !title.is_empty() && !title.chars().any(char::is_control));
    let valid_url = object
        .get("url")
        .and_then(Value::as_str)
        .is_some_and(is_deliverable_link);
    valid_title && valid_url
}

// Linkless items have no URL identity; candidate indexes distinguish them.
fn has_duplicate_candidate_url(items: &[Value]) -> bool {
    let mut seen = HashSet::new();
    for item in items {
        let Some(url) = item
            .as_object()
            .and_then(|object| object.get("url"))
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
        else {
            continue;
        };
        if !seen.insert(url) {
            return true;
        }
    }
    false
}

pub(super) fn normalize_brief(brief: &mut Map<String, Value>) {
    if matches!(brief.get("must_include"), None | Some(Value::Null)) {
        brief.insert("must_include".to_owned(), Value::Array(Vec::new()));
    }
    if matches!(brief.get("candidates"), None | Some(Value::Null)) {
        brief.insert("candidates".to_owned(), Value::Array(Vec::new()));
    }
    if matches!(brief.get("health_footnote"), None | Some(Value::Null)) {
        brief.insert("health_footnote".to_owned(), Value::String(String::new()));
    }
}

fn read_attempt_marker(path: &Path) -> Option<AttemptMarker> {
    if !is_regular_file_no_follow(path) {
        return None;
    }
    fs::read(path)
        .ok()
        .and_then(|bytes| parse_single_json::<AttemptMarker>(&bytes).ok())
        .filter(|marker| {
            marker.schema_version == ATTEMPT_SCHEMA
                && marker.state == "invoking"
                && !marker.attempted_at.is_empty()
        })
}

pub(super) fn read_active_job(path: &Path) -> Result<ActiveJob, String> {
    if !is_regular_file_no_follow(path) {
        return Err(format!(
            "incompatible durable active job: {}",
            path.display()
        ));
    }
    let bytes = fs::read(path)
        .map_err(|_error| format!("incompatible durable active job: {}", path.display()))?;
    let raw = parse_single_json::<Map<String, Value>>(&bytes)
        .map_err(|_error| format!("incompatible durable active job: {}", path.display()))?;
    if !raw.contains_key("candidate_indexes") {
        return Err(format!(
            "incompatible durable active job: {}",
            path.display()
        ));
    }
    let job = parse_single_json::<ActiveJob>(&bytes)
        .map_err(|_error| format!("incompatible durable active job: {}", path.display()))?;
    if job.schema_version != ACTIVE_JOB_SCHEMA {
        return Err(format!(
            "incompatible durable active job: {}",
            path.display()
        ));
    }
    if let Err(diagnostic) = validate_brief_object(&job.brief) {
        return Err(format!(
            "incompatible durable active job ({diagnostic}): {}",
            path.display()
        ));
    }
    if let Some(indexes) = &job.candidate_indexes {
        let candidate_count = selector::brief_candidates_len(&job.brief);
        let candidate_slots = selector::brief_candidate_slots(&job.brief);
        if !selector::validate_candidate_indexes(indexes, candidate_count, candidate_slots) {
            return Err(format!(
                "incompatible durable active job (invalid persisted candidate_indexes): {}",
                path.display()
            ));
        }
    }
    Ok(job)
}

pub(super) fn require_current_durable_state(
    paths: &StatePaths,
    expected_uid: u32,
) -> Result<(), AutomationError> {
    if path_exists_or_symlink(&paths.active_job) {
        let _job = read_active_job(&paths.active_job).map_err(AutomationError::software)?;
    }
    if path_exists_or_symlink(&paths.attempt_marker)
        && read_attempt_marker(&paths.attempt_marker).is_none()
    {
        return Err(AutomationError::software(format!(
            "incompatible durable run attempt: {}",
            paths.attempt_marker.display()
        )));
    }
    if !is_dir_no_follow(&paths.pending_dir) {
        return Err(AutomationError::software(format!(
            "malformed pending queue: {}",
            paths.pending_dir.display()
        )));
    }
    let entries = sorted_dir_entries(&paths.pending_dir).map_err(|error| {
        AutomationError::software(format!(
            "malformed pending queue ({error}): {}",
            paths.pending_dir.display()
        ))
    })?;
    for entry in entries {
        if !outbox::validate_pending_outbox_entry(&entry, &paths.sent_dir, expected_uid) {
            return Err(AutomationError::software(format!(
                "incompatible persisted outbox: {}",
                entry.display()
            )));
        }
    }
    Ok(())
}

pub(super) fn sorted_dir_entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("read directory {}", dir.display()))? {
        paths.push(entry?.path());
    }
    paths.sort();
    Ok(paths)
}

/// Brackets one run's database commit; the run ID later tells whether that commit happened.
pub(super) fn write_attempt_marker(paths: &StatePaths, run_id: &str) -> Result<()> {
    let marker = json!({
        "schema_version": ATTEMPT_SCHEMA,
        "state": "invoking",
        "attempted_at": super::now_utc_z(),
        "run_id": run_id,
    });
    write_json_atomic(&paths.attempt_marker, &marker)
}

// Remove the marker first and sync so a crash mid-cleanup cannot orphan it.
pub(super) fn clear_attempt(paths: &StatePaths) -> Result<()> {
    remove_if_exists(&paths.attempt_marker)?;
    sync_dir(&paths.state_root)?;
    remove_if_exists(&paths.attempt_result)?;
    remove_if_exists(&paths.attempt_stderr)?;
    sync_dir(&paths.state_root)
}

pub(super) fn write_active_job(paths: &StatePaths, job: &ActiveJob) -> Result<()> {
    write_json_atomic(&paths.active_job, job)
}

pub(super) fn clear_active_job(paths: &StatePaths) -> Result<()> {
    remove_if_exists(&paths.active_job)?;
    sync_dir(&paths.state_root)
}

pub(super) fn recover_attempt(paths: &StatePaths, db_paths: &Paths) -> Result<(), AutomationError> {
    if !path_exists_or_symlink(&paths.attempt_marker) {
        return Ok(());
    }
    let marker = read_attempt_marker(&paths.attempt_marker).ok_or_else(|| {
        AutomationError::software(format!(
            "incompatible durable run attempt: {}",
            paths.attempt_marker.display()
        ))
    })?;
    if is_regular_file_no_follow(&paths.active_job) {
        return clear_attempt(paths)
            .map_err(|error| AutomationError::fail(format!("clear attempt: {error:#}")));
    }
    if let Some(run_id) = &marker.run_id
        && !run_is_committed(db_paths, run_id)?
    {
        eprintln!(
            "siftwire automation: SiftWire run {run_id} stopped before its commit; collecting again"
        );
        return clear_attempt(paths)
            .map_err(|error| AutomationError::fail(format!("clear attempt: {error:#}")));
    }
    if !is_regular_file_no_follow(&paths.attempt_result)
        || (marker.run_id.is_none() && !is_regular_file_no_follow(&paths.attempt_stderr))
    {
        return Err(AutomationError::software(format!(
            "run_brief has an uncertain durable attempt; refusing an unsafe retry: {}",
            paths.attempt_marker.display()
        )));
    }
    let bytes = fs::read(&paths.attempt_result)
        .map_err(|error| AutomationError::software(format!("read run_brief result: {error}")))?;
    if let Ok(rejected) = parse_single_json::<RejectedBrief>(&bytes)
        && rejected.rejected
        && !rejected.rejection_reason.is_empty()
    {
        clear_attempt(paths)
            .map_err(|error| AutomationError::fail(format!("clear rejected attempt: {error:#}")))?;
        return Err(AutomationError::fail(format!(
            "run_brief rejected the request: {}",
            rejected.rejection_reason
        )));
    }
    let brief = validate_brief_bytes(&bytes).map_err(|diagnostic| {
        AutomationError::software(format!(
            "run_brief result is not recoverable ({diagnostic}); refusing an unsafe retry"
        ))
    })?;
    let job = ActiveJob {
        schema_version: ACTIVE_JOB_SCHEMA.to_owned(),
        brief,
        candidate_indexes: None,
    };
    write_active_job(paths, &job)
        .map_err(|error| AutomationError::fail(format!("save active job: {error:#}")))?;
    clear_attempt(paths).map_err(|error| AutomationError::fail(format!("clear attempt: {error:#}")))
}

fn run_is_committed(db_paths: &Paths, run_id: &str) -> Result<bool, AutomationError> {
    Store::open(&db_paths.database_path)
        .and_then(|store| store.delivery_preparation(run_id))
        .map(|run| run.is_some_and(|run| run.status == "ok"))
        .map_err(|error| AutomationError::fail(format!("read run {run_id}: {error:#}")))
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, Value, json};

    use super::{normalize_brief, validate_brief_bytes, validate_brief_object};

    fn valid_brief() -> Map<String, Value> {
        let mut map = Map::new();
        map.insert("runner_protocol".to_owned(), json!("siftwire-runner/v6"));
        map.insert(
            "capabilities".to_owned(),
            json!(["prepared-delivery/v1", "current-news/v1"]),
        );
        map.insert("rejected".to_owned(), json!(false));
        map.insert("run_id".to_owned(), json!("brief-run-1"));
        map.insert(
            "must_include".to_owned(),
            json!([{"title": "Required", "url": "https://example.com/required"}]),
        );
        map.insert(
            "candidates".to_owned(),
            json!([{"title": "Story", "url": "https://example.com/story"}]),
        );
        map.insert("max_delivery_items".to_owned(), json!(2));
        map.insert("candidate_slots".to_owned(), json!(1));
        map.insert("health_footnote".to_owned(), json!(""));
        map.insert(
            "reader_priorities".to_owned(),
            json!("Favor fixture interests."),
        );
        map
    }

    #[test]
    fn brief_validation_accepts_linkless_omitted_and_null_fields_and_normalizes() {
        let mut omitted = valid_brief();
        let _removed = omitted.remove("must_include");
        assert_eq!(
            validate_brief_object(&omitted),
            Ok(()),
            "omitted must_include rejected"
        );

        let mut null_fields = valid_brief();
        null_fields.insert("must_include".to_owned(), Value::Null);
        null_fields.insert("candidates".to_owned(), Value::Null);
        null_fields.insert("health_footnote".to_owned(), Value::Null);
        assert_eq!(
            validate_brief_object(&null_fields),
            Ok(()),
            "null optional arrays/footnote rejected"
        );
        normalize_brief(&mut null_fields);
        assert_eq!(null_fields.get("must_include"), Some(&json!([])));
        assert_eq!(null_fields.get("candidates"), Some(&json!([])));
        assert_eq!(null_fields.get("health_footnote"), Some(&json!("")));

        let mut linkless = valid_brief();
        linkless.insert(
            "must_include".to_owned(),
            json!([{"title": "Required", "url": ""}]),
        );
        linkless.insert(
            "candidates".to_owned(),
            json!([{"title": "First", "url": ""}, {"title": "Second", "url": ""}]),
        );
        assert_eq!(
            validate_brief_object(&linkless),
            Ok(()),
            "linkless items rejected"
        );
    }

    #[test]
    fn brief_validation_rejects_bad_contracts_multiple_docs_and_invalid_items() {
        assert_eq!(
            validate_brief_bytes(br#"{"a":1} {"b":2}"#).err().as_deref(),
            Some("result is not one JSON object"),
            "multiple JSON documents accepted"
        );

        let contract_cases = [
            (
                "runner_protocol",
                json!("siftwire-runner/v4"),
                "runner protocol is missing or incompatible",
            ),
            (
                "capabilities",
                json!("prepared-delivery/v1 current-news/v1"),
                "capabilities is not an array",
            ),
            (
                "capabilities",
                json!(["current-news/v1"]),
                "prepared-delivery/v1 capability is missing",
            ),
            (
                "capabilities",
                json!(["prepared-delivery/v1"]),
                "current-news/v1 capability is missing",
            ),
            (
                "rejected",
                json!(true),
                "result was rejected or omitted rejected=false",
            ),
            ("candidates", json!({}), "candidates is not an array"),
            (
                "candidate_slots",
                json!(5),
                "candidate_slots is missing or invalid",
            ),
        ];
        for (field, value, expected) in contract_cases {
            let mut brief = valid_brief();
            brief.insert(field.to_owned(), value);
            assert_eq!(
                validate_brief_object(&brief).err().as_deref(),
                Some(expected),
                "contract check mismatch for {field}"
            );
        }

        let mut duplicate = valid_brief();
        duplicate.insert(
            "candidates".to_owned(),
            json!([
                {"title": "A", "url": "https://example.com/same"},
                {"title": "B", "url": "https://example.com/same"}
            ]),
        );
        let duplicate_error = validate_brief_object(&duplicate).err().unwrap_or_default();
        assert_eq!(
            duplicate_error, "duplicate candidate URL",
            "duplicate candidate URL not detected"
        );
        assert!(
            !duplicate_error.contains("https://example.com/same"),
            "duplicate URL leaked into diagnostic"
        );

        let invalid_items = [
            json!({"title": "Bad"}),
            json!({"title": "Bad", "url": null}),
            json!({"title": "Bad", "url": 7}),
            json!({"title": "Bad", "url": "javascript:alert(1)"}),
            json!({"title": "Bad", "url": "https://example.com/a b"}),
            json!({"title": "Bad", "url": "https://example.com/\u{0001}"}),
            json!({"title": "", "url": ""}),
            json!({"title": 7, "url": ""}),
            json!({"title": "Bad\nTitle", "url": ""}),
        ];
        for group in ["must_include", "candidates"] {
            for item in &invalid_items {
                let mut brief = valid_brief();
                brief.insert(group.to_owned(), json!([item]));
                assert!(
                    validate_brief_object(&brief).is_err(),
                    "accepted invalid {group} item: {item}"
                );
            }
        }
    }
}
