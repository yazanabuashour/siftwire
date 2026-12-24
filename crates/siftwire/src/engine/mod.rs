mod admission;
mod dedup;
mod feed;
mod fetcher;
mod forum;
mod health;
mod http;
mod model;
mod policy;
mod process;
mod publication_time;
mod recent;
mod schedule;
mod selection;

pub use dedup::{CollectedItem, cap_candidates_per_source, classify};
pub use feed::is_deliverable_link;
pub use fetcher::{Fetcher, source_fetch_host};
pub use forum::suppress_delivered_forum_threads;
pub use health::{
    add_recurring_failure_warnings, brief_summary, build_health_footnote, enabled_source_keys,
};
pub use model::FetchOutput;
pub use process::process_source;
pub use recent::{RecentSuppression, suppress_recent_candidates};
pub use schedule::{SportsOptions, prepare_sports_updates, render_sports_section};
pub use selection::CURRENT_NEWS_HOURS;

#[cfg(test)]
mod tests;
