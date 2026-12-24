#![expect(
    clippy::panic_in_result_fn,
    reason = "behavior tests return Result for fixture decoding while assertions report contract failures"
)]

use jiff::Timestamp;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use anyhow::{Context, Result, bail};

use crate::contract::{CurrentNewsStatus, HealthDelta};
use crate::domain::{OutletPolicy, OutletPolicyIndex, Source};
use crate::storage::{FetchLog, SourceState, StoredSentItem};

use super::dedup::{ClassifiedItems, classify};
use super::feed::{is_deliverable_link, normalize_item, parse_feed};
use super::fetcher::process_feed_items;
use super::health::{add_recurring_failure_warnings, build_health_footnote};
use super::model::FetchedItem;
use super::policy::apply_outlet_policies;
use super::process::collect_items;
use super::selection::select_new_items;
use super::{CollectedItem, FetchOutput, process_source, suppress_recent_candidates};

fn classify_and_dedupe(items: Vec<CollectedItem>) -> ClassifiedItems {
    let mut classified = classify(items);
    classified.dedupe_candidates();
    classified
}

fn fetched(title: &str, url: &str, identity: &str) -> FetchedItem {
    FetchedItem {
        title: title.to_owned(),
        url: url.to_owned(),
        identity: identity.to_owned(),
        ..FetchedItem::default()
    }
}

fn source(key: &str) -> Source {
    Source {
        key: key.to_owned(),
        label: key.to_owned(),
        kind: "rss".to_owned(),
        section: "technology".to_owned(),
        threshold: "medium".to_owned(),
        enabled: true,
        ..Source::default()
    }
}

fn collected(source: &Source, title: &str, url: &str) -> Result<CollectedItem> {
    collect_items(source, &[fetched(title, url, url)])
        .into_iter()
        .next()
        .context("collected fixture item")
}

fn process_local(source: &Source, item: FetchedItem) -> Result<FetchedItem> {
    process_feed_items(source, vec![item])
        .into_iter()
        .next()
        .context("processed local item")
}

#[test]
fn rss_and_atom_parsing_preserve_identity_and_raw_dates() -> Result<()> {
    let required = Source {
        threshold: "always".to_owned(),
        ..source("required")
    };
    let rss = parse_feed(
        &required,
        br#"<?xml version="1.0"?><rss version="2.0"><channel>
        <item><title><![CDATA[ RSS  Story ]]></title><link>https://example.test/rss</link>
        <guid>rss-guid</guid><pubDate>Thu, 23 Apr 2026 01:00:00 G&#77;&#x54;</pubDate>
        <description>Publisher summary with   context.</description>
        <source>Outlet &#38; Co &#x1F680; &amp; Partners</source></item></channel></rss>"#,
    )?;
    let rss_item = rss.first().context("RSS item")?;
    assert_eq!(rss_item.title, "RSS Story", "RSS title cleaning changed");
    assert_eq!(rss_item.identity, "rss-guid", "RSS identity changed");
    let collected = super::selection::item_to_brief_item(&required, rss_item);
    assert_eq!(collected.summary, "Publisher summary with context.");
    assert_eq!(
        rss_item.published_at, "Thu, 23 Apr 2026 01:00:00 GMT",
        "RSS raw publication date changed"
    );
    assert!(
        rss_item.outlet.is_empty(),
        "RSS source metadata became an outlet"
    );

    let atom = parse_feed(
        &required,
        br#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom">
        <title>Fixture</title><id>tag:example.test,2026:feed</id><updated>2026-04-23T00:00:00Z</updated>
        <entry><title>Atom Story</title><id>tag:example.test,2026:atom</id>
        <updated>2026-04-23T01:02:03Z</updated><link rel="alternate" href="https://example.test/atom" />
        </entry></feed>"#,
    )?;
    let atom_item = atom.first().context("Atom item")?;
    assert_eq!(
        atom_item.url, "https://example.test/atom",
        "Atom link selection changed"
    );
    assert_eq!(
        atom_item.identity, "tag:example.test,2026:atom",
        "Atom identity changed"
    );
    assert_eq!(
        atom_item.published_at, "2026-04-23T01:02:03Z",
        "Atom update changed"
    );

    let rdf = parse_feed(
        &source("rdf"),
        br#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:r="http://purl.org/rss/1.0/" xmlns:d="http://purl.org/dc/elements/1.1/">
        <r:item><r:title>Linkless</r:title><d:date>2026-04-20T00:00:00Z</d:date></r:item>
        <r:item><r:title>Empty link</r:title><r:link/><d:date>2026-04-20T00:00:00Z</d:date></r:item>
        <r:item><r:title>Nested link</r:title><r:link><r:link>https://example.test/fake</r:link></r:link><d:date>2026-04-20T00:00:00Z</d:date></r:item>
        <r:item><r:link>https://example.test/no-title</r:link><d:date>2026-04-20T00:00:00Z</d:date></r:item>
        <r:item><r:title>RDF Story</r:title><r:link><!-- comment -->https://example.test/rdf</r:link><d:date>2026-04-23T01:00:00Z</d:date></r:item>
        <r:item><r:title>RDF undated</r:title><r:link>https://example.test/undated<r:ignored/></r:link><r:description><d:date>2026-04-23T01:00:00Z</d:date></r:description></r:item>
        </rdf:RDF>"#,
    )?;
    assert_eq!(
        rdf.iter()
            .map(|item| (item.identity.as_str(), item.published_at.as_str()))
            .collect::<Vec<_>>(),
        [
            ("https://example.test/rdf", "2026-04-23T01:00:00Z"),
            ("https://example.test/undated", "")
        ],
        "RSS1 linkless or untitled entries shifted publication onto another identity"
    );

    let invalid = parse_feed(
        &required,
        br#"<?xml version="1.0"?><error><message>bad</message></error>"#,
    );
    let Err(error) = invalid else {
        bail!("non-feed XML was accepted");
    };
    assert!(
        error.to_string().contains("parse feed XML") && !error.to_string().contains("HTML"),
        "feed diagnostic changed: {error}"
    );

    for html in [
        b"<html><head></head><body>interstitial</body></html>".as_slice(),
        b"\xEF\xBB\xBF\n  <!DOCTYPE html><html lang=\"en\"></html>".as_slice(),
    ] {
        let Err(html_error) = parse_feed(&required, html) else {
            bail!("HTML response was accepted as a feed");
        };
        assert_eq!(
            html_error.to_string(),
            "parse feed XML: received HTML instead of RSS/Atom",
            "HTML feed diagnostic changed"
        );
    }
    Ok(())
}

#[test]
fn latest_seen_selection_matches_saved_identities() {
    let prior = fetched("Prior", "https://publisher.test/prior", "canonical-prior");
    let items = vec![
        fetched("Newest", "https://publisher.test/new", "canonical-new"),
        prior,
        fetched("Older", "https://publisher.test/old", "canonical-old"),
    ];

    let feed_state = SourceState {
        latest_identity: "canonical-prior".to_owned(),
        ..SourceState::default()
    };
    let selected = select_new_items(&items, Some(&feed_state));
    assert_eq!(selected.len(), 1, "feed identity did not stop selection");
    assert_eq!(
        selected.first().map(|item| item.title.as_str()),
        Some("Newest"),
        "wrong new item"
    );

    let canonical_state = SourceState {
        latest_identity: "stale-canonical".to_owned(),
        latest_feed_identity: "canonical-prior".to_owned(),
        ..SourceState::default()
    };
    assert_eq!(
        select_new_items(&items, Some(&canonical_state)).len(),
        1,
        "canonical identity did not match latest feed state"
    );

    let missing_state = SourceState {
        latest_identity: "outside-window".to_owned(),
        ..SourceState::default()
    };
    assert_eq!(
        select_new_items(&items, Some(&missing_state)).len(),
        1,
        "unbounded missing state should keep only the latest item"
    );
}

#[test]
fn guidless_rss_links_keep_saved_marker_boundaries() -> Result<()> {
    let source = Source {
        threshold: "always".to_owned(),
        ..source("required")
    };
    let items = parse_feed(
        &source,
        br#"<rss version="2.0" xml:base="https://example.test/"><channel>
        <item><title>Literal caret</title><link>story&#94;part</link></item>
        <item><title>Escaped caret</title><link>story%5Epart</link></item>
        </channel></rss>"#,
    )?;
    let literal = "https://example.test/story^part";
    let escaped = "https://example.test/story%5Epart";
    assert_eq!(
        items.get(1).map(|item| item.identity.as_str()),
        Some(escaped),
        "the escaped identity must remain available to match the saved marker"
    );
    let state = |identity: &str| SourceState {
        latest_identity: identity.to_owned(),
        ..SourceState::default()
    };
    let next = process_source(
        &source,
        Ok(FetchOutput {
            items: items.clone(),
            ..FetchOutput::default()
        }),
        &OutletPolicyIndex::default(),
        Some(&state(escaped)),
        Timestamp::default(),
    );
    assert_eq!(
        next.collected
            .iter()
            .map(|item| item.brief_item.url.as_str())
            .collect::<Vec<_>>(),
        [literal],
        "the new literal link must not be skipped by the escaped marker"
    );
    assert_eq!(
        next.next_state.context("next marker")?.latest_identity,
        literal,
        "new markers must keep the format read by older runners"
    );
    assert!(
        select_new_items(&items, Some(&state(literal))).is_empty(),
        "the already-seen literal link must not resurface"
    );
    Ok(())
}

#[test]
fn outlet_extraction_and_policy_matching_work_together() -> Result<()> {
    let mut title_source = source("title");
    title_source.outlet_extraction = "title_suffix".to_owned();
    let title_item = process_local(
        &title_source,
        fetched(
            "Story - Blocked Outlet",
            "https://story.test/title",
            "title",
        ),
    )?;

    let alias_item = process_local(
        &title_source,
        fetched("Story - example.com", "https://story.test/alias", "alias"),
    )?;
    let watched_item = process_local(
        &title_source,
        fetched("Story - Watch Outlet", "https://story.test/watch", "watch"),
    )?;

    let policies = vec![
        OutletPolicy {
            name: "Blocked Outlet.com".to_owned(),
            policy: "block".to_owned(),
            enabled: true,
            ..OutletPolicy::default()
        },
        OutletPolicy {
            name: "Publisher".to_owned(),
            aliases: vec!["example.com".to_owned()],
            policy: "block".to_owned(),
            enabled: true,
            ..OutletPolicy::default()
        },
        OutletPolicy {
            name: "Watch Outlet".to_owned(),
            policy: "watch".to_owned(),
            enabled: true,
            ..OutletPolicy::default()
        },
    ];
    let policy_index = OutletPolicyIndex::new(&policies);
    let result = apply_outlet_policies(
        &source("combined"),
        vec![title_item, alias_item, watched_item],
        &policy_index,
    );
    assert_eq!(
        result.audit.len(),
        3,
        "not every extracted outlet was audited"
    );
    assert_eq!(result.items.len(), 1, "block/watch policy behavior changed");
    assert_eq!(
        result.items.first().map(|item| item.outlet.as_str()),
        Some("Watch Outlet"),
        "watch policy removed its item"
    );
    Ok(())
}

#[test]
fn same_run_exact_url_dedupes_different_titles() -> Result<()> {
    let feed = source("hnrss");
    let url = "https://www.githubstatus.com/incidents/zkxwbgr0cnmx";
    let mut current = collected(&feed, "Incident with Github.com", url)?;
    current.brief_item.published_at = "Mon, 17 Aug 2026 13:40:55 +0000".to_owned();
    let mut resolved = collected(&feed, "Incident with Github.com [resolved]", url)?;
    resolved.brief_item.published_at = "Mon, 17 Aug 2026 13:35:06 +0000".to_owned();

    let mut same_title = current.clone();
    same_title.brief_item.url = "https://example.test/other-url".to_owned();
    same_title.brief_item.published_at = "Mon, 17 Aug 2026 13:36:00 +0000".to_owned();
    let other_feed = Source {
        priority_rank: i64::MIN,
        ..source("other-default-group")
    };
    let mut cross_source = collected(&other_feed, "Syndicated incident", url)?;
    cross_source.brief_item.published_at = "Mon, 17 Aug 2026 13:39:00 +0000".to_owned();
    let classified = classify_and_dedupe(vec![resolved, same_title, cross_source, current]);

    assert_eq!(
        classified
            .candidates
            .iter()
            .map(|item| item.brief_item.title.as_str())
            .collect::<Vec<_>>(),
        ["Incident with Github.com"],
        "exact-URL dedup across default source groups did not keep the newest item"
    );
    assert_eq!(
        classified
            .candidates
            .first()
            .map(|item| item.source.key.as_str()),
        Some("hnrss"),
        "cross-source URL dedup changed the representative's source identity"
    );
    assert_eq!(
        classified.suppressed.len(),
        3,
        "URL duplicates were not audited"
    );
    Ok(())
}

#[test]
fn normalized_items_have_clean_titles_and_deliverable_links() -> Result<()> {
    let feed = Source {
        url: "https://feed.test/blog/feed.xml".to_owned(),
        ..source("feed")
    };
    for (link, expected) in [
        ("https://feed.test/a^b?x=1", "https://feed.test/a^b?x=1"),
        ("/status", "https://feed.test/status"),
        ("post?id=1", "https://feed.test/blog/post?id=1"),
        ("//cdn.test/x", "https://cdn.test/x"),
        ("https://feed.test/a b", "https://feed.test/a%20b"),
        ("HTTPS://Feed.test/x", "https://feed.test/x"),
        ("javascript:alert(1)", ""),
        ("mailto:editor@feed.test", ""),
        ("https://", ""),
        ("", ""),
    ] {
        let item = normalize_item(&feed, fetched("Title", link, "saved-marker"))
            .with_context(|| format!("dropped {link:?}"))?;
        assert_eq!(item.url, expected, "{link:?}");
        assert!(is_deliverable_link(&item.url), "{link:?}");
        assert_eq!(item.identity, "saved-marker", "{link:?}");
    }
    let controls = normalize_item(&feed, fetched("A\u{1}\u{85} B\u{7f}", "", "id"));
    assert_eq!(controls.map(|item| item.title), Some("A B".to_owned()));
    assert_eq!(normalize_item(&feed, fetched("\u{1}", "", "id")), None);
    Ok(())
}

#[test]
fn same_run_preference_flows_into_recent_exact_headline_suppression() -> Result<()> {
    let title = "Sony raises PlayStation 5 prices in US";
    let mut generic = source("generic");
    generic.dedup_group = "news".to_owned();
    generic.priority_rank = i64::MAX;
    let mut preferred = source("preferred");
    preferred.dedup_group = "news".to_owned();
    preferred.priority_rank = i64::MIN;
    let independent = source("independent");
    let mut older = collected(&preferred, title, "https://preferred.test/older")?;
    older.brief_item.published_at = "2026-04-22T23:00:00Z".to_owned();
    let mut newer = collected(&generic, title, "https://generic.test/newer")?;
    newer.brief_item.published_at = "2026-04-23T00:00:00Z".to_owned();
    let mut tie = newer.clone();
    tie.source = preferred.clone();
    tie.brief_item.source_key = preferred.key.clone();
    tie.brief_item.priority_rank = preferred.priority_rank;
    tie.brief_item.url = "https://preferred.test/newer".to_owned();

    let date_winner = classify_and_dedupe(vec![older.clone(), newer.clone()]);
    assert_eq!(
        date_winner
            .candidates
            .first()
            .map(|item| item.source.key.as_str()),
        Some("generic"),
        "priority overrode newer publication"
    );
    let classified = classify_and_dedupe(vec![
        older,
        newer,
        tie,
        collected(&independent, title, "https://independent.test/story")?,
    ]);
    assert_eq!(
        classified.candidates.len(),
        2,
        "dedup groups collapsed incorrectly"
    );
    assert!(
        classified
            .candidates
            .iter()
            .any(|item| item.source.key == "preferred"),
        "same-run dedup did not keep the preferred source"
    );
    assert_eq!(
        classified.suppressed.len(),
        2,
        "same-run suppression audit changed"
    );

    let sent_at = crate::timestamp::parse("2026-04-23T00:00:00Z")?;
    let recent = [StoredSentItem {
        title: title.to_owned(),
        url: "https://previous.test/story".to_owned(),
        kind: String::new(),
        sent_at,
    }];
    let suppressed = suppress_recent_candidates(classified.candidates, &recent);
    assert!(
        suppressed.candidates.is_empty(),
        "recent title dedup left candidates"
    );
    assert_eq!(
        suppressed.suppressed_recent.len(),
        2,
        "recent suppression audit changed"
    );
    assert!(
        suppressed.suppressed_recent.iter().all(|item| {
            item.matched_prior_title == title && item.prior_sent_at == "2026-04-23T00:00:00Z"
        }),
        "recent suppression lost prior delivery evidence"
    );
    Ok(())
}

#[test]
fn health_footnotes_report_current_gaps_and_durable_changes() {
    let delta = HealthDelta {
        new_warnings: vec![
            "Feed `new` failed this run (new error)".to_owned(),
            "Feed `flap` failed this run (again)".to_owned(),
        ],
        resolved_warnings: vec![
            "Feed `old` failed this run (old error)".to_owned(),
            "Feed `flap` failed this run (before)".to_owned(),
        ],
    };
    let footnote = build_health_footnote(&delta, &[], &[]);
    assert_eq!(
        footnote,
        "Source coverage - NEW: new | RESOLVED: old | FLAPPED (new+resolved this run): flap.",
        "health footnote categories changed"
    );

    let gaps = [
        crate::contract::FetchStatus {
            source_key: "broken".to_owned(),
            status: "error".to_owned(),
            ..crate::contract::FetchStatus::default()
        },
        crate::contract::FetchStatus {
            source_key: "empty".to_owned(),
            status: "ok".to_owned(),
            current_news: Some(CurrentNewsStatus::default()),
            ..crate::contract::FetchStatus::default()
        },
        crate::contract::FetchStatus {
            source_key: "empty_required".to_owned(),
            status: "ok".to_owned(),
            ..crate::contract::FetchStatus::default()
        },
        crate::contract::FetchStatus {
            source_key: "off_season".to_owned(),
            status: "ok".to_owned(),
            ..crate::contract::FetchStatus::default()
        },
    ];
    let sources = [
        source("empty"),
        Source {
            threshold: "always".to_owned(),
            ..source("empty_required")
        },
        Source {
            kind: "sports_schedule".to_owned(),
            ..source("off_season")
        },
    ];
    assert_eq!(
        build_health_footnote(&HealthDelta::default(), &gaps, &sources),
        "Source coverage - UNAVAILABLE: broken | EMPTY FEEDS: empty, empty_required.",
        "continuing failures and empty feeds disappeared without a health transition"
    );

    let logs = vec![
        fetch_log("broken", "ok", ""),
        fetch_log("broken", "error", "first"),
        fetch_log("broken", "error", "second"),
        fetch_log("broken", "error", "latest"),
        fetch_log("retired", "error", "one"),
        fetch_log("retired", "error", "two"),
        fetch_log("retired", "error", "three"),
    ];
    let mut warnings = BTreeMap::new();
    add_recurring_failure_warnings(&logs, &BTreeSet::from(["broken".to_owned()]), &mut warnings);
    assert_eq!(warnings.len(), 1, "recurring warning scope changed");
    assert_eq!(
        warnings.get("feed-recurring:broken").map(String::as_str),
        Some("Feed `broken` has failed 3+ consecutive runs (last error: latest)"),
        "recurring warning content changed"
    );
}

#[test]
fn exact_dedup_keeps_distinct_developments_and_required_items() -> Result<()> {
    let feed = source("news");
    let required = Source {
        threshold: "always".to_owned(),
        ..feed.clone()
    };
    let sports = Source {
        kind: crate::domain::SOURCE_KIND_SCHEDULE.to_owned(),
        ..feed.clone()
    };
    let title = "Harbor bridge closes after inspectors find cracks";
    let changed = "Harbor bridge closes after inspectors find explosives";
    let reused_url = "https://example.test/live";
    let classified = classify_and_dedupe(vec![
        collected(&feed, title, "https://example.test/first")?,
        collected(&feed, changed, reused_url)?,
        collected(
            &feed,
            "Harbor bridge closes amid evacuation",
            "https://example.test/evacuation",
        )?,
        collected(&feed, "!!!", "https://example.test/empty-one")?,
        collected(&feed, "???", "https://example.test/empty-two")?,
        collected(&required, title, "https://example.test/first")?,
        collected(&required, title, "https://example.test/first")?,
        collected(&sports, "Upcoming fixture", "https://example.test/fixture")?,
    ]);
    assert_eq!(
        classified.candidates.len(),
        5,
        "fuzzy or empty-headline matching collapsed distinct items"
    );
    assert_eq!(
        classified.must_include.len(),
        2,
        "Required items were deduplicated or Sports entered ordinary items"
    );
    let recent = [StoredSentItem {
        title: title.to_uppercase(),
        url: reused_url.to_owned(),
        kind: String::new(),
        sent_at: crate::timestamp::parse("2026-04-23T00:00:00Z")?,
    }];
    let result = suppress_recent_candidates(classified.candidates, &recent);
    assert_eq!(
        result.suppressed_recent.len(),
        1,
        "only the exact normalized headline should repeat"
    );
    assert!(
        result.candidates.iter().any(|item| item.title == changed),
        "reused URL hid a changed headline"
    );
    assert_eq!(
        result.candidates.len(),
        4,
        "recent suppression used fuzzy matching"
    );
    Ok(())
}

fn current_news_feed() -> Result<(Source, FetchOutput)> {
    let feed = Source {
        outlet_extraction: "title_suffix".to_owned(),
        threshold: "high".to_owned(),
        ..source("news")
    };
    let dates = [
        "2026-04-23T01:00:00Z",
        "2026-04-22T11:59:59Z",
        "",
        "invalid",
        "2026-04-23T12:00:01Z",
        "2026-04-22T12:00:00Z",
        "2026-04-23T12:00:00Z",
        "2026-04-23T10:00:00Z",
        "Thu, 23 Apr 2026 14:00:00 +0200",
    ];
    let mut xml_items = String::new();
    for (index, date) in dates.iter().enumerate() {
        write!(
            xml_items,
            "<item><title>Story {index} - Publisher</title><guid>id-{index}</guid><link>https://news.google.com/rss/articles/synthetic-{index}</link><pubDate>{date}</pubDate></item>"
        )?;
    }
    let xml = format!(
        r#"<rss version="2.0" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:fake="urn:fake"><channel>
        <!-- <item><pubDate>2026-04-23T10:00:00Z</pubDate></item> -->
        <![CDATA[<item><pubDate>2026-04-23T10:00:00Z</pubDate></item>]]>
        <fake:item><pubDate>2026-04-23T10:00:00Z</pubDate></fake:item>
        <description><item><pubDate>2026-04-23T10:00:00Z</pubDate></item></description>
        <item><pubDate>2026-04-20T00:00:00Z</pubDate></item>
        <item><title/><pubDate>2026-04-20T00:00:00Z</pubDate></item>
        {xml_items}
        <item><title>Parsed publication - Publisher</title><guid>id-dc</guid><link>https://news.google.com/rss/articles/synthetic-dc</link><!-- <pubDate>invalid</pubDate> --><dc:date>2026-04-23T11:00:00Z</dc:date></item>
        <item><title>Comment date - Publisher</title><!-- <pubDate>2026-04-23T11:00:00Z</pubDate> --></item>
        <item><title>CDATA date - Publisher</title><description><![CDATA[<pubDate>2026-04-23T11:00:00Z</pubDate>]]></description></item>
        <item><title>Nested date - Publisher</title><description><pubDate>2026-04-23T11:00:00Z</pubDate></description></item>
        <item><title>Foreign dates - Publisher</title><fake:pubDate>2026-04-23T11:00:00Z</fake:pubDate><fake:date>2026-04-23T11:00:00Z</fake:date></item>
        <item><title>Invalid primary - Publisher</title><pubDate>invalid</pubDate><dc:date>2026-04-23T11:00:00Z</dc:date></item>
        <item><title>Empty primary - Publisher</title><pubDate/><dc:date>2026-04-23T11:00:00Z</dc:date></item>
        <item><title>Nested primary - Publisher</title><pubDate><fake:date>2026-04-23T11:00:00Z</fake:date></pubDate><dc:date>2026-04-23T11:00:00Z</dc:date></item>
        <item><title>Nested fallback - Publisher</title><description><dc:date>2026-04-23T11:00:00Z</dc:date></description></item>
        </channel></rss>"#
    );
    let parsed = parse_feed(&feed, xml.as_bytes())?;
    let items = process_feed_items(&feed, parsed.clone());
    assert_eq!(items.len(), 18, "feed entries were lost");
    for (actual, original) in items.iter().zip(&parsed) {
        assert_eq!(actual.url, original.url, "optional URL changed");
        assert_eq!(
            actual.identity, original.identity,
            "optional identity changed"
        );
        assert_eq!(
            actual.outlet, "Publisher",
            "title-suffix extraction was lost"
        );
    }
    Ok((
        feed,
        FetchOutput {
            items,
            ..FetchOutput::default()
        },
    ))
}

#[test]
fn current_news_uses_the_whole_feed_and_dates_not_markers_or_order() -> Result<()> {
    let (mut feed, output) = current_news_feed()?;
    let now = crate::timestamp::parse("2026-04-23T12:00:00Z")?;
    let expected = CurrentNewsStatus {
        since: "2026-04-22T12:00:00Z".to_owned(),
        until: "2026-04-23T12:00:00Z".to_owned(),
        eligible_items: 6,
        stale_items: 1,
        undated_items: 10,
        future_items: 1,
    };
    let state = SourceState {
        latest_identity: "id-0".to_owned(),
        ..SourceState::default()
    };
    let empty_policies = OutletPolicyIndex::default();
    let fresh = process_source(&feed, Ok(output.clone()), &empty_policies, None, now);
    let mut reordered = output.clone();
    reordered.items.reverse();
    feed.threshold = "medium".to_owned();
    let repeated = process_source(&feed, Ok(reordered), &empty_policies, Some(&state), now);
    assert!(
        fresh.next_state.is_none(),
        "optional source proposed a marker"
    );
    assert!(
        repeated.next_state.is_none(),
        "optional source advanced a marker"
    );
    assert_eq!(fresh.status.items, 18, "fetch count must precede selection");
    assert_eq!(
        fresh.status.new_items, None,
        "current news is not marker-new"
    );
    assert!(fresh.warnings.contains_key("news_dates:news"));
    assert_eq!(
        serde_json::to_value(&fresh.status.current_news)?,
        serde_json::to_value(&expected)?,
        "publication classifications changed"
    );
    assert_eq!(
        serde_json::to_value(&repeated.status.current_news)?,
        serde_json::to_value(&fresh.status.current_news)?,
        "marker or order changed counts"
    );
    let urls = |items: &[CollectedItem]| {
        items
            .iter()
            .map(|item| item.brief_item.url.clone())
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(
        urls(&fresh.collected),
        BTreeSet::from(
            ["0", "5", "6", "7", "8", "dc"]
                .map(|id| { format!("https://news.google.com/rss/articles/synthetic-{id}") })
        ),
        "boundary or beyond-five item lost"
    );
    assert_eq!(
        urls(&fresh.collected),
        urls(&repeated.collected),
        "marker or order changed candidates"
    );
    let blocked_policies = [OutletPolicy {
        name: "Publisher".to_owned(),
        policy: "block".to_owned(),
        enabled: true,
        ..OutletPolicy::default()
    }];
    let blocked_index = OutletPolicyIndex::new(&blocked_policies);
    let blocked = process_source(&feed, Ok(output), &blocked_index, Some(&state), now);
    assert_eq!(
        serde_json::to_value(&blocked.status.current_news)?,
        serde_json::to_value(&expected)?,
        "outlet policy changed date accounting"
    );
    assert!(
        blocked.collected.is_empty(),
        "blocked outlet survived date eligibility"
    );
    assert_eq!(blocked.status.suppressed_policy, 6);
    assert_eq!(blocked.status.new_items, None);
    assert!(blocked.next_state.is_none());
    Ok(())
}

#[test]
fn current_news_preserves_declared_feed_encoding() -> Result<()> {
    let xml = b"<?xml version=\"1.0\" encoding=\"ISO-8859-1\"?>\
        <rss version=\"2.0\"><channel><title>Fixture</title>\
        <item><title>Encoded date</title><guid>encoded</guid>\
        <pubDate>\xA0Thu, 23 Apr 2026 11:00:00 GMT\xA0</pubDate>\
        </item></channel></rss>";
    let items = parse_feed(&source("encoded"), xml)?;
    assert_eq!(items.len(), 1, "encoded feed lost its item");
    let item = items.first().context("encoded feed item")?;
    assert_eq!(item.identity, "encoded", "encoded feed identity changed");
    assert_eq!(
        item.published_at, "Thu, 23 Apr 2026 11:00:00 GMT",
        "declared encoding was not applied to publication text"
    );

    let prefixed_xml = b"<?xml version='1.0' encoding='Shift_JIS'?><rss xmlns:\xC3\xAA='http://purl.org/dc/elements/1.1/' version='2.0'>\
        <channel><title>Fixture</title><item><title>Prefixed date</title>\
        <\xC3\xAA:date>2026-04-23T11:00:00Z</\xC3\xAA:date></item></channel></rss>";
    let prefixed_items = parse_feed(&source("encoded"), prefixed_xml)?;
    assert_eq!(
        prefixed_items
            .first()
            .context("prefixed item")?
            .published_at,
        "2026-04-23T11:00:00Z",
        "declared encoding must apply to namespace prefixes as well as text"
    );
    Ok(())
}

const ATOM_PUBLICATION_XML: &[u8] = br#"<feed xmlns="http://www.w3.org/2005/Atom">
        <title>Fixture</title><id>fixture</id><updated>2026-04-23T12:00:00Z</updated>
        <entry><title>Old publication</title><id>old</id><published>2026-04-20T00:00:00Z</published><updated>2026-04-23T12:00:00Z</updated></entry>
        <entry><title>Update only</title><id>updated</id><updated>2026-04-23T12:00:00Z</updated></entry>
        <entry><title>Invalid publication</title><id>invalid</id><published>invalid</published><updated>2026-04-23T12:00:00Z</updated></entry>
        <!-- <entry><published>2026-04-23T11:00:00Z</published></entry> -->
        <![CDATA[<entry><published>2026-04-23T11:00:00Z</published></entry>]]>
        <entry xmlns="urn:fake"><published>2026-04-23T11:00:00Z</published></entry>
        <content><entry><published>2026-04-23T11:00:00Z</published></entry></content>
        <entry><published>2026-04-20T00:00:00Z</published></entry>
        <entry><title/><published>2026-04-20T00:00:00Z</published></entry>
        <entry><title>Publication only</title><id>published</id><!-- <published>invalid</published> --><p:published xmlns:p="http://www.w3.org/2005/Atom"><![CDATA[2026-04-23T11:00:00Z]]></p:published></entry>
        <entry><title>No dates</title><id>missing</id></entry>
        <entry><title>Comment date</title><!-- <published>2026-04-23T11:00:00Z</published> --></entry>
        <entry><title>CDATA date</title><content><![CDATA[<published>2026-04-23T11:00:00Z</published>]]></content></entry>
        <entry><title>Nested date</title><content><published>2026-04-23T11:00:00Z</published></content></entry>
        <entry><title>Foreign date</title><published xmlns="urn:fake">2026-04-23T11:00:00Z</published><unknown:published>2026-04-23T11:00:00Z</unknown:published></entry>
        <entry><title>Unbound date</title><published xmlns="">2026-04-23T11:00:00Z</published></entry>
        <entry><title>Empty primary</title><published/><pubDate>2026-04-23T11:00:00Z</pubDate><updated>2026-04-23T12:00:00Z</updated></entry>
        <entry><title>Invalid primary</title><published>invalid</published><pubDate>2026-04-23T11:00:00Z</pubDate></entry>
        <unknown:entry><title>Undeclared entry</title><published>2026-04-23T11:00:00Z</published></unknown:entry>
        <entry><title>Nested primary</title><published><date>2026-04-23T11:00:00Z</date></published></entry>
        </feed>"#;

#[test]
fn current_news_atom_requires_publication_while_required_keeps_updated() -> Result<()> {
    let feed = source("atom");
    let now = crate::timestamp::parse("2026-04-23T12:00:00Z")?;
    let empty_policies = OutletPolicyIndex::default();
    let fetch = |items| {
        Ok(FetchOutput {
            items,
            ..FetchOutput::default()
        })
    };
    let processed = process_source(
        &feed,
        fetch(parse_feed(&feed, ATOM_PUBLICATION_XML)?),
        &empty_policies,
        None,
        now,
    );
    let status = processed
        .status
        .current_news
        .context("current-news stats")?;
    assert_eq!(
        (
            status.eligible_items,
            status.stale_items,
            status.undated_items,
            status.future_items
        ),
        (1, 1, 12, 0),
        "Atom updated or fetch time became publication"
    );
    assert_eq!(
        processed
            .collected
            .first()
            .map(|item| item.brief_item.title.as_str()),
        Some("Publication only"),
        "wrong Atom publication selected"
    );
    let required = Source {
        threshold: "always".to_owned(),
        ..feed
    };
    let required_items = parse_feed(&required, ATOM_PUBLICATION_XML)?;
    assert_eq!(
        required_items
            .first()
            .map(|item| item.published_at.as_str()),
        Some("2026-04-23T12:00:00Z"),
        "Required lost Atom updated date"
    );
    let state = SourceState {
        latest_identity: "invalid".to_owned(),
        ..SourceState::default()
    };
    let required_outcome = process_source(
        &required,
        fetch(required_items),
        &empty_policies,
        Some(&state),
        now,
    );
    assert!(
        required_outcome.status.current_news.is_none(),
        "Required entered current-news selection"
    );
    assert_eq!(
        required_outcome.collected.len(),
        2,
        "Required marker selection changed"
    );
    assert_eq!(required_outcome.status.new_items, Some(2));
    let next = required_outcome
        .next_state
        .context("Required next marker")?;
    assert_eq!(next.latest_identity, "old");
    assert_eq!(next.latest_feed_identity, "old");
    assert_eq!(next.checked_at, now);
    Ok(())
}

#[test]
fn summaries_drop_google_news_wrappers_strip_html_and_cap_length() -> Result<()> {
    let feed = Source {
        threshold: "always".to_owned(),
        ..source("feed")
    };
    let long_body = "word ".repeat(60);
    let xml = format!(
        r##"<?xml version="1.0"?><rss version="2.0"><channel>
        <item><title>Wrapper</title><guid>g1</guid><description>&lt;a href="https://news.google.com/rss/articles/CBMi123"&gt;Wrapper&lt;/a&gt;&amp;nbsp;&lt;font color="#6f6f6f"&gt;Wire&lt;/font&gt;</description></item>
        <item><title>Cluster</title><guid>g2</guid><description>&lt;ol&gt;&lt;li&gt;&lt;a href="https://news.google.com/rss/articles/CBMi456"&gt;Cluster&lt;/a&gt;&lt;/li&gt;&lt;/ol&gt;</description></item>
        <item><title>Html</title><guid>g3</guid><description>AT&amp;T&amp;nbsp;note&lt;br&gt;2 &lt; 3 &amp;mdash; {long_body}</description></item>
        </channel></rss>"##
    );
    let items = parse_feed(&feed, xml.as_bytes())?;
    assert_eq!(items.len(), 3, "expected all three items");
    assert!(
        items.first().context("wrapper")?.summary.is_empty(),
        "Google News wrapper summary was not dropped"
    );
    assert!(
        items.get(1).context("cluster")?.summary.is_empty(),
        "Google News cluster summary was not dropped"
    );
    let html_summary = &items.get(2).context("html")?.summary;
    assert!(
        html_summary.starts_with("AT&T note 2 < 3 — word "),
        "HTML stripping or entity decoding failed: {html_summary}"
    );
    assert!(
        html_summary.ends_with("...") && html_summary.chars().count() <= 240,
        "summary length cap failed: len={}",
        html_summary.chars().count()
    );
    Ok(())
}

#[test]
fn cap_candidates_per_source_limits_sports_and_general_feeds() {
    let mut items = Vec::new();
    for index in 0_u8..20 {
        // Older headlines sort earlier alphabetically (A..T) while newer ones sort later (Z..).
        let (title, published_at) = if index < 5 {
            (
                format!("A older sports {index:02}"),
                format!("2026-04-23T01:{index:02}:00Z"),
            )
        } else {
            (
                format!("Z newer sports {index:02}"),
                format!("2026-04-23T10:{index:02}:00Z"),
            )
        };
        items.push(crate::contract::BriefItem {
            source_key: "team_news".to_owned(),
            section: "sports".to_owned(),
            title,
            published_at,
            ..crate::contract::BriefItem::default()
        });
    }
    for index in 0_u8..35 {
        items.push(crate::contract::BriefItem {
            source_key: "world".to_owned(),
            section: "world".to_owned(),
            title: format!("World {index:02}"),
            published_at: format!("2026-04-23T11:{index:02}:00Z"),
            ..crate::contract::BriefItem::default()
        });
    }
    let (kept, suppressed) = super::cap_candidates_per_source(items);
    assert_eq!(kept.len(), 45, "expected 15 sports + 30 world candidates");
    assert_eq!(suppressed.len(), 10, "expected 5 sports + 5 world capped");
    assert!(
        kept.iter()
            .filter(|item| item.source_key == "team_news")
            .all(|item| item.title.starts_with("Z newer")),
        "per-source cap dropped newer sports headlines in favor of alphabetically earlier older ones"
    );
    assert!(
        suppressed
            .iter()
            .all(|item| item.reason == "source_candidate_cap"),
        "unexpected suppression reason"
    );
}

fn fetch_log(source_key: &str, status: &str, error: &str) -> FetchLog {
    FetchLog {
        source_key: source_key.to_owned(),
        status: status.to_owned(),
        error: error.to_owned(),
        ..FetchLog::default()
    }
}
