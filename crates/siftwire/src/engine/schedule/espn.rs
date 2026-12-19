use anyhow::{Context, Result};
use jiff::Timestamp;
use serde::Deserialize;
use url::Url;

use crate::contract::{SportsImage, SportsUpdate};
use crate::domain::Source;
use crate::engine::http::HttpClient;

use super::{
    SPORTS_STATUS_FINAL, SPORTS_STATUS_UPCOMING, SportsOptions, fetch_urls, fixture_identity,
    parse_kickoff, prepare_sports_updates, provider_http_url, provider_image_url, update_status,
};

// Use a recognized scripted-client user agent for ESPN's edge.
const ESPN_USER_AGENT: &str = "curl/8";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EspnSchedule {
    events: Vec<EspnEvent>,
    season: Option<EspnSeason>,
    #[serde(default)]
    leagues: Vec<EspnLeague>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EspnSeason {
    #[serde(default)]
    display_name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EspnEvent {
    #[serde(default)]
    id: String,
    #[serde(default)]
    date: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    competitions: Vec<EspnCompetition>,
    #[serde(default)]
    links: Vec<EspnLink>,
    #[serde(default)]
    status: EspnStatus,
    #[serde(rename = "$ref")]
    reference: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EspnCompetition {
    #[serde(default)]
    id: String,
    #[serde(default)]
    date: String,
    #[serde(default)]
    competitors: Vec<EspnCompetitor>,
    #[serde(default)]
    status: EspnStatus,
    #[serde(default, rename = "type")]
    kind: EspnCompetitionType,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EspnCompetitor {
    #[serde(default)]
    id: String,
    #[serde(default, rename = "type")]
    kind: String,
    order: Option<i64>,
    #[serde(default)]
    home_away: String,
    #[serde(default)]
    team: EspnTeam,
    #[serde(default)]
    athlete: EspnAthlete,
    #[serde(default)]
    records: Vec<EspnRecord>,
    #[serde(default)]
    score: serde_json::Value,
    #[serde(default)]
    winner: bool,
}

#[derive(Deserialize, Default)]
struct EspnStatus {
    #[serde(default, rename = "displayClock")]
    display_clock: String,
    #[serde(default)]
    period: i64,
    #[serde(default, rename = "type")]
    kind: EspnStatusType,
}

#[derive(Deserialize, Default)]
struct EspnStatusType {
    #[serde(default)]
    completed: bool,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct EspnTeam {
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    logos: Vec<EspnLogo>,
}

#[derive(Deserialize)]
struct EspnLeague {
    #[serde(default)]
    logos: Vec<EspnLogo>,
}

#[derive(Deserialize)]
struct EspnLogo {
    #[serde(default)]
    href: String,
    #[serde(default)]
    rel: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct EspnAthlete {
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    full_name: String,
}

#[derive(Deserialize)]
struct EspnRecord {
    #[serde(default)]
    name: String,
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    summary: String,
}

#[derive(Deserialize, Default)]
struct EspnCompetitionType {
    #[serde(default)]
    abbreviation: String,
}

#[derive(Deserialize)]
struct EspnLink {
    #[serde(default)]
    href: String,
    #[serde(default)]
    rel: Vec<String>,
}

pub(super) fn fetch_schedule(
    client: &HttpClient,
    source: &Source,
    now: Timestamp,
    options: &SportsOptions,
) -> Result<Vec<SportsUpdate>> {
    let fixture_endpoint = espn_fixture_endpoint(&source.url)?;
    let mut endpoints = vec![source.url.as_str()];
    if let Some(endpoint) = fixture_endpoint.as_deref() {
        endpoints.push(endpoint);
    }
    let bodies = fetch_urls(client, &endpoints, &[("user-agent", ESPN_USER_AGENT)])?;
    let mut updates = Vec::new();
    for body in bodies {
        updates.extend(espn_updates(source, &body, now, options)?);
    }
    Ok(prepare_sports_updates(updates))
}

pub(super) fn fetch_scoreboard(
    client: &HttpClient,
    source: &Source,
    now: Timestamp,
    options: &SportsOptions,
) -> Result<Vec<SportsUpdate>> {
    let endpoint = espn_range_endpoint(&source.url, now, options)?;
    let body = client.get_with_headers(&endpoint, &[("user-agent", ESPN_USER_AGENT)])?;
    espn_scoreboard_updates_from_body(source, &body, now, options)
}

fn espn_fixture_endpoint(configured: &str) -> Result<Option<String>> {
    let mut url = Url::parse(configured).context("parse ESPN schedule URL")?;
    if !url.path().contains("/sports/soccer/")
        || !url.path().ends_with("/schedule")
        || url.query_pairs().any(|(key, _value)| key == "fixture")
    {
        return Ok(None);
    }
    url.query_pairs_mut().append_pair("fixture", "true");
    Ok(Some(url.into()))
}

fn espn_updates(
    source: &Source,
    body: &[u8],
    now: Timestamp,
    options: &SportsOptions,
) -> Result<Vec<SportsUpdate>> {
    let schedule: EspnSchedule =
        serde_json::from_slice(body).context("parse ESPN schedule JSON")?;
    let competition = competition_name(schedule.season.as_ref(), source);
    let updates = schedule
        .events
        .iter()
        .filter_map(|event| espn_event_update(source, event, competition.as_str(), now, options))
        .collect();
    Ok(updates)
}

fn espn_event_update(
    source: &Source,
    event: &EspnEvent,
    competition: &str,
    now: Timestamp,
    options: &SportsOptions,
) -> Option<SportsUpdate> {
    let kickoff = parse_kickoff(&event.date)?;
    let status = update_status(kickoff, event_completed(event), now, options)?;
    let url = event_url(source, event)?;
    let title = event_title(event, status);
    Some(SportsUpdate {
        fixture_identity: fixture_identity("espn", event.id.as_str(), &url),
        source_key: source.key.clone(),
        source_label: source.label.clone(),
        status: status.to_owned(),
        title: if title.trim().is_empty() {
            source.label.clone()
        } else {
            title
        },
        competition: competition.to_owned(),
        url,
        starts_at: kickoff,
        images: espn_event_images(event),
    })
}

fn event_completed(event: &EspnEvent) -> bool {
    event.status.kind.completed
        || event
            .competitions
            .first()
            .is_some_and(|competition| competition.status.kind.completed)
}

fn event_title(event: &EspnEvent, status: &str) -> String {
    let Some((away, home)) = event_sides(event) else {
        return event.name.clone();
    };
    let away_name = away.team.display_name.trim();
    let home_name = home.team.display_name.trim();
    if away_name.is_empty() || home_name.is_empty() {
        return event.name.clone();
    }
    if status != SPORTS_STATUS_FINAL {
        return format!("{away_name} vs {home_name}");
    }
    if let Some((away_score, home_score)) = score_text(&away.score).zip(score_text(&home.score)) {
        return format!("{away_name} {away_score} - {home_score} {home_name}");
    }
    match (away.winner, home.winner) {
        (true, false) => format!("{away_name} defeated {home_name}"),
        (false, true) => format!("{home_name} defeated {away_name}"),
        _ => format!("{away_name} vs {home_name}"),
    }
}

fn score_text(score: &serde_json::Value) -> Option<String> {
    let score = score
        .as_object()
        .and_then(|value| value.get("displayValue").or_else(|| value.get("value")))
        .unwrap_or(score);
    match score {
        serde_json::Value::String(value) if !value.trim().is_empty() => Some(value.clone()),
        serde_json::Value::Number(value) => Some(value.to_string()),
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::String(_)
        | serde_json::Value::Array(_)
        | serde_json::Value::Object(_) => None,
    }
}

fn event_sides(event: &EspnEvent) -> Option<(&EspnCompetitor, &EspnCompetitor)> {
    let competition = event.competitions.first()?;
    let home = competition
        .competitors
        .iter()
        .find(|side| side.home_away == "home")?;
    let away = competition
        .competitors
        .iter()
        .find(|side| side.home_away == "away")?;
    Some((away, home))
}

fn espn_event_images(event: &EspnEvent) -> Vec<SportsImage> {
    event_sides(event)
        .into_iter()
        .flat_map(<[&EspnCompetitor; 2]>::from)
        .filter_map(|competitor| {
            espn_logo_image(&competitor.team.logos, &competitor.team.display_name)
        })
        .collect()
}

fn espn_league_images(leagues: &[EspnLeague], source: &Source) -> Vec<SportsImage> {
    leagues
        .first()
        .and_then(|league| espn_logo_image(&league.logos, &source.label))
        .into_iter()
        .collect()
}

fn espn_logo_image(logos: &[EspnLogo], alt: &str) -> Option<SportsImage> {
    let logo = logos
        .iter()
        .find(|logo| logo.rel.iter().any(|rel| rel == "default"))
        .or_else(|| logos.first())?;
    Some(SportsImage {
        url: provider_image_url(&logo.href)?,
        alt: alt.trim().to_owned(),
    })
}

fn espn_athlete_image(competitor: &EspnCompetitor) -> Option<SportsImage> {
    let id = competitor.id.trim();
    if id.is_empty() || !id.chars().all(|character| character.is_ascii_digit()) {
        return None;
    }
    Some(SportsImage {
        url: format!("https://a.espncdn.com/i/headshots/mma/players/full/{id}.png"),
        alt: athlete_name(competitor).to_owned(),
    })
}

fn event_url(source: &Source, event: &EspnEvent) -> Option<String> {
    if let Some(url) = espn_game_url(source, &event.id) {
        return Some(url);
    }
    for wanted in ["summary", "canonical", "web", "mobile"] {
        if let Some(url) = event.links.iter().find_map(|link| {
            link.rel
                .iter()
                .any(|rel| rel == wanted)
                .then(|| provider_http_url(&link.href))
                .flatten()
        }) {
            return Some(url);
        }
    }
    event
        .reference
        .as_deref()
        .and_then(provider_http_url)
        .or_else(|| provider_http_url(&source.url))
}

fn espn_game_url(source: &Source, id: &str) -> Option<String> {
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let url = Url::parse(&source.url).ok()?;
    if url.host_str() != Some("site.api.espn.com") {
        return None;
    }
    let path = url.path();
    let sport = if path.contains("/sports/soccer/") {
        "soccer/match"
    } else if path.contains("/sports/basketball/nba/") {
        "nba/game"
    } else if path.contains("/sports/football/nfl/") {
        "nfl/game"
    } else if path.contains("/sports/football/college-football/") {
        "college-football/game"
    } else {
        return None;
    };
    Some(format!("https://www.espn.com/{sport}/_/gameId/{id}"))
}

fn competition_name(season: Option<&EspnSeason>, source: &Source) -> String {
    season
        .map(|season| season.display_name.clone())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| source.label.clone())
}

fn espn_scoreboard_updates_from_body(
    source: &Source,
    body: &[u8],
    now: Timestamp,
    options: &SportsOptions,
) -> Result<Vec<SportsUpdate>> {
    let schedule: EspnSchedule =
        serde_json::from_slice(body).context("parse ESPN scoreboard JSON")?;
    let league_images = espn_league_images(&schedule.leagues, source);
    let mut updates = Vec::new();
    for event in &schedule.events {
        let Some(url) = espn_fightcenter_url(event) else {
            continue;
        };
        let event_update =
            espn_scoreboard_event_update(source, event, &url, &league_images, now, options);
        if event_update
            .as_ref()
            .is_some_and(|update| update.status == SPORTS_STATUS_UPCOMING)
        {
            updates.extend(event_update);
            continue;
        }
        let usable_bouts = event
            .competitions
            .iter()
            .filter_map(espn_scoreboard_bout)
            .collect::<Vec<_>>();
        if usable_bouts.is_empty() {
            updates.extend(event_update);
            continue;
        }
        for (competition, competitors) in usable_bouts {
            if let Some(update) =
                espn_bout_update(source, event, competition, &competitors, &url, now, options)
            {
                updates.push(update);
            }
        }
    }
    Ok(updates)
}

fn espn_scoreboard_bout(
    competition: &EspnCompetition,
) -> Option<(&EspnCompetition, Vec<&EspnCompetitor>)> {
    if competition.id.trim().is_empty()
        || competition.competitors.len() != 2
        || competition
            .competitors
            .iter()
            .any(|competitor| competitor.kind != "athlete" || athlete_name(competitor).is_empty())
    {
        return None;
    }
    let mut competitors = competition.competitors.iter().collect::<Vec<_>>();
    competitors.sort_by_key(|competitor| competitor.order.unwrap_or(i64::MAX));
    Some((competition, competitors))
}

fn espn_bout_update(
    source: &Source,
    event: &EspnEvent,
    competition: &EspnCompetition,
    competitors: &[&EspnCompetitor],
    url: &str,
    now: Timestamp,
    options: &SportsOptions,
) -> Option<SportsUpdate> {
    let kickoff = parse_kickoff(if competition.date.trim().is_empty() {
        &event.date
    } else {
        &competition.date
    })?;
    let completed = competition.status.kind.completed || event.status.kind.completed;
    let status = update_status(kickoff, completed, now, options)?;
    let first = *competitors.first()?;
    let second = *competitors.get(1)?;
    Some(SportsUpdate {
        fixture_identity: fixture_identity("espn_scoreboard", &competition.id, url),
        source_key: source.key.clone(),
        source_label: source.label.clone(),
        status: status.to_owned(),
        title: espn_bout_title(first, second, status),
        competition: espn_bout_competition(event, competition, status),
        url: url.to_owned(),
        starts_at: kickoff,
        images: competitors
            .iter()
            .filter_map(|competitor| espn_athlete_image(competitor))
            .collect(),
    })
}

fn espn_scoreboard_event_update(
    source: &Source,
    event: &EspnEvent,
    url: &str,
    images: &[SportsImage],
    now: Timestamp,
    options: &SportsOptions,
) -> Option<SportsUpdate> {
    let kickoff = parse_kickoff(&event.date)?;
    let status = update_status(kickoff, event_completed(event), now, options)?;
    let title = if event.name.trim().is_empty() {
        source.label.clone()
    } else {
        event.name.trim().to_owned()
    };
    Some(SportsUpdate {
        fixture_identity: fixture_identity("espn_scoreboard", &event.id, url),
        source_key: source.key.clone(),
        source_label: source.label.clone(),
        status: status.to_owned(),
        title,
        competition: format!("{} · Event start", source.label),
        url: url.to_owned(),
        starts_at: kickoff,
        images: images.to_vec(),
    })
}

fn athlete_name(competitor: &EspnCompetitor) -> &str {
    if competitor.athlete.display_name.trim().is_empty() {
        competitor.athlete.full_name.trim()
    } else {
        competitor.athlete.display_name.trim()
    }
}

fn athlete_record(competitor: &EspnCompetitor) -> Option<&str> {
    competitor
        .records
        .iter()
        .find(|record| {
            (record.kind == "total" || record.name == "overall")
                && !record.summary.trim().is_empty()
        })
        .or_else(|| {
            competitor
                .records
                .iter()
                .find(|record| !record.summary.trim().is_empty())
        })
        .map(|record| record.summary.trim())
}

fn athlete_with_record(competitor: &EspnCompetitor) -> String {
    let name = athlete_name(competitor);
    athlete_record(competitor)
        .map_or_else(|| name.to_owned(), |record| format!("{name} ({record})"))
}

fn espn_bout_title(first: &EspnCompetitor, second: &EspnCompetitor, status: &str) -> String {
    if status == SPORTS_STATUS_FINAL && first.winner != second.winner {
        let (winner, loser) = if first.winner {
            (first, second)
        } else {
            (second, first)
        };
        return format!(
            "{} defeated {}",
            athlete_with_record(winner),
            athlete_with_record(loser)
        );
    }
    format!(
        "{} vs {}",
        athlete_with_record(first),
        athlete_with_record(second)
    )
}

fn espn_bout_competition(event: &EspnEvent, competition: &EspnCompetition, status: &str) -> String {
    let mut parts = [event.name.trim(), competition.kind.abbreviation.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if status == SPORTS_STATUS_FINAL {
        match (
            competition.status.period,
            competition.status.display_clock.trim(),
        ) {
            (period, clock) if period > 0 && !clock.is_empty() => {
                parts.push(format!("round {period} at {clock}"));
            }
            (period, _) if period > 0 => parts.push(format!("round {period}")),
            (_, clock) if !clock.is_empty() => parts.push(format!("ended at {clock}")),
            _ => {}
        }
    }
    parts.join(", ")
}

fn espn_fightcenter_url(event: &EspnEvent) -> Option<String> {
    event
        .links
        .iter()
        .find(|link| {
            ["event", "summary", "desktop"]
                .iter()
                .any(|wanted| link.rel.iter().any(|rel| rel == wanted))
                && is_espn_fightcenter_url(&link.href)
        })
        .map(|link| link.href.clone())
}

fn is_espn_fightcenter_url(value: &str) -> bool {
    Url::parse(value).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.host_str() == Some("www.espn.com")
            && url.username().is_empty()
            && url.password().is_none()
            && url.path().contains("/mma/fightcenter/")
    })
}

fn espn_range_endpoint(endpoint: &str, now: Timestamp, options: &SportsOptions) -> Result<String> {
    let start = now
        .checked_sub(options.post_game_window)
        .unwrap_or(now)
        .strftime("%Y%m%d");
    let horizon = now
        .checked_add(options.pre_game_window)
        .unwrap_or(now)
        .strftime("%Y%m%d");
    let mut endpoint = Url::parse(endpoint).context("parse ESPN scoreboard endpoint")?;
    let query = endpoint
        .query_pairs()
        .filter(|(key, _value)| key != "dates")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    endpoint
        .query_pairs_mut()
        .clear()
        .extend_pairs(query)
        .append_pair("dates", &format!("{start}-{horizon}"));
    Ok(endpoint.into())
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::panic_in_result_fn,
        reason = "behavior tests return Result for fixture decoding while assertions report contract failures"
    )]

    use anyhow::{Context, Result};

    use super::{
        espn_fixture_endpoint, espn_game_url, espn_range_endpoint,
        espn_scoreboard_updates_from_body, espn_updates,
    };
    use crate::domain::{SCHEDULE_FORMAT_ESPN, SCHEDULE_FORMAT_ESPN_SCOREBOARD, Source};
    use crate::engine::schedule::tests::{now, options, schedule_source};
    use crate::engine::schedule::{SPORTS_STATUS_FINAL, SPORTS_STATUS_UPCOMING};

    #[test]
    fn soccer_schedules_fetch_fixtures_and_link_to_games() -> Result<()> {
        let endpoint = "https://site.api.espn.com/apis/site/v2/sports/soccer/eng.1/teams/382/schedule?season=2026";
        assert_eq!(
            espn_fixture_endpoint(endpoint)?,
            Some(format!("{endpoint}&fixture=true"))
        );
        assert_eq!(
            espn_fixture_endpoint(&format!("{endpoint}&fixture=true"))?,
            None
        );
        assert_eq!(
            espn_fixture_endpoint(
                "https://fixture.example/sports/basketball/nba/teams/1/schedule"
            )?,
            None
        );
        let source = Source {
            url: endpoint.to_owned(),
            ..schedule_source(SCHEDULE_FORMAT_ESPN)
        };
        assert_eq!(
            espn_game_url(&source, "123"),
            Some("https://www.espn.com/soccer/match/_/gameId/123".to_owned())
        );
        assert_eq!(espn_game_url(&source, "not-a-provider-id"), None);
        Ok(())
    }

    #[test]
    fn espn_schedule_emits_upcoming_fixture_and_recent_result() -> Result<()> {
        let body = br#"{"events":[
            {"id":"401","date":"2026-08-30T12:00Z","name":"Team Beta at Team Alpha",
             "competitions":[{"competitors":[
                {"homeAway":"home","team":{"displayName":"Team Alpha","logos":[{"href":"https://a.espncdn.com/alpha.png","rel":["default"]}]}},
                {"homeAway":"away","team":{"displayName":"Team Beta","logos":[{"href":"http://a.espncdn.com/beta.png","rel":["default"]}]}}]}],
             "links":[{"href":"https://fixture.example/events/401","rel":["web"]}]},
            {"id":"400","date":"2026-08-22T12:00Z","name":"Team Gamma at Team Alpha",
             "status":{"type":{"completed":true}},
             "competitions":[{"competitors":[
                {"homeAway":"home","score":"3","winner":true,"team":{"displayName":"Team Alpha"}},
                {"homeAway":"away","score":"1","winner":false,"team":{"displayName":"Team Gamma"}}]}]},
            {"id":"402","date":"2026-09-20T20:00Z","name":"Far fixture"},
            {"id":"invalid","date":"not-a-date","name":"Invalid kickoff"},
            {"id":"399","date":"2026-08-20T20:00Z","name":"Old result",
             "status":{"type":{"completed":true}}}
        ],"season":{"displayName":"Example League"}}"#;
        let updates = espn_updates(
            &schedule_source(SCHEDULE_FORMAT_ESPN),
            body,
            now()?,
            &options(),
        )?;
        assert_eq!(updates.len(), 2, "sports windows selected the wrong events");
        let upcoming = updates
            .iter()
            .find(|update| update.status == SPORTS_STATUS_UPCOMING)
            .context("missing upcoming fixture")?;
        assert_eq!(upcoming.title, "Team Beta vs Team Alpha");
        assert_eq!(upcoming.competition, "Example League");
        assert_eq!(upcoming.fixture_identity, "espn:id:401");
        assert_eq!(
            upcoming
                .images
                .iter()
                .map(|image| image.url.as_str())
                .collect::<Vec<_>>(),
            [
                "https://a.espncdn.com/beta.png",
                "https://a.espncdn.com/alpha.png"
            ]
        );
        let result = updates
            .iter()
            .find(|update| update.status == SPORTS_STATUS_FINAL)
            .context("missing recent result")?;
        assert_eq!(result.title, "Team Gamma 1 - 3 Team Alpha");
        Ok(())
    }

    #[test]
    fn espn_reference_scores_and_teams_fall_back_to_event_name() -> Result<()> {
        let body = br#"{"events":[
            {"id":"core-1","date":"2026-08-23T12:00Z","name":"Fighter A vs Fighter B",
             "status":{"type":{"completed":true}},
             "competitions":[{"competitors":[
                {"homeAway":"home","score":{"$ref":"https://fixture.example/score/home"},"team":{"$ref":"https://fixture.example/team/a"}},
                {"homeAway":"away","score":{"$ref":"https://fixture.example/score/away"},"team":{"$ref":"https://fixture.example/team/b"}}]}]}
        ]}"#;
        let updates = espn_updates(
            &schedule_source(SCHEDULE_FORMAT_ESPN),
            body,
            now()?,
            &options(),
        )?;
        assert_eq!(
            updates.first().map(|update| update.title.as_str()),
            Some("Fighter A vs Fighter B")
        );
        Ok(())
    }

    #[test]
    fn espn_scoreboard_uses_fightcenter_link_and_bout_result() -> Result<()> {
        let body = br#"{"events":[{
            "id":"event-1","date":"2026-08-23T12:00Z","name":"UFC Example",
            "$ref":"https://site.api.espn.com/apis/sports/event-1",
            "links":[
                {"href":"https://site.api.espn.com/apis/sports/event-1","rel":["event"]},
                {"href":"https://www.espn.com/mma/fightcenter/_/id/event-1/league/ufc","rel":["summary"]}
            ],
            "status":{"type":{"completed":true}},
            "competitions":[{
                "id":"bout-42","date":"2026-08-23T12:00Z","type":{"abbreviation":"Welterweight"},
                "status":{"period":2,"displayClock":"3:14","type":{"completed":true}},
                "competitors":[
                    {"id":"202","type":"athlete","order":2,"winner":false,"athlete":{"displayName":"Fighter B"},"records":[{"type":"total","summary":"9-3-0"}]},
                    {"id":"101","type":"athlete","order":1,"winner":true,"athlete":{"displayName":"Fighter A"},"records":[{"type":"total","summary":"12-1-0"}]}
                ]
            }]
        }]}"#;
        let updates = espn_scoreboard_updates_from_body(
            &schedule_source(SCHEDULE_FORMAT_ESPN_SCOREBOARD),
            body,
            now()?,
            &options(),
        )?;
        let update = updates.first().context("missing UFC bout result")?;
        assert_eq!(update.fixture_identity, "espn_scoreboard:id:bout-42");
        assert_eq!(
            update.title,
            "Fighter A (12-1-0) defeated Fighter B (9-3-0)"
        );
        assert_eq!(
            update.competition,
            "UFC Example, Welterweight, round 2 at 3:14"
        );
        assert_eq!(
            update.url,
            "https://www.espn.com/mma/fightcenter/_/id/event-1/league/ufc"
        );
        assert_eq!(
            update
                .images
                .iter()
                .map(|image| image.url.as_str())
                .collect::<Vec<_>>(),
            [
                "https://a.espncdn.com/i/headshots/mma/players/full/101.png",
                "https://a.espncdn.com/i/headshots/mma/players/full/202.png"
            ]
        );
        Ok(())
    }

    #[test]
    fn espn_scoreboard_collapses_upcoming_bouts_into_one_card() -> Result<()> {
        let body = br#"{"events":[{
            "id":"event-2","date":"2026-08-30T12:00Z","name":"UFC Example",
            "links":[{"href":"https://www.espn.com/mma/fightcenter/_/id/event-2/league/ufc","rel":["event"]}],
            "competitions":[
                {"id":"bout-1","competitors":[{"type":"athlete","athlete":{"displayName":"Alpha"}},{"type":"athlete","athlete":{"displayName":"Beta"}}]},
                {"id":"bout-2","competitors":[{"type":"athlete","athlete":{"displayName":"Gamma"}},{"type":"athlete","athlete":{"displayName":"Delta"}}]}
            ]
        }],"leagues":[{"logos":[{"href":"https://a.espncdn.com/ufc.png","rel":["default"]}]}]}"#;
        let updates = espn_scoreboard_updates_from_body(
            &schedule_source(SCHEDULE_FORMAT_ESPN_SCOREBOARD),
            body,
            now()?,
            &options(),
        )?;
        assert_eq!(updates.len(), 1);
        assert_eq!(
            updates.first().map(|update| update.title.as_str()),
            Some("UFC Example")
        );
        assert_eq!(
            updates.first().map(|update| update.competition.as_str()),
            Some("Team Alpha · Event start")
        );
        assert_eq!(
            updates
                .first()
                .and_then(|update| update.images.first())
                .map(|image| image.url.as_str()),
            Some("https://a.espncdn.com/ufc.png")
        );
        Ok(())
    }

    #[test]
    fn espn_scoreboard_sets_the_configured_date_window() -> Result<()> {
        for (endpoint, expected) in [
            (
                "https://site.api.espn.com/apis/site/v2/sports/mma/ufc/scoreboard?limit=50",
                "https://site.api.espn.com/apis/site/v2/sports/mma/ufc/scoreboard?limit=50&dates=20260821-20260831",
            ),
            (
                "https://site.api.espn.com/apis/site/v2/sports/mma/ufc/scoreboard?limit=50#card",
                "https://site.api.espn.com/apis/site/v2/sports/mma/ufc/scoreboard?limit=50&dates=20260821-20260831#card",
            ),
            (
                "https://site.api.espn.com/apis/site/v2/sports/mma/ufc/scoreboard?dates=20260801-20260802&limit=50&dates=20260803-20260804#card",
                "https://site.api.espn.com/apis/site/v2/sports/mma/ufc/scoreboard?limit=50&dates=20260821-20260831#card",
            ),
        ] {
            assert_eq!(espn_range_endpoint(endpoint, now()?, &options())?, expected);
        }
        Ok(())
    }
}
