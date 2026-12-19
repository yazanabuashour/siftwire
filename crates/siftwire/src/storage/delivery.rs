use anyhow::{Context, Result, anyhow, ensure};
use jiff::Timestamp;
use rusqlite::{OptionalExtension, Transaction, params};

use super::{
    Delivery, DeliveryInsertError, DeliveryPlan, Store, StoredSentItem, format_timestamp,
    parse_timestamp,
};

impl Store {
    /// Returns recent deliveries newest first.
    ///
    /// The limit must be positive.
    ///
    /// # Errors
    ///
    /// Returns an error when the limit is non-positive or a stored row is invalid.
    pub fn recent_deliveries(&self, limit: i64) -> Result<Vec<Delivery>> {
        ensure!(limit > 0, "delivery limit must be positive");
        let mut statement = self
            .connection
            .prepare(
                "SELECT run_id, message, delivered_at FROM delivery \
                 ORDER BY rtrim(delivered_at, 'Z') DESC, id DESC LIMIT ?1",
            )
            .context("prepare recent delivery query")?;
        let rows = statement
            .query_map([limit], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .context("query recent deliveries")?;
        rows.map(|row| {
            let (run_id, message, delivered_at) = row.context("read delivery row")?;
            Ok(Delivery {
                run_id,
                message,
                delivered_at: parse_timestamp(&delivered_at)?,
            })
        })
        .collect()
    }

    /// Returns sent items at or after the supplied UTC timestamp, newest first.
    ///
    /// # Errors
    ///
    /// Returns an error when `SQLite` cannot read a sent item row.
    pub fn recent_sent_items(&self, since: Timestamp) -> Result<Vec<StoredSentItem>> {
        // The raw lower bound retains index use; normalization orders fractions correctly.
        let mut statement = self
            .connection
            .prepare(
                "SELECT title, url, kind, sent_at FROM sent_item \
                 WHERE sent_at >= rtrim(?1, 'Z') AND rtrim(sent_at, 'Z') >= rtrim(?1, 'Z') \
                 AND kind != 'sports_schedule' \
                 ORDER BY rtrim(sent_at, 'Z') DESC, id DESC",
            )
            .context("prepare recent sent item query")?;
        let rows = statement
            .query_map([format_timestamp(since)], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .context("query recent sent items")?;
        rows.map(|row| {
            let (title, url, kind, sent_at) = row.context("read sent item row")?;
            Ok(StoredSentItem {
                title,
                url,
                kind,
                sent_at: parse_timestamp(&sent_at)?,
            })
        })
        .collect()
    }

    pub fn sent_feed_urls(&self) -> Result<Vec<String>> {
        let mut statement = self
            .connection
            .prepare("SELECT DISTINCT url FROM sent_item WHERE kind = 'rss' AND url != ''")
            .context("prepare sent feed URL query")?;
        let rows = statement
            .query_map([], |row| row.get(0))
            .context("query sent feed URLs")?;
        rows.collect::<Result<_, _>>()
            .context("read sent feed URLs")
    }

    /// Atomically records one idempotent delivery and its sent items.
    ///
    /// Repeating a run identifier with the same message returns the original items.
    /// Repeating it with a different message returns [`DeliveryInsertError::Conflict`].
    ///
    /// # Errors
    ///
    /// Returns a conflict for a changed message, or a storage error when validation or `SQLite`
    /// work fails.
    pub fn insert_delivery(
        &self,
        plan: &DeliveryPlan,
    ) -> Result<Vec<StoredSentItem>, DeliveryInsertError> {
        let run_id = &plan.run_id;
        let message = &plan.message;
        if run_id.trim().is_empty() {
            return Err(anyhow!("run_id is required").into());
        }
        let transaction = self
            .connection
            .unchecked_transaction()
            .context("begin delivery insert")?;
        let claimed = transaction
            .execute(
                "INSERT INTO delivery_once (run_id, message) VALUES (?1, ?2) \
                 ON CONFLICT(run_id) DO NOTHING",
                params![run_id, message],
            )
            .with_context(|| format!("claim delivery run {run_id}"))?;
        if claimed == 0 {
            return existing_delivery(transaction, run_id, message);
        }
        let delivered_at = self.timestamp();
        let delivered_at_text = format_timestamp(delivered_at);
        transaction
            .execute(
                "INSERT INTO delivery (run_id, message, delivered_at) VALUES (?1, ?2, ?3)",
                params![run_id, message, delivered_at_text],
            )
            .with_context(|| format!("insert delivery for run {run_id}"))?;
        let delivery_id = transaction.last_insert_rowid();
        let mut items = Vec::with_capacity(plan.items.len());
        if !plan.items.is_empty() {
            let mut statement = transaction
                .prepare_cached(
                    "INSERT INTO sent_item \
                     (delivery_id, run_id, title, url, kind, title_key, sent_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )
                .context("prepare sent item insert")?;
            for item in &plan.items {
                let stored = StoredSentItem {
                    title: item.title.clone(),
                    url: item.url.clone(),
                    kind: item.kind.clone(),
                    sent_at: delivered_at,
                };
                statement
                    .execute(params![
                        delivery_id,
                        run_id,
                        stored.title,
                        stored.url,
                        stored.kind,
                        normalize_title_key(&stored.title),
                        delivered_at_text,
                    ])
                    .with_context(|| format!("insert sent item for run {run_id}"))?;
                items.push(stored);
            }
        }
        transaction
            .execute(
                "UPDATE delivery_once SET delivery_id = ?1 WHERE run_id = ?2",
                params![delivery_id, run_id],
            )
            .with_context(|| format!("complete delivery claim for run {run_id}"))?;
        transaction
            .commit()
            .with_context(|| format!("commit delivery for run {run_id}"))?;
        Ok(items)
    }
}

fn existing_delivery(
    transaction: Transaction<'_>,
    run_id: &str,
    message: &str,
) -> Result<Vec<StoredSentItem>, DeliveryInsertError> {
    let stored = transaction
        .query_row(
            "SELECT message, delivery_id FROM delivery_once WHERE run_id = ?1",
            [run_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?)),
        )
        .optional()
        .with_context(|| format!("read delivery claim for run {run_id}"))?
        .ok_or_else(|| anyhow!("delivery idempotency record disappeared for run {run_id}"))?;
    if stored.0 != message {
        return Err(DeliveryInsertError::Conflict);
    }
    let delivery_id = stored
        .1
        .ok_or_else(|| anyhow!("delivery idempotency record is incomplete"))?;
    let items = sent_items_for_delivery(&transaction, delivery_id)?;
    transaction
        .commit()
        .with_context(|| format!("commit idempotent delivery for run {run_id}"))?;
    Ok(items)
}

fn sent_items_for_delivery(
    transaction: &Transaction<'_>,
    delivery_id: i64,
) -> Result<Vec<StoredSentItem>> {
    let mut statement = transaction
        .prepare(
            "SELECT title, url, kind, sent_at FROM sent_item WHERE delivery_id = ?1 ORDER BY id",
        )
        .context("prepare idempotent delivery item query")?;
    let rows = statement
        .query_map([delivery_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .context("query idempotent delivery items")?;
    rows.map(|row| {
        let (title, url, kind, sent_at) = row.context("read idempotent delivery item")?;
        Ok(StoredSentItem {
            title,
            url,
            kind,
            sent_at: parse_timestamp(&sent_at)?,
        })
    })
    .collect()
}

/// Produces the normalized key used for sent-title deduplication.
#[must_use]
pub fn normalize_title_key(text: &str) -> String {
    let trimmed = text.trim();
    let mut normalized = String::with_capacity(trimmed.len());
    let mut pending_space = false;
    for character in trimmed.chars() {
        for lower in character.to_lowercase() {
            if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
                if pending_space && !normalized.is_empty() {
                    normalized.push(' ');
                }
                normalized.push(lower);
                pending_space = false;
            } else {
                pending_space = true;
            }
        }
    }
    normalized
}
