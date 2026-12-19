mod outbox;
mod selector;
mod state;

use std::cmp::Reverse;
use std::env;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::SystemTime;

use anyhow::{Context, Result, anyhow};
use jiff::Timestamp;
use serde_json::{Value, json};

use crate::contract::{BriefRequest, BriefResult, Paths};
use crate::paths;
use crate::storage::Store;

use self::outbox::OutboxContext;
use self::selector::{SelectContext, SelectionMode};
use self::state::{ACTIVE_JOB_SCHEMA, ActiveJob, StatePaths};
use super::{brief, notes};

const RENDER_PROMPT: &str = include_str!("../../../automation/siftwire-render.md");
const PROMPT_FILE: &str = "siftwire-render.md";

const EXIT_FAILURE_CODE: u8 = 1;
const EXIT_USAGE: u8 = 64;
// Delivery can be complete here, so this status names only an unfinished Notes copy.
const EXIT_NOTES_INCOMPLETE: u8 = 69;
const EXIT_SOFTWARE: u8 = 70;
const EXIT_TEMPFAIL: u8 = 75;
const EXIT_COMMAND_NOT_FOUND: u8 = 127;

// Keep 60 recent run directories (~30 days at 2 runs/day) after clean scheduled runs.
const RUN_RETENTION_LIMIT: usize = 60;

enum Mode {
    Scheduled,
    Replay {
        brief: PathBuf,
        output_dir: PathBuf,
        prompt: Option<PathBuf>,
    },
}

pub(super) struct AutomationError {
    pub code: u8,
    pub message: Option<String>,
}

impl AutomationError {
    pub(super) const fn message(code: u8, message: String) -> Self {
        Self {
            code,
            message: Some(message),
        }
    }

    pub(super) fn fail(message: impl Into<String>) -> Self {
        Self::message(EXIT_FAILURE_CODE, message.into())
    }

    pub(super) fn software(message: impl Into<String>) -> Self {
        Self::message(EXIT_SOFTWARE, message.into())
    }

    pub(super) const fn silent(code: u8) -> Self {
        Self {
            code,
            message: None,
        }
    }

    pub(super) fn emit(&self) {
        if let Some(message) = &self.message {
            eprintln!("siftwire automation: {message}");
        }
    }
}

/// Runs the native scheduled brief or offline selection replay state machine.
pub fn run(arguments: &[String]) -> ExitCode {
    let embedded_prompt = match paths::automation_directory().and_then(|dir| install_prompt(&dir)) {
        Ok(path) => path,
        Err(error) => {
            eprintln!("siftwire automation: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    let mode = match parse_arguments(arguments) {
        Ok(mode) => mode,
        Err(usage) => {
            eprintln!("{usage}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    match mode {
        Mode::Replay {
            brief,
            output_dir,
            prompt,
        } => match run_replay(&brief, &output_dir, prompt.as_deref(), &embedded_prompt) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                error.emit();
                ExitCode::from(error.code)
            }
        },
        Mode::Scheduled => run_scheduled(&embedded_prompt),
    }
}

fn parse_arguments(arguments: &[String]) -> Result<Mode, &'static str> {
    match arguments {
        [] => Ok(Mode::Scheduled),
        [flag, brief, output_dir] if flag == "--replay" => Ok(Mode::Replay {
            brief: PathBuf::from(brief),
            output_dir: PathBuf::from(output_dir),
            prompt: None,
        }),
        [flag, prompt_flag, prompt, brief, output_dir]
            if flag == "--replay" && prompt_flag == "--prompt" =>
        {
            Ok(Mode::Replay {
                brief: PathBuf::from(brief),
                output_dir: PathBuf::from(output_dir),
                prompt: Some(PathBuf::from(prompt)),
            })
        }
        [flag, ..] if flag == "--replay" => Err(
            "Usage: siftwire automation --replay [--prompt PROMPT_FILE] BRIEF_JSON NEW_OUTPUT_DIRECTORY",
        ),
        _ => Err(
            "Usage: siftwire automation [--replay [--prompt PROMPT_FILE] BRIEF_JSON NEW_OUTPUT_DIRECTORY]",
        ),
    }
}

fn run_replay(
    replay_brief: &Path,
    replay_directory: &Path,
    prompt_override: Option<&Path>,
    embedded_prompt: &Path,
) -> Result<(), AutomationError> {
    let agent_run_bin = require_command("agent-run")?;
    let (render_prompt, render_prompt_dir) =
        resolve_readable_prompt(prompt_override.unwrap_or(embedded_prompt))?;
    let brief_bytes = fs::read(replay_brief).map_err(|error| {
        AutomationError::fail(format!(
            "replay brief is not readable ({error}): {}",
            replay_brief.display()
        ))
    })?;
    let mut brief_map = state::validate_brief_bytes(&brief_bytes).map_err(|diagnostic| {
        AutomationError::fail(format!("replay brief is invalid ({diagnostic})"))
    })?;
    state::normalize_brief(&mut brief_map);

    state::create_private_dir_new(replay_directory)
        .map_err(|error| AutomationError::fail(format!("{error:#}")))?;
    let run_dir = fs::canonicalize(replay_directory)
        .map_err(|error| AutomationError::fail(format!("resolve replay directory: {error}")))?;
    state::write_json_atomic(&run_dir.join("brief.json"), &brief_map)
        .map_err(|error| AutomationError::fail(format!("write replay brief: {error:#}")))?;
    let prompt_snapshot = snapshot_prompt(&render_prompt, &run_dir)?;
    let (selected, origin) = selector::select_candidates(&SelectContext {
        agent_run_bin: &agent_run_bin,
        render_prompt_dir: &render_prompt_dir,
        prompt_snapshot: &prompt_snapshot,
        run_dir: &run_dir,
        brief: &brief_map,
        mode: SelectionMode::Replay,
        resumed_indexes: None,
    })?;
    selector::record_selection_receipt(
        &run_dir,
        &brief_map,
        selected.len(),
        SelectionMode::Replay,
        origin,
    );
    println!("{}", json!({ "candidate_indexes": selected }));
    eprintln!(
        "siftwire automation: replay complete; evidence: {}",
        run_dir.display()
    );
    Ok(())
}

fn run_scheduled(embedded_prompt: &Path) -> ExitCode {
    let notes_request = read_notes_request();
    let prepared = match prepare_scheduled_host(embedded_prompt) {
        Ok(host) => host,
        Err(error) => {
            error.emit();
            return ExitCode::from(error.code);
        }
    };
    let status = match run_scheduled_body(&prepared) {
        Ok(()) => 0_u8,
        Err(error) => {
            error.emit();
            error.code
        }
    };
    finish_run(
        status,
        &prepared.run_dir,
        &prepared.state_paths.run_root,
        &prepared.db_paths.database_path,
        notes_request.as_ref(),
    )
}

struct ScheduledHost {
    agent_run_bin: PathBuf,
    mailgate_bin: PathBuf,
    render_prompt: PathBuf,
    render_prompt_dir: PathBuf,
    db_paths: Paths,
    state_paths: StatePaths,
    run_dir: PathBuf,
    expected_uid: u32,
    _run_lock: fs::File,
}

fn prepare_scheduled_host(embedded_prompt: &Path) -> Result<ScheduledHost, AutomationError> {
    let agent_run_bin = require_command("agent-run")?;
    let (render_prompt, render_prompt_dir) = resolve_readable_prompt(embedded_prompt)?;
    let mailgate_name = non_empty_env("MAILGATE_BIN").unwrap_or_else(|| "mailgate".to_owned());
    let mailgate_bin = require_command(&mailgate_name)?;

    let db_paths = paths::resolve(None)
        .map_err(|error| AutomationError::fail(format!("resolve database path: {error:#}")))?;
    if !is_readable_file(Path::new(&db_paths.database_path)) {
        return Err(AutomationError::fail(format!(
            "database is not readable: {}",
            db_paths.database_path
        )));
    }
    outbox::require_mailgate_profile(&mailgate_bin).map_err(|_error| {
        AutomationError::fail("Mailgate validation failed or profile siftwire is unavailable")
    })?;

    let state_paths = resolve_state_paths()
        .map_err(|error| AutomationError::fail(format!("resolve state directory: {error:#}")))?;
    state::create_private_dir_all(&state_paths.state_root)
        .and_then(|()| state::create_private_dir_all(&state_paths.run_root))
        .and_then(|()| state::create_private_dir_all(&state_paths.sent_dir))
        .map_err(|error| AutomationError::fail(format!("{error:#}")))?;
    if !state::path_exists_or_symlink(&state_paths.pending_dir) {
        state::create_private_dir_all(&state_paths.pending_dir)
            .map_err(|error| AutomationError::fail(format!("{error:#}")))?;
    }

    let run_lock = state::acquire_run_lock(&state_paths.lock_file)?;
    let expected_uid = state::current_uid(&state_paths.state_root)
        .map_err(|error| AutomationError::fail(format!("determine user UID: {error:#}")))?;
    state::require_current_durable_state(&state_paths, expected_uid)?;
    let run_dir = state::create_unique_run_dir(&state_paths.run_root)
        .map_err(|error| AutomationError::fail(format!("{error:#}")))?;

    Ok(ScheduledHost {
        agent_run_bin,
        mailgate_bin,
        render_prompt,
        render_prompt_dir,
        db_paths,
        state_paths,
        run_dir,
        expected_uid,
        _run_lock: run_lock,
    })
}

fn run_scheduled_body(host: &ScheduledHost) -> Result<(), AutomationError> {
    // Validate the SQLite database schema before settling outbox or collecting.
    let store = Store::open(&host.db_paths.database_path)
        .map_err(|error| AutomationError::fail(format!("database validation failed: {error:#}")))?;
    drop(store);

    let outbox_ctx = OutboxContext {
        pending_dir: &host.state_paths.pending_dir,
        sent_dir: &host.state_paths.sent_dir,
        run_dir: &host.run_dir,
        db_paths: &host.db_paths,
        mailgate_bin: &host.mailgate_bin,
        expected_uid: host.expected_uid,
    };
    outbox::process_outbox(&outbox_ctx)?;
    state::recover_attempt(&host.state_paths)?;
    let mut active_job = ensure_active_job(host)?;

    let siftwire_run_id = active_job
        .brief
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let outbox_digest = notes::sha256_hex(&siftwire_run_id);
    let sent_outbox = host
        .state_paths
        .sent_dir
        .join(format!("{outbox_digest}.json"));
    // Reconcile runs already delivered before re-selecting or calling prepare_delivery.
    if state::is_regular_file_no_follow(&sent_outbox) {
        state::clear_active_job(&host.state_paths)
            .map_err(|error| AutomationError::fail(format!("clear active job: {error:#}")))?;
        println!("siftwire automation: recovered completed SiftWire run {siftwire_run_id}");
        return Ok(());
    }
    if state::path_exists_or_symlink(&sent_outbox) {
        return Err(AutomationError::fail(format!(
            "unexpected outbox state for run {siftwire_run_id}"
        )));
    }

    let selected = select_for_active_job(host, &mut active_job)?;
    let prepared = prepare_delivery(
        &host.state_paths,
        &host.run_dir,
        &host.db_paths,
        &siftwire_run_id,
        &selected,
    )?;
    deliver_prepared_plan(
        host,
        &outbox_ctx,
        &siftwire_run_id,
        &outbox_digest,
        &prepared,
    )
}

fn ensure_active_job(host: &ScheduledHost) -> Result<ActiveJob, AutomationError> {
    if fs::symlink_metadata(&host.state_paths.active_job)
        .is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        return Err(AutomationError::fail(format!(
            "refusing symlink active job: {}",
            host.state_paths.active_job.display()
        )));
    }
    if !state::path_exists_or_symlink(&host.state_paths.active_job) {
        return collect_brief(&host.state_paths, &host.db_paths);
    }
    state::read_active_job(&host.state_paths.active_job).map_err(AutomationError::software)
}

fn select_for_active_job(
    host: &ScheduledHost,
    active_job: &mut ActiveJob,
) -> Result<Vec<usize>, AutomationError> {
    let mut normalized = active_job.brief.clone();
    state::normalize_brief(&mut normalized);
    state::write_json_atomic(&host.run_dir.join("brief.json"), &normalized)
        .map_err(|error| AutomationError::fail(format!("write brief evidence: {error:#}")))?;
    let prompt_snapshot = snapshot_prompt(&host.render_prompt, &host.run_dir)?;

    let (selected, origin) = selector::select_candidates(&SelectContext {
        agent_run_bin: &host.agent_run_bin,
        render_prompt_dir: &host.render_prompt_dir,
        prompt_snapshot: &prompt_snapshot,
        run_dir: &host.run_dir,
        brief: &normalized,
        mode: SelectionMode::Scheduled,
        resumed_indexes: active_job.candidate_indexes.as_deref(),
    })?;
    selector::record_selection_receipt(
        &host.run_dir,
        &normalized,
        selected.len(),
        SelectionMode::Scheduled,
        origin,
    );
    if active_job.candidate_indexes.is_none() {
        active_job.candidate_indexes = Some(selected.clone());
        state::write_active_job(&host.state_paths, active_job).map_err(|error| {
            AutomationError::fail(format!("persist active job selection: {error:#}"))
        })?;
    }
    Ok(selected)
}

fn deliver_prepared_plan(
    host: &ScheduledHost,
    outbox_ctx: &OutboxContext<'_>,
    siftwire_run_id: &str,
    outbox_digest: &str,
    prepared: &BriefResult,
) -> Result<(), AutomationError> {
    let outbox_path = host
        .state_paths
        .pending_dir
        .join(format!("{outbox_digest}.json"));
    let sent_outbox = host
        .state_paths
        .sent_dir
        .join(format!("{outbox_digest}.json"));
    if state::path_exists_or_symlink(&outbox_path) || state::path_exists_or_symlink(&sent_outbox) {
        return Err(AutomationError::fail(format!(
            "unexpected outbox state for run {siftwire_run_id}"
        )));
    }
    outbox::create_outbox(&outbox_path, outbox_digest, prepared)
        .map_err(|error| AutomationError::fail(format!("write outbox: {error:#}")))?;
    state::clear_active_job(&host.state_paths)
        .map_err(|error| AutomationError::fail(format!("clear active job: {error:#}")))?;
    outbox::process_outbox(outbox_ctx)?;
    println!("siftwire automation: complete for SiftWire run {siftwire_run_id}");
    Ok(())
}

fn collect_brief(state_paths: &StatePaths, db_paths: &Paths) -> Result<ActiveJob, AutomationError> {
    state::remove_if_exists(&state_paths.attempt_result)
        .and_then(|()| state::remove_if_exists(&state_paths.attempt_stderr))
        .and_then(|()| state::write_attempt_marker(state_paths))
        .map_err(|error| AutomationError::fail(format!("write attempt marker: {error:#}")))?;

    let request = BriefRequest {
        action: "run_brief".to_owned(),
        dry_run: false,
        ..BriefRequest::default()
    };
    let result = match Store::open(&db_paths.database_path)
        .and_then(|store| brief::run_action(db_paths.clone(), &store, &request))
    {
        Ok(result) => result,
        Err(error) => {
            let _stderr_write = state::write_atomic(
                &state_paths.attempt_stderr,
                format!("run brief task: {error:#}\n").as_bytes(),
            );
            let _result_write = state::write_atomic(&state_paths.attempt_result, b"");
            return Err(AutomationError::fail(format!(
                "run_brief failed ({error:#}); durable attempt requires reconciliation: {}",
                state_paths.attempt_marker.display()
            )));
        }
    };
    if result.rejected && !result.rejection_reason.is_empty() {
        state::clear_attempt(state_paths)
            .map_err(|error| AutomationError::fail(format!("clear rejected attempt: {error:#}")))?;
        return Err(AutomationError::fail(format!(
            "run_brief rejected the request: {}",
            result.rejection_reason
        )));
    }
    let Value::Object(brief_map) = serde_json::to_value(&result)
        .map_err(|error| AutomationError::software(format!("encode run_brief result: {error}")))?
    else {
        return Err(AutomationError::software(
            "run_brief result is not one JSON object",
        ));
    };
    if let Err(diagnostic) = state::validate_brief_object(&brief_map) {
        let _result_write = state::write_json_atomic(&state_paths.attempt_result, &brief_map);
        let _stderr_write = state::write_atomic(&state_paths.attempt_stderr, b"");
        return Err(AutomationError::software(format!(
            "run_brief result is not recoverable ({diagnostic}); refusing an unsafe retry"
        )));
    }
    let job = ActiveJob {
        schema_version: ACTIVE_JOB_SCHEMA.to_owned(),
        brief: brief_map,
        candidate_indexes: None,
    };
    state::write_active_job(state_paths, &job)
        .map_err(|error| AutomationError::fail(format!("write active job: {error:#}")))?;
    state::clear_attempt(state_paths)
        .map_err(|error| AutomationError::fail(format!("clear attempt: {error:#}")))?;
    Ok(job)
}

fn prepare_delivery(
    state_paths: &StatePaths,
    run_dir: &Path,
    db_paths: &Paths,
    siftwire_run_id: &str,
    selected: &[usize],
) -> Result<BriefResult, AutomationError> {
    let request = BriefRequest {
        action: "prepare_delivery".to_owned(),
        run_id: siftwire_run_id.to_owned(),
        candidate_indexes: selected.to_vec(),
        ..BriefRequest::default()
    };
    let result = match Store::open(&db_paths.database_path)
        .and_then(|store| brief::run_action(db_paths.clone(), &store, &request))
    {
        Ok(result) => result,
        Err(error) => {
            let _stderr_write = state::write_atomic(
                &run_dir.join("prepared.stderr"),
                format!("run brief task: {error:#}\n").as_bytes(),
            );
            return Err(AutomationError::fail(format!(
                "prepare_delivery failed ({error:#}); retained {}",
                state_paths.active_job.display()
            )));
        }
    };
    state::write_json_atomic(&run_dir.join("prepared.json"), &result).map_err(|error| {
        AutomationError::fail(format!("write prepared delivery evidence: {error:#}"))
    })?;
    if !validate_prepared_result(&result, siftwire_run_id) {
        let detail = if result.rejected && !result.rejection_reason.is_empty() {
            format!(" ({})", result.rejection_reason)
        } else {
            String::new()
        };
        return Err(AutomationError::fail(format!(
            "prepare_delivery returned invalid result{detail}; retained {}",
            state_paths.active_job.display()
        )));
    }
    Ok(result)
}

fn validate_prepared_result(result: &BriefResult, expected_run_id: &str) -> bool {
    !result.rejected
        && result.run_id == expected_run_id
        && !result.delivery_plan_id.is_empty()
        && !result.message.is_empty()
        && !result.text.is_empty()
}

fn finish_run(
    mut status: u8,
    run_dir: &Path,
    run_root: &Path,
    database_path: &str,
    notes_request: Option<&notes::Request>,
) -> ExitCode {
    if !publish_to_notes(database_path, run_dir, notes_request) {
        eprintln!(
            "siftwire automation: Notes publication is incomplete; delivery was not gated and the next run retries it"
        );
        if status == 0 {
            status = EXIT_NOTES_INCOMPLETE;
        }
    }
    if status == 0 {
        prune_old_runs(run_root, run_dir);
    }
    eprintln!(
        "siftwire automation: retained evidence: {}",
        run_dir.display()
    );
    ExitCode::from(status)
}

fn publish_to_notes(
    database_path: &str,
    run_dir: &Path,
    notes_request: Option<&notes::Request>,
) -> bool {
    let Some(request) = notes_request else {
        return true;
    };
    let pub_out = run_dir.join("publication.json");
    let pub_err = run_dir.join("publication.stderr");
    let outcome = Store::open(database_path).and_then(|store| notes::publish(&store, request));
    match outcome {
        Ok(report) => {
            let finished = report.pending.is_empty();
            let _stderr_write = state::write_atomic(&pub_err, b"");
            state::write_json_atomic(&pub_out, &report).is_ok() && finished
        }
        Err(error) => {
            let _out_write = state::write_atomic(&pub_out, b"");
            let _err_write = state::write_atomic(
                &pub_err,
                format!("publish to Notes: {error:#}\n").as_bytes(),
            );
            false
        }
    }
}

fn prune_old_runs(run_root: &Path, current_run_dir: &Path) {
    if !state::is_dir_no_follow(run_root) {
        return;
    }
    let Ok(real_run_root) = fs::canonicalize(run_root) else {
        return;
    };
    let Ok(entries) = fs::read_dir(&real_run_root) else {
        return;
    };
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path == current_run_dir {
            continue;
        }
        let is_run_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("run."));
        if !is_run_name {
            continue;
        }
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        candidates.push((modified, path));
    }
    candidates.sort_by(|left, right| {
        Reverse(left.0)
            .cmp(&Reverse(right.0))
            .then_with(|| right.1.cmp(&left.1))
    });
    // Retain current_run_dir plus the newest RUN_RETENTION_LIMIT - 1 prior runs.
    for (_, old_path) in candidates
        .into_iter()
        .skip(RUN_RETENTION_LIMIT.saturating_sub(1))
    {
        let _removed = fs::remove_dir_all(old_path);
    }
}

fn read_notes_request() -> Option<notes::Request> {
    let api_url = env::var("SIFTWIRE_NOTES_API_URL").unwrap_or_default();
    let public_url = env::var("SIFTWIRE_NOTES_PUBLIC_URL").unwrap_or_default();
    let token_file = env::var("SIFTWIRE_NOTES_TOKEN_FILE").unwrap_or_default();
    let start_date = env::var("SIFTWIRE_NOTES_START_DATE").unwrap_or_default();
    if api_url.is_empty() && public_url.is_empty() && token_file.is_empty() && start_date.is_empty()
    {
        return None;
    }
    Some(notes::Request {
        api_url,
        public_url,
        token_file,
        start_date,
    })
}

fn resolve_state_paths() -> Result<StatePaths> {
    let state_root = if let Some(explicit) = non_empty_env("SIFTWIRE_STATE_DIR") {
        PathBuf::from(explicit)
    } else if let Some(xdg_state) = non_empty_env("XDG_STATE_HOME") {
        PathBuf::from(xdg_state).join("automations/siftwire")
    } else {
        let home = non_empty_env("HOME")
            .ok_or_else(|| anyhow!("resolve user home: HOME is not set or empty"))?;
        PathBuf::from(home).join(".local/state/automations/siftwire")
    };
    let run_root =
        non_empty_env("SIFTWIRE_RUN_ROOT").map_or_else(|| state_root.join("runs"), PathBuf::from);
    Ok(StatePaths::new(state_root, run_root))
}

fn non_empty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

fn is_readable_file(path: &Path) -> bool {
    fs::File::open(path)
        .and_then(|file| file.metadata())
        .is_ok_and(|metadata| metadata.is_file())
}

fn resolve_readable_prompt(path: &Path) -> Result<(PathBuf, PathBuf), AutomationError> {
    if !is_readable_file(path) {
        return Err(AutomationError::fail(format!(
            "render prompt is not readable: {}",
            path.display()
        )));
    }
    let resolved = fs::canonicalize(path).map_err(|error| {
        AutomationError::fail(format!(
            "resolve render prompt ({error}): {}",
            path.display()
        ))
    })?;
    let parent = resolved
        .parent()
        .ok_or_else(|| {
            AutomationError::fail(format!(
                "render prompt has no parent directory: {}",
                resolved.display()
            ))
        })?
        .to_owned();
    Ok((resolved, parent))
}

fn snapshot_prompt(render_prompt: &Path, run_dir: &Path) -> Result<PathBuf, AutomationError> {
    let bytes = fs::read(render_prompt).map_err(|error| {
        AutomationError::fail(format!(
            "read render prompt ({error}): {}",
            render_prompt.display()
        ))
    })?;
    let destination = run_dir.join(PROMPT_FILE);
    state::write_atomic(&destination, &bytes)
        .map_err(|error| AutomationError::fail(format!("snapshot render prompt: {error:#}")))?;
    Ok(destination)
}

// The selector runs from this directory and trusts it, so it holds only the prompt.
fn install_prompt(directory: &Path) -> Result<PathBuf> {
    let path = directory.join(PROMPT_FILE);
    if state::is_regular_file_no_follow(&path)
        && fs::read(&path).is_ok_and(|current| current == RENDER_PROMPT.as_bytes())
    {
        return Ok(path);
    }
    state::create_private_dir_all(directory)?;
    state::write_atomic(&path, RENDER_PROMPT.as_bytes())
        .with_context(|| format!("write {}", path.display()))?;
    Ok(path)
}

fn require_command(name: &str) -> Result<PathBuf, AutomationError> {
    resolve_command(name).ok_or_else(|| {
        AutomationError::message(EXIT_COMMAND_NOT_FOUND, format!("missing command: {name}"))
    })
}

fn resolve_command(name: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let path = Path::new(name);
    if path.components().count() > 1 || name.contains(std::path::MAIN_SEPARATOR) {
        return is_executable_file(path).then(|| absolutize_path(path));
    }
    let path_var = env::var_os("PATH")?;
    for directory in env::split_paths(&path_var) {
        let candidate = if directory.as_os_str().is_empty() {
            PathBuf::from(name)
        } else {
            directory.join(name)
        };
        if is_executable_file(&candidate) {
            return Some(absolutize_path(&candidate));
        }
    }
    None
}

fn absolutize_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_owned()
    } else {
        env::current_dir().map_or_else(|_error| path.to_owned(), |cwd| cwd.join(path))
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let mode = metadata.permissions().mode();
        if let Ok(self_uid) = fs::metadata("/proc/self").map(|meta| meta.uid())
            && metadata.uid() != self_uid
        {
            return mode & 0o011 != 0;
        }
        mode & 0o111 != 0
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

// Mailgate loads the Resend key in its own process; Notes config stays out of child envs.
pub(super) fn scrub_child_env(command: &mut Command) {
    command
        .env_remove("RESEND_API_KEY")
        .env_remove("RESENT_API_KEY");
    for (key, _value) in env::vars_os() {
        if key
            .to_str()
            .is_some_and(|name| name.starts_with("SIFTWIRE_NOTES_"))
        {
            command.env_remove(key);
        }
    }
}

pub(super) fn now_utc_z() -> String {
    Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::panic_in_result_fn,
        reason = "behavior tests return Result for fixture setup while assertions report contract failures"
    )]

    use std::fs;
    use std::time::{Duration, SystemTime};

    use anyhow::Result;
    use tempfile::TempDir;

    use super::{RUN_RETENTION_LIMIT, prune_old_runs};

    #[test]
    fn prune_old_runs_keeps_sixty_newest_including_current_and_ignores_other_entries() -> Result<()>
    {
        let temp = TempDir::new()?;
        let run_root = temp.path();
        let current = run_root.join("run.current");
        fs::create_dir(&current)?;
        let unrelated = run_root.join("keep-me");
        fs::create_dir(&unrelated)?;

        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for index in 0..65_u64 {
            let dir = run_root.join(format!("run.old{index:02}"));
            fs::create_dir(&dir)?;
            let stamp = base + Duration::from_secs(index.saturating_mul(60));
            fs::File::open(&dir)?.set_modified(stamp)?;
        }
        let canonical_current = fs::canonicalize(&current)?;
        prune_old_runs(run_root, &canonical_current);

        let mut remaining_runs = fs::read_dir(run_root)?
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.starts_with("run."))
            .collect::<Vec<_>>();
        remaining_runs.sort();
        assert_eq!(
            remaining_runs.len(),
            RUN_RETENTION_LIMIT,
            "expected exactly {RUN_RETENTION_LIMIT} retained run dirs"
        );
        assert!(
            remaining_runs.contains(&"run.current".to_owned()),
            "current run dir was pruned"
        );
        assert!(
            remaining_runs.contains(&"run.old64".to_owned()),
            "newest prior run dir was pruned"
        );
        assert!(
            remaining_runs.contains(&"run.old06".to_owned()),
            "59th newest prior run dir was pruned"
        );
        assert!(
            !remaining_runs.contains(&"run.old05".to_owned()),
            "60th prior run dir survived pruning"
        );
        assert!(unrelated.is_dir(), "unrelated directory was removed");
        Ok(())
    }
}
