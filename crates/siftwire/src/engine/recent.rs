use std::collections::HashMap;

use crate::contract::{BriefItem, SuppressedRecentItem};
use crate::storage::{StoredSentItem, normalize_title_key};

use super::dedup::{CollectedItem, sort_brief_items};

#[derive(Clone, Debug, Default)]
pub struct RecentSuppression {
    pub candidates: Vec<BriefItem>,
    pub suppressed_recent: Vec<SuppressedRecentItem>,
}

#[must_use]
pub fn suppress_recent_candidates(
    items: Vec<CollectedItem>,
    recent: &[StoredSentItem],
) -> RecentSuppression {
    let mut recent_by_title = HashMap::<String, &StoredSentItem>::with_capacity(recent.len());
    for prior in recent {
        let key = normalize_title_key(&prior.title);
        if !key.is_empty() {
            recent_by_title.entry(key).or_insert(prior);
        }
    }
    let mut candidates = Vec::with_capacity(items.len());
    let mut suppressed_recent = Vec::new();
    for item in items {
        // A changed headline at a reused URL remains for the agent's recent-context judgment.
        let key = normalize_title_key(&item.brief_item.title);
        let prior = (!key.is_empty())
            .then(|| recent_by_title.get(&key).copied())
            .flatten();
        let Some(prior) = prior else {
            candidates.push(item.brief_item);
            continue;
        };
        suppressed_recent.push(SuppressedRecentItem {
            source_key: item.source.key,
            title: item.brief_item.title,
            url: item.brief_item.url,
            matched_prior_title: prior.title.clone(),
            prior_sent_at: crate::timestamp::wire(prior.sent_at),
        });
    }
    sort_brief_items(&mut candidates);
    RecentSuppression {
        candidates,
        suppressed_recent,
    }
}
