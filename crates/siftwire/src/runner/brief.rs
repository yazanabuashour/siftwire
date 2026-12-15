use jiff::{SignedDuration, Timestamp};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use anyhow::{Context, Result};

use crate::contract::ItemDisposition;
use crate::contract::{
    BriefItem, BriefRequest, BriefResult, FetchStatus, HealthDelta, Paths, PreviousBrief,
    SportsUpdate, SuppressedItem, SuppressedPolicyItem,
};
use crate::domain::{OUTLET_POLICY_BLOCK, Source};
use crate::engine::{
    CURRENT_NEWS_HOURS, FetchOutput, Fetcher, RecentSuppression, SportsOptions,
    add_recurring_failure_warnings, brief_summary, build_health_footnote,
    cap_candidates_per_source, classify, enabled_source_keys, prepare_sports_updates,
    process_source, render_sports_section, suppress_delivered_forum_threads,
    suppress_recent_candidates,
};
use crate::storage::RUN_ITEM_ANNOTATION;
use crate::storage::{
    Delivery, FetchLog, RUN_ITEM_CANDIDATE, RUN_ITEM_DROPPED, RUN_ITEM_MUST_INCLUDE,
    RunDeliveryContext, RunItemRow, Store,
};

use super::delivery;
use super::options::BriefOptions;

const SOURCE_FETCH_CONCURRENCY: usize = 4;

pub(super) fn run_action(
    paths: Paths,
    store: &Store,
    request: &BriefRequest,
) -> Result<BriefResult> {
    match request.action.as_str() {
        "validate" => Ok(BriefResult {
            paths,
            summary: "valid".to_owned(),
            ..BriefResult::default()
        }),
        "run_brief" => run(paths, store, request.dry_run),
        "prepare_delivery" => delivery::prepare(paths, store, request),
        "confirm_delivery" => delivery::confirm(paths, store, request),
        _ => Ok(delivery::rejected(
            paths,
            &format!("unsupported brief action {:?}", request.action),
        )),
    }
}

fn run(paths: Paths, store: &Store, dry_run: bool) -> Result<BriefResult> {
    if !dry_run {
        store.lock_collection()?;
    }
    let sources = store.list_sources(true)?;
    if sources.is_empty() {
        return Ok(delivery::rejected(paths, "no enabled sources configured"));
    }
    let previous = store.recent_deliveries(2)?;
    let run_id = if dry_run {
        "dry-run".to_owned()
    } else {
        store.start_run(false)?
    };
    let now = Timestamp::now();
    let mut options = BriefOptions::from_config(&store.runtime_config()?, now);
    let recent = recent_sent_items(store, now)?;
    let mut accumulator = collect_sources(store, &sources, &run_id, dry_run, now, &options.sports)?;
    let mut classified = classify(std::mem::take(&mut accumulator.collected));
    suppress_delivered_forum_threads(&mut classified, store)?;
    classified.dedupe_candidates();
    let mut recent_result = suppress_recent_candidates(classified.candidates, &recent);
    let (candidates, capped) =
        cap_candidates_per_source(std::mem::take(&mut recent_result.candidates));
    classified.suppressed.extend(capped);
    let mut run_rows = if dry_run {
        Vec::new()
    } else {
        run_item_rows(
            &classified.must_include,
            &candidates,
            &recent_result,
            &classified.suppressed,
            &accumulator.suppressed_policy,
        )
    };
    for row in &mut run_rows {
        if let Some(source) = sources.iter().find(|source| source.key == row.source_key) {
            row.source_label.clone_from(&source.label);
        }
    }
    accumulator.warnings.append(&mut options.warnings);
    let health_delta = finish_health(store, &sources, &mut accumulator, now, dry_run)?;
    let health_footnote = build_health_footnote(&health_delta, &accumulator.statuses);
    let sports_updates = prepare_sports_updates(std::mem::take(&mut accumulator.sports_updates));
    let sports_section = render_sports_section(&sports_updates, &options.sports.timezone);
    accumulator
        .statuses
        .sort_by(|left, right| left.source_key.cmp(&right.source_key));
    let summary = brief_summary(
        &classified.must_include,
        &candidates,
        sports_updates.len(),
        &health_footnote,
    );
    if !dry_run {
        store.insert_run_items(&run_id, &run_rows)?;
        persist_delivery_context(store, &run_id, &options, &sports_updates, &health_footnote)?;
        store.finish_run(&run_id, "ok", &summary)?;
    }
    let candidate_slots = usize::try_from(options.max_delivery_items).unwrap_or_default();
    Ok(BriefResult {
        paths,
        run_id,
        must_include: classified.must_include,
        candidates,
        previous_briefs: previous.into_iter().map(previous_brief).collect(),
        delivery_message_scope: "current_brief_only".to_owned(),
        recent_sent: recent.into_iter().map(delivery::sent_item).collect(),
        suppressed: classified.suppressed,
        suppressed_recent: recent_result.suppressed_recent,
        suppressed_policy: accumulator.suppressed_policy,
        fetch_status: accumulator.statuses,
        sports_section,
        sports_updates,
        health_footnote,
        reader_priorities: options.reader_priorities,
        health_delta,
        max_delivery_items: options.max_delivery_items,
        candidate_slots,
        summary,
        ..BriefResult::default()
    })
}

fn recent_sent_items(store: &Store, now: Timestamp) -> Result<Vec<crate::storage::StoredSentItem>> {
    let since = now
        .checked_sub(SignedDuration::from_hours(CURRENT_NEWS_HOURS))
        .context("calculate recent delivery window")?;
    store.recent_sent_items(since)
}

#[derive(Default)]
struct Accumulator {
    collected: Vec<crate::engine::CollectedItem>,
    sports_updates: Vec<SportsUpdate>,
    suppressed_policy: Vec<SuppressedPolicyItem>,
    statuses: Vec<FetchStatus>,
    warnings: BTreeMap<String, String>,
}

fn finish_health(
    store: &Store,
    sources: &[Source],
    accumulator: &mut Accumulator,
    now: Timestamp,
    dry_run: bool,
) -> Result<HealthDelta> {
    if !dry_run {
        let logs = store.recent_fetch_logs(500)?;
        add_recurring_failure_warnings(
            &logs,
            &enabled_source_keys(sources),
            &mut accumulator.warnings,
        );
    }
    let delta = store.health_delta(&accumulator.warnings, !dry_run)?;
    if !dry_run {
        store.set_runtime_config("last_check", &crate::timestamp::wire(now))?;
    }
    Ok(delta)
}

fn collect_sources(
    store: &Store,
    sources: &[Source],
    run_id: &str,
    dry_run: bool,
    now: Timestamp,
    sports_options: &SportsOptions,
) -> Result<Accumulator> {
    let policies = store.list_outlet_policies()?;
    let run = SourceRun {
        store,
        policies: &policies,
        run_id,
        dry_run,
        now,
    };
    let mut accumulator = Accumulator::default();
    for (source, output) in sources
        .iter()
        .zip(fetch_sources(sources, now, sports_options))
    {
        record_source(source, output, &run, &mut accumulator)?;
    }
    Ok(accumulator)
}

struct SourceRun<'a> {
    store: &'a Store,
    policies: &'a [crate::domain::OutletPolicy],
    run_id: &'a str,
    dry_run: bool,
    now: Timestamp,
}

fn record_source(
    source: &Source,
    output: Result<FetchOutput>,
    run: &SourceRun<'_>,
    accumulator: &mut Accumulator,
) -> Result<()> {
    let state = if source.is_current_news() {
        None
    } else {
        run.store.source_state(&source.key)?
    };
    let outcome = process_source(source, output, run.policies, state.as_ref(), run.now);
    if !run.dry_run {
        if let Some(next_state) = &outcome.next_state {
            run.store.upsert_source_state(next_state)?;
        }
        let status = &outcome.status;
        run.store.insert_fetch_log(&FetchLog {
            run_id: run.run_id.to_owned(),
            source_label: status.source_label.clone(),
            source_key: status.source_key.clone(),
            status: status.status.clone(),
            error: status.error.clone(),
            item_count: status.items,
            new_item_count: status.new_items,
            current_news: status.current_news.clone(),
            ..FetchLog::default()
        })?;
    }
    accumulator.collected.extend(outcome.collected);
    accumulator.sports_updates.extend(outcome.sports_updates);
    accumulator
        .suppressed_policy
        .extend(outcome.suppressed_policy);
    accumulator.warnings.extend(outcome.warnings);
    accumulator.statuses.push(outcome.status);
    Ok(())
}

fn fetch_sources(
    sources: &[Source],
    now: Timestamp,
    sports_options: &SportsOptions,
) -> Vec<Result<FetchOutput>> {
    let fetcher = Fetcher::new();
    run_bounded_ordered(sources, SOURCE_FETCH_CONCURRENCY, |source| {
        fetcher.fetch(source, now, sports_options)
    })
}

fn run_bounded_ordered<Input, Output, Work>(
    inputs: &[Input],
    concurrency: usize,
    work: Work,
) -> Vec<Result<Output>>
where
    Input: Sync,
    Output: Send,
    Work: Fn(&Input) -> Result<Output> + Sync,
{
    if inputs.is_empty() {
        return Vec::new();
    }
    let next = AtomicUsize::new(0);
    thread::scope(|scope| {
        let workers = (0..concurrency.min(inputs.len()))
            .map(|_worker| {
                let next = &next;
                let work = &work;
                scope.spawn(move || {
                    let mut outputs = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(input) = inputs.get(index) else {
                            break;
                        };
                        outputs.push((index, work(input)));
                    }
                    outputs
                })
            })
            .collect::<Vec<_>>();
        let mut ordered = std::iter::repeat_with(|| None)
            .take(inputs.len())
            .collect::<Vec<_>>();
        for worker in workers {
            let Ok(outputs) = worker.join() else {
                continue;
            };
            for (index, output) in outputs {
                if let Some(slot) = ordered.get_mut(index) {
                    *slot = Some(output);
                }
            }
        }
        ordered
            .into_iter()
            .map(|output| {
                output.unwrap_or_else(|| Err(anyhow::anyhow!("source fetch worker panicked")))
            })
            .collect()
    })
}

/// Converts one finished run's outcome into persisted selection evidence.
/// Dropped rows keep their own context because suppression happens before the
/// full item view exists.
fn run_item_rows(
    must_include: &[BriefItem],
    candidates: &[BriefItem],
    recent_result: &RecentSuppression,
    suppressed: &[SuppressedItem],
    suppressed_policy: &[SuppressedPolicyItem],
) -> Vec<RunItemRow> {
    let mut rows: Vec<RunItemRow> = must_include
        .iter()
        .map(|item| item_row(RUN_ITEM_MUST_INCLUDE, item, "", ""))
        .collect();
    rows.extend(
        candidates
            .iter()
            .map(|item| item_row(RUN_ITEM_CANDIDATE, item, "", "")),
    );
    rows.extend(suppressed.iter().map(|item| RunItemRow {
        category: RUN_ITEM_DROPPED.to_owned(),
        source_key: item.source_key.clone(),
        title: item.title.clone(),
        url: item.url.clone(),
        reason: item.reason.clone(),
        ..RunItemRow::default()
    }));
    rows.extend(recent_result.suppressed_recent.iter().map(|item| {
        RunItemRow {
            category: RUN_ITEM_DROPPED.to_owned(),
            source_key: item.source_key.clone(),
            title: item.title.clone(),
            url: item.url.clone(),
            reason: "recently_sent".to_owned(),
            detail: serde_json::json!({
                "matched_prior_title": item.matched_prior_title,
                "prior_sent_at": item.prior_sent_at,
            })
            .to_string(),
            ..RunItemRow::default()
        }
    }));
    rows.extend(
        suppressed_policy
            .iter()
            .map(|item| RunItemRow {
                category: if item.policy == OUTLET_POLICY_BLOCK { RUN_ITEM_DROPPED } else { RUN_ITEM_ANNOTATION }.to_owned(),
                source_key: item.source_key.clone(),
                outlet: item.outlet.clone(),
                title: item.title.clone(),
                url: item.url.clone(),
                reason: "outlet_policy".to_owned(),
                detail: serde_json::json!({ "policy": item.policy, "outlet": item.outlet,
                    "disposition": if item.policy == OUTLET_POLICY_BLOCK { ItemDisposition::Dropped } else { ItemDisposition::Retained }
                }).to_string(),
                ..RunItemRow::default()
            }),
    );
    rows
}

fn item_row(category: &str, item: &BriefItem, reason: &str, detail: &str) -> RunItemRow {
    RunItemRow {
        category: category.to_owned(),
        source_key: item.source_key.clone(),
        source_label: item.source_label.clone(),
        kind: item.kind.clone(),
        section: item.section.clone(),
        threshold: item.threshold.clone(),
        priority_rank: item.priority_rank,
        published_at: item.published_at.clone(),
        outlet: item.outlet.clone(),
        title: item.title.clone(),
        url: item.url.clone(),
        reason: reason.to_owned(),
        detail: detail.to_owned(),
        ..RunItemRow::default()
    }
}

fn persist_delivery_context(
    store: &Store,
    run_id: &str,
    options: &BriefOptions,
    sports_updates: &[SportsUpdate],
    health_footnote: &str,
) -> Result<()> {
    store.insert_run_delivery_context(
        run_id,
        &RunDeliveryContext {
            max_delivery_items: options.max_delivery_items,
            sports_updates: sports_updates.to_vec(),
            sports_timezone: options
                .sports
                .timezone
                .iana_name()
                .context("sports time zone must have an IANA name")?
                .to_owned(),
            health_footnote: health_footnote.to_owned(),
        },
    )
}

fn previous_brief(delivery: Delivery) -> PreviousBrief {
    PreviousBrief {
        run_id: delivery.run_id,
        delivered_at: crate::timestamp::wire(delivery.delivered_at),
        message: delivery.message,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Condvar, Mutex, mpsc};
    use std::time::Duration;

    use anyhow::{Context, Result};

    use super::run_bounded_ordered;

    #[test]
    fn bounded_workers_start_new_work_when_a_slot_opens() {
        let inputs = (0_u8..8).collect::<Vec<_>>();
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_gate = Arc::clone(&gate);
        let (started_sender, started_receiver) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            run_bounded_ordered(&inputs, 4, |input| -> Result<u8> {
                started_sender
                    .send(*input)
                    .context("report started bounded work")?;
                if *input == 0 {
                    let (lock, condition) = &*worker_gate;
                    let mut released = lock
                        .lock()
                        .map_err(|error| anyhow::anyhow!("lock bounded worker gate: {error}"))?;
                    while !*released {
                        released = condition.wait(released).map_err(|error| {
                            anyhow::anyhow!("wait for bounded worker gate: {error}")
                        })?;
                    }
                    drop(released);
                }
                Ok(*input)
            })
        });

        let mut started = Vec::new();
        for _expected in 0..5 {
            let Ok(input) = started_receiver.recv_timeout(Duration::from_secs(5)) else {
                break;
            };
            started.push(input);
        }
        let (lock, condition) = &*gate;
        let mut released = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *released = true;
        condition.notify_all();
        drop(released);
        let results = worker
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        assert!(
            started.len() == 5,
            "work did not advance beyond the four occupied slots while the first input remained blocked: {started:?}"
        );
        let outputs = results
            .into_iter()
            .filter_map(Result::ok)
            .collect::<Vec<_>>();
        assert_eq!(
            outputs,
            (0_u8..8).collect::<Vec<_>>(),
            "bounded worker results lost source order"
        );
    }
}
