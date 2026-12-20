#![expect(
    clippy::panic_in_result_fn,
    reason = "process tests return Result for setup while assertions report contract failures"
)]

use jiff::{SignedDuration, Timestamp};

#[path = "process_contract/admission.rs"]
mod admission;
#[path = "process_contract/architecture.rs"]
mod architecture;
#[cfg(unix)]
#[path = "process_contract/automation.rs"]
mod automation;
#[cfg(unix)]
#[path = "process_contract/concurrency.rs"]
mod concurrency;
#[path = "process_contract/current_news.rs"]
mod current_news;
#[path = "process_contract/errors.rs"]
mod errors;

use std::collections::BTreeMap;
use std::fs;
use std::process::{Command, Output, Stdio};
use std::sync::LazyLock;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::json;
use tempfile::TempDir;

const BINARY: &str = env!("CARGO_BIN_EXE_siftwire");

// Cargo exposes paths for normal binaries only. Ask it for the test executable once.
fn fixture_runner() -> Result<&'static str> {
    static RUNNER: LazyLock<Result<String>> = LazyLock::new(|| {
        let profile = std::path::Path::new(BINARY)
            .parent()
            .context("Cargo profile directory")?;
        let mut cargo = Command::new(env!("CARGO"));
        cargo
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args([
                "test",
                "--locked",
                "--no-run",
                "--test",
                "fixture_runner",
                "--message-format=json-render-diagnostics",
                "--target-dir",
            ])
            .arg(profile.parent().context("Cargo target directory")?);
        if !profile.ends_with("debug") {
            cargo
                .arg("--profile")
                .arg(profile.file_name().context("Cargo profile name")?);
        }
        let output = cargo.output()?;
        anyhow::ensure!(
            output.status.success(),
            "build fixture runner: {}",
            text(&output.stderr)
        );
        for line in std::str::from_utf8(&output.stdout)?.lines() {
            let artifact: serde_json::Value = serde_json::from_str(line)?;
            if artifact.pointer("/target/name") == Some(&json!("fixture_runner"))
                && let Some(executable) = artifact
                    .get("executable")
                    .and_then(serde_json::Value::as_str)
            {
                return Ok(executable.to_owned());
            }
        }
        anyhow::bail!("Cargo did not report the fixture runner executable")
    });
    RUNNER
        .as_deref()
        .map_err(|error| anyhow::anyhow!("{error:#}"))
}

#[derive(Deserialize)]
struct ConfigStatus {
    runner_protocol: String,
    capabilities: Vec<String>,
    rejected: bool,
    #[serde(default)]
    runtime_config: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct RunResult {
    runner_protocol: String,
    capabilities: Vec<String>,
    rejected: bool,
    run_id: String,
    #[serde(default)]
    delivery_message_scope: String,
    #[serde(default)]
    must_include: Vec<Item>,
    #[serde(default)]
    candidates: Vec<Item>,
    #[serde(default)]
    sports_section: String,
    #[serde(default)]
    sports_updates: Vec<serde_json::Value>,
    #[serde(default)]
    candidate_slots: usize,
    #[serde(default)]
    reader_priorities: String,
    #[serde(default)]
    suppressed_recent: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct Item {
    title: String,
    url: String,
    #[serde(default)]
    section: String,
}

#[derive(Deserialize)]
struct DeliveryResult {
    rejected: bool,
    #[serde(default)]
    delivery_plan_id: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    html: String,
    #[serde(default)]
    prepared_items: Vec<Item>,
    #[serde(default)]
    rejection_reason: String,
    #[serde(default)]
    final_answer: String,
    #[serde(default)]
    sent_items: Vec<Item>,
}

#[test]
fn process_framing_and_exits() -> Result<()> {
    let unknown = invoke(&["unknown"], None)?;
    assert_eq!(
        unknown.status.code(),
        Some(2),
        "unknown command: {unknown:?}"
    );
    assert!(
        text(&unknown.stderr).contains("unknown siftwire command"),
        "unknown diagnostic: {unknown:?}"
    );

    let temp = TempDir::new()?;
    let database = temp.path().join("siftwire.sqlite");
    let database_text = database.to_string_lossy().into_owned();
    let equals_database = format!("--db={database_text}");
    let result = invoke_json(
        &["config", &equals_database],
        &json!({"action":"inspect_config"}),
    )?;
    assert_eq!(
        result.pointer("/paths/database_path"),
        Some(&json!(database_text))
    );

    let rejected_database = temp.path().join("rejected.sqlite");
    let rejected_database_text = rejected_database.to_string_lossy().into_owned();
    for input in [
        "null",
        "[]",
        "{\"action\":",
        "{\"action\":\"inspect_config\",\"unknown\":true}",
        "{\"action\":\"inspect_config\"}\n{\"action\":\"inspect_config\"}",
    ] {
        let output = invoke(&["config", "--db", &rejected_database_text], Some(input))?;
        assert_eq!(output.status.code(), Some(1), "input {input:?}: {output:?}");
        assert!(output.stdout.is_empty(), "input {input:?}: {output:?}");
        assert!(
            text(&output.stderr).contains("decode config request:"),
            "input {input:?}: {output:?}"
        );
        assert!(
            !rejected_database.exists(),
            "transport failure initialized storage for input {input:?}"
        );
    }
    Ok(())
}

const DELIVERY_STORY_URL: &str = r"https://example.test/article?pattern=\d";

fn delivery_feed_xml() -> String {
    format!(
        r#"<?xml version="1.0"?><rss version="2.0"><channel><title>Fixture</title><item><title>Contract story</title><link>{DELIVERY_STORY_URL}</link><guid>story-1</guid><pubDate>{}</pubDate></item></channel></rss>"#,
        rss_date(Timestamp::now())
    )
}

#[test]
fn config_and_delivery_through_process_contract() -> Result<()> {
    let temp = TempDir::new()?;
    let feed = temp.path().join("feed.xml");
    fs::write(&feed, delivery_feed_xml())?;
    let feed_url = url::Url::from_file_path(&feed)
        .map_err(|()| anyhow::anyhow!("fixture path is not an absolute file URL"))?;
    let database = temp.path().join("contract.sqlite");
    let database_text = database.to_string_lossy().into_owned();
    let upsert = json!({
        "action": "upsert_source",
        "source": {
            "key": "fixture", "label": "Fixture", "kind": "rss",
            "url": feed_url, "section": "technology", "threshold": "medium",
            "enabled": true
        }
    });
    let config = ["config", "--db", &database_text];
    let refused: ConfigStatus = decode(invoke_json(&config, &upsert)?)?;
    assert!(
        refused.rejected,
        "the production runner accepted a local feed"
    );
    let configured: ConfigStatus = decode(invoke_fixture(&config, &upsert)?)?;
    assert!(!configured.rejected, "source configuration was rejected");
    assert_eq!(configured.runner_protocol, "siftwire-runner/v6");
    for capability in [
        "current-news/v1",
        "prepared-delivery/v1",
        "rss-release-routing/v1",
        "reader-priorities/v1",
    ] {
        assert!(
            configured
                .capabilities
                .iter()
                .any(|value| value == capability),
            "config omitted {capability}"
        );
    }

    let run: RunResult = decode(invoke_fixture(
        &["brief", "--db", &database_text],
        &json!({"action": "run_brief", "dry_run": false}),
    )?)?;
    assert!(!run.rejected, "run was rejected");
    assert_eq!(run.runner_protocol, "siftwire-runner/v6");
    for capability in [
        "current-news/v1",
        "prepared-delivery/v1",
        "rss-release-routing/v1",
        "reader-priorities/v1",
    ] {
        assert!(
            run.capabilities.iter().any(|value| value == capability),
            "run omitted {capability}"
        );
    }
    assert_eq!(run.candidates.len(), 1, "candidate count differs");
    assert_eq!(
        run.delivery_message_scope, "current_brief_only",
        "delivery message scope differs"
    );
    let item = run
        .candidates
        .first()
        .context("run did not return a candidate")?;
    let message = format!("## News\n\n- [{}](<{}>)", item.title, item.url);
    let prepared = assert_normal_prepared_plan(&database_text, &run.run_id, &message)?;
    assert!(
        prepared
            .html
            .contains(&format!(r#"href="{DELIVERY_STORY_URL}""#)),
        "prepared HTML did not preserve the query backslash"
    );
    let request = json!({
        "action": "confirm_delivery",
        "run_id": run.run_id.clone(),
        "delivery_plan_id": prepared.delivery_plan_id
    });
    let delivery: DeliveryResult =
        decode(invoke_json(&["brief", "--db", &database_text], &request)?)?;
    assert!(!delivery.rejected, "delivery was rejected");
    assert_eq!(
        delivery.final_answer,
        format!("Current brief\n\n{message}"),
        "final answer differs"
    );
    let retry: DeliveryResult = decode(invoke_json(&["brief", "--db", &database_text], &request)?)?;
    assert!(!retry.rejected, "identical retry was rejected");

    assert_delivery_conflict_and_followup_runs(&database_text, &run.run_id)?;
    assert_runs_report_selection_evidence(&database_text, &run.run_id, &message, &prepared.html)?;
    Ok(())
}

fn assert_delivery_conflict_and_followup_runs(database: &str, run_id: &str) -> Result<()> {
    let prepare_after_delivery: DeliveryResult = decode(invoke_json(
        &["brief", "--db", database],
        &json!({"action": "prepare_delivery", "run_id": run_id, "candidate_indexes": [0]}),
    )?)?;
    assert!(
        prepare_after_delivery.rejected
            && prepare_after_delivery
                .rejection_reason
                .contains("already delivered"),
        "delivered run accepted another preparation"
    );
    let repeat: RunResult = decode(invoke_fixture(
        &["brief", "--db", database],
        &json!({"action": "run_brief", "dry_run": false}),
    )?)?;
    assert!(repeat.candidates.is_empty(), "repeat candidate returned");
    assert_eq!(
        repeat.suppressed_recent.len(),
        1,
        "confirmed current news must reach delivery-based suppression"
    );
    let empty: DeliveryResult = decode(invoke_json(
        &["brief", "--db", database],
        &json!({"action": "prepare_delivery", "run_id": repeat.run_id, "candidate_indexes": []}),
    )?)?;
    assert!(!empty.rejected, "empty preparation was rejected");
    assert_eq!(
        empty.message, "NO_REPLY",
        "empty brief must not invent content"
    );
    assert!(
        empty.html.is_empty(),
        "empty brief must not produce rich email"
    );
    let confirmed: DeliveryResult = decode(invoke_json(
        &["brief", "--db", database],
        &json!({"action": "confirm_delivery", "run_id": repeat.run_id, "delivery_plan_id": empty.delivery_plan_id}),
    )?)?;
    assert!(!confirmed.rejected, "empty delivery was rejected");
    let dry: RunResult = decode(invoke_fixture(
        &["brief", "--db", database],
        &json!({"action": "run_brief", "dry_run": true}),
    )?)?;
    assert!(!dry.rejected, "dry run was rejected");
    Ok(())
}

fn assert_normal_prepared_plan(
    database: &str,
    run_id: &str,
    message: &str,
) -> Result<DeliveryResult> {
    let unprepared = invoke_cli_json(&["runs", "show", run_id, "--json", "--db", database])?;
    assert_eq!(
        unprepared.get("delivery_html"),
        Some(&serde_json::Value::Null),
        "undelivered run must expose null HTML"
    );
    let prepared: DeliveryResult = decode(invoke_json(
        &["brief", "--db", database],
        &json!({"action": "prepare_delivery", "run_id": run_id, "candidate_indexes": [0]}),
    )?)?;
    assert!(!prepared.rejected, "normal delivery plan was rejected");
    assert_eq!(prepared.message, message, "prepared normal message differs");
    assert!(!prepared.html.is_empty(), "fixture must prepare rich HTML");
    let unconfirmed = invoke_cli_json(&["runs", "show", run_id, "--json", "--db", database])?;
    assert_eq!(
        unconfirmed.get("delivery_html"),
        Some(&serde_json::Value::Null),
        "prepared HTML must stay hidden until confirmation"
    );
    let db = rusqlite::Connection::open(database)?;
    let context: String = db.query_row(
        "SELECT context_json FROM brief_run_delivery_context WHERE run_id = ?1",
        [run_id],
        |row| row.get(0),
    )?;
    let selection: String = db.query_row(
        "SELECT selection_json FROM fetch_log WHERE run_id = ?1",
        [run_id],
        |row| row.get(0),
    )?;
    db.execute(
        "UPDATE fetch_log SET selection_json = 'invalid archive JSON' WHERE run_id = ?1",
        [run_id],
    )?;
    db.execute(
        "UPDATE brief_run_delivery_context SET context_json = \
         json_set(context_json, '$.sports_timezone', 'invalid renderer timezone') WHERE run_id = ?1",
        [run_id],
    )?;
    let replay: DeliveryResult = decode(invoke_json(
        &["brief", "--db", database],
        &json!({"action": "prepare_delivery", "run_id": run_id, "candidate_indexes": [0]}),
    )?)?;
    assert!(
        !replay.rejected,
        "saved plan replay read archive or rendering inputs"
    );
    assert_eq!(
        replay.delivery_plan_id, prepared.delivery_plan_id,
        "replay changed the saved plan identifier"
    );
    assert_eq!(
        replay.message, prepared.message,
        "replay changed the exact Markdown body"
    );
    assert_eq!(
        replay.text, prepared.text,
        "replay changed the exact plain-text body"
    );
    assert_eq!(
        replay.html, prepared.html,
        "replay changed the exact HTML body"
    );
    let changed: DeliveryResult = decode(invoke_json(
        &["brief", "--db", database],
        &json!({"action": "prepare_delivery", "run_id": run_id, "candidate_indexes": []}),
    )?)?;
    assert!(
        changed.rejected,
        "run accepted a second delivery plan with different candidates"
    );
    assert!(
        changed
            .rejection_reason
            .contains("different candidate indexes"),
        "candidate conflict depended on archive or renderer inputs"
    );
    db.execute(
        "UPDATE brief_run_delivery_context SET context_json = ?1 WHERE run_id = ?2",
        rusqlite::params![context, run_id],
    )?;
    db.execute(
        "UPDATE fetch_log SET selection_json = ?1 WHERE run_id = ?2",
        rusqlite::params![selection, run_id],
    )?;
    Ok(prepared)
}

fn assert_runs_report_selection_evidence(
    database_text: &str,
    run_id: &str,
    message: &str,
    html: &str,
) -> Result<()> {
    let configured: ConfigStatus = decode(invoke_json(
        &["config", "--db", database_text],
        &json!({"action": "set_brief_options", "sports_timezone": "Pacific/Auckland"}),
    )?)?;
    assert!(!configured.rejected, "updated timezone was rejected");
    let listing = invoke_cli_json(&["runs", "list", "--json", "--db", database_text])?;
    let runs = listing
        .get("runs")
        .and_then(|runs| runs.as_array())
        .context("runs list payload differs")?;
    assert_eq!(runs.len(), 2, "dry runs must not persist run rows");
    assert!(
        runs.iter().all(|run| run.get("delivery_html").is_none()),
        "runs list must not expose delivery HTML"
    );

    let detail = invoke_cli_json(&["runs", "show", run_id, "--json", "--db", database_text])?;
    assert_eq!(
        detail.get("delivery_html").and_then(|value| value.as_str()),
        Some(html),
        "confirmed HTML must exactly match the immutable prepared body"
    );
    let stored_message = detail
        .pointer("/run/message")
        .and_then(|value| value.as_str())
        .context("run delivery message missing")?;
    assert_eq!(stored_message, message, "delivered message differs");
    let delivery_statuses: Vec<&str> = detail
        .pointer("/candidates")
        .and_then(|items| items.as_array())
        .context("candidates payload differs")?
        .iter()
        .filter_map(|item| {
            item.get("delivery_status")
                .and_then(serde_json::Value::as_str)
        })
        .collect();
    assert_eq!(
        delivery_statuses,
        vec!["sent"],
        "candidate delivery statuses differ"
    );
    assert_eq!(
        detail
            .pointer("/sent_items")
            .and_then(|items| items.as_array())
            .map(Vec::len),
        Some(1),
        "sent item count differs"
    );
    let missing = invoke(
        &["runs", "show", "missing-run", "--db", database_text],
        None,
    )?;
    assert_eq!(missing.status.code(), Some(1), "unknown run: {missing:?}");
    Ok(())
}

fn rss_date(timestamp: Timestamp) -> String {
    timestamp
        .strftime("%a, %-d %b %Y %H:%M:%S +0000")
        .to_string()
}

fn write_sports_schedule(temp: &TempDir) -> Result<url::Url> {
    let now = Timestamp::now();
    let upcoming = now
        .checked_add(SignedDuration::from_hours(144))
        .context("calculate upcoming fixture")?;
    let completed = now
        .checked_sub(SignedDuration::from_hours(24))
        .context("calculate completed fixture")?;
    let schedule = temp.path().join("schedule.json");
    fs::write(
        &schedule,
        serde_json::to_vec(&json!({
            "events": [
                {
                    "id": "upcoming-1",
                    "date": upcoming.to_string(),
                    "name": "Team Beta at Team Alpha",
                    "links": [{"href": "https://example.test/events/upcoming-1", "rel": ["web"]}],
                    "competitions": [{"competitors": [
                        {"homeAway": "home", "team": {"displayName": "Team Alpha"}},
                        {"homeAway": "away", "team": {"displayName": "Team Beta"}}
                    ]}]
                },
                {
                    "id": "final-1",
                    "date": completed.to_string(),
                    "name": "Team Gamma at Team Alpha",
                    "links": [{"href": "https://example.test/events/final-1", "rel": ["web"]}],
                    "status": {"type": {"completed": true}},
                    "competitions": [{"competitors": [
                        {"homeAway": "home", "score": "2", "winner": true, "team": {"displayName": "Team Alpha"}},
                        {"homeAway": "away", "score": "0", "winner": false, "team": {"displayName": "Team Gamma"}}
                    ]}]
                }
            ],
            "season": {"displayName": "Example League"}
        }))?,
    )?;
    url::Url::from_file_path(&schedule)
        .map_err(|()| anyhow::anyhow!("fixture path is not an absolute file URL"))
}

#[test]
fn sports_updates_use_their_own_recurring_section() -> Result<()> {
    let temp = TempDir::new()?;
    let schedule_url = write_sports_schedule(&temp)?;
    let database_text = temp
        .path()
        .join("sports.sqlite")
        .to_string_lossy()
        .into_owned();

    let configured: ConfigStatus = decode(invoke_json(
        &["config", "--db", &database_text],
        &json!({
            "action": "set_brief_options",
            "max_delivery_items": 5,
            "sports_pre_game_days": 7,
            "sports_post_game_days": 3,
            "sports_timezone": "UTC",
            "reader_priorities": "  Favor team news.\n"
        }),
    )?)?;
    assert!(!configured.rejected, "sports options were rejected");
    assert_eq!(
        configured
            .runtime_config
            .get("sports_timezone")
            .map(String::as_str),
        Some("UTC"),
        "sports timezone was not stored"
    );

    let source: ConfigStatus = decode(invoke_fixture(
        &["config", "--db", &database_text],
        &json!({
            "action": "upsert_source",
            "source": {
                "key": "team_alpha", "label": "Team Alpha", "kind": "sports_schedule",
                "url": schedule_url, "section": "sports", "threshold": "medium",
                "schedule_format": "espn", "enabled": true
            }
        }),
    )?)?;
    assert!(!source.rejected, "sports source was rejected");

    let run: RunResult = decode(invoke_fixture(
        &["brief", "--db", &database_text],
        &json!({"action": "run_brief", "dry_run": false}),
    )?)?;
    assert!(run.must_include.is_empty(), "sports entered must_include");
    assert!(
        run.candidates.is_empty(),
        "sports entered candidate selection"
    );
    assert_eq!(
        run.candidate_slots, 5,
        "sports consumed normal candidate capacity"
    );
    assert_eq!(run.reader_priorities, "Favor team news.");
    assert_eq!(run.sports_updates.len(), 2, "sports updates are incomplete");
    assert!(run.sports_section.contains("### Upcoming fixtures"));
    assert!(run.sports_section.contains("### Recent results"));
    assert_sports_prepared_plan(&database_text, &run)?;
    Ok(())
}

fn assert_sports_prepared_plan(database: &str, run: &RunResult) -> Result<()> {
    let prepared: DeliveryResult = decode(invoke_json(
        &["brief", "--db", database],
        &json!({"action": "prepare_delivery", "run_id": run.run_id, "candidate_indexes": []}),
    )?)?;
    assert!(!prepared.rejected, "sports delivery plan was rejected");
    assert_eq!(
        prepared.message, run.sports_section,
        "prepared message duplicated or omitted sports"
    );
    assert!(
        prepared.text.contains("Upcoming fixtures"),
        "plain text omitted upcoming fixtures"
    );
    assert!(
        prepared.text.contains("Recent results"),
        "plain text omitted recent results"
    );
    assert!(
        prepared.html.contains(">Sports</h2>"),
        "HTML omitted sports section"
    );
    assert_eq!(
        prepared.prepared_items.len(),
        2,
        "prepared sports item evidence differs"
    );
    let delivery: DeliveryResult = decode(invoke_json(
        &["brief", "--db", database],
        &json!({
            "action": "confirm_delivery",
            "run_id": run.run_id,
            "delivery_plan_id": prepared.delivery_plan_id
        }),
    )?)?;
    assert!(!delivery.rejected, "sports delivery was rejected");
    assert_eq!(
        delivery.sent_items.len(),
        2,
        "confirmed sports item evidence differs"
    );
    Ok(())
}

#[test]
fn default_database_rejects_empty_home_and_blank_overrides() -> Result<()> {
    for database in [None, Some(" ")] {
        let mut command = runner_command(BINARY);
        command.env("HOME", "");
        if let Some(database) = database {
            command.env("SIFTWIRE_DATABASE_PATH", database);
        }
        let output = invoke_command(command, &["config"], Some(r#"{"action":"inspect_config"}"#))?;
        assert_eq!(
            output.status.code(),
            Some(1),
            "empty HOME selected a database: {output:?}"
        );
        assert!(
            text(&output.stderr).contains("HOME is not set or empty"),
            "empty HOME diagnostic changed: {output:?}"
        );
    }
    Ok(())
}

fn invoke_json(arguments: &[&str], request: &serde_json::Value) -> Result<serde_json::Value> {
    run_json(BINARY, arguments, Some(request))
}

fn invoke_fixture(arguments: &[&str], request: &serde_json::Value) -> Result<serde_json::Value> {
    run_json(fixture_runner()?, arguments, Some(request))
}

fn invoke_cli_json(arguments: &[&str]) -> Result<serde_json::Value> {
    run_json(BINARY, arguments, None)
}

fn run_json(
    binary: &str,
    arguments: &[&str],
    request: Option<&serde_json::Value>,
) -> Result<serde_json::Value> {
    let input = request.map(serde_json::to_string).transpose()?;
    let output = invoke_command(runner_command(binary), arguments, input.as_deref())?;
    if !output.status.success() {
        anyhow::bail!("siftwire {arguments:?}: {}", text(&output.stderr));
    }
    serde_json::from_slice(&output.stdout).context("decode siftwire output")
}

fn invoke(arguments: &[&str], input: Option<&str>) -> Result<Output> {
    invoke_command(runner_command(BINARY), arguments, input)
}

fn runner_command(binary: &str) -> Command {
    let mut command = Command::new(binary);
    command
        .env_remove("SIFTWIRE_BIN")
        .env_remove("SIFTWIRE_DATABASE_PATH")
        .env_remove("SIFTWIRE_RENDER_PROMPT")
        .env_remove("XDG_DATA_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn invoke_command(mut command: Command, arguments: &[&str], input: Option<&str>) -> Result<Output> {
    let mut child = command.args(arguments).spawn().context("start siftwire")?;
    if let Some(input) = input {
        use std::io::Write as _;
        child
            .stdin
            .take()
            .context("open siftwire stdin")?
            .write_all(input.as_bytes())?;
    }
    child.wait_with_output().context("wait for siftwire")
}

fn decode<T: for<'de> Deserialize<'de>>(value: serde_json::Value) -> Result<T> {
    serde_json::from_value(value).context("decode typed siftwire result")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn retired_delivery_writes_and_commands_are_rejected() -> Result<()> {
    let temp = TempDir::new()?;
    let database = temp
        .path()
        .join("rejected.sqlite")
        .to_string_lossy()
        .into_owned();
    invoke_json(&["config", "--db", &database], &json!({"action":"init"}))?;
    let retired = invoke_json(
        &["brief", "--db", &database],
        &json!({"action":"record_delivery","run_id":"old"}),
    )?;
    assert_eq!(
        retired.get("rejected"),
        Some(&json!(true)),
        "manual delivery action remained writable"
    );
    assert_eq!(
        retired.get("candidate_slots"),
        Some(&json!(0)),
        "zero capacity must remain explicit on the wire"
    );
    let body = invoke(
        &["brief", "--db", &database],
        Some(r#"{"action":"record_delivery","run_id":"old","message":"changed"}"#),
    )?;
    assert_eq!(
        body.status.code(),
        Some(1),
        "removed message field must fail decoding"
    );
    assert!(body.stdout.is_empty(), "decode failure emitted a result");
    let removed = invoke(&["source", "list", "--db", &database], None)?;
    assert_eq!(
        removed.status.code(),
        Some(2),
        "removed source command remained available"
    );
    assert!(
        removed.stdout.is_empty(),
        "removed command emitted result JSON"
    );
    Ok(())
}
