use std::collections::BTreeSet;
use std::fmt::Write as _;

use jiff::tz::TimeZone;

use crate::contract::SportsUpdate;

use super::{SPORTS_STATUS_FINAL, SPORTS_STATUS_UPCOMING};

#[must_use]
pub fn prepare_sports_updates(updates: Vec<SportsUpdate>) -> Vec<SportsUpdate> {
    let mut seen = BTreeSet::new();
    let mut updates = updates
        .into_iter()
        .filter(|update| seen.insert(update.fixture_identity.clone()))
        .collect::<Vec<_>>();
    updates.sort_by(|left, right| {
        u8::from(left.status != SPORTS_STATUS_UPCOMING)
            .cmp(&u8::from(right.status != SPORTS_STATUS_UPCOMING))
            .then_with(|| {
                if left.status == SPORTS_STATUS_FINAL {
                    right.starts_at.cmp(&left.starts_at)
                } else {
                    left.starts_at.cmp(&right.starts_at)
                }
            })
            .then_with(|| left.source_key.cmp(&right.source_key))
            .then_with(|| left.title.cmp(&right.title))
    });
    updates
}

#[must_use]
pub fn render_sports_section(updates: &[SportsUpdate], timezone: &TimeZone) -> String {
    if updates.is_empty() {
        return String::new();
    }
    let mut section = "## Sports".to_owned();
    append_sports_group(
        &mut section,
        "Upcoming fixtures",
        SPORTS_STATUS_UPCOMING,
        updates,
        timezone,
    );
    append_sports_group(
        &mut section,
        "Recent results",
        SPORTS_STATUS_FINAL,
        updates,
        timezone,
    );
    section
}

fn append_sports_group(
    section: &mut String,
    heading: &str,
    status: &str,
    updates: &[SportsUpdate],
    timezone: &TimeZone,
) {
    let mut matching = updates
        .iter()
        .filter(|update| update.status == status)
        .peekable();
    if matching.peek().is_none() {
        return;
    }
    let _heading_result = write!(section, "\n\n### {heading}");
    for update in matching {
        let local = update.starts_at.to_zoned_datetime(timezone.clone());
        let when = local.strftime("%a %b %-d, %-I:%M %p %Z");
        let competition = markdown_inline_text(&update.competition);
        let detail = if status == SPORTS_STATUS_FINAL {
            format!("{competition}, final {when}")
        } else {
            format!("{competition}, {when}")
        };
        if update.url.is_empty() {
            let _result = write!(
                section,
                "\n- {} - {detail}",
                markdown_inline_text(&update.title)
            );
        } else {
            let _result = write!(
                section,
                "\n- [{}](<{}>) - {detail}",
                markdown_inline_text(&update.title),
                markdown_link_destination(&update.url)
            );
        }
    }
}

fn markdown_inline_text(value: &str) -> String {
    value
        .replace(['\r', '\n'], " ")
        .replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]")
}

fn markdown_link_destination(value: &str) -> String {
    value
        .replace('\\', "%5C")
        .replace('<', "%3C")
        .replace('>', "%3E")
        .replace(' ', "%20")
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::panic_in_result_fn,
        reason = "behavior tests return Result for fixture decoding while assertions report contract failures"
    )]

    use anyhow::Result;

    use super::{prepare_sports_updates, render_sports_section};
    use crate::contract::SportsUpdate;
    use crate::domain::SCHEDULE_FORMAT_ESPN;
    use crate::engine::FetchOutput;
    use crate::engine::schedule::SPORTS_STATUS_UPCOMING;
    use crate::engine::schedule::tests::{now, schedule_source};

    #[test]
    fn sports_section_is_separate_deduplicated_and_timezone_aware() -> Result<()> {
        let upcoming = SportsUpdate {
            fixture_identity: "espn:id:401".to_owned(),
            source_key: "team_alpha".to_owned(),
            source_label: "Team Alpha".to_owned(),
            status: SPORTS_STATUS_UPCOMING.to_owned(),
            title: "Team ] Beta vs Team Alpha".to_owned(),
            competition: "Example [League".to_owned(),
            url: "https://fixture.example/events/401?next=>".to_owned(),
            starts_at: crate::timestamp::parse("2026-08-30T12:00:00+00:00")?,
            images: Vec::new(),
        };
        let source = schedule_source(SCHEDULE_FORMAT_ESPN);
        let processed = crate::engine::process_source(
            &source,
            Ok(FetchOutput {
                sports_updates: vec![upcoming.clone(), upcoming],
                ..FetchOutput::default()
            }),
            &crate::domain::OutletPolicyIndex::default(),
            None,
            now()?,
        );
        assert!(processed.collected.is_empty());
        assert!(processed.next_state.is_none());
        assert_eq!(processed.status.items, 2);
        assert_eq!(processed.status.new_items, Some(2));
        let updates = prepare_sports_updates(processed.sports_updates);
        let section = render_sports_section(&updates, &jiff::tz::db().get("America/New_York")?);
        assert_eq!(updates.len(), 1, "duplicate fixture survived");
        assert!(section.starts_with("## Sports\n\n### Upcoming fixtures"));
        assert!(section.contains("Sun Aug 30, 8:00 AM EDT"));
        assert!(section.contains(
            "- [Team \\] Beta vs Team Alpha](<https://fixture.example/events/401?next=%3E>) - Example \\[League"
        ));
        Ok(())
    }
}
