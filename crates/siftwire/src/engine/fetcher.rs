use std::env;

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use serde::Deserialize;
use url::Url;

use crate::domain::{SOURCE_KIND_GITHUB_RELEASE, SOURCE_KIND_RSS, SOURCE_KIND_SCHEDULE, Source};
use crate::storage::{HttpCacheUpdate, HttpValidator, Store};

use super::feed::parse_feed;
use super::http::{ConditionalResponse, HttpClient, HttpConditionalHeaders};
use super::model::{FetchOutput, FetchedItem};
use super::schedule::SportsOptions;

const GITHUB_TOKEN_ENVS: &[&str] = &["SIFTWIRE_GITHUB_TOKEN", "GITHUB_TOKEN"];

pub struct Fetcher {
    client: HttpClient,
    github_auth_header: Option<String>,
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(deserialize_with = "crate::serde_util::null_default")]
    name: String,
    html_url: String,
    published_at: String,
    draft: bool,
    prerelease: bool,
}

impl Fetcher {
    #[must_use]
    pub fn new() -> Self {
        Self {
            client: HttpClient::new(),
            github_auth_header: configured_github_auth_header(),
        }
    }

    /// Fetches and processes one source, using optional HTTP conditional GET validators.
    ///
    /// # Errors
    ///
    /// Returns an error when the source kind is unsupported or its response cannot be fetched or
    /// parsed.
    pub fn fetch(
        &self,
        source: &Source,
        validator: Option<&HttpValidator>,
        now: Timestamp,
        sports_options: &SportsOptions,
    ) -> Result<FetchOutput> {
        match source.kind.as_str() {
            SOURCE_KIND_RSS => self.fetch_feed(source, validator),
            SOURCE_KIND_GITHUB_RELEASE => self.fetch_github_releases(source, validator),
            SOURCE_KIND_SCHEDULE => {
                super::schedule::fetch_schedule(&self.client, source, now, sports_options)
            }
            unsupported => bail!("unsupported source kind {unsupported:?}"),
        }
    }

    /// Hydrates a `304 Not Modified` fetch result from cached items, or recovers with an
    /// unconditional fetch if the cached payload is missing or corrupt.
    ///
    /// # Errors
    ///
    /// Propagates the fetch error when either the original or recovery fetch fails.
    pub fn hydrate_not_modified(
        &self,
        store: &Store,
        source: &Source,
        output: Result<FetchOutput>,
        now: Timestamp,
        sports_options: &SportsOptions,
    ) -> Result<FetchOutput> {
        let mut result = output?;
        let Some(cache_key) = result.not_modified_cache_key.take() else {
            return Ok(result);
        };
        let cached_items = store
            .http_cache_items_json(&source.key, &cache_key)
            .ok()
            .flatten()
            .and_then(|json| serde_json::from_str::<Vec<FetchedItem>>(&json).ok());
        let Some(items) = cached_items else {
            let mut recovered = self.fetch(source, None, now, sports_options)?;
            if recovered.cache_update.is_none() {
                recovered.cache_update = Some(HttpCacheUpdate::Clear {
                    source_key: source.key.clone(),
                });
            }
            return Ok(recovered);
        };
        result.items = if source.kind == SOURCE_KIND_RSS {
            process_feed_items(source, items)
        } else {
            items
        };
        Ok(result)
    }

    fn fetch_feed(
        &self,
        source: &Source,
        validator: Option<&HttpValidator>,
    ) -> Result<FetchOutput> {
        let mut output = self.fetch_cached(
            source,
            &source.url,
            feed_cache_key(source),
            &[],
            validator,
            |body| parse_feed(source, body),
        )?;
        output.items = process_feed_items(source, output.items);
        Ok(output)
    }

    fn fetch_github_releases(
        &self,
        source: &Source,
        validator: Option<&HttpValidator>,
    ) -> Result<FetchOutput> {
        // The filter for prereleases runs after the fetch, so take GitHub's largest page.
        let endpoint = format!(
            "https://api.github.com/repos/{}/releases?per_page=100",
            source.repo
        );
        let cache_key = format!("github:{endpoint}");
        let mut headers = Vec::new();
        if let Some(auth) = &self.github_auth_header {
            headers.push(("authorization", auth.as_str()));
        }
        self.fetch_cached(source, &endpoint, cache_key, &headers, validator, |body| {
            parse_releases(source, body)
        })
    }

    fn fetch_cached(
        &self,
        source: &Source,
        endpoint: &str,
        cache_key: String,
        headers: &[(&str, &str)],
        validator: Option<&HttpValidator>,
        parse: impl FnOnce(&[u8]) -> Result<Vec<FetchedItem>>,
    ) -> Result<FetchOutput> {
        let matching = matching_validator(validator, &cache_key);
        match self.client.get_conditional(endpoint, headers, matching)? {
            ConditionalResponse::NotModified {
                etag,
                last_modified,
            } => Ok(not_modified_output(
                &source.key,
                cache_key,
                matching,
                etag,
                last_modified,
            )),
            ConditionalResponse::Modified {
                body,
                etag,
                last_modified,
            } => {
                let items = parse(&body)?;
                let cache_update = build_cache_update(
                    &source.key,
                    &cache_key,
                    etag,
                    last_modified,
                    &items,
                    validator.is_some(),
                )?;
                Ok(FetchOutput {
                    items,
                    cache_update,
                    ..FetchOutput::default()
                })
            }
        }
    }
}

impl Default for Fetcher {
    fn default() -> Self {
        Self::new()
    }
}

/// Returns the lowercase host name used to interleave source fetches across hosts.
#[must_use]
pub fn source_fetch_host(source: &Source) -> String {
    if source.kind == SOURCE_KIND_GITHUB_RELEASE {
        return "api.github.com".to_owned();
    }
    Url::parse(&source.url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default()
}

fn configured_github_auth_header() -> Option<String> {
    GITHUB_TOKEN_ENVS.iter().find_map(|name| {
        env::var(name)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(|token| format!("Bearer {token}"))
    })
}

fn feed_cache_key(source: &Source) -> String {
    let mode = if source.is_current_news() {
        "current"
    } else {
        "marker"
    };
    format!("rss:{mode}:{}", source.url)
}

fn matching_validator<'a>(
    validator: Option<&'a HttpValidator>,
    cache_key: &str,
) -> Option<HttpConditionalHeaders<'a>> {
    validator
        .filter(|cached| {
            cached.cache_key == cache_key
                && (!cached.etag.is_empty() || !cached.last_modified.is_empty())
        })
        .map(|cached| HttpConditionalHeaders {
            etag: cached.etag.as_str(),
            last_modified: cached.last_modified.as_str(),
        })
}

fn not_modified_output(
    source_key: &str,
    cache_key: String,
    previous: Option<HttpConditionalHeaders<'_>>,
    etag: Option<String>,
    last_modified: Option<String>,
) -> FetchOutput {
    let etag_changed = etag
        .as_deref()
        .is_some_and(|next| previous.is_none_or(|prev| prev.etag != next));
    let last_modified_changed = last_modified
        .as_deref()
        .is_some_and(|next| previous.is_none_or(|prev| prev.last_modified != next));
    let cache_update =
        (etag_changed || last_modified_changed).then(|| HttpCacheUpdate::RefreshValidators {
            source_key: source_key.to_owned(),
            etag: etag_changed.then_some(etag).flatten(),
            last_modified: last_modified_changed.then_some(last_modified).flatten(),
        });
    FetchOutput {
        not_modified_cache_key: Some(cache_key),
        cache_update,
        ..FetchOutput::default()
    }
}

fn build_cache_update(
    source_key: &str,
    cache_key: &str,
    etag: Option<String>,
    last_modified: Option<String>,
    items: &[FetchedItem],
    had_cached_row: bool,
) -> Result<Option<HttpCacheUpdate>> {
    if etag.is_some() || last_modified.is_some() {
        let items_json = serde_json::to_string(items).context("serialize cached feed items")?;
        return Ok(Some(HttpCacheUpdate::Store {
            source_key: source_key.to_owned(),
            cache_key: cache_key.to_owned(),
            etag: etag.unwrap_or_default(),
            last_modified: last_modified.unwrap_or_default(),
            items_json,
        }));
    }
    Ok(had_cached_row.then(|| HttpCacheUpdate::Clear {
        source_key: source_key.to_owned(),
    }))
}

pub(super) fn process_feed_items(source: &Source, items: Vec<FetchedItem>) -> Vec<FetchedItem> {
    items
        .into_iter()
        .map(|mut item| {
            if source.outlet_extraction == "title_suffix" {
                item.outlet = item
                    .title
                    .rsplit_once(" - ")
                    .map_or_else(String::new, |(_title, outlet)| outlet.trim().to_owned());
            }
            item
        })
        .collect()
}

fn parse_releases(source: &Source, body: &[u8]) -> Result<Vec<FetchedItem>> {
    let releases: Vec<GitHubRelease> =
        serde_json::from_slice(body).context("parse GitHub releases JSON")?;
    Ok(releases
        .into_iter()
        .filter_map(|release| release_item(source, release))
        .collect())
}

fn release_item(source: &Source, release: GitHubRelease) -> Option<FetchedItem> {
    let tag = release.tag_name.trim();
    if release.draft || release.prerelease || tag.is_empty() {
        return None;
    }
    let release_name = if release.name.trim().is_empty() {
        tag
    } else {
        release.name.trim()
    };
    let title = if source.repo.is_empty() {
        release_name.to_owned()
    } else {
        format!("{} {release_name}", source.repo)
    };
    let url = if release.html_url.is_empty() && !source.repo.is_empty() {
        format!("https://github.com/{}/releases/tag/{tag}", source.repo)
    } else {
        release.html_url
    };
    Some(FetchedItem {
        title,
        url,
        published_at: release.published_at,
        identity: tag.to_owned(),
        outlet: String::new(),
        summary: String::new(),
    })
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::panic_in_result_fn,
        reason = "release behavior tests return Result for fixture decoding"
    )]

    use super::parse_releases;
    use crate::domain::Source;
    use anyhow::Result;

    #[test]
    fn releases_filter_unpublished_tags_and_preserve_name_and_url_fallbacks() -> Result<()> {
        let items = parse_releases(
            &Source {
                repo: "owner/project".to_owned(),
                ..Source::default()
            },
            br#"[
                {"tag_name":"v3","name":" Release three ","html_url":"https://github.com/owner/project/releases/tag/v3","published_at":"2026-04-23T00:00:00Z","draft":false,"prerelease":false},
                {"tag_name":"v2","name":null,"html_url":"","published_at":"2026-04-22T00:00:00Z","draft":false,"prerelease":false},
                {"tag_name":" v1 ","name":" ","html_url":"","published_at":"2026-04-21T00:00:00Z","draft":false,"prerelease":false},
                {"tag_name":"draft","name":"Draft","html_url":"","published_at":"","draft":true,"prerelease":false},
                {"tag_name":"preview","name":"Preview","html_url":"","published_at":"","draft":false,"prerelease":true},
                {"tag_name":" ","name":"Missing tag","html_url":"","published_at":"","draft":false,"prerelease":false}
            ]"#,
        )?;
        assert_eq!(
            items
                .iter()
                .map(|item| (
                    item.title.as_str(),
                    item.identity.as_str(),
                    item.url.as_str(),
                    item.published_at.as_str()
                ))
                .collect::<Vec<_>>(),
            [
                (
                    "owner/project Release three",
                    "v3",
                    "https://github.com/owner/project/releases/tag/v3",
                    "2026-04-23T00:00:00Z"
                ),
                (
                    "owner/project v2",
                    "v2",
                    "https://github.com/owner/project/releases/tag/v2",
                    "2026-04-22T00:00:00Z"
                ),
                (
                    "owner/project v1",
                    "v1",
                    "https://github.com/owner/project/releases/tag/v1",
                    "2026-04-21T00:00:00Z"
                ),
            ],
            "release filtering, identity, or fallbacks changed"
        );
        assert!(
            parse_releases(&Source::default(), b"not JSON").is_err(),
            "malformed release response was accepted"
        );
        Ok(())
    }
}
