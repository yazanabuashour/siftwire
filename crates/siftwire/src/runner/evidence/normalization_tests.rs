#![expect(
    clippy::panic_in_result_fn,
    reason = "assertions report normalized delivery contracts"
)]

use jiff::{SignedDuration, Timestamp};

use super::*;
use crate::contract::{BriefRequest, Paths, SportsUpdate};
use crate::storage::{BriefRunCommit, RunDeliveryContext, Store};
use anyhow::{Context, Result};

fn normalized_fixture() -> Result<(tempfile::TempDir, Store, String)> {
    let temp = tempfile::TempDir::new()?;
    let database = temp.path().join("normalized.sqlite");
    let store = Store::open(&database)?;
    let run_id = store.start_run(false)?;
    rusqlite::Connection::open(&database)?.execute(
        "INSERT INTO sqlite_sequence(name, seq) VALUES ('brief_run_item', 9007199254740992)",
        [],
    )?;
    let update = SportsUpdate {
        source_key: "sports".to_owned(),
        status: "upcoming".to_owned(),
        title: "Alpha at Beta".to_owned(),
        competition: "League".to_owned(),
        url: "https://EXAMPLE.test:443/card".to_owned(),
        starts_at: Timestamp::new(1_800_000_000, 0).unwrap_or_default(),
        ..SportsUpdate::default()
    };
    let mut second = update.clone();
    second.starts_at = second
        .starts_at
        .checked_add(SignedDuration::from_hours(24))
        .context("next fixture time")?;
    let context = RunDeliveryContext {
        max_delivery_items: 7,
        sports_updates: vec![update.clone(), second],
        sports_timezone: "UTC".to_owned(),
        health_footnote: String::new(),
    };
    let items = vec![
        RunItemRow {
            category: RUN_ITEM_CANDIDATE.to_owned(),
            kind: "rss".to_owned(),
            title: "Normalized".to_owned(),
            url: "https://EXAMPLE.test:443".to_owned(),
            ..RunItemRow::default()
        },
        RunItemRow {
            category: RUN_ITEM_CANDIDATE.to_owned(),
            kind: "rss".to_owned(),
            title: update.title,
            url: update.url,
            ..RunItemRow::default()
        },
    ];
    store.commit_brief_run(&BriefRunCommit {
        run_id: run_id.clone(),
        items,
        context,
        ..BriefRunCommit::default()
    })?;
    Ok((temp, store, run_id))
}

#[test]
fn references_disambiguate_identical_sports_links_and_preserve_large_ids() -> Result<()> {
    let (_temp, store, run_id) = normalized_fixture()?;
    let request = BriefRequest {
        run_id: run_id.clone(),
        candidate_indexes: vec![0],
        ..BriefRequest::default()
    };
    let prepared = crate::runner::delivery::prepare(Paths::default(), &store, &request)?;
    assert!(!prepared.rejected);
    assert_eq!(
        prepared.prepared_items.len(),
        3,
        "normal item and both sports fixtures must survive preparation"
    );
    let wire = serde_json::to_value(&prepared.prepared_items)?;
    assert_eq!(
        wire.pointer("/0/run_item_ids/0")
            .and_then(serde_json::Value::as_str),
        Some("9007199254740993")
    );
    assert_eq!(
        wire.pointer("/0/url").and_then(serde_json::Value::as_str),
        Some("https://example.test/")
    );
    assert!(
        prepared
            .prepared_items
            .iter()
            .skip(1)
            .all(|item| item.run_item_ids.is_empty())
    );
    let detail = store.run_detail(&run_id)?.context("prepared detail")?;
    let pending_evidence = DeliveryEvidenceIndex::new(&detail);
    assert!(
        detail
            .items
            .iter()
            .all(|row| pending_evidence.status(row) == DeliveryStatus::NotDelivered)
    );
    let replay = crate::runner::delivery::prepare(Paths::default(), &store, &request)?;
    assert_eq!(prepared.prepared_items, replay.prepared_items);
    assert_eq!(prepared.html, replay.html);
    crate::runner::delivery::confirm(
        Paths::default(),
        &store,
        &BriefRequest {
            delivery_plan_id: prepared.delivery_plan_id,
            ..BriefRequest::default()
        },
    )?;
    let mut delivered_detail = store.run_detail(&run_id)?.context("delivered detail")?;
    let delivered_evidence = DeliveryEvidenceIndex::new(&delivered_detail);
    assert_eq!(
        delivered_detail
            .items
            .iter()
            .map(|row| delivered_evidence.status(row))
            .collect::<Vec<_>>(),
        [DeliveryStatus::Sent, DeliveryStatus::NotSelected]
    );
    assert_eq!(
        delivered_detail.delivery_html.as_deref(),
        Some(prepared.html.as_str())
    );
    delivered_detail.delivery_plan = None;
    let missing_plan_evidence = DeliveryEvidenceIndex::new(&delivered_detail);
    // Delivery evidence requires the confirmed plan, not parsed message links.
    assert_eq!(
        delivered_detail
            .items
            .iter()
            .map(|row| missing_plan_evidence.status(row))
            .collect::<Vec<_>>(),
        [DeliveryStatus::Unknown, DeliveryStatus::Unknown]
    );
    Ok(())
}
