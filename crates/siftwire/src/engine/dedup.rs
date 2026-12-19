use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use feed_url::Url;
use jiff::Timestamp;

use crate::contract::{BriefItem, SuppressedItem};
use crate::domain::{Reporting, Source};
use crate::storage::normalize_title_key;

use super::admission::rejection_reason;
use super::selection::parse_item_time;

#[derive(Clone, Debug)]
pub struct CollectedItem {
    pub source: Source,
    pub brief_item: BriefItem,
}

#[derive(Clone, Debug, Default)]
pub struct ClassifiedItems {
    pub must_include: Vec<BriefItem>,
    pub candidates: Vec<CollectedItem>,
    pub suppressed: Vec<SuppressedItem>,
}

impl ClassifiedItems {
    pub fn dedupe_candidates(&mut self) {
        let (candidates, duplicates) = collapse_duplicates(std::mem::take(&mut self.candidates));
        self.candidates = candidates;
        self.suppressed.extend(duplicates);
    }
}

#[must_use]
pub fn classify(items: Vec<CollectedItem>) -> ClassifiedItems {
    let mut must_include = Vec::new();
    let mut candidates = Vec::new();
    let mut suppressed = Vec::new();
    for item in items {
        match item.source.reporting() {
            Reporting::Required => must_include.push(item.brief_item),
            Reporting::Sports => {}
            Reporting::Major | Reporting::Highlights => {
                if let Some(reason) = rejection_reason(&item.source, &item.brief_item) {
                    suppressed.push(suppressed_item(&item.brief_item, reason));
                } else {
                    candidates.push(item);
                }
            }
        }
    }
    sort_brief_items(&mut must_include);
    ClassifiedItems {
        must_include,
        candidates,
        suppressed,
    }
}

pub fn sort_brief_items(items: &mut [BriefItem]) {
    items.sort_by(|left, right| {
        left.priority_rank
            .cmp(&right.priority_rank)
            .then_with(|| left.source_key.cmp(&right.source_key))
            .then_with(|| left.title.cmp(&right.title))
    });
}

struct DedupEntry {
    item: CollectedItem,
    published_at: Option<Timestamp>,
}

enum SeenUrl {
    SingleSource(String),
    Absolute,
    RelativeSources(HashSet<String>),
}

fn collapse_duplicates(items: Vec<CollectedItem>) -> (Vec<CollectedItem>, Vec<SuppressedItem>) {
    let mut entries = items
        .into_iter()
        .map(|item| {
            let published_at = parse_item_time(&item.brief_item.published_at);
            DedupEntry { item, published_at }
        })
        .collect::<Vec<_>>();
    entries.sort_by(|left, right| {
        compare_parsed_dates(left.published_at, right.published_at)
            .then_with(|| compare_preference_entry(left, right))
    });
    let mut seen_urls = HashMap::<String, SeenUrl>::with_capacity(entries.len());
    let mut seen_group_titles = HashSet::<(String, String)>::with_capacity(entries.len());
    let mut representatives = Vec::with_capacity(entries.len());
    let mut suppressed = Vec::new();
    for entry in entries {
        let title_key = normalize_title_key(&entry.item.brief_item.title);
        let group_title = (!title_key.is_empty())
            .then(|| (effective_group(&entry.item.source).to_owned(), title_key));
        if group_title
            .as_ref()
            .is_some_and(|key| seen_group_titles.contains(key))
            || !claim_url(
                &mut seen_urls,
                &entry.item.brief_item.url,
                &entry.item.source.key,
            )
        {
            suppressed.push(suppressed_item(
                &entry.item.brief_item,
                "same_run_duplicate",
            ));
        } else {
            if let Some(key) = group_title {
                seen_group_titles.insert(key);
            }
            representatives.push(entry);
        }
    }
    representatives.sort_by(compare_preference_entry);
    let candidates = representatives
        .into_iter()
        .map(|entry| entry.item)
        .collect();
    (candidates, suppressed)
}

fn claim_url(seen_urls: &mut HashMap<String, SeenUrl>, url: &str, source_key: &str) -> bool {
    if url.is_empty() {
        return true;
    }
    match seen_urls.get_mut(url) {
        None => {
            seen_urls.insert(url.to_owned(), SeenUrl::SingleSource(source_key.to_owned()));
            true
        }
        Some(SeenUrl::Absolute) => false,
        Some(seen @ SeenUrl::SingleSource(_)) => {
            if let SeenUrl::SingleSource(first_source) = seen {
                if first_source == source_key {
                    return false;
                }
                if Url::parse(url).is_ok() {
                    *seen = SeenUrl::Absolute;
                    return false;
                }
                let first = std::mem::take(first_source);
                *seen = SeenUrl::RelativeSources(HashSet::from([first, source_key.to_owned()]));
            }
            true
        }
        Some(SeenUrl::RelativeSources(sources)) => sources.insert(source_key.to_owned()),
    }
}

fn effective_group(source: &Source) -> &str {
    if source.dedup_group.is_empty() {
        &source.key
    } else {
        &source.dedup_group
    }
}

fn compare_preference_entry(left: &DedupEntry, right: &DedupEntry) -> Ordering {
    left.item
        .source
        .priority_rank
        .cmp(&right.item.source.priority_rank)
        .then_with(|| compare_parsed_dates(left.published_at, right.published_at))
        .then_with(|| left.item.source.key.cmp(&right.item.source.key))
        .then_with(|| left.item.brief_item.title.cmp(&right.item.brief_item.title))
}

fn compare_parsed_dates(left: Option<Timestamp>, right: Option<Timestamp>) -> Ordering {
    match (left, right) {
        (Some(left), Some(right)) => right.cmp(&left),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

const SPORTS_SOURCE_CANDIDATE_CAP: usize = 15;
const DEFAULT_SOURCE_CANDIDATE_CAP: usize = 30;

#[must_use]
pub fn cap_candidates_per_source(
    candidates: Vec<BriefItem>,
) -> (Vec<BriefItem>, Vec<SuppressedItem>) {
    let mut timed = candidates
        .into_iter()
        .map(|item| {
            let published_at = parse_item_time(&item.published_at);
            (item, published_at)
        })
        .collect::<Vec<_>>();
    timed.sort_by(|(left, left_time), (right, right_time)| {
        left.priority_rank
            .cmp(&right.priority_rank)
            .then_with(|| compare_parsed_dates(*left_time, *right_time))
            .then_with(|| left.source_key.cmp(&right.source_key))
            .then_with(|| left.title.cmp(&right.title))
    });
    let mut kept = Vec::with_capacity(timed.len());
    let mut suppressed = Vec::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    for (item, _published_at) in timed {
        let cap = if item.section == "sports" {
            SPORTS_SOURCE_CANDIDATE_CAP
        } else {
            DEFAULT_SOURCE_CANDIDATE_CAP
        };
        let seen = counts.entry(item.source_key.clone()).or_insert(0);
        *seen = seen.saturating_add(1);
        if *seen <= cap {
            kept.push(item);
        } else {
            suppressed.push(suppressed_item(&item, "source_candidate_cap"));
        }
    }
    sort_brief_items(&mut kept);
    (kept, suppressed)
}

pub fn suppressed_item(item: &BriefItem, reason: &str) -> SuppressedItem {
    SuppressedItem {
        source_key: item.source_key.clone(),
        title: item.title.clone(),
        url: item.url.clone(),
        reason: reason.to_owned(),
    }
}
