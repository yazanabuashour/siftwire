mod espn;
mod lol;
mod render;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use anyhow::{Result, bail};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use url::Url;

use crate::domain::{
    SCHEDULE_FORMAT_ESPN, SCHEDULE_FORMAT_ESPN_SCOREBOARD, SCHEDULE_FORMAT_RIOT, Source,
};

use super::http::HttpClient;
use super::model::FetchOutput;

pub use render::{prepare_sports_updates, render_sports_section};

pub const SPORTS_STATUS_FINAL: &str = "final";
pub const SPORTS_STATUS_UPCOMING: &str = "upcoming";

const SCHEDULE_FETCH_CONCURRENCY: usize = 3;

#[derive(Clone, Debug)]
pub struct SportsOptions {
    pub pre_game_window: SignedDuration,
    pub post_game_window: SignedDuration,
    pub timezone: TimeZone,
}

/// Fetches one schedule source and returns recurring fixture and result updates.
pub(super) fn fetch_schedule(
    client: &HttpClient,
    source: &Source,
    now: Timestamp,
    options: &SportsOptions,
) -> Result<FetchOutput> {
    let sports_updates = match source.schedule_format.as_str() {
        SCHEDULE_FORMAT_ESPN => espn::fetch_schedule(client, source, now, options)?,
        SCHEDULE_FORMAT_ESPN_SCOREBOARD => espn::fetch_scoreboard(client, source, now, options)?,
        SCHEDULE_FORMAT_RIOT => lol::fetch_updates(client, source, now, options)?,
        other => bail!("unsupported schedule format {other:?}"),
    };
    Ok(FetchOutput {
        sports_updates,
        ..FetchOutput::default()
    })
}

fn update_status(
    kickoff: Timestamp,
    completed: bool,
    now: Timestamp,
    options: &SportsOptions,
) -> Option<&'static str> {
    if kickoff > now {
        let limit = now.checked_add(options.pre_game_window).ok()?;
        return (kickoff <= limit).then_some(SPORTS_STATUS_UPCOMING);
    }
    if completed {
        let limit = now.checked_sub(options.post_game_window).ok()?;
        return (kickoff >= limit).then_some(SPORTS_STATUS_FINAL);
    }
    None
}

fn parse_kickoff(value: &str) -> Option<Timestamp> {
    let trimmed = value.trim();
    if let Ok(kickoff) = crate::timestamp::parse(trimmed) {
        return Some(kickoff);
    }
    // ESPN omits seconds on some UTC kickoffs.
    let without_zone = trimmed.strip_suffix('Z')?;
    crate::timestamp::parse(&format!("{without_zone}:00+00:00")).ok()
}

fn fixture_identity(provider: &str, id: &str, url: &str) -> String {
    if id.trim().is_empty() {
        format!("{provider}:url:{url}")
    } else {
        format!("{provider}:id:{}", id.trim())
    }
}

fn provider_http_url(value: &str) -> Option<String> {
    let url = Url::parse(value).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.into())
}

fn provider_image_url(value: &str) -> Option<String> {
    let mut url = Url::parse(value).ok()?;
    if url.scheme() == "http" {
        url.set_scheme("https").ok()?;
    }
    (url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(
            url.host_str(),
            Some("a.espncdn.com" | "static.lolesports.com")
        ))
    .then(|| url.into())
}

fn fetch_urls<U: AsRef<str> + Sync>(
    client: &HttpClient,
    urls: &[U],
    headers: &[(&str, &str)],
) -> Result<Vec<Vec<u8>>> {
    if urls.len() <= 1 {
        return urls
            .iter()
            .map(|url| client.get_with_headers(url.as_ref(), headers))
            .collect();
    }
    let next = AtomicUsize::new(0);
    let mut indexed = thread::scope(|scope| {
        let workers = (0..SCHEDULE_FETCH_CONCURRENCY.min(urls.len()))
            .map(|_worker| {
                let next = &next;
                scope.spawn(move || {
                    let mut results = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(url) = urls.get(index) else {
                            break;
                        };
                        results.push((index, client.get_with_headers(url.as_ref(), headers)));
                    }
                    results
                })
            })
            .collect::<Vec<_>>();
        let mut collected = Vec::with_capacity(urls.len());
        for worker in workers {
            let results = worker
                .join()
                .map_err(|_panic| anyhow::anyhow!("schedule fetch worker panicked"))?;
            collected.extend(results);
        }
        Ok::<_, anyhow::Error>(collected)
    })?;
    indexed.sort_unstable_by_key(|(index, _result)| *index);
    indexed.into_iter().map(|(_index, result)| result).collect()
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::panic_in_result_fn,
        reason = "behavior tests return Result for fixture decoding while assertions report contract failures"
    )]

    use anyhow::{Context, Result};
    use jiff::tz::TimeZone;
    use jiff::{SignedDuration, Timestamp};

    use super::{
        SPORTS_STATUS_FINAL, SPORTS_STATUS_UPCOMING, SportsOptions, provider_http_url,
        provider_image_url, update_status,
    };
    use crate::domain::{SCHEDULE_FORMAT_RIOT, SOURCE_KIND_SCHEDULE, Source};

    pub(super) fn schedule_source(format: &str) -> Source {
        Source {
            key: "team_alpha".to_owned(),
            label: "Team Alpha".to_owned(),
            kind: SOURCE_KIND_SCHEDULE.to_owned(),
            url: "https://fixture.example/schedule".to_owned(),
            section: "sports".to_owned(),
            threshold: "medium".to_owned(),
            enabled: true,
            schedule_format: format.to_owned(),
            api_key: if format == SCHEDULE_FORMAT_RIOT {
                "public-frontend-key".to_owned()
            } else {
                String::new()
            },
            ..Source::default()
        }
    }

    pub(super) fn now() -> Result<Timestamp> {
        crate::timestamp::parse("2026-08-24T15:00:00Z")
    }

    pub(super) fn options() -> SportsOptions {
        SportsOptions {
            pre_game_window: SignedDuration::from_hours(168),
            post_game_window: SignedDuration::from_hours(72),
            timezone: TimeZone::UTC,
        }
    }

    #[test]
    fn configured_window_boundaries_are_inclusive() -> Result<()> {
        let moment = now()?;
        let options = options();
        let upcoming = moment
            .checked_add(SignedDuration::from_hours(168))
            .context("calculate upcoming boundary")?;
        let recent = moment
            .checked_sub(SignedDuration::from_hours(72))
            .context("calculate result boundary")?;
        let old = moment
            .checked_sub(SignedDuration::from_hours(96))
            .context("calculate old result")?;
        assert_eq!(
            update_status(upcoming, false, moment, &options),
            Some(SPORTS_STATUS_UPCOMING)
        );
        assert_eq!(
            update_status(recent, true, moment, &options),
            Some(SPORTS_STATUS_FINAL)
        );
        assert_eq!(update_status(old, true, moment, &options), None);
        Ok(())
    }

    #[test]
    fn provider_links_and_images_reject_active_credentials_and_unexpected_hosts() {
        assert!(provider_http_url("javascript:alert(1)").is_none());
        assert!(provider_http_url("https://user@example.test/event").is_none());
        assert!(provider_image_url("https://127.0.0.1/logo.png").is_none());
        assert!(provider_image_url("https://tracker.example/logo.png").is_none());
        assert!(provider_image_url("https://a.espncdn.com/logo.png").is_some());
        assert!(provider_image_url("http://static.lolesports.com/logo.png").is_some());
    }
}
