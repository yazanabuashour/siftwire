use jiff::{SignedDuration, Timestamp};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use anyhow::{Context, Result};

use crate::contract::ItemDisposition;
use crate::contract::{
    BriefItem, BriefRequest, BriefResult, FetchStatus, HealthDelta, Paths, PreviousBrief,
    SportsUpdate, SuppressedItem, SuppressedPolicyItem,
};
use crate::domain::{OUTLET_POLICY_BLOCK, OutletPolicyIndex, Source};
use crate::engine::{
    CURRENT_NEWS_HOURS, FetchOutput, Fetcher, RecentSuppression, SportsOptions,
    add_recurring_failure_warnings, brief_summary, build_health_footnote,
    cap_candidates_per_source, classify, enabled_source_keys, prepare_sports_updates,
    process_source, render_sports_section, source_fetch_host, suppress_delivered_forum_threads,
    suppress_recent_candidates,
};
use crate::storage::RUN_ITEM_ANNOTATION;
use crate::storage::{
    BriefRunCommit, CollectionBatch, Delivery, FetchLog, HttpValidator, RUN_ITEM_CANDIDATE,
    RUN_ITEM_DROPPED, RUN_ITEM_MUST_INCLUDE, RunDeliveryContext, RunItemRow, Store,
};

use super::delivery;
use super::options::BriefOptions;

const SOURCE_FETCH_CONCURRENCY: usize = 16;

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
    let collection = collect(paths, store, dry_run)?;
    if let Some(commit) = &collection.commit {
        store.commit_brief_run(commit)?;
    }
    Ok(collection.result)
}

/// A finished collection; its evidence becomes durable only when the caller commits it.
pub(super) struct Collection {
    pub result: BriefResult,
    /// Absent for dry runs and rejected requests.
    pub commit: Option<BriefRunCommit>,
}

/// Collects a brief while holding the durable collection lock until `store` closes.
pub(super) fn collect(paths: Paths, store: &Store, dry_run: bool) -> Result<Collection> {
    if !dry_run {
        store.lock_collection()?;
    }
    let sources = store.list_sources(true)?;
    if sources.is_empty() {
        return Ok(Collection {
            result: delivery::rejected(paths, "no enabled sources configured"),
            commit: None,
        });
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
    let source_labels = sources
        .iter()
        .map(|source| (source.key.as_str(), source.label.as_str()))
        .collect::<HashMap<_, _>>();
    for row in &mut run_rows {
        if let Some(label) = source_labels.get(row.source_key.as_str()) {
            (*label).clone_into(&mut row.source_label);
        }
    }
    accumulator.warnings.append(&mut options.warnings);
    let health_delta = finish_health(store, &sources, &mut accumulator, dry_run)?;
    let health_footnote = build_health_footnote(&health_delta, &accumulator.statuses, &sources);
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
    let commit = if dry_run {
        None
    } else {
        Some(BriefRunCommit {
            run_id: run_id.clone(),
            collection: accumulator.batch,
            warnings: accumulator.warnings,
            items: run_rows,
            context: delivery_context(&options, &sports_updates, &health_footnote)?,
            summary: summary.clone(),
            last_check: now,
        })
    };
    let candidate_slots = usize::try_from(options.max_delivery_items).unwrap_or_default();
    let result = BriefResult {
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
    };
    Ok(Collection { result, commit })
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
    batch: CollectionBatch,
}

fn finish_health(
    store: &Store,
    sources: &[Source],
    accumulator: &mut Accumulator,
    dry_run: bool,
) -> Result<HealthDelta> {
    if !dry_run {
        let mut logs = store.recent_fetch_logs(500)?;
        logs.extend(accumulator.batch.fetch_logs.iter().cloned());
        add_recurring_failure_warnings(
            &logs,
            &enabled_source_keys(sources),
            &mut accumulator.warnings,
        );
    }
    store.health_delta(&accumulator.warnings)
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
    let policy_index = OutletPolicyIndex::new(&policies);
    let states = store.list_source_states()?;
    let validators = store.list_http_cache_validators()?;
    let fetcher = Fetcher::new();
    let outputs = fetch_sources(&fetcher, sources, &validators, now, sports_options);
    let mut accumulator = Accumulator::default();
    for (source, output) in sources.iter().zip(outputs) {
        let mut output = fetcher.hydrate_not_modified(store, source, output, now, sports_options);
        let cache_update = output
            .as_mut()
            .ok()
            .and_then(|fetched| fetched.cache_update.take());
        let state = (!source.is_current_news())
            .then(|| states.get(&source.key))
            .flatten();
        let outcome = process_source(source, output, &policy_index, state, now);
        if !dry_run {
            if let Some(next_state) = outcome.next_state {
                accumulator.batch.states.push(next_state);
            }
            if let Some(update) = cache_update {
                accumulator.batch.cache_updates.push(update);
            }
            let fetch_status = &outcome.status;
            accumulator.batch.fetch_logs.push(FetchLog {
                run_id: run_id.to_owned(),
                source_label: fetch_status.source_label.clone(),
                source_key: fetch_status.source_key.clone(),
                status: fetch_status.status.clone(),
                error: fetch_status.error.clone(),
                item_count: fetch_status.items,
                new_item_count: fetch_status.new_items,
                current_news: fetch_status.current_news.clone(),
                ..FetchLog::default()
            });
        }
        accumulator.collected.extend(outcome.collected);
        accumulator.sports_updates.extend(outcome.sports_updates);
        accumulator
            .suppressed_policy
            .extend(outcome.suppressed_policy);
        accumulator.warnings.extend(outcome.warnings);
        accumulator.statuses.push(outcome.status);
    }
    Ok(accumulator)
}

fn fetch_sources(
    fetcher: &Fetcher,
    sources: &[Source],
    validators: &HashMap<String, HttpValidator>,
    now: Timestamp,
    sports_options: &SportsOptions,
) -> Vec<Result<FetchOutput>> {
    let dispatch_order = interleave_sources_by_host(sources);
    let outputs = run_bounded_ordered(&dispatch_order, SOURCE_FETCH_CONCURRENCY, |&index| {
        let source = sources
            .get(index)
            .ok_or_else(|| anyhow::anyhow!("invalid source dispatch index {index}"))?;
        let validator = validators.get(&source.key);
        fetcher.fetch(source, validator, now, sports_options)
    });
    let mut indexed = dispatch_order.into_iter().zip(outputs).collect::<Vec<_>>();
    indexed.sort_unstable_by_key(|(index, _output)| *index);
    indexed.into_iter().map(|(_index, output)| output).collect()
}

/// Orders source indexes round-robin across hosts so slow single-source hosts and
/// paced multi-source hosts start together at t=0.
fn interleave_sources_by_host(sources: &[Source]) -> Vec<usize> {
    let mut by_host: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, source) in sources.iter().enumerate() {
        by_host
            .entry(source_fetch_host(source))
            .or_default()
            .push(index);
    }
    let mut buckets = by_host.into_values().collect::<Vec<_>>();
    buckets.sort_by_key(|bucket| std::cmp::Reverse(bucket.len()));
    let max_depth = buckets.first().map_or(0, Vec::len);
    let mut order = Vec::with_capacity(sources.len());
    for round in 0..max_depth {
        for bucket in &buckets {
            if let Some(&index) = bucket.get(round) {
                order.push(index);
            }
        }
    }
    order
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

fn delivery_context(
    options: &BriefOptions,
    sports_updates: &[SportsUpdate],
    health_footnote: &str,
) -> Result<RunDeliveryContext> {
    Ok(RunDeliveryContext {
        max_delivery_items: options.max_delivery_items,
        sports_updates: sports_updates.to_vec(),
        sports_timezone: options
            .sports
            .timezone
            .iana_name()
            .context("sports time zone must have an IANA name")?
            .to_owned(),
        health_footnote: health_footnote.to_owned(),
    })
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
