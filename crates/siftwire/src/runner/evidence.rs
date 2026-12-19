#[cfg(test)]
mod normalization_tests;

use std::collections::HashSet;

use crate::storage::{RUN_ITEM_CANDIDATE, RunDetail, RunItemRow};

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DeliveryStatus {
    Sent,
    NotSelected,
    NotDelivered,
    Unknown,
}

enum EvidenceState<'a> {
    NotDelivered,
    Unknown,
    Delivered {
        sent_item_ids: HashSet<&'a str>,
        not_selected_candidates: HashSet<*const RunItemRow>,
    },
}

pub(super) struct DeliveryEvidenceIndex<'a> {
    state: EvidenceState<'a>,
}

impl<'a> DeliveryEvidenceIndex<'a> {
    #[must_use]
    pub(super) fn new(detail: &'a RunDetail) -> Self {
        if detail.summary.delivered_at.is_none() {
            return Self {
                state: EvidenceState::NotDelivered,
            };
        }
        let Some(plan) = &detail.delivery_plan else {
            return Self {
                state: EvidenceState::Unknown,
            };
        };
        if detail.summary.message.as_deref() != Some(plan.message.as_str()) {
            return Self {
                state: EvidenceState::Unknown,
            };
        }
        let sent_item_ids = plan
            .items
            .iter()
            .flat_map(|item| item.run_item_ids.iter().map(String::as_str))
            .collect();
        let selected_candidate_indexes: HashSet<usize> =
            plan.candidate_indexes.iter().copied().collect();
        let not_selected_candidates = detail
            .items
            .iter()
            .filter(|item| item.category == RUN_ITEM_CANDIDATE)
            .enumerate()
            .filter(|(index, _item)| !selected_candidate_indexes.contains(index))
            .map(|(_index, item)| std::ptr::from_ref(item))
            .collect();
        Self {
            state: EvidenceState::Delivered {
                sent_item_ids,
                not_selected_candidates,
            },
        }
    }

    #[must_use]
    pub(super) fn status(&self, row: &'a RunItemRow) -> DeliveryStatus {
        use DeliveryStatus::{NotDelivered, NotSelected, Sent, Unknown};
        match &self.state {
            EvidenceState::NotDelivered => NotDelivered,
            EvidenceState::Unknown => Unknown,
            EvidenceState::Delivered {
                sent_item_ids,
                not_selected_candidates,
            } => {
                if sent_item_ids.contains(row.id.as_str()) {
                    return Sent;
                }
                if not_selected_candidates.contains(&std::ptr::from_ref(row)) {
                    return NotSelected;
                }
                Unknown
            }
        }
    }
}
