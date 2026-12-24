#![expect(
    clippy::panic_in_result_fn,
    reason = "storage behavior tests return Result for SQLite setup while assertions report contract failures"
)]

use jiff::Timestamp;

use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::thread;

use anyhow::{Context, Result, bail};
use rusqlite::Connection;
use tempfile::TempDir;

use crate::contract::DeliveryItem;
use crate::domain::{
    SCHEDULE_FILTER_STANDINGS_TOP_TWO, SCHEDULE_FORMAT_RIOT, SOURCE_KIND_SCHEDULE, Source,
};

use super::{
    BriefRunCommit, CollectionBatch, DeliveryPlan, RUNTIME_CONFIG_MAX_DELIVERY_ITEMS, Store,
};

#[cfg(unix)]
#[test]
fn collection_descriptor_preserves_sqlite_lifetime_locks() -> Result<()> {
    const PROBE: &str = "SIFTWIRE_TEST_SQLITE_LOCK_PROBE";
    const EXPECTED: &str = "SIFTWIRE_TEST_SQLITE_LOCK_EXPECTED";
    if let Some(path) = std::env::var_os(PROBE) {
        let file = fs::OpenOptions::new().read(true).write(true).open(path)?;
        let result =
            rustix::fs::fcntl_lock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive);
        let locked = matches!(
            result,
            Err(rustix::io::Errno::ACCESS | rustix::io::Errno::AGAIN)
        );
        assert_eq!(
            locked,
            std::env::var(EXPECTED)?.as_str() == "locked",
            "SQL exclusive probe: {result:?}"
        );
        return Ok(());
    }
    let temp = TempDir::new()?;
    let path = temp.path().join("lifetime.sqlite");
    let store = Store::open(&path)?;
    store.runtime_config()?;
    store.lock_collection()?;
    let probe = |expected: &str| -> Result<()> {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "storage::tests::collection_descriptor_preserves_sqlite_lifetime_locks",
                "--nocapture",
            ])
            .env(PROBE, &path)
            .env(EXPECTED, expected)
            .output()?;
        assert!(
            output.status.success(),
            "SQL lock lifetime failed: {output:?}"
        );
        Ok(())
    };
    probe("locked")?;
    drop(store);
    probe("unlocked")?;
    Ok(())
}

fn schema_version(store: &Store) -> Result<i64> {
    store
        .connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .context("read schema user_version")
}

fn downgrade_schema_to(store: &Store, version: i64) -> Result<()> {
    store.connection.execute_batch(
        "DROP TABLE source_http_cache; \
         DROP INDEX idx_delivery_delivered_at; \
         DROP INDEX idx_brief_run_started_at; \
         DROP INDEX idx_sent_item_kind_url; \
         DROP INDEX idx_sent_item_run_id; \
         DROP INDEX idx_sent_item_delivery_id;",
    )?;
    if version < 2 {
        store
            .connection
            .execute_batch("ALTER TABLE brief_source DROP COLUMN release_url_prefixes_json;")?;
    }
    store
        .connection
        .execute_batch(&format!("PRAGMA user_version = {version};"))?;
    Ok(())
}

fn test_store() -> Result<(TempDir, Store)> {
    let temp = TempDir::new()?;
    let store = Store::open(temp.path().join("siftwire.sqlite"))?;
    Ok((temp, store))
}

#[test]
fn incompatible_databases_are_rejected_without_mutation() -> Result<()> {
    let temp = TempDir::new()?;
    for (name, sql) in [
        (
            "old",
            "CREATE TABLE brief_source (key TEXT PRIMARY KEY); INSERT INTO brief_source VALUES ('preserve');",
        ),
        (
            "partial",
            "CREATE TABLE brief_source (key TEXT PRIMARY KEY); PRAGMA user_version = 1;",
        ),
        ("future", "PRAGMA user_version = 4;"),
        ("foreign", "PRAGMA application_id = 42;"),
    ] {
        let path = temp.path().join(format!("{name}.sqlite"));
        Connection::open(&path)?.execute_batch(sql)?;
        let before = fs::read(&path)?;
        let error = Store::open(&path)
            .err()
            .context("incompatible database accepted")?;
        assert!(error.to_string().contains("incompatible"), "{error:#}");
        assert_eq!(fs::read(&path)?, before, "rejection mutated {name}");
        assert!(!sidecar(&path, "-wal").exists());
    }
    let path = temp.path().join("modified.sqlite");
    let store = Store::open(&path)?;
    store
        .connection
        .execute_batch("DROP INDEX idx_fetch_log_run_id")?;
    drop(store);
    let before = fs::read(&path)?;
    assert!(
        Store::open(&path).is_err(),
        "modified current schema accepted"
    );
    assert_eq!(fs::read(&path)?, before);
    Ok(())
}

#[test]
fn incompatible_uncheckpointed_wal_is_rejected_without_mutation() -> Result<()> {
    let temp = TempDir::new()?;
    let source = temp.path().join("source.sqlite");
    drop(Store::open(&source)?);
    let writer = Connection::open(&source)?;
    writer.execute_batch(
        "PRAGMA wal_autocheckpoint = 0; \
         PRAGMA user_version = 4; \
         CREATE TABLE preserved (value TEXT); \
         INSERT INTO preserved VALUES ('committed only in WAL');",
    )?;
    // Copy while the writer is open to reproduce an interrupted process without
    // SQLite's last-connection checkpoint. The main database alone is compatible.
    let path = temp.path().join("interrupted.sqlite");
    let wal = sidecar(&path, "-wal");
    fs::copy(&source, &path)?;
    fs::copy(sidecar(&source, "-wal"), &wal)?;
    let before = fs::read(&path)?;
    let wal_before = fs::read(&wal)?;
    assert!(!wal_before.is_empty(), "fixture has no committed WAL");
    let error = Store::open(&path)
        .err()
        .context("incompatible WAL database accepted")?;
    assert!(error.to_string().contains("incompatible"), "{error:#}");
    assert!(fs::read(&path)? == before, "rejection checkpointed WAL");
    assert!(fs::read(&wal)? == wal_before, "rejection modified WAL");
    Ok(())
}

fn runtime_config_snapshot(store: &Store) -> Result<Vec<(String, String, String)>> {
    Ok(store
        .connection
        .prepare("SELECT key_name, value_text, updated_at FROM runtime_config ORDER BY key_name")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

#[test]
fn reopening_preserves_configuration_state_and_delivery_evidence() -> Result<()> {
    let (temp, store) = test_store()?;
    store.lock_collection()?;
    let runtime = store.runtime_config()?;
    assert_eq!(
        runtime
            .get(RUNTIME_CONFIG_MAX_DELIVERY_ITEMS)
            .map(String::as_str),
        Some("7")
    );
    store.upsert_source(Source {
        key: "feed".to_owned(),
        label: "Feed".to_owned(),
        kind: "rss".to_owned(),
        url: "https://example.test/feed".to_owned(),
        section: "news".to_owned(),
        threshold: "high".to_owned(),
        enabled: true,
        ..Source::default()
    })?;
    let run_id = store.start_run(false)?;
    store.commit_brief_run(&BriefRunCommit {
        run_id: run_id.clone(),
        collection: CollectionBatch {
            states: vec![feed_state("guid")],
            ..CollectionBatch::default()
        },
        items: vec![super::RunItemRow {
            category: super::RUN_ITEM_CANDIDATE.to_owned(),
            source_key: "feed".to_owned(),
            kind: "rss".to_owned(),
            threshold: "high".to_owned(),
            title: "Recorded story".to_owned(),
            ..super::RunItemRow::default()
        }],
        ..BriefRunCommit::default()
    })?;
    let message = "Exact email\r\n  Preserve spacing & punctuation.\n";
    let html = "<p>Exact email &amp; spacing</p>\r\n";
    let plan = DeliveryPlan {
        html: html.to_owned(),
        ..delivery_plan(&run_id, message, Vec::new())
    };
    store.insert_delivery_plan(&plan)?;
    store.insert_delivery(&plan)?;
    let state = store
        .list_source_states()?
        .remove("feed")
        .context("original state")?;
    let items = serde_json::to_value(store.run_detail(&run_id)?.context("original run")?.items)?;
    let config_rows = runtime_config_snapshot(&store)?;
    downgrade_schema_to(&store, 2)?;
    drop(store);
    let upgraded_v2 = Store::open(temp.path().join("siftwire.sqlite"))?;
    assert_eq!(schema_version(&upgraded_v2)?, 3);
    downgrade_schema_to(&upgraded_v2, 1)?;
    drop(upgraded_v2);
    let migrated = Store::open(temp.path().join("siftwire.sqlite"))?;
    assert_eq!(schema_version(&migrated)?, 3);
    let source = migrated.list_sources(true)?.remove(0);
    assert_eq!(source.release_url_prefixes, Vec::<String>::new());
    migrated.upsert_source(Source {
        threshold: "medium".to_owned(),
        release_url_prefixes: vec!["https://example.test/releases/".to_owned()],
        ..source
    })?;
    drop(migrated);
    let reopened = Store::open(temp.path().join("siftwire.sqlite"))?;
    assert_eq!(
        reopened.list_sources(true)?.remove(0).release_url_prefixes,
        ["https://example.test/releases/"]
    );
    assert_eq!(
        reopened
            .list_source_states()?
            .get("feed")
            .context("preserved state")?
            .checked_at,
        state.checked_at
    );
    let detail = reopened.run_detail(&run_id)?.context("preserved run")?;
    assert_eq!(serde_json::to_value(detail.items)?, items);
    assert_eq!(detail.summary.message.as_deref(), Some(message));
    assert_eq!(detail.delivery_html.as_deref(), Some(html));
    assert_eq!(
        runtime_config_snapshot(&reopened)?,
        config_rows,
        "reopening rewrote configuration"
    );
    Ok(())
}

#[test]
fn malformed_stored_values_are_rejected_instead_of_adapted() -> Result<()> {
    let (_temp, store) = test_store()?;
    store
        .recent_deliveries(0)
        .err()
        .context("zero delivery limit accepted")?;
    store
        .recent_fetch_logs(0)
        .err()
        .context("zero fetch log limit accepted")?;
    store.connection.execute_batch(
        "INSERT INTO brief_source (key, label, kind, url, section, threshold, enabled, created_at, updated_at) \
         VALUES ('feed', 'Feed', 'atom', 'https://example.test/feed', 'news', 'high', 0, '', ''); \
         INSERT INTO outlet_policy VALUES ('Outlet', 'invalid json', 'allow', '', 1, '', ''); \
         INSERT INTO delivery (run_id, message, delivered_at) VALUES ('run', 'message', 'invalid timestamp');"
    )?;
    assert!(
        store.list_sources(false).is_err(),
        "stored atom was adapted"
    );
    assert!(
        store.list_outlet_policies().is_err(),
        "malformed aliases were discarded"
    );
    assert!(
        store.recent_deliveries(1).is_err(),
        "malformed timestamp became zero time"
    );
    let run_id = store.start_run(false)?;
    store.commit_brief_run(&BriefRunCommit {
        run_id,
        collection: CollectionBatch {
            fetch_logs: vec![super::FetchLog::default()],
            ..CollectionBatch::default()
        },
        ..BriefRunCommit::default()
    })?;
    store
        .connection
        .execute("UPDATE fetch_log SET selection_json = ''", [])?;
    assert!(
        store.recent_fetch_logs(1).is_err(),
        "missing selection evidence was fabricated"
    );
    Ok(())
}

#[test]
fn riot_schedule_filter_round_trips_through_storage() -> Result<()> {
    let (_temp, store) = test_store()?;
    store.upsert_source(Source {
        key: "lol_example".to_owned(),
        label: "Example League".to_owned(),
        kind: SOURCE_KIND_SCHEDULE.to_owned(),
        url: "https://esports.example/persisted/gw/getSchedule?leagueId=fixture".to_owned(),
        section: "sports".to_owned(),
        enabled: true,
        schedule_format: SCHEDULE_FORMAT_RIOT.to_owned(),
        schedule_filter: SCHEDULE_FILTER_STANDINGS_TOP_TWO.to_owned(),
        api_key: "public-key".to_owned(),
        ..Source::default()
    })?;
    let sources = store.list_sources(false)?;
    assert_eq!(
        sources
            .first()
            .map(|source| source.schedule_filter.as_str()),
        Some(SCHEDULE_FILTER_STANDINGS_TOP_TWO)
    );
    Ok(())
}

#[test]
fn concurrent_fresh_database_initializations_are_serialized() -> Result<()> {
    let temp = TempDir::new()?;
    let path = temp.path().join("fresh.sqlite");
    let barrier = Arc::new(Barrier::new(2));
    let workers = (0..2)
        .map(|_worker| {
            let barrier = Arc::clone(&barrier);
            let path = path.clone();
            thread::spawn(move || -> Result<BTreeMap<String, String>> {
                barrier.wait();
                Store::open(path)?.runtime_config()
            })
        })
        .collect::<Vec<_>>();
    for worker in workers {
        let runtime = worker
            .join()
            .map_err(|_panic| anyhow::anyhow!("initialization worker panicked"))??;
        assert_eq!(
            runtime
                .get(RUNTIME_CONFIG_MAX_DELIVERY_ITEMS)
                .map(String::as_str),
            Some("7")
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn new_database_paths_are_owner_only_without_changing_existing_parents() -> Result<()> {
    let temp = TempDir::new()?;
    let explicit_parent = temp.path().join("explicit");
    fs::create_dir(&explicit_parent)?;
    fs::set_permissions(&explicit_parent, fs::Permissions::from_mode(0o755))?;
    let database = explicit_parent.join("siftwire.sqlite");
    let _store = Store::open(&database)?;
    assert_eq!(mode(&explicit_parent)?, 0o755);
    assert_eq!(mode(&database)?, 0o600);
    for sidecar in [
        sidecar(&database, "-wal"),
        sidecar(&database, "-shm"),
        sidecar(&database, ".siftwire-initialization.lock"),
    ] {
        assert_eq!(
            mode(&sidecar)?,
            0o600,
            "new SQLite sidecar was not owner-only: {}",
            sidecar.display()
        );
    }
    let nested_database = temp.path().join("new/nested/siftwire.sqlite");
    let _nested_store = Store::open(&nested_database)?;
    assert_eq!(
        mode(nested_database.parent().context("nested database parent")?)?,
        0o700
    );
    Ok(())
}

#[cfg(unix)]
fn mode(path: &Path) -> Result<u32> {
    Ok(fs::metadata(path)?.permissions().mode() & 0o777)
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn delivery_plan(run_id: &str, message: &str, items: Vec<DeliveryItem>) -> DeliveryPlan {
    DeliveryPlan {
        id: format!("plan-{run_id}"),
        run_id: run_id.to_owned(),
        candidate_indexes: Vec::new(),
        message: message.to_owned(),
        text: message.to_owned(),
        html: String::new(),
        items,
    }
}

#[test]
fn delivery_replay_returns_original_items_and_changed_messages_conflict() -> Result<()> {
    let (temp, store) = test_store()?;
    let original = DeliveryItem {
        title: "Original Story".to_owned(),
        url: "https://example.test/original".to_owned(),
        kind: "rss".to_owned(),
        ..DeliveryItem::default()
    };
    let plan = delivery_plan("run-1", "same message", vec![original]);
    let inserted = store.insert_delivery(&plan)?;
    let inserted_item = inserted.first().context("inserted sent item")?;
    drop(store);
    let reopened = Store::open(temp.path().join("siftwire.sqlite"))?;
    let replay = reopened.insert_delivery(&DeliveryPlan {
        items: vec![DeliveryItem {
            title: "Replacement".to_owned(),
            url: "https://example.test/replacement".to_owned(),
            ..DeliveryItem::default()
        }],
        ..plan.clone()
    })?;
    let replayed_item = replay.first().context("replayed sent item")?;
    assert_eq!(replay.len(), 1);
    assert_eq!(replayed_item.title, "Original Story");
    assert_eq!(replayed_item.url, "https://example.test/original");
    assert_eq!(replayed_item.kind, "rss");
    assert_eq!(replayed_item.sent_at, inserted_item.sent_at);
    assert_eq!(
        reopened
            .recent_deliveries(1)?
            .first()
            .context("original delivery")?
            .delivered_at,
        inserted_item.sent_at
    );
    let Err(conflict) = reopened.insert_delivery(&DeliveryPlan {
        message: "changed message".to_owned(),
        ..plan.clone()
    }) else {
        bail!("changed delivery message was accepted");
    };
    assert!(conflict.is_conflict(), "{conflict}");
    reopened.connection.execute(
        "UPDATE delivery_once SET delivery_id = NULL WHERE run_id = ?1",
        [&plan.run_id],
    )?;
    let error = reopened
        .insert_delivery(&plan)
        .err()
        .context("incomplete claim accepted")?;
    assert!(!error.is_conflict());
    assert!(error.to_string().contains("incomplete"));
    assert_eq!(reopened.recent_deliveries(10)?.len(), 1);
    Ok(())
}

#[test]
fn delivered_run_with_empty_plan_html_has_no_delivery_html() -> Result<()> {
    let (temp, store) = test_store()?;
    let run_id = store.start_run(false)?;
    store.commit_brief_run(&BriefRunCommit {
        run_id: run_id.clone(),
        ..BriefRunCommit::default()
    })?;
    let plan = delivery_plan(&run_id, "NO_REPLY", Vec::new());
    store.insert_delivery_plan(&plan)?;
    store.insert_delivery(&plan)?;
    drop(store);
    let reopened = Store::open(temp.path().join("siftwire.sqlite"))?;
    let detail = reopened.run_detail(&run_id)?.context("delivered run")?;
    assert!(detail.summary.delivered_at.is_some());
    assert_eq!(detail.delivery_html, None);
    Ok(())
}

#[test]
fn sports_delivery_evidence_does_not_enter_normal_recent_suppression() -> Result<()> {
    let (temp, store) = test_store()?;
    let run_id = store.start_run(false)?;
    let sports_title = "Team Alpha defeated Team Beta";
    let sports_url = "https://example.test/result";
    store.insert_delivery(&delivery_plan(
        &run_id,
        "message",
        vec![
            DeliveryItem {
                title: "Normal story".to_owned(),
                url: "https://example.test/story".to_owned(),
                kind: "rss".to_owned(),
                ..DeliveryItem::default()
            },
            DeliveryItem {
                title: sports_title.to_owned(),
                url: sports_url.to_owned(),
                kind: "sports_schedule".to_owned(),
                ..DeliveryItem::default()
            },
        ],
    ))?;
    drop(store);
    let reopened = Store::open(temp.path().join("siftwire.sqlite"))?;
    let recent = reopened.recent_sent_items(Timestamp::default())?;
    assert_eq!(recent.len(), 1);
    assert_eq!(
        recent.first().map(|item| item.title.as_str()),
        Some("Normal story")
    );
    Ok(())
}

fn apply_warnings(
    store: &Store,
    warnings: &BTreeMap<String, String>,
) -> Result<crate::contract::HealthDelta> {
    let delta = store.health_delta(warnings)?;
    store.commit_brief_run(&BriefRunCommit {
        run_id: store.start_run(false)?,
        warnings: warnings.clone(),
        ..BriefRunCommit::default()
    })?;
    Ok(delta)
}

fn feed_state(identity: &str) -> super::SourceState {
    super::SourceState {
        source_key: "feed".to_owned(),
        latest_identity: identity.to_owned(),
        ..super::SourceState::default()
    }
}

fn warning_row(store: &Store, key: &str) -> Result<(i64, String, String, Option<String>)> {
    store
        .connection
        .query_row(
            "SELECT active, first_seen_at, last_seen_at, resolved_at \
             FROM health_warning WHERE key_name = ?1",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .context("read health warning row")
}

#[test]
fn health_delta_previews_persists_and_resolves_by_warning_key() -> Result<()> {
    let (_temp, mut store) = test_store()?;
    let at = |seconds: i64| super::format_timestamp(Timestamp::new(seconds, 0).unwrap_or_default());
    let first = BTreeMap::from([(
        "feed:a".to_owned(),
        "Feed `a` failed this run (timeout)".to_owned(),
    )]);
    store.now = || Timestamp::new(1_700_000_001, 0).unwrap_or_default();
    let preview = store.health_delta(&first)?;
    assert_eq!(preview.new_warnings.len(), 1);
    assert_eq!(preview.resolved_warnings, Vec::<String>::new());
    assert_eq!(
        apply_warnings(&store, &first)?.new_warnings,
        preview.new_warnings
    );
    assert_eq!(
        warning_row(&store, "feed:a")?,
        (1, at(1_700_000_001), at(1_700_000_001), None),
        "initial activation did not record warning timestamps"
    );
    store.now = || Timestamp::new(1_700_000_002, 0).unwrap_or_default();
    let unchanged = apply_warnings(&store, &first)?;
    assert_eq!(unchanged.new_warnings, Vec::<String>::new());
    assert_eq!(unchanged.resolved_warnings, Vec::<String>::new());
    assert_eq!(
        warning_row(&store, "feed:a")?,
        (1, at(1_700_000_001), at(1_700_000_002), None),
        "continuous active warning did not preserve first_seen_at"
    );
    let second = BTreeMap::from([(
        "feed:b".to_owned(),
        "Feed `b` failed this run (HTTP 502)".to_owned(),
    )]);
    store.now = || Timestamp::new(1_700_000_003, 0).unwrap_or_default();
    let changed = apply_warnings(&store, &second)?;
    assert_eq!(
        changed.new_warnings,
        ["Feed `b` failed this run (HTTP 502)"]
    );
    assert_eq!(
        changed.resolved_warnings,
        ["Feed `a` failed this run (timeout)"]
    );
    assert_eq!(
        warning_row(&store, "feed:a")?,
        (
            0,
            at(1_700_000_001),
            at(1_700_000_003),
            Some(at(1_700_000_003)),
        ),
        "resolved warning did not record resolved_at"
    );
    store.now = || Timestamp::new(1_700_000_004, 0).unwrap_or_default();
    assert_eq!(
        apply_warnings(&store, &first)?.new_warnings,
        ["Feed `a` failed this run (timeout)"]
    );
    assert_eq!(
        warning_row(&store, "feed:a")?,
        (1, at(1_700_000_004), at(1_700_000_004), None),
        "reactivating a resolved warning did not reset first_seen_at"
    );
    Ok(())
}

#[test]
fn a_failed_run_commit_leaves_markers_evidence_and_warnings_unchanged() -> Result<()> {
    let (_temp, store) = test_store()?;
    store.upsert_source(Source {
        key: "feed".to_owned(),
        label: "Feed".to_owned(),
        kind: "rss".to_owned(),
        url: "https://example.test/feed".to_owned(),
        section: "news".to_owned(),
        threshold: "always".to_owned(),
        enabled: true,
        ..Source::default()
    })?;
    let commit = |run_id: String, identity: &str| BriefRunCommit {
        run_id,
        collection: CollectionBatch {
            states: vec![feed_state(identity)],
            fetch_logs: vec![super::FetchLog::default()],
            ..CollectionBatch::default()
        },
        warnings: BTreeMap::from([(identity.to_owned(), format!("Feed `{identity}` failed"))]),
        ..BriefRunCommit::default()
    };
    store.commit_brief_run(&commit(store.start_run(false)?, "first"))?;
    store
        .commit_brief_run(&commit("unknown-run".to_owned(), "second"))
        .err()
        .context("a commit without its run row succeeded")?;
    assert_eq!(
        store
            .list_source_states()?
            .get("feed")
            .map(|state| state.latest_identity.as_str()),
        Some("first"),
        "a failed commit advanced the source marker"
    );
    assert_eq!(store.recent_fetch_logs(10)?.len(), 1);
    assert_eq!(
        store.health_delta(&BTreeMap::new())?.resolved_warnings,
        ["Feed `first` failed"],
        "a failed commit changed active warnings"
    );
    Ok(())
}

#[test]
fn collection_batch_persists_http_cache_validators_by_cache_key() -> Result<()> {
    let (_temp, store) = test_store()?;
    store.upsert_source(Source {
        key: "feed".to_owned(),
        label: "Feed".to_owned(),
        kind: "rss".to_owned(),
        url: "https://example.test/feed".to_owned(),
        section: "news".to_owned(),
        threshold: "always".to_owned(),
        enabled: true,
        ..Source::default()
    })?;
    let key = "rss:marker:https://example.test/feed";
    let run_id = store.start_run(false)?;
    store.commit_brief_run(&BriefRunCommit {
        run_id,
        collection: CollectionBatch {
            cache_updates: vec![super::HttpCacheUpdate::Store {
                source_key: "feed".to_owned(),
                cache_key: key.to_owned(),
                etag: "\"v1\"".to_owned(),
                last_modified: String::new(),
                items_json: "[]".to_owned(),
            }],
            ..CollectionBatch::default()
        },
        ..BriefRunCommit::default()
    })?;
    assert_eq!(
        store
            .list_http_cache_validators()?
            .get("feed")
            .map(|validator| validator.etag.as_str()),
        Some("\"v1\""),
        "HTTP cache validator was not stored"
    );
    assert_eq!(
        store.http_cache_items_json("feed", key)?.as_deref(),
        Some("[]"),
        "matching HTTP cache payload missing"
    );
    assert_eq!(
        store.http_cache_items_json("feed", "rss:current:https://example.test/feed")?,
        None,
        "mismatched cache key returned stale payload"
    );
    Ok(())
}

#[test]
fn finalization_prunes_old_delivered_evidence_while_preserving_deliveries_and_undelivered_runs()
-> Result<()> {
    let (_temp, store) = test_store()?;
    let context = super::RunDeliveryContext {
        max_delivery_items: 7,
        sports_updates: Vec::new(),
        sports_timezone: "UTC".to_owned(),
        health_footnote: String::new(),
    };
    for index in 0..33_i64 {
        let tick = Timestamp::new(1_700_000_000_i64.saturating_add(index), 0).unwrap_or_default();
        let run_id = format!("run-{index:02}");
        store.connection.execute(
            "INSERT INTO brief_run (id, started_at, dry_run, status, summary) VALUES (?1, ?2, 0, 'running', '')",
            rusqlite::params![run_id, super::format_timestamp(tick)],
        )?;
        let item = super::RunItemRow {
            category: super::RUN_ITEM_CANDIDATE.to_owned(),
            source_key: "feed".to_owned(),
            title: format!("Story {index}"),
            ..super::RunItemRow::default()
        };
        store.commit_brief_run(&BriefRunCommit {
            run_id: run_id.clone(),
            items: vec![item],
            context: context.clone(),
            last_check: tick,
            ..BriefRunCommit::default()
        })?;
        if index != 1 && index < 32 {
            let plan = delivery_plan(&run_id, "body", Vec::new());
            store.insert_delivery_plan(&plan)?;
            store.insert_delivery(&plan)?;
        }
    }
    let oldest = store.run_detail("run-00")?.context("oldest delivered")?;
    assert!(
        oldest.items.is_empty(),
        "old delivered run kept brief_run_item rows"
    );
    assert_eq!(
        oldest.summary.message.as_deref(),
        Some("body"),
        "pruning damaged delivery history"
    );
    assert_eq!(
        store
            .run_detail("run-01")?
            .context("undelivered")?
            .items
            .len(),
        1,
        "pruned undelivered run items"
    );
    assert_eq!(
        store.run_detail("run-31")?.context("recent")?.items.len(),
        1,
        "pruned recent run items"
    );
    Ok(())
}
