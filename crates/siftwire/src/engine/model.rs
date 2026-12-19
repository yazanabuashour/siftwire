use serde::{Deserialize, Serialize};

use crate::storage::HttpCacheUpdate;

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct FetchedItem {
    pub title: String,
    pub summary: String,
    pub url: String,
    pub published_at: String,
    pub identity: String,
    pub outlet: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FetchOutput {
    pub items: Vec<FetchedItem>,
    pub sports_updates: Vec<crate::contract::SportsUpdate>,
    pub not_modified_cache_key: Option<String>,
    pub cache_update: Option<HttpCacheUpdate>,
}
