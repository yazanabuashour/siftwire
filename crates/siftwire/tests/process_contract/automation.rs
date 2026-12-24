use std::fmt::Write as _;
use std::fs;
use std::io::Read as _;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::{fixture_runner, invoke_cli_json, invoke_fixture, invoke_json, rss_date, text};

const PROMPT: &str = include_str!("../../automation/siftwire-render.md");

const FAKE_AGENT_RUN: &str = r#"#!/bin/sh
set -eu
if [ -n "${RESEND_API_KEY+x}" ] || [ -n "${RESENT_API_KEY+x}" ]; then
  echo "leaked sensitive env into agent-run" >&2
  exit 91
fi
[ "$#" -eq 1 ]
prompt="$1"
prompt_snapshot="${prompt#Read and follow }"
prompt_snapshot="${prompt_snapshot%. Read the editorial projection at *}"
selector_input="${prompt#*Read the editorial projection at }"
selector_input="${selector_input%. Write the selection JSON to *}"
attempt_file="${prompt##*Write the selection JSON to }"
attempt_file="${attempt_file%.}"
[ "$prompt_snapshot" = "$(dirname "$selector_input")/siftwire-render.md" ]
if [ -n "${TEST_AGENT_PWD_CAPTURE:-}" ]; then
  printf '%s\n' "$PWD" >"$TEST_AGENT_PWD_CAPTURE"
fi
if [ -n "${TEST_AGENT_INPUT_CAPTURE:-}" ]; then
  cp -- "$selector_input" "$TEST_AGENT_INPUT_CAPTURE"
fi
if [ -n "${TEST_AGENT_COUNT:-}" ]; then
  printf 'call\n' >>"$TEST_AGENT_COUNT"
fi
if [ "${TEST_AGENT_DIAGNOSTIC:-0}" = "1" ]; then
  printf 'fixture observer diagnostic\n' >&2
fi
selection='{"candidate_indexes":[0]}'
case "${TEST_AGENT_MODE:-select_first}" in
  select_none) selection='{"candidate_indexes":[]}' ;;
  invalid_always) selection='{"candidate_indexes":[99]}' ;;
  exit_failure)
    printf '%s\n' "$selection" >"$attempt_file"
    exit 9
    ;;
esac
if [ -n "${TEST_AGENT_INVALID_ONCE:-}" ] && [ ! -e "$TEST_AGENT_INVALID_ONCE" ]; then
  : >"$TEST_AGENT_INVALID_ONCE"
  selection='{"candidate_indexes":[99]}'
fi
printf '%s\n' '{"candidate_indexes":[1]}' 'human log line'
printf '%s\n' "$selection" >"$attempt_file"
if [ -n "${TEST_AGENT_WAIT_FIFO:-}" ]; then
  printf 'ready\n' >"$TEST_AGENT_READY_FIFO"
  read -r _ <"$TEST_AGENT_WAIT_FIFO"
fi
"#;

const FAKE_MAILGATE: &str = r#"#!/bin/sh
set -eu
if [ -n "${RESEND_API_KEY+x}" ] || [ -n "${RESENT_API_KEY+x}" ]; then
  echo "leaked sensitive env into mailgate" >&2
  exit 92
fi
if [ "$*" = "validate" ]; then
  if [ "${TEST_MAILGATE_MISSING_PROFILE:-0}" = "1" ]; then
    printf '%s\n' '{"schema_version":"mailgate/config-validation/v1","provider":"resend","profiles":["other"]}'
  else
    printf '%s\n' '{"schema_version":"mailgate/config-validation/v1","provider":"resend","profiles":["other","siftwire"]}'
  fi
  exit 0
fi
[ "$*" = "send --profile siftwire" ]
if [ "${TEST_MAILGATE_FORBID_SEND:-0}" = "1" ]; then
  echo "mailgate send was forbidden" >&2
  exit 93
fi
request="$(cat)"
if [ -n "${TEST_MAILGATE_REQUEST:-}" ]; then
  printf '%s\n' "$request" >"$TEST_MAILGATE_REQUEST"
fi
if [ -n "${TEST_MAILGATE_SEND_COUNT:-}" ]; then
  printf 'send\n' >>"$TEST_MAILGATE_SEND_COUNT"
fi
case "$request" in
  *"${TEST_MAILGATE_FAIL_KEY:-no failing key}"*) exit 1 ;;
esac
if [ "${TEST_MAILGATE_REJECT:-0}" = "1" ]; then
  printf '%s\n' '{"schema_version":"mailgate/send-result/v2","submission_state":"rejected"}'
  exit 0
fi
printf '%s\n' '{"schema_version":"mailgate/send-result/v2","submission_state":"provider_accepted","delivery_state":"provider_accepted","profile":"siftwire","request_digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","provider":"resend","provider_message_id":"email-1","provider_accepted_at":"2026-08-11T12:00:00Z","replayed":false}'
"#;

struct AutomationHarness {
    temp: TempDir,
    home: PathBuf,
    bin: PathBuf,
    state: PathBuf,
    runs: PathBuf,
    database: PathBuf,
    mailgate: PathBuf,
    binary: &'static str,
}

impl AutomationHarness {
    fn new() -> Result<Self> {
        let temp = TempDir::new()?;
        let home = temp.path().join("home");
        let bin = temp.path().join("bin");
        let state = temp.path().join("state");
        let runs = state.join("runs");
        let database = temp.path().join("siftwire.sqlite");
        fs::create_dir_all(&home)?;
        fs::create_dir_all(&bin)?;
        let agent_run = bin.join("agent-run");
        let mailgate = bin.join("mailgate");
        write_executable(&agent_run, FAKE_AGENT_RUN)?;
        write_executable(&mailgate, FAKE_MAILGATE)?;
        Ok(Self {
            temp,
            home,
            bin,
            state,
            runs,
            database,
            mailgate,
            binary: fixture_runner()?,
        })
    }

    fn init_db(&self) -> Result<()> {
        let db = self.database.to_string_lossy().into_owned();
        invoke_json(&["config", "--db", &db], &json!({"action": "init"}))?;
        Ok(())
    }

    fn write_rss_feed_at(
        &self,
        filename: &str,
        items: &[(&str, &str)],
        published_at: jiff::Timestamp,
    ) -> Result<String> {
        let path = self.temp.path().join(filename);
        let published = rss_date(published_at);
        let mut xml =
            String::from(r#"<?xml version="1.0"?><rss version="2.0"><channel><title>F</title>"#);
        for (title, link) in items {
            let link_tag = if link.is_empty() {
                String::new()
            } else {
                format!("<link>{link}</link>")
            };
            let _write = write!(
                xml,
                "<item><title>{title}</title>{link_tag}<guid>{title}</guid><pubDate>{published}</pubDate></item>"
            );
        }
        xml.push_str("</channel></rss>");
        fs::write(&path, xml)?;
        let url = url::Url::from_file_path(&path).map_err(|()| anyhow::anyhow!("feed file URL"))?;
        Ok(url.into())
    }

    fn upsert_rss_source(
        &self,
        key: &str,
        url: &str,
        section: &str,
        threshold: &str,
    ) -> Result<()> {
        let db = self.database.to_string_lossy().into_owned();
        invoke_fixture(
            &["config", "--db", &db],
            &json!({
                "action": "upsert_source",
                "source": {
                    "key": key,
                    "label": key,
                    "kind": "rss",
                    "url": url,
                    "section": section,
                    "threshold": threshold,
                    "enabled": true
                }
            }),
        )?;
        Ok(())
    }

    fn set_news_feed(&self, filename: &str, items: &[(&str, &str)]) -> Result<()> {
        let url = self.write_rss_feed_at(filename, items, jiff::Timestamp::now())?;
        self.upsert_rss_source("news", &url, "technology", "medium")
    }

    fn set_stale_news_feed(&self, filename: &str) -> Result<()> {
        let stale = jiff::Timestamp::now()
            .checked_sub(jiff::SignedDuration::from_hours(48))
            .context("calculate stale timestamp")?;
        let url = self.write_rss_feed_at(
            filename,
            &[("Old story", "https://example.test/old")],
            stale,
        )?;
        self.upsert_rss_source("news", &url, "technology", "medium")
    }

    fn set_reader_priorities(&self, priorities: &str) -> Result<()> {
        let db = self.database.to_string_lossy().into_owned();
        invoke_json(
            &["config", "--db", &db],
            &json!({"action": "set_brief_options", "reader_priorities": priorities}),
        )?;
        Ok(())
    }

    fn command(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Command {
        let mut command = Command::new(self.binary);
        let path = format!("{}:/usr/bin:/bin", self.bin.display());
        command
            .arg("automation")
            .args(args)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", path)
            .env("SIFTWIRE_DATABASE_PATH", &self.database)
            .env("SIFTWIRE_STATE_DIR", &self.state)
            .env("SIFTWIRE_RUN_ROOT", &self.runs)
            .env("MAILGATE_BIN", &self.mailgate)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in extra_env {
            command.env(key, value);
        }
        command
    }

    fn run(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Result<Output> {
        self.command(args, extra_env)
            .output()
            .context("run siftwire automation")
    }

    fn run_replay(
        &self,
        prompt: Option<&Path>,
        brief: &Path,
        out_dir: &Path,
        extra_env: &[(&str, &str)],
    ) -> Result<Output> {
        let brief_str = brief.to_string_lossy().into_owned();
        let out_str = out_dir.to_string_lossy().into_owned();
        prompt.map_or_else(
            || self.run(&["--replay", &brief_str, &out_str], extra_env),
            |prompt_path| {
                let prompt_str = prompt_path.to_string_lossy().into_owned();
                self.run(
                    &["--replay", "--prompt", &prompt_str, &brief_str, &out_str],
                    extra_env,
                )
            },
        )
    }

    fn installed_prompt_path(&self) -> PathBuf {
        self.home
            .join(".local/share/siftwire/automation")
            .join(env!("CARGO_PKG_VERSION"))
            .join("siftwire-render.md")
    }
}

fn retained_evidence_dir(output: &Output) -> Result<PathBuf> {
    let stderr = text(&output.stderr);
    stderr
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("siftwire automation: retained evidence: "))
        .map(PathBuf::from)
        .with_context(|| format!("missing retained evidence line in stderr: {stderr}"))
}

fn write_executable(path: &Path, body: &str) -> Result<()> {
    fs::write(path, body)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

fn read_json(path: &Path) -> Result<Value> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("decode {}", path.display()))
}

fn line_count(path: &Path) -> usize {
    fs::read_to_string(path).map_or(0, |contents| contents.lines().count())
}

fn assert_mode(path: &Path, expected: u32) -> Result<()> {
    let actual = fs::symlink_metadata(path)?.permissions().mode() & 0o7777;
    assert_eq!(actual, expected, "unexpected mode for {}", path.display());
    Ok(())
}

fn assert_field(object: &Value, key: &str, expected: &Value) {
    assert_eq!(
        object.get(key),
        Some(expected),
        "unexpected field {key} in {object}"
    );
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn wait_for_fifo_ready(&mut self, ready_fifo: &Path) -> Result<()> {
        let fd = rustix::fs::open(
            ready_fifo,
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .context("open ready FIFO")?;
        let mut reader: fs::File = fd.into();
        let started = Instant::now();
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 64];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => {}
                Ok(count) => {
                    buf.extend_from_slice(chunk.get(..count).unwrap_or_default());
                    if buf.windows(5).any(|window| window == b"ready") {
                        return Ok(());
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error).context("read ready FIFO"),
            }
            if self.0.as_mut().context("child")?.try_wait()?.is_some() {
                let output = self.0.take().context("child")?.wait_with_output()?;
                bail!("automation exited before FIFO rendezvous: {output:?}");
            }
            ensure!(
                started.elapsed() < Duration::from_secs(60),
                "automation FIFO rendezvous stalled"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _kill = child.kill();
            let _wait = child.wait();
        }
    }
}

#[test]
fn automation_preflight_installs_prompt_guards_deps_and_uses_xdg_defaults() -> Result<()> {
    let harness = AutomationHarness::new()?;
    let usage = harness.run(&["--unknown"], &[])?;
    assert_eq!(usage.status.code(), Some(64), "usage exit: {usage:?}");
    let prompt = harness.installed_prompt_path();
    assert_eq!(
        fs::read_to_string(&prompt)?,
        PROMPT,
        "embedded prompt mismatch"
    );
    assert_mode(&prompt, 0o600)?;
    assert_mode(prompt.parent().context("prompt dir")?, 0o700)?;

    let missing_agent = harness.run(&[], &[("PATH", "/usr/bin:/bin")])?;
    assert_eq!(
        missing_agent.status.code(),
        Some(127),
        "missing agent-run exit: {missing_agent:?}"
    );
    assert!(
        !harness.state.exists(),
        "state dir created despite missing agent-run"
    );

    let missing_mailgate = harness.run(&[], &[("MAILGATE_BIN", "nonexistent-mailgate")])?;
    assert_eq!(
        missing_mailgate.status.code(),
        Some(127),
        "missing mailgate exit: {missing_mailgate:?}"
    );
    assert!(
        !harness.state.exists(),
        "state dir created despite missing mailgate"
    );

    let missing_db = harness.run(&[], &[])?;
    assert_eq!(
        missing_db.status.code(),
        Some(1),
        "missing database exit: {missing_db:?}"
    );
    assert!(
        !harness.database.exists(),
        "automation silently created missing database"
    );

    harness.init_db()?;
    let bad_mailgate = harness.run(&[], &[("TEST_MAILGATE_MISSING_PROFILE", "1")])?;
    assert_eq!(
        bad_mailgate.status.code(),
        Some(1),
        "missing mailgate profile exit: {bad_mailgate:?}"
    );

    // XDG_STATE_HOME and XDG_DATA_HOME resolve defaults when explicit overrides are absent.
    let xdg_data = harness.temp.path().join("xdg-data");
    let xdg_state = harness.temp.path().join("xdg-state");
    let xdg_db = xdg_data.join("siftwire/siftwire.sqlite");
    let xdg_db_str = xdg_db.to_string_lossy().into_owned();
    let stale_url = harness.write_rss_feed_at(
        "xdg-stale.xml",
        &[("Old", "https://example.test/old")],
        jiff::Timestamp::now()
            .checked_sub(jiff::SignedDuration::from_hours(48))
            .context("stale time")?,
    )?;
    invoke_fixture(
        &["config", "--db", &xdg_db_str],
        &json!({
            "action": "upsert_source",
            "source": {
                "key": "news", "label": "news", "kind": "rss", "url": stale_url,
                "section": "technology", "threshold": "medium", "enabled": true
            }
        }),
    )?;
    let path = format!("{}:/usr/bin:/bin", harness.bin.display());
    let xdg_output = Command::new(harness.binary)
        .arg("automation")
        .env_clear()
        .env("HOME", &harness.home)
        .env("PATH", path)
        .env("XDG_DATA_HOME", &xdg_data)
        .env("XDG_STATE_HOME", &xdg_state)
        .env("MAILGATE_BIN", &harness.mailgate)
        .stdin(Stdio::null())
        .output()?;
    assert!(
        xdg_output.status.success(),
        "XDG default run failed: {}",
        text(&xdg_output.stderr)
    );
    assert!(
        xdg_data
            .join("siftwire/automation")
            .join(env!("CARGO_PKG_VERSION"))
            .join("siftwire-render.md")
            .is_file(),
        "prompt not installed under XDG_DATA_HOME"
    );
    let sent_count = fs::read_dir(xdg_state.join("automations/siftwire/outbox/sent"))?.count();
    assert_eq!(sent_count, 1, "sent outbox not placed under XDG_STATE_HOME");
    Ok(())
}

#[test]
fn automation_scheduled_end_to_end_delivers_confirms_and_isolates_env() -> Result<()> {
    let harness = AutomationHarness::new()?;
    harness.init_db()?;
    let blog_url = harness.write_rss_feed_at(
        "blog.xml",
        &[("Required post", "https://example.test/required")],
        jiff::Timestamp::now(),
    )?;
    harness.upsert_rss_source("blog", &blog_url, "blogs", "always")?;
    harness.set_news_feed(
        "news.xml",
        &[
            ("First news", "https://example.test/news-1"),
            ("Second news", "https://example.test/news-2"),
        ],
    )?;
    harness.set_reader_priorities("Focus on infrastructure.")?;

    let pwd_capture = harness.temp.path().join("agent.pwd");
    let input_capture = harness.temp.path().join("selector-input.json");
    let invalid_once = harness.temp.path().join("invalid-once");
    let mailgate_req = harness.temp.path().join("mailgate-request.json");
    let output = harness.run(
        &[],
        &[
            ("RESEND_API_KEY", "secret-resend"),
            ("RESENT_API_KEY", "secret-resent"),
            ("SIFTWIRE_RENDER_PROMPT", "/nonexistent/custom-prompt.md"),
            ("TEST_AGENT_PWD_CAPTURE", &pwd_capture.to_string_lossy()),
            ("TEST_AGENT_INPUT_CAPTURE", &input_capture.to_string_lossy()),
            ("TEST_AGENT_INVALID_ONCE", &invalid_once.to_string_lossy()),
            ("TEST_AGENT_DIAGNOSTIC", "1"),
            ("TEST_MAILGATE_REQUEST", &mailgate_req.to_string_lossy()),
        ],
    )?;
    assert!(
        output.status.success(),
        "scheduled run failed: stdout={} stderr={}",
        text(&output.stdout),
        text(&output.stderr)
    );
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("selector emitted diagnostics")
            && stderr.contains("invalid candidate selection on attempt 1")
            && stderr.contains("retained evidence:"),
        "unexpected stderr diagnostics: {stderr}"
    );
    let prompt_dir = harness
        .installed_prompt_path()
        .parent()
        .context("prompt dir")?
        .canonicalize()?;
    assert_eq!(
        fs::read_to_string(&pwd_capture)?.trim(),
        prompt_dir.to_string_lossy(),
        "agent-run did not run in private prompt dir"
    );
    let run_dir = retained_evidence_dir(&output)?;
    verify_scheduled_evidence(&harness, &run_dir, &input_capture, &mailgate_req)
}

fn verify_scheduled_evidence(
    harness: &AutomationHarness,
    run_dir: &Path,
    input_capture: &Path,
    mailgate_req: &Path,
) -> Result<()> {
    assert_mode(run_dir, 0o700)?;
    assert_mode(&run_dir.join("selector-input.json"), 0o600)?;
    assert_mode(&run_dir.join("selection-receipt.json"), 0o600)?;
    assert_mode(&run_dir.join("selection.1.json"), 0o600)?;
    assert_mode(&run_dir.join("selection.2.json"), 0o600)?;
    assert_eq!(
        line_count(&run_dir.join("selector-input.json")),
        1,
        "selector-input.json must be compact single-line JSON"
    );
    assert_eq!(
        fs::read_to_string(run_dir.join("siftwire-render.md"))?,
        PROMPT,
        "SIFTWIRE_RENDER_PROMPT must not override embedded prompt"
    );
    assert_field(
        &read_json(&run_dir.join("selection.1.json"))?,
        "candidate_indexes",
        &json!([99]),
    );
    assert_eq!(
        fs::read(run_dir.join("selection.2.json"))?,
        fs::read(run_dir.join("selection.json"))?,
        "winning attempt was not copied to selection.json"
    );

    let projection = read_json(input_capture)?;
    assert_field(&projection, "input_kind", &json!("editorial_projection"));
    assert_field(
        &projection,
        "reader_priorities",
        &json!("Focus on infrastructure."),
    );
    assert!(projection.get("paths").is_none(), "paths leaked");

    let run_id = projection
        .get("run_id")
        .and_then(Value::as_str)
        .context("run_id in projection")?;
    let receipt = read_json(&run_dir.join("selection-receipt.json"))?;
    assert_field(
        &receipt,
        "schema_version",
        &json!("siftwire-selection-receipt/v1"),
    );
    assert_field(&receipt, "mode", &json!("scheduled"));
    assert_field(&receipt, "selection_origin", &json!("agent"));
    assert_field(&receipt, "candidate_count", &json!(2));
    assert_field(&receipt, "selected_candidate_count", &json!(1));
    assert_field(&receipt, "required_count", &json!(1));
    assert_field(&receipt, "empty_selection_with_candidates", &json!(false));

    verify_scheduled_delivery(harness, run_dir, run_id, mailgate_req)
}

fn verify_scheduled_delivery(
    harness: &AutomationHarness,
    run_dir: &Path,
    run_id: &str,
    mailgate_req: &Path,
) -> Result<()> {
    let digest = sha256(run_id);
    let prepared = read_json(&run_dir.join("prepared.json"))?;
    let mail = read_json(mailgate_req)?;
    assert_field(&mail, "schema_version", &json!("mailgate/send-request/v1"));
    assert_field(
        &mail,
        "idempotency_key",
        &json!(format!("siftwire-v2-{digest}")),
    );
    assert_eq!(mail.get("text"), prepared.get("text"), "mail text mismatch");
    assert_eq!(mail.get("html"), prepared.get("html"), "mail html mismatch");
    assert!(
        mail.get("subject")
            .and_then(Value::as_str)
            .is_some_and(|subject| subject.starts_with("SiftWire — ")),
        "unexpected subject: {mail}"
    );
    assert!(
        mail.get("from").is_none() && mail.get("to").is_none(),
        "Mailgate request must not include from/to: {mail}"
    );

    let sent = harness
        .state
        .join("outbox/sent")
        .join(format!("{digest}.json"));
    assert!(sent.is_file(), "sent outbox missing");
    assert!(
        !harness.state.join("active-job.json").exists(),
        "active-job.json was not cleared"
    );
    assert!(
        !harness.state.join("run-brief-attempt.json").exists(),
        "run-brief-attempt.json was not cleared"
    );

    let sent_record = read_json(&sent)?;
    assert_field(&sent_record, "email_id", &json!("email-1"));
    assert_field(&sent_record, "delivery_attempt_count", &json!(1));
    assert_field(
        &sent_record,
        "delivery_record_source",
        &json!("runner-result"),
    );

    let db = harness.database.to_string_lossy().into_owned();
    let delivered = invoke_cli_json(&["runs", "list", "--delivered", "--json", "--db", &db])?;
    assert_eq!(
        delivered.pointer("/runs/0/run_id"),
        Some(&json!(run_id)),
        "delivery not recorded in SQLite: {delivered}"
    );
    Ok(())
}

#[test]
fn automation_empty_candidates_and_empty_selection_behave_cleanly() -> Result<()> {
    let harness = AutomationHarness::new()?;
    harness.init_db()?;
    harness.set_stale_news_feed("stale.xml")?;

    let agent_count = harness.temp.path().join("agent.count");
    let no_candidates = harness.run(
        &[],
        &[
            ("TEST_AGENT_COUNT", &agent_count.to_string_lossy()),
            ("TEST_MAILGATE_FORBID_SEND", "1"),
        ],
    )?;
    assert!(
        no_candidates.status.success(),
        "no-candidate run failed: {}",
        text(&no_candidates.stderr)
    );
    assert_eq!(
        line_count(&agent_count),
        0,
        "agent-run should be skipped when there are no candidates"
    );
    assert!(
        text(&no_candidates.stdout).contains("recorded NO_REPLY without sending an email"),
        "missing NO_REPLY confirmation"
    );
    let receipt =
        read_json(&retained_evidence_dir(&no_candidates)?.join("selection-receipt.json"))?;
    assert_field(&receipt, "selection_origin", &json!("no_candidates"));
    assert_field(&receipt, "empty_selection_with_candidates", &json!(false));

    harness.set_news_feed("populated.xml", &[("Story A", "https://example.test/a")])?;
    let empty_selection = harness.run(
        &[],
        &[
            ("TEST_AGENT_MODE", "select_none"),
            ("TEST_MAILGATE_FORBID_SEND", "1"),
        ],
    )?;
    assert!(
        empty_selection.status.success(),
        "empty-selection run failed: {}",
        text(&empty_selection.stderr)
    );
    assert!(
        text(&empty_selection.stderr).contains("no news selected from 1 candidates with 7 slots"),
        "missing empty selection warning: {}",
        text(&empty_selection.stderr)
    );
    let empty_receipt =
        read_json(&retained_evidence_dir(&empty_selection)?.join("selection-receipt.json"))?;
    assert_field(&empty_receipt, "selection_origin", &json!("agent"));
    assert_field(
        &empty_receipt,
        "empty_selection_with_candidates",
        &json!(true),
    );
    Ok(())
}

#[test]
fn automation_selector_failure_exit_gating_and_lock_contention_exit_75() -> Result<()> {
    let harness = AutomationHarness::new()?;
    harness.init_db()?;
    harness.set_news_feed("news.xml", &[("Story", "https://example.test/s")])?;

    let agent_count = harness.temp.path().join("agent-fail.count");
    let exit_failure = harness.run(
        &[],
        &[
            ("TEST_AGENT_MODE", "exit_failure"),
            ("TEST_AGENT_COUNT", &agent_count.to_string_lossy()),
        ],
    )?;
    assert_eq!(exit_failure.status.code(), Some(1), "exit_failure status");
    assert_eq!(
        line_count(&agent_count),
        1,
        "nonzero child exit must not retry"
    );
    assert_field(
        &read_json(&harness.state.join("active-job.json"))?,
        "candidate_indexes",
        &Value::Null,
    );

    let invalid_count = harness.temp.path().join("agent-invalid.count");
    let exhausted = harness.run(
        &[],
        &[
            ("TEST_AGENT_MODE", "invalid_always"),
            ("TEST_AGENT_COUNT", &invalid_count.to_string_lossy()),
        ],
    )?;
    assert_eq!(exhausted.status.code(), Some(1), "3x invalid exit");
    assert_eq!(
        line_count(&invalid_count),
        3,
        "invalid selection must retry 3 times"
    );

    let ready_fifo = harness.temp.path().join("ready.fifo");
    let wait_fifo = harness.temp.path().join("wait.fifo");
    assert!(
        Command::new("mkfifo")
            .args([&ready_fifo, &wait_fifo])
            .status()?
            .success(),
        "mkfifo failed"
    );
    let mut guard = ChildGuard(Some(
        harness
            .command(
                &[],
                &[
                    ("TEST_AGENT_READY_FIFO", &ready_fifo.to_string_lossy()),
                    ("TEST_AGENT_WAIT_FIFO", &wait_fifo.to_string_lossy()),
                ],
            )
            .spawn()?,
    ));
    guard.wait_for_fifo_ready(&ready_fifo)?;
    assert_field(
        &read_json(&harness.state.join("active-job.json"))?,
        "candidate_indexes",
        &Value::Null,
    );
    let contended = harness.run(&[], &[])?;
    assert_eq!(
        contended.status.code(),
        Some(75),
        "concurrent run must exit 75: {contended:?}"
    );
    fs::write(&wait_fifo, "release\n")?;
    let first_output = guard.0.take().context("child")?.wait_with_output()?;
    assert!(
        first_output.status.success(),
        "resumed run failed: {}",
        text(&first_output.stderr)
    );
    let db = rusqlite::Connection::open(&harness.database)?;
    let run_count: i64 = db.query_row("SELECT COUNT(*) FROM brief_run", [], |row| row.get(0))?;
    assert_eq!(
        run_count, 1,
        "resuming active-job must not re-run run_brief"
    );
    Ok(())
}

#[test]
fn automation_durable_state_rejection_and_crash_recovery() -> Result<()> {
    let harness = AutomationHarness::new()?;
    harness.init_db()?;

    let rejected = harness.run(&[], &[])?;
    assert_eq!(rejected.status.code(), Some(1), "empty DB run_brief exit");
    assert!(
        !harness.state.join("run-brief-attempt.json").exists(),
        "rejected run_brief retained attempt marker"
    );
    assert!(
        !harness.state.join("active-job.json").exists(),
        "rejected run_brief created active job"
    );

    assert_incompatible_durable_state_exits_70(&harness)?;
    assert_crash_recovery_paths(&harness)
}

fn assert_incompatible_durable_state_exits_70(harness: &AutomationHarness) -> Result<()> {
    let valid_digest = "a".repeat(64);
    let valid_outbox = json!({
        "schema_version": "siftwire-email-outbox/v2",
        "siftwire_run_id": "run-1",
        "delivery_plan_id": "plan-1",
        "needs_email": false,
        "idempotency_key": format!("siftwire-v2-{valid_digest}"),
        "request_body": null,
        "email_id": null,
        "delivery_attempt_count": 0,
        "last_delivery_attempt_at": null
    })
    .to_string();
    let corrupt_selection_active = json!({
        "schema_version": "siftwire-active-job/v2",
        "brief": {
            "runner_protocol": "siftwire-runner/v6",
            "capabilities": ["prepared-delivery/v1", "current-news/v1"],
            "rejected": false,
            "run_id": "corrupt-idx",
            "candidates": [{"title": "Story", "url": "https://example.test/c"}],
            "max_delivery_items": 2,
            "candidate_slots": 1
        },
        "candidate_indexes": [9]
    })
    .to_string();
    let inconsistent_receipt_outbox = json!({
        "schema_version": "siftwire-email-outbox/v2",
        "siftwire_run_id": "run-2",
        "delivery_plan_id": "plan-2",
        "needs_email": true,
        "idempotency_key": format!("siftwire-v2-{}", "b".repeat(64)),
        "request_body": "{\"subject\":\"S\",\"text\":\"T\",\"html\":\"<p>H</p>\"}",
        "email_id": null,
        "mailgate_receipt": {"schema_version": "mailgate/send-result/v2"},
        "delivery_attempt_count": 0,
        "last_delivery_attempt_at": null
    })
    .to_string();

    for (rel, body, mode) in [
        (
            "active-job.json",
            r#"{"schema_version":"foreign/v1","brief":{}}"#,
            0o600,
        ),
        ("active-job.json", corrupt_selection_active.as_str(), 0o600),
        (
            "run-brief-attempt.json",
            r#"{"schema_version":"foreign-attempt/v1","state":"invoking","attempted_at":"2026-08-11T12:00:00Z"}"#,
            0o600,
        ),
        ("outbox/pending/.unrecognized", "garbage", 0o600),
        (
            "outbox/pending/inconsistent.json",
            inconsistent_receipt_outbox.as_str(),
            0o600,
        ),
        ("outbox/pending/loose.json", valid_outbox.as_str(), 0o644),
    ] {
        let path = harness.state.join(rel);
        fs::write(&path, body)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
        let run = harness.run(&[], &[("TEST_MAILGATE_FORBID_SEND", "1")])?;
        assert_eq!(
            run.status.code(),
            Some(70),
            "{rel} (mode {mode:o}) must exit 70: {}",
            text(&run.stderr)
        );
        assert_eq!(
            fs::read_to_string(&path)?,
            body,
            "{rel} was modified despite exit 70"
        );
        fs::remove_file(&path)?;
    }

    assert_pending_queue_conflict_and_symlink_exit_70(harness, &valid_outbox)
}

fn assert_pending_queue_conflict_and_symlink_exit_70(
    harness: &AutomationHarness,
    valid_outbox: &str,
) -> Result<()> {
    // Pending/sent conflict must exit 70 before invoking Mailgate.
    let conflict_pending = harness.state.join("outbox/pending/conflict.json");
    let conflict_sent = harness.state.join("outbox/sent/conflict.json");
    fs::write(&conflict_pending, valid_outbox)?;
    fs::set_permissions(&conflict_pending, fs::Permissions::from_mode(0o600))?;
    fs::write(&conflict_sent, valid_outbox)?;
    assert_eq!(
        harness
            .run(&[], &[("TEST_MAILGATE_FORBID_SEND", "1")])?
            .status
            .code(),
        Some(70),
        "pending/sent conflict must exit 70"
    );
    fs::remove_file(&conflict_pending)?;
    fs::remove_file(&conflict_sent)?;

    // Symlinked pending dir exits 70.
    let real_pending = harness.state.join("outbox/pending");
    fs::remove_dir(&real_pending)?;
    let decoy = harness.temp.path().join("decoy-pending");
    fs::create_dir(&decoy)?;
    symlink(&decoy, &real_pending)?;
    assert_eq!(
        harness.run(&[], &[])?.status.code(),
        Some(70),
        "symlinked pending dir must exit 70"
    );
    fs::remove_file(&real_pending)?;
    fs::create_dir(&real_pending)?;
    Ok(())
}

fn assert_crash_recovery_paths(harness: &AutomationHarness) -> Result<()> {
    // Uncertain attempt (empty run-brief-result.json) exits 70 and keeps marker.
    fs::write(
        harness.state.join("run-brief-attempt.json"),
        r#"{"schema_version":"siftwire-run-attempt/v1","state":"invoking","attempted_at":"2026-08-11T12:00:00Z"}"#,
    )?;
    fs::write(harness.state.join("run-brief-result.json"), "")?;
    fs::write(harness.state.join("run-brief.stderr"), "")?;
    assert_eq!(
        harness.run(&[], &[])?.status.code(),
        Some(70),
        "empty run-brief-result must exit 70"
    );
    assert!(
        harness.state.join("run-brief-attempt.json").is_file()
            && !harness.state.join("active-job.json").exists(),
        "uncertain attempt should retain marker without active job"
    );

    // Recoverable linkless attempt promotes to active-job and delivers without re-collecting.
    let blog_url = harness.write_rss_feed_at(
        "linkless-req.xml",
        &[("Linkless required", "")],
        jiff::Timestamp::now(),
    )?;
    harness.upsert_rss_source("blog", &blog_url, "blogs", "always")?;
    harness.set_news_feed(
        "linkless-news.xml",
        &[("Linkless first", ""), ("Linkless second", "")],
    )?;
    let db_str = harness.database.to_string_lossy().into_owned();
    let real_brief = invoke_fixture(
        &["brief", "--db", &db_str],
        &json!({"action": "run_brief", "dry_run": false}),
    )?;
    fs::write(
        harness.state.join("run-brief-result.json"),
        serde_json::to_vec(&real_brief)?,
    )?;
    let recovered = harness.run(&[], &[])?;
    assert!(
        recovered.status.success(),
        "linkless attempt recovery failed: {}",
        text(&recovered.stderr)
    );
    assert!(
        !harness.state.join("run-brief-attempt.json").exists(),
        "recovered attempt marker was not cleared"
    );

    assert_journaled_attempt_follows_the_database(harness, &db_str)?;
    assert_overlapping_active_and_pending_recovery(harness, &db_str)?;
    assert_resumed_selection_skips_agent(harness, &db_str)
}

fn assert_journaled_attempt_follows_the_database(
    harness: &AutomationHarness,
    db_str: &str,
) -> Result<()> {
    let run_count = || -> Result<i64> {
        let db = rusqlite::Connection::open(&harness.database)?;
        Ok(db.query_row("SELECT COUNT(*) FROM brief_run", [], |row| row.get(0))?)
    };
    let journal = |run_id: &str, result: &Value| -> Result<()> {
        let marker = json!({
            "schema_version": "siftwire-run-attempt/v1", "state": "invoking",
            "attempted_at": "2026-08-11T12:00:00Z", "run_id": run_id,
        });
        fs::write(
            harness.state.join("run-brief-result.json"),
            result.to_string(),
        )?;
        fs::write(
            harness.state.join("run-brief-attempt.json"),
            marker.to_string(),
        )?;
        Ok(())
    };
    harness.set_news_feed("journal.xml", &[("Story J", "https://example.test/j")])?;
    let committed = invoke_fixture(
        &["brief", "--db", db_str],
        &json!({"action": "run_brief", "dry_run": false}),
    )?;
    let committed_id = committed
        .get("run_id")
        .and_then(Value::as_str)
        .context("committed run_id")?;
    let before = run_count()?;
    journal(committed_id, &committed)?;
    let recovered = harness.run(&[], &[])?;
    assert!(
        recovered.status.success(),
        "committed attempt was not recovered: {}",
        text(&recovered.stderr)
    );
    assert_eq!(run_count()?, before, "a committed attempt collected again");
    assert!(
        harness
            .state
            .join("outbox/sent")
            .join(format!("{}.json", sha256(committed_id)))
            .is_file(),
        "the recovered brief was not delivered"
    );

    journal("never-committed", &committed)?;
    let recollected = harness.run(&[], &[])?;
    assert!(
        recollected.status.success(),
        "an uncommitted attempt blocked the next run: {}",
        text(&recollected.stderr)
    );
    assert_eq!(
        run_count()?,
        before.saturating_add(1),
        "an uncommitted attempt must collect again"
    );
    assert!(
        !harness.state.join("run-brief-attempt.json").exists(),
        "the uncommitted attempt was not cleared"
    );
    Ok(())
}

fn assert_overlapping_active_and_pending_recovery(
    harness: &AutomationHarness,
    db_str: &str,
) -> Result<()> {
    // Crash between create_outbox and clear_active_job leaves both records on disk.
    harness.set_news_feed(
        "overlap.xml",
        &[("Overlap story", "https://example.test/overlap")],
    )?;
    let overlap_brief = invoke_fixture(
        &["brief", "--db", db_str],
        &json!({"action": "run_brief", "dry_run": false}),
    )?;
    let overlap_run_id = overlap_brief
        .get("run_id")
        .and_then(Value::as_str)
        .context("overlap run_id")?;
    let prepared = invoke_json(
        &["brief", "--db", db_str],
        &json!({"action": "prepare_delivery", "run_id": overlap_run_id, "candidate_indexes": [0]}),
    )?;
    let overlap_digest = sha256(overlap_run_id);
    let pending_overlap = harness
        .state
        .join("outbox/pending")
        .join(format!("{overlap_digest}.json"));
    let body = json!({
        "subject": "SiftWire — test",
        "text": prepared.get("text"),
        "html": prepared.get("html")
    })
    .to_string();
    fs::write(
        &pending_overlap,
        json!({
            "schema_version": "siftwire-email-outbox/v2",
            "siftwire_run_id": overlap_run_id,
            "delivery_plan_id": prepared.get("delivery_plan_id"),
            "needs_email": true,
            "idempotency_key": format!("siftwire-v2-{overlap_digest}"),
            "request_body": body,
            "email_id": null,
            "delivery_attempt_count": 0,
            "last_delivery_attempt_at": null,
            "delivery_recorded_at": null,
            "delivery_record_source": null
        })
        .to_string(),
    )?;
    fs::set_permissions(&pending_overlap, fs::Permissions::from_mode(0o600))?;
    fs::write(
        harness.state.join("active-job.json"),
        json!({
            "schema_version": "siftwire-active-job/v2",
            "brief": overlap_brief,
            "candidate_indexes": [0]
        })
        .to_string(),
    )?;
    let agent_count = harness.temp.path().join("overlap-agent.count");
    let send_count = harness.temp.path().join("overlap-send.count");
    let overlap_run = harness.run(
        &[],
        &[
            ("TEST_AGENT_COUNT", &agent_count.to_string_lossy()),
            ("TEST_MAILGATE_SEND_COUNT", &send_count.to_string_lossy()),
        ],
    )?;
    assert!(
        overlap_run.status.success(),
        "overlapping active+pending recovery failed: {}",
        text(&overlap_run.stderr)
    );
    assert!(
        text(&overlap_run.stdout).contains(&format!(
            "recovered completed SiftWire run {overlap_run_id}"
        )),
        "missing completed-run recovery message: {}",
        text(&overlap_run.stdout)
    );
    assert_eq!(line_count(&agent_count), 0, "overlap recovery called agent");
    assert_eq!(line_count(&send_count), 1, "overlap recovery sent twice");
    assert!(
        !harness.state.join("active-job.json").exists(),
        "overlap recovery left active-job.json behind"
    );
    Ok(())
}

fn assert_resumed_selection_skips_agent(harness: &AutomationHarness, db_str: &str) -> Result<()> {
    harness.set_news_feed("resume2.xml", &[("Story 2", "https://example.test/r2")])?;
    let resume_brief = invoke_fixture(
        &["brief", "--db", db_str],
        &json!({"action": "run_brief", "dry_run": false}),
    )?;
    fs::write(
        harness.state.join("active-job.json"),
        json!({
            "schema_version": "siftwire-active-job/v2",
            "brief": resume_brief,
            "candidate_indexes": [0]
        })
        .to_string(),
    )?;
    let resumed_agent = harness.temp.path().join("resumed-agent.count");
    let resumed = harness.run(
        &[],
        &[("TEST_AGENT_COUNT", &resumed_agent.to_string_lossy())],
    )?;
    assert!(
        resumed.status.success(),
        "resumed run failed: {}",
        text(&resumed.stderr)
    );
    assert_eq!(
        line_count(&resumed_agent),
        0,
        "resumed selection must not invoke agent-run"
    );
    let receipt = read_json(&retained_evidence_dir(&resumed)?.join("selection-receipt.json"))?;
    assert_field(&receipt, "selection_origin", &json!("resumed"));
    Ok(())
}

type SavedDeliveryPlan = (String, String, String, String, String, String, String);

fn take_delivery_plan(database: &Path) -> Result<SavedDeliveryPlan> {
    let conn = rusqlite::Connection::open(database)?;
    let plan = conn.query_row(
        "SELECT id, run_id, candidate_indexes_json, message, text_body, html_body, items_json FROM delivery_plan",
        [],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        },
    )?;
    conn.execute("DELETE FROM delivery_plan", [])?;
    Ok(plan)
}

fn restore_delivery_plan(database: &Path, plan: &SavedDeliveryPlan) -> Result<()> {
    let conn = rusqlite::Connection::open(database)?;
    conn.execute(
        "INSERT INTO delivery_plan (id, run_id, candidate_indexes_json, message, text_body, html_body, items_json) VALUES (?1,?2,?3,?4,?5,?6,?7)",
        rusqlite::params![plan.0, plan.1, plan.2, plan.3, plan.4, plan.5, plan.6],
    )?;
    Ok(())
}

#[test]
fn automation_delivers_despite_dirty_feed_items_and_unfinished_outbox_writes() -> Result<()> {
    let harness = AutomationHarness::new()?;
    harness.init_db()?;
    harness.set_news_feed(
        "dirty.xml",
        &[
            ("Control\u{7f}title", "https://example.test/a b"),
            ("Script", "javascript:alert(1)"),
        ],
    )?;
    let pending = harness.state.join("outbox/pending");
    fs::create_dir_all(&pending)?;
    fs::write(pending.join(".tmp.0123456789abcdef"), "{\"schema")?;
    let output = harness.run(&[], &[])?;
    assert!(
        output.status.success(),
        "dirty input bricked the run: {}",
        text(&output.stderr)
    );
    assert_eq!(fs::read_dir(&pending)?.count(), 0, "pending is not empty");
    assert_eq!(
        fs::read_to_string(harness.state.join("outbox/tmp/.tmp.0123456789abcdef"))?,
        "{\"schema",
        "the unfinished write was not kept for inspection"
    );
    let brief = read_json(&retained_evidence_dir(&output)?.join("brief.json"))?;
    let mut items = brief
        .get("candidates")
        .and_then(Value::as_array)
        .context("candidates")?
        .iter()
        .map(|item| (item.get("title").cloned(), item.get("url").cloned()))
        .collect::<Vec<_>>();
    items.sort_by_key(|(title, _)| title.as_ref().map(ToString::to_string));
    assert_eq!(
        items,
        [
            (
                Some(json!("Control title")),
                Some(json!("https://example.test/a%20b"))
            ),
            (Some(json!("Script")), Some(json!(""))),
        ],
        "feed items were not normalized"
    );
    Ok(())
}

#[test]
fn automation_outbox_retries_confirmation_without_resending_email() -> Result<()> {
    let harness = AutomationHarness::new()?;
    harness.init_db()?;
    harness.set_news_feed("retry.xml", &[("Story", "https://example.test/x")])?;

    let rejected_send = harness.run(&[], &[("TEST_MAILGATE_REJECT", "1")])?;
    assert_eq!(
        rejected_send.status.code(),
        Some(1),
        "rejected Mailgate receipt must fail"
    );
    let pending_entries = fs::read_dir(harness.state.join("outbox/pending"))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    assert_eq!(pending_entries.len(), 1, "expected one pending outbox");
    let pending_path = pending_entries.first().context("pending outbox")?.clone();
    let pending = read_json(&pending_path)?;
    assert_field(&pending, "needs_email", &json!(true));
    assert_field(&pending, "email_id", &Value::Null);
    assert_field(&pending, "delivery_attempt_count", &json!(0));

    let saved_plan = take_delivery_plan(&harness.database)?;
    // Without new stories, the later briefs send nothing and only the saved record is in play.
    harness.set_stale_news_feed("stale-after-retry.xml")?;
    let send_count = harness.temp.path().join("send.count");
    let first_confirm_fail = harness.run(
        &[],
        &[("TEST_MAILGATE_SEND_COUNT", &send_count.to_string_lossy())],
    )?;
    assert_eq!(
        first_confirm_fail.status.code(),
        Some(69),
        "missing delivery plan must fail confirm_delivery"
    );
    assert_eq!(line_count(&send_count), 1, "Mailgate should send once");
    let after_first = read_json(&pending_path)?;
    assert_field(&after_first, "email_id", &json!("email-1"));
    assert_field(&after_first, "delivery_attempt_count", &json!(2));

    restore_delivery_plan(&harness.database, &saved_plan)?;
    let settled = harness.run(&[], &[("TEST_MAILGATE_FORBID_SEND", "1")])?;
    assert!(
        settled.status.success(),
        "retry settlement failed: {}",
        text(&settled.stderr)
    );
    let sent_path = harness
        .state
        .join("outbox/sent")
        .join(pending_path.file_name().context("filename")?);
    let sent = read_json(&sent_path)?;
    assert_field(&sent, "delivery_attempt_count", &json!(3));
    assert_field(&sent, "delivery_record_source", &json!("runner-result"));
    assert_eq!(
        sent.get("idempotency_key"),
        after_first.get("idempotency_key"),
        "idempotency_key mutated across retries"
    );
    assert_eq!(
        sent.get("request_body"),
        after_first.get("request_body"),
        "request_body mutated across retries"
    );
    assert_eq!(
        sent.get("mailgate_receipt"),
        after_first.get("mailgate_receipt"),
        "mailgate_receipt mutated on final confirmation"
    );
    Ok(())
}

#[test]
fn automation_failed_outbox_record_does_not_block_a_new_brief() -> Result<()> {
    let harness = AutomationHarness::new()?;
    harness.init_db()?;
    harness.set_news_feed("first.xml", &[("First", "https://example.test/first")])?;
    let pending_dir = harness.state.join("outbox/pending");
    let sent_dir = harness.state.join("outbox/sent");
    let names = |dir: &Path| -> Result<Vec<String>> {
        let mut names = fs::read_dir(dir)?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect::<Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    };

    assert_eq!(
        harness
            .run(&[], &[("TEST_MAILGATE_REJECT", "1")])?
            .status
            .code(),
        Some(1),
        "a failed send must fail the run"
    );
    let stuck = names(&pending_dir)?;
    let stuck_name = stuck.first().context("pending record")?;
    let stuck_path = pending_dir.join(stuck_name);
    let before = fs::read(&stuck_path)?;
    let stuck_record = read_json(&stuck_path)?;
    let stuck_key = stuck_record
        .get("idempotency_key")
        .and_then(Value::as_str)
        .context("idempotency key")?;

    harness.set_news_feed("second.xml", &[("Second", "https://example.test/second")])?;
    let continued = harness.run(&[], &[("TEST_MAILGATE_FAIL_KEY", stuck_key)])?;
    assert_eq!(
        continued.status.code(),
        Some(69),
        "only the stuck record must keep failing the run visibly"
    );
    assert!(
        text(&continued.stdout).contains("complete for SiftWire run"),
        "the delivered brief was not reported"
    );
    assert_eq!(names(&pending_dir)?, stuck, "only the stuck record waits");
    assert_eq!(fs::read(&stuck_path)?, before, "stuck record was rewritten");
    assert_eq!(names(&sent_dir)?.len(), 1, "the new brief must be sent");
    assert!(
        !harness.state.join("active-job.json").exists(),
        "the delivered brief left its job active"
    );

    // Crash after queueing: the job and its undeliverable record both remain.
    let evidence = retained_evidence_dir(&continued)?;
    let mut brief = read_json(&evidence.join("brief.json"))?;
    *brief.get_mut("run_id").context("brief run_id")? = stuck_record
        .get("siftwire_run_id")
        .context("stuck run_id")?
        .clone();
    fs::write(
        harness.state.join("active-job.json"),
        json!({
            "schema_version": "siftwire-active-job/v2",
            "brief": brief,
            "candidate_indexes": [0]
        })
        .to_string(),
    )?;
    let queued = harness.run(&[], &[("TEST_MAILGATE_FAIL_KEY", stuck_key)])?;
    assert_eq!(queued.status.code(), Some(1), "stuck record stays visible");
    assert!(
        !harness.state.join("active-job.json").exists(),
        "a queued job must not block the next brief: {}",
        text(&queued.stderr)
    );
    assert_eq!(names(&pending_dir)?, stuck, "queued delivery was lost");

    harness.set_stale_news_feed("stale.xml")?;
    let settled = harness.run(&[], &[])?;
    assert!(settled.status.success(), "{}", text(&settled.stderr));
    assert!(names(&pending_dir)?.is_empty(), "recovered record remains");
    assert!(sent_dir.join(stuck_name).is_file(), "recovered record lost");
    Ok(())
}

#[test]
fn automation_replay_mode_is_isolated_and_supports_prompt_override() -> Result<()> {
    let harness = AutomationHarness::new()?;
    let brief_path = harness.temp.path().join("saved-brief.json");
    let brief_json = json!({
        "runner_protocol": "siftwire-runner/v6",
        "capabilities": ["prepared-delivery/v1", "current-news/v1"],
        "rejected": false,
        "run_id": "replay-run-1",
        "must_include": [],
        "candidates": [{"title": "Story", "url": "https://example.test/story"}],
        "max_delivery_items": 2,
        "candidate_slots": 1,
        "health_footnote": ""
    });
    fs::write(&brief_path, serde_json::to_vec(&brief_json)?)?;
    let before = fs::read(&brief_path)?;

    let out_dir = harness.temp.path().join("replay-out");
    let replay_env = [
        ("SIFTWIRE_DATABASE_PATH", "/nonexistent/replay.sqlite"),
        ("MAILGATE_BIN", "/nonexistent/forbidden-mailgate"),
    ];
    let output = harness.run_replay(None, &brief_path, &out_dir, &replay_env)?;
    assert!(
        output.status.success(),
        "replay failed: {}",
        text(&output.stderr)
    );
    assert_eq!(fs::read(&brief_path)?, before, "replay altered input brief");
    assert!(!harness.state.exists(), "replay touched state dir");
    let stdout_json: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        stdout_json,
        json!({"candidate_indexes": [0]}),
        "replay stdout mismatch"
    );
    let receipt = read_json(&out_dir.join("selection-receipt.json"))?;
    assert_field(&receipt, "mode", &json!("replay"));
    assert_field(&receipt, "selection_origin", &json!("agent"));

    let existing = harness.run_replay(None, &brief_path, &out_dir, &replay_env)?;
    assert_eq!(
        existing.status.code(),
        Some(1),
        "existing replay output directory must be rejected"
    );

    verify_replay_edge_cases(&harness, &brief_path, &brief_json, &replay_env)
}

fn verify_replay_edge_cases(
    harness: &AutomationHarness,
    brief_path: &Path,
    brief_json: &Value,
    replay_env: &[(&str, &str)],
) -> Result<()> {
    let bad_brief = harness.temp.path().join("bad-brief.json");
    let mut bad = brief_json.clone();
    if let Some(map) = bad.as_object_mut() {
        map.insert("runner_protocol".to_owned(), json!("siftwire-runner/v4"));
    }
    fs::write(&bad_brief, serde_json::to_vec(&bad)?)?;
    let bad_out = harness.temp.path().join("bad-out");
    let rejected = harness.run_replay(None, &bad_brief, &bad_out, replay_env)?;
    assert_eq!(
        rejected.status.code(),
        Some(1),
        "incompatible replay brief must fail"
    );
    assert!(!bad_out.exists(), "invalid replay created output dir");

    let zero_brief = harness.temp.path().join("zero-brief.json");
    let mut zero = brief_json.clone();
    if let Some(map) = zero.as_object_mut() {
        map.insert("candidate_slots".to_owned(), json!(0));
    }
    fs::write(&zero_brief, serde_json::to_vec(&zero)?)?;
    let zero_out = harness.temp.path().join("zero-out");
    let agent_count = harness.temp.path().join("replay-zero.count");
    let count_str = agent_count.to_string_lossy().into_owned();
    let mut zero_env = replay_env.to_vec();
    zero_env.push(("TEST_AGENT_COUNT", count_str.as_str()));
    let zero_run = harness.run_replay(None, &zero_brief, &zero_out, &zero_env)?;
    assert!(
        zero_run.status.success(),
        "zero-capacity replay failed: {}",
        text(&zero_run.stderr)
    );
    assert_eq!(
        line_count(&agent_count),
        0,
        "zero-capacity replay must skip agent-run"
    );
    assert_field(
        &read_json(&zero_out.join("selection-receipt.json"))?,
        "selection_origin",
        &json!("no_capacity"),
    );

    let custom_dir = harness.temp.path().join("custom-prompt-dir");
    fs::create_dir(&custom_dir)?;
    let custom_prompt = custom_dir.join("custom.md");
    fs::write(&custom_prompt, "# Custom offline prompt\n")?;
    let custom_out = harness.temp.path().join("custom-out");
    let custom_run =
        harness.run_replay(Some(&custom_prompt), brief_path, &custom_out, replay_env)?;
    assert!(
        custom_run.status.success(),
        "replay --prompt failed: {}",
        text(&custom_run.stderr)
    );
    assert_eq!(
        fs::read_to_string(custom_out.join("siftwire-render.md"))?,
        "# Custom offline prompt\n",
        "custom prompt snapshot mismatch"
    );
    Ok(())
}

fn sha256(text: &str) -> String {
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, text.as_bytes());
    let mut hex = String::with_capacity(digest.as_ref().len().saturating_mul(2));
    for byte in digest.as_ref() {
        let _ignored = write!(hex, "{byte:02x}");
    }
    hex
}
