use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use rusqlite::{OptionalExtension, Transaction, params};

use super::{FetchLog, SourceState, Store, format_timestamp, parse_timestamp};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HttpValidator {
    pub cache_key: String,
    pub etag: String,
    pub last_modified: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HttpCacheUpdate {
    Store {
        source_key: String,
        cache_key: String,
        etag: String,
        last_modified: String,
        items_json: String,
    },
    RefreshValidators {
        source_key: String,
        etag: Option<String>,
        last_modified: Option<String>,
    },
    Clear {
        source_key: String,
    },
}

const UPSERT_SOURCE_STATE_SQL: &str = "INSERT INTO source_state \
    (source_key, latest_identity, latest_feed_identity, latest_title, latest_url, \
    latest_published_at, checked_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
    ON CONFLICT(source_key) DO UPDATE SET latest_identity = excluded.latest_identity, \
    latest_feed_identity = excluded.latest_feed_identity, \
    latest_title = excluded.latest_title, latest_url = excluded.latest_url, \
    latest_published_at = excluded.latest_published_at, \
    checked_at = excluded.checked_at";

impl Store {
    /// Loads all persisted source states in one query.
    ///
    /// # Errors
    ///
    /// Returns an error when `SQLite` cannot read the table or a timestamp is invalid.
    pub fn list_source_states(&self) -> Result<HashMap<String, SourceState>> {
        let mut statement = self
            .connection
            .prepare_cached(
                "SELECT source_key, latest_identity, latest_feed_identity, latest_title, \
                 latest_url, latest_published_at, checked_at FROM source_state",
            )
            .context("prepare source state list query")?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                ))
            })
            .context("query source states")?;
        let mut states = HashMap::new();
        for row in rows {
            let row = row.context("read source state row")?;
            let state = SourceState {
                source_key: row.0,
                latest_identity: row.1,
                latest_feed_identity: row.2,
                latest_title: row.3,
                latest_url: row.4,
                latest_published_at: row.5,
                checked_at: parse_timestamp(&row.6)?,
            };
            states.insert(state.source_key.clone(), state);
        }
        Ok(states)
    }

    /// Loads lightweight HTTP cache validators without reading cached item payloads.
    ///
    /// # Errors
    ///
    /// Returns an error when `SQLite` cannot read cached validator headers.
    pub fn list_http_cache_validators(&self) -> Result<HashMap<String, HttpValidator>> {
        let mut statement = self
            .connection
            .prepare_cached(
                "SELECT source_key, cache_key, etag, last_modified FROM source_http_cache",
            )
            .context("prepare HTTP cache validator query")?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    HttpValidator {
                        cache_key: row.get(1)?,
                        etag: row.get(2)?,
                        last_modified: row.get(3)?,
                    },
                ))
            })
            .context("query HTTP cache validators")?;
        let mut validators = HashMap::new();
        for row in rows {
            let (source_key, validator) = row.context("read HTTP cache validator row")?;
            validators.insert(source_key, validator);
        }
        Ok(validators)
    }

    /// Reads the cached item JSON payload for one source when its cache key still matches.
    ///
    /// # Errors
    ///
    /// Returns an error when `SQLite` cannot read the cached payload.
    pub fn http_cache_items_json(
        &self,
        source_key: &str,
        expected_cache_key: &str,
    ) -> Result<Option<String>> {
        self.connection
            .query_row(
                "SELECT items_json FROM source_http_cache WHERE source_key = ?1 AND cache_key = ?2",
                params![source_key, expected_cache_key],
                |row| row.get(0),
            )
            .optional()
            .with_context(|| format!("read HTTP cache payload for {source_key}"))
    }

    /// Persists source states, fetch logs, and HTTP cache updates in one transaction.
    ///
    /// # Errors
    ///
    /// Returns an error when any validation or `SQLite` write fails.
    pub fn record_collection_batch(
        &self,
        states: &[SourceState],
        logs: &[FetchLog],
        cache_updates: &[HttpCacheUpdate],
    ) -> Result<()> {
        let now = self.timestamp();
        let now_text = format_timestamp(now);
        let transaction = self
            .connection
            .unchecked_transaction()
            .context("begin collection batch write")?;
        persist_source_states(&transaction, states, now)?;
        super::runs_health::insert_fetch_logs_tx(&transaction, logs, now)?;
        persist_http_cache_updates(&transaction, cache_updates, &now_text)?;
        transaction
            .commit()
            .context("commit collection batch write")
    }
}

fn persist_source_states(
    transaction: &Transaction<'_>,
    states: &[SourceState],
    now: Timestamp,
) -> Result<()> {
    if states.is_empty() {
        return Ok(());
    }
    let mut statement = transaction
        .prepare_cached(UPSERT_SOURCE_STATE_SQL)
        .context("prepare batched source state upsert")?;
    for state in states {
        if state.source_key.trim().is_empty() || state.latest_identity.trim().is_empty() {
            bail!("source state key and latest identity are required");
        }
        let checked_at = if state.checked_at == Timestamp::default() {
            now
        } else {
            state.checked_at
        };
        statement
            .execute(params![
                state.source_key,
                state.latest_identity,
                state.latest_feed_identity,
                state.latest_title,
                state.latest_url,
                state.latest_published_at,
                format_timestamp(checked_at),
            ])
            .with_context(|| format!("upsert source state {}", state.source_key))?;
    }
    Ok(())
}

fn persist_http_cache_updates(
    transaction: &Transaction<'_>,
    updates: &[HttpCacheUpdate],
    now: &str,
) -> Result<()> {
    if updates.is_empty() {
        return Ok(());
    }
    let mut store_stmt = transaction
        .prepare_cached(
            "INSERT INTO source_http_cache \
             (source_key, cache_key, etag, last_modified, items_json, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
             ON CONFLICT(source_key) DO UPDATE SET cache_key = excluded.cache_key, \
             etag = excluded.etag, last_modified = excluded.last_modified, \
             items_json = excluded.items_json, updated_at = excluded.updated_at",
        )
        .context("prepare HTTP cache upsert")?;
    let mut refresh_stmt = transaction
        .prepare_cached(
            "UPDATE source_http_cache \
             SET etag = COALESCE(?2, etag), last_modified = COALESCE(?3, last_modified), updated_at = ?4 \
             WHERE source_key = ?1",
        )
        .context("prepare HTTP cache refresh")?;
    let mut clear_stmt = transaction
        .prepare_cached("DELETE FROM source_http_cache WHERE source_key = ?1")
        .context("prepare HTTP cache delete")?;
    for update in updates {
        match update {
            HttpCacheUpdate::Store {
                source_key,
                cache_key,
                etag,
                last_modified,
                items_json,
            } => {
                store_stmt
                    .execute(params![
                        source_key,
                        cache_key,
                        etag,
                        last_modified,
                        items_json,
                        now,
                    ])
                    .with_context(|| format!("store HTTP cache for {source_key}"))?;
            }
            HttpCacheUpdate::RefreshValidators {
                source_key,
                etag,
                last_modified,
            } => {
                refresh_stmt
                    .execute(params![source_key, etag, last_modified, now])
                    .with_context(|| format!("refresh HTTP cache validators for {source_key}"))?;
            }
            HttpCacheUpdate::Clear { source_key } => {
                clear_stmt
                    .execute([source_key])
                    .with_context(|| format!("clear HTTP cache for {source_key}"))?;
            }
        }
    }
    Ok(())
}
