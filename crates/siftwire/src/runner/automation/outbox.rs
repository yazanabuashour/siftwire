use std::env;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::contract::{BriefRequest, BriefResult, Paths};
use crate::runner::brief;
use crate::storage::Store;

use super::state::{
    TEMP_PREFIX, create_private_dir_all, is_private_owned_file, parse_single_json,
    path_exists_or_symlink, sorted_dir_entries, sync_dir, write_atomic, write_json_atomic,
    write_json_atomic_via,
};
use super::{AutomationError, now_utc_z, scrub_child_env};

const OUTBOX_SCHEMA: &str = "siftwire-email-outbox/v2";
const MAILGATE_VALIDATE_SCHEMA: &str = "mailgate/config-validation/v1";
const MAILGATE_REQUEST_SCHEMA: &str = "mailgate/send-request/v1";
const MAILGATE_RESULT_SCHEMA: &str = "mailgate/send-result/v2";

#[derive(Deserialize)]
struct MailgateValidation {
    schema_version: String,
    provider: String,
    profiles: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MailgateRequestBody {
    subject: String,
    text: String,
    html: String,
}

#[derive(Deserialize)]
struct MailgateReceipt {
    schema_version: String,
    submission_state: String,
    delivery_state: String,
    profile: String,
    provider: String,
    provider_message_id: String,
    provider_accepted_at: String,
    request_digest: String,
    #[serde(rename = "replayed")]
    _replayed: bool,
}

#[derive(Deserialize)]
struct OutboxFields {
    schema_version: String,
    siftwire_run_id: String,
    delivery_plan_id: String,
    needs_email: bool,
    idempotency_key: String,
    #[serde(default)]
    request_body: Option<String>,
    #[serde(default)]
    email_id: Option<String>,
    #[serde(default)]
    email_accepted_at: Option<String>,
    #[serde(default)]
    mailgate_receipt: Option<Value>,
    delivery_attempt_count: u64,
    last_delivery_attempt_at: Option<String>,
    #[serde(default)]
    delivery_recorded_at: Option<String>,
}

struct ParsedOutbox {
    raw: Map<String, Value>,
    fields: OutboxFields,
}

pub(super) fn require_mailgate_profile(mailgate_bin: &Path) -> Result<()> {
    let mut command = Command::new(mailgate_bin);
    command
        .arg("validate")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    scrub_child_env(&mut command);
    let output = command.output().context("run mailgate validate")?;
    if !output.status.success() {
        bail!("mailgate validate exited with {}", output.status);
    }
    let validation = parse_single_json::<MailgateValidation>(&output.stdout)?;
    let valid = validation.schema_version == MAILGATE_VALIDATE_SCHEMA
        && validation.provider == "resend"
        && validation
            .profiles
            .iter()
            .any(|profile| profile == "siftwire");
    if !valid {
        bail!("mailgate validation did not advertise resend profile siftwire");
    }
    Ok(())
}

pub(super) fn validate_pending_outbox_entry(
    path: &Path,
    sent_dir: &Path,
    expected_uid: u32,
) -> bool {
    let is_json = path.extension().is_some_and(|ext| ext == "json");
    if !is_json || !is_private_owned_file(path, expected_uid) {
        return false;
    }
    if path
        .file_name()
        .is_none_or(|name| path_exists_or_symlink(&sent_dir.join(name)))
    {
        return false;
    }
    fs::read(path)
        .ok()
        .and_then(|bytes| parse_outbox_record(&bytes))
        .is_some()
}

/// Holds unfinished record writes, so a crash never leaves one among the pending records.
fn staging_dir(pending_dir: &Path) -> PathBuf {
    pending_dir.with_file_name("tmp")
}

fn write_record<T: Serialize + ?Sized>(outbox_path: &Path, record: &T) -> Result<()> {
    let pending_dir = outbox_path
        .parent()
        .context("outbox record has no directory")?;
    write_json_atomic_via(&staging_dir(pending_dir), outbox_path, record)
}

/// Moves unfinished writes from earlier releases out of the pending records.
///
/// The caller holds the run lock, so no writer still owns them.
pub(super) fn quarantine_unfinished_writes(pending_dir: &Path) -> Result<()> {
    let staging = staging_dir(pending_dir);
    for path in sorted_dir_entries(pending_dir)? {
        let Some(name) = path
            .file_name()
            .filter(|name| name.as_encoded_bytes().starts_with(TEMP_PREFIX.as_bytes()))
        else {
            continue;
        };
        create_private_dir_all(&staging)?;
        let quarantined = staging.join(name);
        fs::rename(&path, &quarantined)
            .with_context(|| format!("quarantine unfinished write {}", path.display()))?;
        eprintln!(
            "siftwire automation: quarantined unfinished outbox write: {}",
            quarantined.display()
        );
    }
    Ok(())
}

fn parse_outbox_record(bytes: &[u8]) -> Option<ParsedOutbox> {
    let raw = parse_single_json::<Map<String, Value>>(bytes).ok()?;
    if !raw.contains_key("last_delivery_attempt_at") {
        return None;
    }
    let fields = parse_single_json::<OutboxFields>(bytes).ok()?;
    if !validate_outbox_fields(&fields) {
        return None;
    }
    Some(ParsedOutbox { raw, fields })
}

fn validate_outbox_fields(fields: &OutboxFields) -> bool {
    let valid_identity = fields.schema_version == OUTBOX_SCHEMA
        && !fields.siftwire_run_id.is_empty()
        && !fields.delivery_plan_id.is_empty()
        && is_valid_idempotency_key(&fields.idempotency_key)
        && fields
            .last_delivery_attempt_at
            .as_deref()
            .is_none_or(|stamp| !stamp.is_empty())
        && fields
            .delivery_recorded_at
            .as_deref()
            .is_none_or(|stamp| !stamp.is_empty())
        && fields.email_id.as_deref().is_none_or(|id| !id.is_empty());
    if !valid_identity {
        return false;
    }
    // Reject partial or mismatched acceptance metadata so an already-accepted email cannot resend.
    let has_receipt = fields
        .mailgate_receipt
        .as_ref()
        .is_some_and(|value| !value.is_null());
    let has_accepted_at = fields.email_accepted_at.is_some();
    if has_receipt || has_accepted_at {
        let Some(email_id) = fields.email_id.as_deref() else {
            return false;
        };
        if fields
            .email_accepted_at
            .as_deref()
            .is_some_and(str::is_empty)
        {
            return false;
        }
        if let Some(receipt_value) = fields.mailgate_receipt.as_ref().filter(|v| !v.is_null()) {
            let Ok(receipt) = serde_json::from_value::<MailgateReceipt>(receipt_value.clone())
            else {
                return false;
            };
            if !is_valid_mailgate_receipt(&receipt) || receipt.provider_message_id != email_id {
                return false;
            }
        }
    }
    if fields.needs_email && fields.email_id.is_none() {
        let Some(raw_body) = fields.request_body.as_deref() else {
            return false;
        };
        if parse_mailgate_request_body(raw_body).is_none() {
            return false;
        }
    }
    true
}

fn is_valid_idempotency_key(value: &str) -> bool {
    value.strip_prefix("siftwire-v2-").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    })
}

pub(super) fn create_outbox(
    outbox_path: &Path,
    digest: &str,
    prepared: &BriefResult,
) -> Result<()> {
    let needs_email = prepared.message != "NO_REPLY";
    let request_body = if needs_email {
        let body = json!({
            "subject": format_email_subject(),
            "text": prepared.text,
            "html": prepared.html,
        });
        Value::String(serde_json::to_string(&body).context("encode Mailgate request body")?)
    } else {
        Value::Null
    };
    let record = json!({
        "schema_version": OUTBOX_SCHEMA,
        "siftwire_run_id": prepared.run_id,
        "delivery_plan_id": prepared.delivery_plan_id,
        "needs_email": needs_email,
        "idempotency_key": format!("siftwire-v2-{digest}"),
        "request_body": request_body,
        "email_id": Value::Null,
        "delivery_attempt_count": 0,
        "last_delivery_attempt_at": Value::Null,
        "delivery_recorded_at": Value::Null,
        "delivery_record_source": Value::Null,
    });
    write_record(outbox_path, &record)
}

pub(super) struct OutboxContext<'a> {
    pub pending_dir: &'a Path,
    pub sent_dir: &'a Path,
    pub run_dir: &'a Path,
    pub db_paths: &'a Paths,
    pub mailgate_bin: &'a Path,
    pub expected_uid: u32,
}

pub(super) fn process_outbox(context: &OutboxContext<'_>) -> Result<(), AutomationError> {
    let entries = sorted_dir_entries(context.pending_dir)
        .map_err(|error| AutomationError::fail(format!("list pending outbox: {error:#}")))?;
    let mut first_error_code = 0_u8;
    for entry in entries {
        if let Err(error) = finish_outbox(&entry, context) {
            error.emit();
            if first_error_code == 0 {
                first_error_code = error.code;
            }
            eprintln!(
                "siftwire automation: notification remains pending: {}",
                entry.display()
            );
        }
    }
    if first_error_code != 0 {
        return Err(AutomationError::silent(first_error_code));
    }
    Ok(())
}

fn finish_outbox(outbox_path: &Path, context: &OutboxContext<'_>) -> Result<(), AutomationError> {
    if !is_private_owned_file(outbox_path, context.expected_uid) {
        return Err(AutomationError::software(format!(
            "incompatible persisted outbox: {}",
            outbox_path.display()
        )));
    }
    let Some(file_name) = outbox_path.file_name() else {
        return Err(AutomationError::software(format!(
            "incompatible persisted outbox: {}",
            outbox_path.display()
        )));
    };
    let sent_path = context.sent_dir.join(file_name);
    if path_exists_or_symlink(&sent_path) {
        return Err(AutomationError::software(format!(
            "conflicting sent outbox already exists: {}",
            sent_path.display()
        )));
    }
    let bytes = fs::read(outbox_path).map_err(|error| {
        AutomationError::fail(format!("read outbox {}: {error}", outbox_path.display()))
    })?;
    let mut parsed = parse_outbox_record(&bytes).ok_or_else(|| {
        AutomationError::software(format!(
            "incompatible persisted outbox: {}",
            outbox_path.display()
        ))
    })?;
    if parsed.fields.needs_email && parsed.fields.email_id.is_none() {
        send_email(outbox_path, &mut parsed, context.mailgate_bin)?;
    }
    if parsed.fields.delivery_recorded_at.is_none() {
        confirm_delivery(outbox_path, &mut parsed, context.run_dir, context.db_paths)?;
    }
    fs::rename(outbox_path, &sent_path)
        .map_err(|error| AutomationError::fail(format!("move outbox to sent: {error}")))?;
    sync_dir(context.pending_dir)
        .and_then(|()| sync_dir(context.sent_dir))
        .map_err(|error| AutomationError::fail(format!("sync outbox dirs: {error:#}")))?;
    if parsed.fields.needs_email {
        let email_id = parsed.fields.email_id.as_deref().unwrap_or_default();
        println!("siftwire automation: email accepted as Resend message {email_id}");
    } else {
        println!("siftwire automation: recorded NO_REPLY without sending an email");
    }
    Ok(())
}

fn send_email(
    outbox_path: &Path,
    parsed: &mut ParsedOutbox,
    mailgate_bin: &Path,
) -> Result<(), AutomationError> {
    let body = parsed
        .fields
        .request_body
        .as_deref()
        .and_then(parse_mailgate_request_body)
        .ok_or_else(|| {
            AutomationError::software(format!(
                "invalid persisted Mailgate request body: {}",
                outbox_path.display()
            ))
        })?;
    let mailgate_request = json!({
        "schema_version": MAILGATE_REQUEST_SCHEMA,
        "idempotency_key": parsed.fields.idempotency_key,
        "subject": body.subject,
        "text": body.text,
        "html": body.html,
    });
    let mut encoded = serde_json::to_vec(&mailgate_request)
        .map_err(|error| AutomationError::fail(format!("encode Mailgate request: {error}")))?;
    encoded.push(b'\n');

    let (raw_receipt, receipt) = invoke_mailgate_send(mailgate_bin, outbox_path, &encoded)?;
    parsed.fields.email_id = Some(receipt.provider_message_id.clone());
    parsed.raw.insert(
        "email_id".to_owned(),
        Value::String(receipt.provider_message_id),
    );
    parsed.raw.insert(
        "email_accepted_at".to_owned(),
        Value::String(receipt.provider_accepted_at),
    );
    parsed
        .raw
        .insert("mailgate_receipt".to_owned(), Value::Object(raw_receipt));
    write_record(outbox_path, &parsed.raw)
        .map_err(|error| AutomationError::fail(format!("update outbox receipt: {error:#}")))
}

fn invoke_mailgate_send(
    mailgate_bin: &Path,
    outbox_path: &Path,
    encoded: &[u8],
) -> Result<(Map<String, Value>, MailgateReceipt), AutomationError> {
    let mut command = Command::new(mailgate_bin);
    command
        .args(["send", "--profile", "siftwire"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    scrub_child_env(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| AutomationError::fail(format!("start mailgate: {error}")))?;
    let stdin = child.stdin.take();
    // Write stdin concurrently while reading stdout to avoid pipe deadlocks on large HTML payloads.
    let (write_error, output_result) = thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.and_then(|mut pipe| pipe.write_all(encoded).err()));
        let output = child.wait_with_output();
        let write_err = writer.join().ok().flatten();
        (write_err, output)
    });
    let output = output_result
        .map_err(|error| AutomationError::fail(format!("wait for mailgate: {error}")))?;
    if !output.status.success() {
        return Err(AutomationError::fail(format!(
            "Mailgate send failed with {}",
            output.status
        )));
    }
    if let Some(error) = write_error {
        return Err(AutomationError::fail(format!(
            "write mailgate stdin: {error}"
        )));
    }
    parse_mailgate_receipt(&output.stdout).ok_or_else(|| {
        AutomationError::fail(format!(
            "Mailgate returned an invalid receipt for {}",
            outbox_path.display()
        ))
    })
}

fn parse_mailgate_request_body(raw: &str) -> Option<MailgateRequestBody> {
    let body = parse_single_json::<MailgateRequestBody>(raw.as_bytes()).ok()?;
    (!body.subject.is_empty() && !body.text.is_empty() && !body.html.is_empty()).then_some(body)
}

fn parse_mailgate_receipt(bytes: &[u8]) -> Option<(Map<String, Value>, MailgateReceipt)> {
    let raw = parse_single_json::<Map<String, Value>>(bytes).ok()?;
    let receipt = parse_single_json::<MailgateReceipt>(bytes).ok()?;
    is_valid_mailgate_receipt(&receipt).then_some((raw, receipt))
}

fn is_valid_mailgate_receipt(receipt: &MailgateReceipt) -> bool {
    receipt.schema_version == MAILGATE_RESULT_SCHEMA
        && receipt.submission_state == "provider_accepted"
        && !receipt.delivery_state.is_empty()
        && receipt.profile == "siftwire"
        && receipt.provider == "resend"
        && !receipt.provider_message_id.is_empty()
        && !receipt.provider_accepted_at.is_empty()
        && receipt.request_digest.starts_with("sha256:")
}

fn confirm_delivery(
    outbox_path: &Path,
    parsed: &mut ParsedOutbox,
    run_dir: &Path,
    db_paths: &Paths,
) -> Result<(), AutomationError> {
    let next_attempt = parsed.fields.delivery_attempt_count.saturating_add(1);
    parsed.fields.delivery_attempt_count = next_attempt;
    parsed
        .raw
        .insert("delivery_attempt_count".to_owned(), json!(next_attempt));
    parsed.raw.insert(
        "last_delivery_attempt_at".to_owned(),
        Value::String(now_utc_z()),
    );
    write_record(outbox_path, &parsed.raw)
        .map_err(|error| AutomationError::fail(format!("record delivery attempt: {error:#}")))?;

    let delivery_key = outbox_path.file_stem().map_or_else(
        || "outbox".to_owned(),
        |stem| stem.to_string_lossy().into_owned(),
    );
    let delivery_out = run_dir.join(format!("delivery-{delivery_key}.json"));
    let delivery_err = run_dir.join(format!("delivery-{delivery_key}.stderr"));

    let request = BriefRequest {
        action: "confirm_delivery".to_owned(),
        run_id: parsed.fields.siftwire_run_id.clone(),
        delivery_plan_id: parsed.fields.delivery_plan_id.clone(),
        ..BriefRequest::default()
    };
    let outcome = Store::open(&db_paths.database_path)
        .and_then(|store| brief::run_action(db_paths.clone(), &store, &request));
    let result = match outcome {
        Ok(result) => {
            if let Err(error) = write_atomic(&delivery_err, b"")
                .and_then(|()| write_json_atomic(&delivery_out, &result))
            {
                eprintln!(
                    "siftwire automation: failed to write delivery confirmation evidence: {error:#}"
                );
            }
            result
        }
        Err(error) => {
            let _stderr_write = write_atomic(
                &delivery_err,
                format!("run brief task: {error:#}\n").as_bytes(),
            );
            return Err(AutomationError::fail(format!(
                "confirm_delivery failed ({error:#}); retained {}",
                outbox_path.display()
            )));
        }
    };
    if result.rejected
        || result.run_id != parsed.fields.siftwire_run_id
        || result.delivery_plan_id != parsed.fields.delivery_plan_id
    {
        return Err(AutomationError::fail(format!(
            "confirm_delivery returned invalid JSON; retained {}",
            outbox_path.display()
        )));
    }
    let recorded_at = now_utc_z();
    parsed.fields.delivery_recorded_at = Some(recorded_at.clone());
    parsed.raw.insert(
        "delivery_recorded_at".to_owned(),
        Value::String(recorded_at),
    );
    parsed.raw.insert(
        "delivery_record_source".to_owned(),
        Value::String("runner-result".to_owned()),
    );
    write_record(outbox_path, &parsed.raw)
        .map_err(|error| AutomationError::fail(format!("mark delivery recorded: {error:#}")))
}

fn format_email_subject() -> String {
    let local = Timestamp::now().to_zoned_datetime(local_timezone());
    local.strftime("SiftWire — %Y-%m-%d %H:%M %Z").to_string()
}

fn local_timezone() -> TimeZone {
    if let Ok(tz) = env::var("TZ") {
        let name = tz.trim().strip_prefix(':').unwrap_or_else(|| tz.trim());
        if let Some(zone) = resolve_zone_name(name) {
            return zone;
        }
    }
    #[cfg(unix)]
    {
        if let Ok(target) = fs::read_link("/etc/localtime")
            && let Some(text) = target.to_str()
            && let Some(zone) = resolve_zone_name(text)
        {
            return zone;
        }
        if let Ok(contents) = fs::read_to_string("/etc/timezone")
            && let Some(zone) = resolve_zone_name(contents.trim())
        {
            return zone;
        }
        if let Ok(bytes) = fs::read("/etc/localtime")
            && let Ok(zone) = TimeZone::tzif("local", &bytes)
        {
            return zone;
        }
    }
    TimeZone::UTC
}

fn resolve_zone_name(raw: &str) -> Option<TimeZone> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = trimmed
        .split_once("zoneinfo/")
        .map_or(trimmed, |(_prefix, suffix)| {
            suffix
                .strip_prefix("posix/")
                .or_else(|| suffix.strip_prefix("right/"))
                .unwrap_or(suffix)
        });
    crate::timezone::named(candidate).ok()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::{Value, json};
    use tempfile::TempDir;

    use crate::contract::BriefResult;

    use super::{
        create_outbox, is_valid_idempotency_key, parse_mailgate_receipt, parse_outbox_record,
    };

    #[test]
    fn outbox_record_and_receipt_validation_enforce_consistency() {
        let valid_key = format!("siftwire-v2-{}", "a".repeat(64));
        assert!(is_valid_idempotency_key(&valid_key), "valid key rejected");
        assert!(
            !is_valid_idempotency_key("siftwire-legacy"),
            "legacy key accepted"
        );
        assert!(
            !is_valid_idempotency_key(&format!("siftwire-v2-{}", "A".repeat(64))),
            "uppercase key accepted"
        );

        let valid_no_reply = json!({
            "schema_version": "siftwire-email-outbox/v2",
            "siftwire_run_id": "brief-run-1",
            "delivery_plan_id": "plan-brief-run-1",
            "needs_email": false,
            "idempotency_key": valid_key,
            "request_body": null,
            "email_id": null,
            "delivery_attempt_count": 0,
            "last_delivery_attempt_at": null
        });
        assert!(
            parse_outbox_record(valid_no_reply.to_string().as_bytes()).is_some(),
            "valid outbox rejected"
        );

        // Receipt present with missing email_id must be refused so Mailgate cannot resend.
        let inconsistent_acceptance = json!({
            "schema_version": "siftwire-email-outbox/v2",
            "siftwire_run_id": "brief-run-1",
            "delivery_plan_id": "plan-brief-run-1",
            "needs_email": true,
            "idempotency_key": format!("siftwire-v2-{}", "b".repeat(64)),
            "request_body": "{\"subject\":\"S\",\"text\":\"T\",\"html\":\"<p>H</p>\"}",
            "email_id": null,
            "mailgate_receipt": {"schema_version": "mailgate/send-result/v2"},
            "delivery_attempt_count": 0,
            "last_delivery_attempt_at": null
        });
        assert!(
            parse_outbox_record(inconsistent_acceptance.to_string().as_bytes()).is_none(),
            "inconsistent receipt with null email_id was accepted"
        );

        let receipt = json!({
            "schema_version": "mailgate/send-result/v2",
            "submission_state": "provider_accepted",
            "delivery_state": "provider_accepted",
            "profile": "siftwire",
            "provider": "resend",
            "provider_message_id": "email-1",
            "provider_accepted_at": "2026-08-11T12:00:00Z",
            "request_digest": "sha256:abcd",
            "replayed": false
        });
        for (delivery_state, accepted) in [
            ("provider_accepted", true),
            ("complained", true),
            ("future_state", true),
            ("", false),
        ] {
            let mut receipt = receipt.clone();
            if let Some(field) = receipt.get_mut("delivery_state") {
                *field = json!(delivery_state);
            }
            assert_eq!(
                parse_mailgate_receipt(receipt.to_string().as_bytes()).is_some(),
                accepted,
                "acceptance depends on submission_state, not on delivery_state {delivery_state:?}"
            );
        }
        let rejected = json!({
            "schema_version": "mailgate/send-result/v2",
            "submission_state": "rejected"
        });
        assert!(
            parse_mailgate_receipt(rejected.to_string().as_bytes()).is_none(),
            "rejected mailgate receipt accepted"
        );
    }

    #[test]
    fn create_outbox_distinguishes_exact_no_reply_from_trailing_newline() {
        let Ok(temp) = TempDir::new() else {
            return;
        };
        let digest = "a".repeat(64);
        let exact = BriefResult {
            run_id: "run-1".to_owned(),
            delivery_plan_id: "plan-1".to_owned(),
            message: "NO_REPLY".to_owned(),
            text: "NO_REPLY".to_owned(),
            ..BriefResult::default()
        };
        let pending = temp.path().join("pending");
        let exact_path = pending.join("exact.json");
        assert!(
            create_outbox(&exact_path, &digest, &exact).is_ok(),
            "create exact NO_REPLY outbox failed"
        );
        let exact_json: Value = fs::read(&exact_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(Value::Null);
        assert_eq!(exact_json.get("needs_email"), Some(&json!(false)));
        assert_eq!(exact_json.get("request_body"), Some(&Value::Null));

        let newline = BriefResult {
            run_id: "run-2".to_owned(),
            delivery_plan_id: "plan-2".to_owned(),
            message: "NO_REPLY\n".to_owned(),
            text: "TEXT\n".to_owned(),
            html: "<p>HTML</p>\n".to_owned(),
            ..BriefResult::default()
        };
        let newline_path = pending.join("newline.json");
        assert!(
            create_outbox(&newline_path, &digest, &newline).is_ok(),
            "create newline NO_REPLY outbox failed"
        );
        let newline_json: Value = fs::read(&newline_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(Value::Null);
        assert_eq!(newline_json.get("needs_email"), Some(&json!(true)));
        assert!(
            newline_json
                .get("request_body")
                .and_then(Value::as_str)
                .is_some_and(|body| !body.is_empty()),
            "almost-NO_REPLY message lost its Mailgate request body"
        );
    }
}
