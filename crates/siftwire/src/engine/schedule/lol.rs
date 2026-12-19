use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use serde::Deserialize;
use url::Url;

use crate::contract::{SportsImage, SportsUpdate};
use crate::domain::{SCHEDULE_FILTER_STANDINGS_TOP_TWO, Source};
use crate::engine::http::HttpClient;

use super::{
    SPORTS_STATUS_FINAL, SportsOptions, fetch_urls, fixture_identity, parse_kickoff,
    provider_image_url, update_status,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RiotScheduleResponse {
    #[serde(default)]
    data: Option<RiotScheduleData>,
}

#[derive(Deserialize)]
struct RiotScheduleData {
    #[serde(default)]
    schedule: Option<RiotSchedule>,
}

#[derive(Deserialize)]
struct RiotSchedule {
    events: Vec<RiotEvent>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RiotEvent {
    #[serde(default)]
    start_time: String,
    #[serde(default)]
    state: String,
    league: Option<RiotLeague>,
    #[serde(rename = "match")]
    match_up: Option<RiotMatch>,
}

#[derive(Deserialize)]
struct RiotLeague {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct RiotMatch {
    #[serde(default)]
    id: String,
    #[serde(default)]
    teams: Vec<RiotTeam>,
}

#[derive(Clone, Deserialize)]
struct RiotTeam {
    #[serde(default, deserialize_with = "crate::serde_util::null_default")]
    name: String,
    #[serde(default, deserialize_with = "crate::serde_util::null_default")]
    code: String,
    #[serde(default, deserialize_with = "crate::serde_util::null_default")]
    image: String,
    #[serde(default, deserialize_with = "crate::serde_util::null_default")]
    record: RiotRecord,
    result: Option<RiotResult>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RiotResult {
    #[serde(deserialize_with = "crate::serde_util::null_default")]
    outcome: String,
    game_wins: Option<i64>,
}

#[derive(Clone, Default, Deserialize)]
struct RiotRecord {
    #[serde(default)]
    wins: i64,
    #[serde(default)]
    losses: i64,
}

#[derive(Deserialize)]
struct RiotTournamentsResponse {
    data: RiotTournamentsData,
}

#[derive(Deserialize)]
struct RiotTournamentsData {
    leagues: Vec<RiotTournamentLeague>,
}

#[derive(Deserialize)]
struct RiotTournamentLeague {
    tournaments: Vec<RiotTournament>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RiotTournament {
    id: String,
    start_date: String,
    end_date: String,
}

#[derive(Deserialize)]
struct RiotStandingsResponse {
    data: RiotStandingsData,
}

#[derive(Deserialize)]
struct RiotStandingsData {
    standings: Vec<RiotStanding>,
}

#[derive(Deserialize)]
struct RiotStanding {
    stages: Vec<RiotStage>,
}

#[derive(Deserialize)]
struct RiotStage {
    sections: Vec<RiotSection>,
}

#[derive(Deserialize)]
struct RiotSection {
    #[serde(default)]
    rankings: Vec<RiotRanking>,
}

#[derive(Deserialize)]
struct RiotRanking {
    ordinal: i64,
    teams: Vec<RiotRankedTeam>,
}

#[derive(Clone, Deserialize)]
struct RiotRankedTeam {
    #[serde(default, deserialize_with = "crate::serde_util::null_default")]
    code: String,
    #[serde(default, deserialize_with = "crate::serde_util::null_default")]
    name: String,
}

#[derive(Default)]
struct RiotTeamSelection {
    codes: BTreeSet<String>,
    names: BTreeSet<String>,
}

pub(super) fn fetch_updates(
    client: &HttpClient,
    source: &Source,
    now: Timestamp,
    options: &SportsOptions,
) -> Result<Vec<SportsUpdate>> {
    let headers = [("x-api-key", source.api_key.as_str())];
    let body = client.get_with_headers(&source.url, &headers)?;
    let response = parse_riot_schedule(&body)?;
    let events = riot_schedule_events(&response)?;
    let eligible = events
        .iter()
        .filter(|event| riot_event_update(source, event, now, options).is_some())
        .collect::<Vec<_>>();
    if eligible.is_empty() {
        return Ok(Vec::new());
    }
    if source.schedule_filter != SCHEDULE_FILTER_STANDINGS_TOP_TWO {
        return Ok(riot_updates_for_events(source, events, now, options));
    }

    let tournaments_url =
        riot_gateway_endpoint(&source.url, "getTournamentsForLeague", "leagueId", None)?;
    let tournament_body = client.get_with_headers(&tournaments_url, &headers)?;
    let tournament_response: RiotTournamentsResponse =
        serde_json::from_slice(&tournament_body).context("parse Riot tournaments JSON")?;
    let tournament_ids = riot_overlapping_tournaments(&tournament_response, now, options);
    if tournament_ids.is_empty() {
        return Ok(Vec::new());
    }

    let standings_urls = tournament_ids
        .iter()
        .map(|tournament_id| {
            riot_gateway_endpoint(
                &source.url,
                "getStandings",
                "tournamentId",
                Some(tournament_id),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let standings_bodies = fetch_urls(client, &standings_urls, &headers)?;
    let mut teams = Vec::new();
    let mut found_rankings = false;
    for standings_body in standings_bodies {
        let standings: RiotStandingsResponse =
            serde_json::from_slice(&standings_body).context("parse Riot standings JSON")?;
        if let Some(rankings) = riot_first_rankings(&standings) {
            found_rankings = true;
            teams.extend(riot_top_two_rankings(rankings));
        }
    }
    let selection = if found_rankings {
        riot_team_selection(teams)
    } else {
        riot_schedule_record_selection(events)
    };
    if selection.codes.is_empty() && selection.names.is_empty() {
        return Ok(Vec::new());
    }
    Ok(eligible
        .into_iter()
        .filter(|event| riot_event_matches_selection(event, &selection))
        .filter_map(|event| riot_event_update(source, event, now, options))
        .collect())
}

#[cfg(test)]
fn riot_updates(
    source: &Source,
    body: &[u8],
    now: Timestamp,
    options: &SportsOptions,
) -> Result<Vec<SportsUpdate>> {
    let response = parse_riot_schedule(body)?;
    Ok(riot_updates_for_events(
        source,
        riot_schedule_events(&response)?,
        now,
        options,
    ))
}

fn parse_riot_schedule(body: &[u8]) -> Result<RiotScheduleResponse> {
    serde_json::from_slice(body).context("parse Riot schedule JSON")
}

fn riot_schedule_events(response: &RiotScheduleResponse) -> Result<&[RiotEvent]> {
    response
        .data
        .as_ref()
        .and_then(|data| data.schedule.as_ref())
        .map(|schedule| schedule.events.as_slice())
        .context("Riot schedule JSON has no schedule events")
}

fn riot_updates_for_events(
    source: &Source,
    events: &[RiotEvent],
    now: Timestamp,
    options: &SportsOptions,
) -> Vec<SportsUpdate> {
    events
        .iter()
        .filter_map(|event| riot_event_update(source, event, now, options))
        .collect()
}

fn riot_gateway_endpoint(
    configured: &str,
    action: &str,
    parameter_name: &str,
    parameter_value: Option<&str>,
) -> Result<String> {
    let mut url = Url::parse(configured).context("parse Riot schedule URL")?;
    let query = url
        .query_pairs()
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    let league_ids = query
        .iter()
        .filter(|(name, _value)| name == "leagueId")
        .map(|(_name, value)| value.trim())
        .collect::<Vec<_>>();
    let [league_id] = league_ids.as_slice() else {
        bail!("Riot schedule URL must contain exactly one leagueId");
    };
    if league_id.is_empty() || league_id.contains(',') {
        bail!("Riot schedule URL must contain exactly one leagueId");
    }
    let marker = "/persisted/gw/";
    let Some((prefix, _configured_action)) = url.path().split_once(marker) else {
        bail!("Riot schedule URL must use a persisted gateway endpoint");
    };
    let path = format!("{prefix}{marker}{action}");
    url.set_path(&path);
    url.set_fragment(None);
    url.set_query(None);
    {
        let mut pairs = url.query_pairs_mut();
        if let Some(language) = query
            .iter()
            .find(|(name, value)| name == "hl" && !value.trim().is_empty())
            .map(|(_name, value)| value.as_str())
        {
            pairs.append_pair("hl", language);
        }
        pairs.append_pair(parameter_name, parameter_value.unwrap_or(league_id));
    }
    Ok(url.into())
}

fn riot_overlapping_tournaments(
    response: &RiotTournamentsResponse,
    now: Timestamp,
    options: &SportsOptions,
) -> Vec<String> {
    let window_start = now
        .checked_sub(options.post_game_window)
        .unwrap_or(now)
        .to_zoned_datetime(TimeZone::UTC)
        .date();
    let window_end = now
        .checked_add(options.pre_game_window)
        .unwrap_or(now)
        .to_zoned_datetime(TimeZone::UTC)
        .date();
    response
        .data
        .leagues
        .iter()
        .flat_map(|league| &league.tournaments)
        .filter(|tournament| {
            tournament_overlaps(tournament, window_start, window_end)
                && !tournament.id.trim().is_empty()
        })
        .map(|tournament| tournament.id.clone())
        .collect()
}

fn tournament_overlaps(tournament: &RiotTournament, window_start: Date, window_end: Date) -> bool {
    Date::strptime("%Y-%m-%d", &tournament.start_date)
        .ok()
        .zip(Date::strptime("%Y-%m-%d", &tournament.end_date).ok())
        .is_some_and(|(start, end)| start <= window_end && end >= window_start)
}

fn riot_first_rankings(response: &RiotStandingsResponse) -> Option<&[RiotRanking]> {
    response
        .data
        .standings
        .iter()
        .flat_map(|standing| &standing.stages)
        .flat_map(|stage| &stage.sections)
        .find(|section| !section.rankings.is_empty())
        .map(|section| section.rankings.as_slice())
}

fn riot_top_two_rankings(rankings: &[RiotRanking]) -> Vec<RiotRankedTeam> {
    let mut rankings = rankings.iter().collect::<Vec<_>>();
    rankings.sort_by_key(|ranking| ranking.ordinal);
    let mut identities = BTreeSet::new();
    let mut teams = Vec::new();
    let mut boundary = None;
    for ranking in rankings {
        if boundary.is_some_and(|boundary| boundary != ranking.ordinal) {
            break;
        }
        for team in &ranking.teams {
            let code = normalized_team(&team.code);
            let name = normalized_team(&team.name);
            let identity = if code.is_empty() { &name } else { &code };
            if !identity.is_empty() && identities.insert(identity.clone()) {
                teams.push(team.clone());
            }
        }
        if identities.len() >= 2 {
            boundary = Some(ranking.ordinal);
        }
    }
    teams
}

fn riot_team_selection(teams: Vec<RiotRankedTeam>) -> RiotTeamSelection {
    let mut selection = RiotTeamSelection::default();
    for team in teams {
        let code = normalized_team(&team.code);
        let name = normalized_team(&team.name);
        if !code.is_empty() {
            selection.codes.insert(code);
        }
        if !name.is_empty() {
            selection.names.insert(name);
        }
    }
    selection
}

fn riot_schedule_record_selection(events: &[RiotEvent]) -> RiotTeamSelection {
    let mut latest = BTreeMap::<String, (Timestamp, RiotTeam)>::new();
    for event in events {
        let Some(kickoff) = parse_kickoff(&event.start_time) else {
            continue;
        };
        let Some(match_up) = &event.match_up else {
            continue;
        };
        for team in &match_up.teams {
            let code = normalized_team(&team.code);
            let name = normalized_team(&team.name);
            if (code.is_empty() && name.is_empty())
                || code == "tbd"
                || name == "tbd"
                || (team.record.wins == 0 && team.record.losses == 0)
            {
                continue;
            }
            let identity = if code.is_empty() { name } else { code };
            if latest
                .get(&identity)
                .is_none_or(|(seen_at, _team)| kickoff > *seen_at)
            {
                latest.insert(identity, (kickoff, team.clone()));
            }
        }
    }
    let mut teams = latest
        .into_values()
        .map(|(_kickoff, team)| team)
        .collect::<Vec<_>>();
    teams.sort_by_key(|team| (Reverse(team.record.wins), team.record.losses));
    let mut ranked = Vec::new();
    let mut boundary = None;
    for team in teams {
        let record = (team.record.wins, team.record.losses);
        if ranked.len() >= 2 && boundary.is_some_and(|boundary| boundary != record) {
            break;
        }
        ranked.push(RiotRankedTeam {
            code: team.code,
            name: team.name,
        });
        boundary = Some(record);
    }
    riot_team_selection(ranked)
}

fn riot_event_matches_selection(event: &RiotEvent, selection: &RiotTeamSelection) -> bool {
    event.match_up.as_ref().is_some_and(|match_up| {
        match_up.teams.len() == 2
            && match_up.teams.iter().all(|team| {
                let name = normalized_team(&team.name);
                !name.is_empty() && name != "tbd"
            })
            && match_up.teams.iter().any(|team| {
                let code = normalized_team(&team.code);
                if !code.is_empty() && selection.codes.contains(&code) {
                    return true;
                }
                selection.names.contains(&normalized_team(&team.name))
            })
    })
}

fn normalized_team(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn riot_event_update(
    source: &Source,
    event: &RiotEvent,
    now: Timestamp,
    options: &SportsOptions,
) -> Option<SportsUpdate> {
    let kickoff = parse_kickoff(&event.start_time)?;
    let status = update_status(
        kickoff,
        event.state.eq_ignore_ascii_case("completed"),
        now,
        options,
    )?;
    let match_up = event.match_up.as_ref()?;
    let mut teams = match_up.teams.iter().filter(|team| {
        let name = normalized_team(&team.name);
        !name.is_empty() && name != "tbd"
    });
    let (first, second) = (teams.next()?, teams.next()?);
    let title = riot_title(first, second, status);
    let competition = event
        .league
        .as_ref()
        .map(|league| league.name.clone())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| source.label.clone());
    // Riot's API exposes no stable per-match page; the public schedule lists it.
    let url = "https://lolesports.com/schedule".to_owned();
    Some(SportsUpdate {
        fixture_identity: fixture_identity(
            "riot",
            match_up.id.as_str(),
            &format!("{url}#{}", match_up.id),
        ),
        source_key: source.key.clone(),
        source_label: source.label.clone(),
        status: status.to_owned(),
        title,
        competition,
        url,
        starts_at: kickoff,
        images: <[&RiotTeam; 2]>::from((first, second))
            .into_iter()
            .filter_map(riot_team_image)
            .collect(),
    })
}

fn riot_team_image(team: &RiotTeam) -> Option<SportsImage> {
    Some(SportsImage {
        url: provider_image_url(&team.image)?,
        alt: team.name.trim().to_owned(),
    })
}

fn riot_title(first: &RiotTeam, second: &RiotTeam, status: &str) -> String {
    if status == SPORTS_STATUS_FINAL {
        let scores = first
            .result
            .as_ref()
            .and_then(|result| result.game_wins)
            .zip(second.result.as_ref().and_then(|result| result.game_wins));
        if let Some((first_score, second_score)) = scores {
            return format!(
                "{} {first_score} - {second_score} {}",
                first.name, second.name
            );
        }
        let first_won = first
            .result
            .as_ref()
            .is_some_and(|result| result.outcome.eq_ignore_ascii_case("win"));
        let second_won = second
            .result
            .as_ref()
            .is_some_and(|result| result.outcome.eq_ignore_ascii_case("win"));
        if first_won != second_won {
            let (winner, loser) = if first_won {
                (&first.name, &second.name)
            } else {
                (&second.name, &first.name)
            };
            return format!("{winner} defeated {loser}");
        }
    }
    format!("{} vs {}", first.name, second.name)
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::panic_in_result_fn,
        reason = "behavior tests return Result for fixture decoding while assertions report contract failures"
    )]

    use anyhow::{Context, Result};

    use super::{
        RiotRankedTeam, RiotStandingsResponse, parse_riot_schedule, riot_event_matches_selection,
        riot_first_rankings, riot_schedule_events, riot_team_selection, riot_top_two_rankings,
        riot_updates,
    };
    use crate::domain::SCHEDULE_FORMAT_RIOT;
    use crate::engine::schedule::tests::{now, options, schedule_source};

    #[test]
    fn riot_rankings_include_the_full_second_place_tie() -> Result<()> {
        let response: RiotStandingsResponse = serde_json::from_str(
            r#"{"data":{"standings":[{"stages":[{"sections":[{"rankings":[
                {"ordinal":2,"teams":[{"code":"B","name":"Beta"}]},
                {"ordinal":1,"teams":[{"code":"A","name":"Alpha"}]},
                {"ordinal":2,"teams":[{"code":"C","name":"Gamma"}]}
            ]}]}]}]}}"#,
        )?;
        let rankings = riot_first_rankings(&response).context("missing rankings")?;
        let teams = riot_top_two_rankings(rankings);
        assert_eq!(
            teams
                .iter()
                .map(|team| team.code.as_str())
                .collect::<Vec<_>>(),
            ["A", "B", "C"]
        );
        Ok(())
    }

    #[test]
    fn riot_schedule_filter_matches_code_then_name() -> Result<()> {
        let body = br#"{"data":{"schedule":{"events":[
            {"startTime":"2026-08-25T10:00:00Z","match":{"id":"code","teams":[{"code":"TOP","name":"Renamed"},{"code":"X","name":"Other"}]}},
            {"startTime":"2026-08-26T10:00:00Z","match":{"id":"name","teams":[{"code":"NEW","name":"Second Team"},{"code":"Y","name":"Other"}]}},
            {"startTime":"2026-08-27T10:00:00Z","match":{"id":"other","teams":[{"code":"NO","name":"Nobody"},{"code":"Z","name":"Other"}]}},
            {"startTime":"2026-08-28T10:00:00Z","match":{"id":"placeholder","teams":[{"code":"TOP","name":"Renamed"},{"code":"TBD","name":"TBD"}]}}
        ]}}}"#;
        let response = parse_riot_schedule(body)?;
        let events = riot_schedule_events(&response)?;
        let selection = riot_team_selection(vec![
            RiotRankedTeam {
                code: " top ".to_owned(),
                name: "Alpha".to_owned(),
            },
            RiotRankedTeam {
                code: String::new(),
                name: " second   team ".to_owned(),
            },
        ]);
        let matching = events
            .iter()
            .filter(|event| riot_event_matches_selection(event, &selection))
            .filter_map(|event| event.match_up.as_ref().map(|match_up| match_up.id.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(matching, ["code", "name"]);
        Ok(())
    }

    #[test]
    fn riot_schedule_reports_completed_match_score() -> Result<()> {
        let body = br#"{"data":{"schedule":{"events":[
            {"startTime":"2026-08-23T10:00:00Z","state":"completed","league":{"name":"Example Esports"},
             "match":{"id":"match-1","teams":[
                {"name":"Blue","image":"http://static.lolesports.com/blue.png","result":{"outcome":"win","gameWins":3}},
                {"name":"Red","image":"https://static.lolesports.com/red.png","result":{"outcome":null,"gameWins":1}}]}}
        ]}}}"#;
        let updates = riot_updates(
            &schedule_source(SCHEDULE_FORMAT_RIOT),
            body,
            now()?,
            &options(),
        )?;
        let update = updates
            .iter()
            .find(|update| update.title == "Blue 3 - 1 Red")
            .context("missing Riot match result")?;
        assert_eq!(
            update
                .images
                .iter()
                .map(|image| image.url.as_str())
                .collect::<Vec<_>>(),
            [
                "https://static.lolesports.com/blue.png",
                "https://static.lolesports.com/red.png"
            ]
        );
        Ok(())
    }
}
