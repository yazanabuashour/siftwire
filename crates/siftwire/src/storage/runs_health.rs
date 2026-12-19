use jiff::Timestamp;
use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use rusqlite::{Transaction, params};

use crate::contract::HealthDelta;

use super::{FetchLog, Store, bool_i64, format_timestamp, new_run_id, parse_timestamp};

const INSERT_FETCH_LOG_SQL: &str = "INSERT INTO fetch_log \
    (run_id, source_key, status, error, item_count, created_at, source_label, selection_json) \
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)";

// Keep full per-item and per-fetch evidence for the most recent 30 runs (~15 days at 2 runs/day),
// matching the 14-day Notes index window while keeping brief_run, delivery, delivery_plan, and
// sent_item indefinitely.
const EVIDENCE_RETENTION_RUNS: i64 = 30;
// Retain at least 2x the 500 fetch logs read for recurring-failure detection.
const FETCH_LOG_MIN_RETENTION: i64 = 1_000;
// Compact only after a major historical prune (>50% freelist and >=20 MiB at 4 KiB pages).
const VACUUM_MIN_FREELIST_PAGES: i64 = 5_120;

macro_rules! recent_run_ids_sql {
    () => {
        "SELECT id FROM brief_run ORDER BY rtrim(started_at, 'Z') DESC, id DESC LIMIT ?1"
    };
}

macro_rules! prune_delivered_table_sql {
    ($table:literal) => {
        concat!(
            "DELETE FROM ",
            $table,
            " WHERE run_id IN (SELECT run_id FROM delivery_once WHERE delivery_id IS NOT NULL AND run_id NOT IN (",
            recent_run_ids_sql!(),
            "))"
        )
    };
}

impl Store {
    /// Starts a persisted brief run and returns its random identifier.
    ///
    /// # Errors
    ///
    /// Returns an error when identifier generation or the `SQLite` insert fails.
    pub fn start_run(&self, dry_run: bool) -> Result<String> {
        let id = new_run_id()?;
        self.connection
            .execute(
                "INSERT INTO brief_run (id, started_at, dry_run, status, summary) \
                 VALUES (?1, ?2, ?3, 'running', '')",
                params![id, format_timestamp(self.timestamp()), bool_i64(dry_run)],
            )
            .context("start brief run")?;
        Ok(id)
    }

    /// Reclaims disk space with `VACUUM` only when the freelist exceeds the compaction tripwire.
    ///
    /// # Errors
    ///
    /// Returns an error when `SQLite` cannot inspect page counts or compact the database.
    pub(super) fn maybe_vacuum_freelist(&self) -> Result<()> {
        let page_count: i64 = self
            .connection
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .context("read sqlite page_count")?;
        let freelist_count: i64 = self
            .connection
            .query_row("PRAGMA freelist_count", [], |row| row.get(0))
            .context("read sqlite freelist_count")?;
        if freelist_count >= VACUUM_MIN_FREELIST_PAGES
            && freelist_count.saturating_mul(2) > page_count
        {
            self.connection
                .execute_batch("VACUUM")
                .context("vacuum reclaimed sqlite pages")?;
        }
        Ok(())
    }

    /// Returns recent fetch logs in chronological order.
    ///
    /// The limit must be positive.
    ///
    /// # Errors
    ///
    /// Returns an error when the limit is non-positive or a stored row is invalid.
    pub fn recent_fetch_logs(&self, limit: i64) -> Result<Vec<FetchLog>> {
        ensure!(limit > 0, "fetch log limit must be positive");
        let mut statement = self
            .connection
            .prepare(
                "SELECT run_id, source_key, status, error, item_count, created_at, source_label, selection_json \
                 FROM fetch_log ORDER BY id DESC LIMIT ?1",
            )
            .context("prepare recent fetch log query")?;
        let rows = statement
            .query_map([limit], raw_fetch_log)
            .context("query recent fetch logs")?;
        let mut logs = Vec::new();
        for row in rows {
            logs.push(row.context("read fetch log row")?.try_into()?);
        }
        logs.reverse();
        Ok(logs)
    }

    /// Compares current warnings with active persisted warnings and optionally stores the change.
    ///
    /// # Errors
    ///
    /// Returns an error when `SQLite` cannot read or atomically update warning state.
    pub fn health_delta(
        &self,
        current: &BTreeMap<String, String>,
        mutate: bool,
    ) -> Result<HealthDelta> {
        let prior = self.active_warnings()?;
        let mut delta = HealthDelta::default();
        for (key, message) in current {
            if !prior.contains_key(key) {
                delta.new_warnings.push(message.clone());
            }
        }
        for (key, message) in &prior {
            if !current.contains_key(key) {
                delta.resolved_warnings.push(message.clone());
            }
        }
        delta.new_warnings.sort();
        delta.resolved_warnings.sort();
        if mutate {
            self.store_health_warnings(current, &prior)?;
        }
        Ok(delta)
    }

    fn active_warnings(&self) -> Result<BTreeMap<String, String>> {
        let mut statement = self
            .connection
            .prepare("SELECT key_name, message FROM health_warning WHERE active = 1")
            .context("prepare active warning query")?;
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .context("query active warnings")?;
        let mut warnings = BTreeMap::new();
        for row in rows {
            let (key, message) = row.context("read active warning row")?;
            warnings.insert(key, message);
        }
        Ok(warnings)
    }

    fn store_health_warnings(
        &self,
        current: &BTreeMap<String, String>,
        prior: &BTreeMap<String, String>,
    ) -> Result<()> {
        if current.is_empty() && prior.is_empty() {
            return Ok(());
        }
        let now = format_timestamp(self.timestamp());
        let transaction = self
            .connection
            .unchecked_transaction()
            .context("begin health warning update")?;
        if !current.is_empty() {
            let mut activate = transaction
                .prepare_cached(
                    "INSERT INTO health_warning \
                     (key_name, message, active, first_seen_at, last_seen_at) \
                     VALUES (?1, ?2, 1, ?3, ?3) ON CONFLICT(key_name) DO UPDATE SET \
                     message = excluded.message, \
                     first_seen_at = CASE WHEN health_warning.active = 0 \
                         THEN excluded.first_seen_at ELSE health_warning.first_seen_at END, \
                     active = 1, \
                     last_seen_at = excluded.last_seen_at, \
                     resolved_at = NULL",
                )
                .context("prepare health warning activation")?;
            for (key, message) in current {
                activate
                    .execute(params![key, message, now])
                    .with_context(|| format!("activate health warning {key}"))?;
            }
        }
        let mut resolved = prior
            .keys()
            .filter(|key| !current.contains_key(*key))
            .peekable();
        if resolved.peek().is_some() {
            let mut resolve = transaction
                .prepare_cached(
                    "UPDATE health_warning SET active = 0, resolved_at = ?1, last_seen_at = ?1 \
                     WHERE key_name = ?2",
                )
                .context("prepare health warning resolution")?;
            for key in resolved {
                resolve
                    .execute(params![now, key])
                    .with_context(|| format!("resolve health warning {key}"))?;
            }
        }
        transaction.commit().context("commit health warning update")
    }
}

pub(super) fn insert_fetch_logs_tx(
    transaction: &Transaction<'_>,
    logs: &[FetchLog],
    now: Timestamp,
) -> Result<()> {
    if logs.is_empty() {
        return Ok(());
    }
    let mut statement = transaction
        .prepare_cached(INSERT_FETCH_LOG_SQL)
        .context("prepare batched fetch log insert")?;
    for log in logs {
        let created_at = if log.created_at == Timestamp::default() {
            now
        } else {
            log.created_at
        };
        let item_count = i64::try_from(log.item_count).context("fetch item count is too large")?;
        let selection_json = serde_json::to_string(&SelectionEvidence {
            new_items: log.new_item_count,
            current_news: log.current_news.clone(),
        })?;
        statement
            .execute(params![
                log.run_id,
                log.source_key,
                log.status,
                log.error,
                item_count,
                format_timestamp(created_at),
                log.source_label,
                selection_json,
            ])
            .with_context(|| format!("insert fetch log for source {}", log.source_key))?;
    }
    Ok(())
}

pub(super) fn prune_historical_evidence_tx(transaction: &Transaction<'_>) -> Result<()> {
    transaction
        .execute(
            prune_delivered_table_sql!("brief_run_item"),
            [EVIDENCE_RETENTION_RUNS],
        )
        .context("prune old brief run items")?;
    transaction
        .execute(
            prune_delivered_table_sql!("brief_run_delivery_context"),
            [EVIDENCE_RETENTION_RUNS],
        )
        .context("prune old delivery contexts")?;
    transaction
        .execute(
            concat!(
                "DELETE FROM fetch_log \
                 WHERE id < COALESCE((SELECT id FROM fetch_log ORDER BY id DESC LIMIT 1 OFFSET ?2), 0) \
                 AND run_id NOT IN (",
                recent_run_ids_sql!(),
                ")"
            ),
            params![
                EVIDENCE_RETENTION_RUNS,
                FETCH_LOG_MIN_RETENTION.saturating_sub(1),
            ],
        )
        .context("prune old fetch logs")?;
    Ok(())
}

#[derive(serde::Deserialize, serde::Serialize)]
struct SelectionEvidence {
    new_items: Option<usize>,
    current_news: Option<crate::contract::CurrentNewsStatus>,
}

pub(super) struct RawFetchLog {
    source_label: String,
    run_id: String,
    source_key: String,
    status: String,
    error: String,
    item_count: i64,
    created_at: String,
    selection_json: String,
}

impl TryFrom<RawFetchLog> for FetchLog {
    type Error = anyhow::Error;

    fn try_from(raw: RawFetchLog) -> Result<Self> {
        let selection: SelectionEvidence =
            serde_json::from_str(&raw.selection_json).context("decode fetch selection evidence")?;
        Ok(Self {
            source_label: raw.source_label,
            run_id: raw.run_id,
            source_key: raw.source_key,
            status: raw.status,
            error: raw.error,
            item_count: usize::try_from(raw.item_count).context("invalid fetch item count")?,
            new_item_count: selection.new_items,
            current_news: selection.current_news,
            created_at: parse_timestamp(&raw.created_at)?,
        })
    }
}

pub(super) fn raw_fetch_log(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawFetchLog> {
    Ok(RawFetchLog {
        source_label: row.get(6)?,
        selection_json: row.get(7)?,
        run_id: row.get(0)?,
        source_key: row.get(1)?,
        status: row.get(2)?,
        error: row.get(3)?,
        item_count: row.get(4)?,
        created_at: row.get(5)?,
    })
}
