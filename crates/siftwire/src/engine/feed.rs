use std::borrow::Cow;
use std::sync::LazyLock;

use anyhow::{Context, Result, bail, ensure};
use feed_rs::model::{Entry, FeedType, Link};
use feed_url::Url;
use quick_xml::NsReader;
use quick_xml::encoding::DecodingReader;
use quick_xml::events::Event;
use quick_xml::name::{Namespace, QName, ResolveResult};
use regex::Regex;

use crate::domain::Source;

use super::model::FetchedItem;

pub fn parse_feed(source: &Source, body: &[u8]) -> Result<Vec<FetchedItem>> {
    let parser = feed_rs::parser::Builder::new()
        .sanitize_content(false)
        // Leave missing IDs empty so fetched_item applies the saved-marker fallback.
        .id_generator(|_, _, _| String::new())
        .build();
    let feed = parser.parse(body).with_context(|| {
        if looks_like_html(body) {
            "parse feed XML: received HTML instead of RSS/Atom"
        } else {
            "parse feed XML"
        }
    })?;
    if feed.feed_type == FeedType::JSON {
        bail!("parse feed XML: unsupported feed root \"json\"");
    }
    let dates = if source.is_current_news() {
        let dates =
            publication_dates(body, &feed.feed_type).context("read feed publication XML")?;
        ensure!(
            dates.len() == feed.entries.len(),
            "parse feed XML: publication entries do not align with feed entries"
        );
        dates
    } else if feed.feed_type == FeedType::Atom {
        raw_dates(body, RawDateKind::Atom)?
    } else {
        raw_dates(body, RawDateKind::Rss)?
    };
    Ok(feed
        .entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            fetched_item(
                entry,
                dates.get(index).map(String::as_str),
                source.is_current_news(),
            )
        })
        .collect())
}

fn fetched_item(entry: &Entry, raw_date: Option<&str>, current_news: bool) -> Option<FetchedItem> {
    let title = clean_text(entry.title.as_ref()?.content.as_str());
    if title.is_empty() {
        return None;
    }
    let url = entry_link(&entry.links);
    let identity = match entry.id.trim() {
        "" if url.is_empty() => title.clone(),
        "" => url.clone(),
        id => id.to_owned(),
    };
    // Optional news never falls back from absent, empty or invalid publication metadata.
    let published_at = if current_news {
        raw_date.unwrap_or_default().to_owned()
    } else {
        raw_date
            .filter(|raw| !raw.is_empty())
            .map_or_else(|| feed_timestamp(entry), str::to_owned)
    };
    Some(FetchedItem {
        title,
        summary: entry
            .summary
            .as_ref()
            .map_or_else(String::new, |summary| clean_summary(&summary.content)),
        url,
        published_at,
        identity,
        outlet: String::new(),
    })
}

fn feed_timestamp(entry: &Entry) -> String {
    let Some(date) = entry.updated.or(entry.published) else {
        return String::new();
    };
    // The feed-rs date is already UTC; preserve its exact fractional and leap-second spelling.
    let mut value = date.to_rfc3339();
    if let Some(utc) = value.strip_suffix("+00:00") {
        value.truncate(utc.len());
        value.push('Z');
    }
    value
}

fn entry_link(links: &[Link]) -> String {
    links
        .iter()
        .find(|link| {
            link.rel
                .as_deref()
                .is_none_or(|relation| relation.is_empty() || relation == "alternate")
        })
        .or_else(|| links.first())
        .map_or_else(String::new, |link| link.href.trim().to_owned())
}

const ATOM_NAMESPACE: Namespace<'_> = Namespace("http://www.w3.org/2005/Atom");
const RSS_NAMESPACE: Namespace<'_> = Namespace("http://purl.org/rss/1.0/");
const DC_NAMESPACE: Namespace<'_> = Namespace("http://purl.org/dc/elements/1.1/");

type PublicationReader<'a> = NsReader<DecodingReader<&'a [u8]>>;

fn publication_dates(body: &[u8], kind: &FeedType) -> Result<Vec<String>> {
    let mut decoder = DecodingReader::new(body);
    let prolog = body.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(body);
    if prolog.starts_with(b"<?xml")
        && let Event::Decl(declaration) = quick_xml::Reader::from_reader(prolog).read_event()?
        && let Some(encoding) = declaration.encoder()
    {
        decoder.set_encoding(encoding);
    }
    let mut reader = NsReader::from_reader(decoder);
    reader.config_mut().expand_empty_elements = true;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_resolved_event_into(&mut buf)? {
            (namespace, Event::Start(root)) => {
                if *kind == FeedType::Atom && root.local_name().as_ref() == "entry" {
                    let declared = publication_namespace(&namespace, kind);
                    return Ok(entry_publication(&mut reader, kind, declared)?
                        .into_iter()
                        .collect());
                }
                return container_publications(
                    &mut reader,
                    kind,
                    matches!(kind, FeedType::RSS0 | FeedType::RSS2),
                );
            }
            (_, Event::Eof) => bail!("missing feed root"),
            _ => {}
        }
    }
}

fn publication_namespace(namespace: &ResolveResult<'_>, kind: &FeedType) -> bool {
    if *kind == FeedType::Atom {
        *namespace == ResolveResult::Bound(ATOM_NAMESPACE)
    } else {
        matches!(namespace, ResolveResult::Unbound)
            || *namespace == ResolveResult::Bound(RSS_NAMESPACE)
    }
}

fn container_publications(
    reader: &mut PublicationReader<'_>,
    kind: &FeedType,
    find_channel: bool,
) -> Result<Vec<String>> {
    let mut dates = Vec::new();
    let mut buf = Vec::new();
    let mut skip = Vec::new();
    loop {
        buf.clear();
        match reader.read_resolved_event_into(&mut buf)? {
            (namespace, Event::Start(element)) => {
                let name = element.local_name();
                // feed-rs chooses the first direct channel by local name, regardless of namespace.
                if find_channel && name.as_ref() == "channel" {
                    return container_publications(reader, kind, false);
                }
                let declared = publication_namespace(&namespace, kind);
                // Mirror feed-rs's default namespace only for entry alignment, not publication trust.
                let feed_namespace = declared
                    || matches!(
                        namespace,
                        ResolveResult::Unbound | ResolveResult::Unknown(_)
                    );
                let entry_name = if *kind == FeedType::Atom {
                    "entry"
                } else {
                    "item"
                };
                if !find_channel && feed_namespace && name.as_ref() == entry_name {
                    if let Some(date) = entry_publication(reader, kind, declared)? {
                        dates.push(date);
                    }
                } else {
                    reader.read_to_end_into(element.name(), &mut skip)?;
                }
            }
            (_, Event::End(_) | Event::Eof) => return Ok(dates),
            _ => {}
        }
    }
}

fn entry_publication(
    reader: &mut PublicationReader<'_>,
    kind: &FeedType,
    declared: bool,
) -> Result<Option<String>> {
    let mut publication = None;
    let mut dublin_core = None;
    let mut has_link = false;
    let mut buf = Vec::new();
    let mut skip = Vec::new();
    loop {
        buf.clear();
        match reader.read_resolved_event_into(&mut buf)? {
            (namespace, Event::Start(element)) => {
                let name = element.local_name();
                let native = publication_namespace(&namespace, kind);
                let date_name = if *kind == FeedType::Atom {
                    "published"
                } else {
                    "pubDate"
                };
                if native && name.as_ref() == date_name {
                    let value = publication_text(reader)?;
                    publication.get_or_insert(value);
                } else if *kind != FeedType::Atom
                    && namespace == ResolveResult::Bound(DC_NAMESPACE)
                    && name.as_ref() == "date"
                {
                    let value = publication_text(reader)?;
                    dublin_core.get_or_insert(value);
                } else if *kind == FeedType::RSS1
                    && (native || matches!(namespace, ResolveResult::Unknown(_)))
                    && name.as_ref() == "link"
                {
                    has_link |= feed_link_has_text(reader, element.name())?;
                } else {
                    reader.read_to_end_into(element.name(), &mut skip)?;
                }
            }
            (_, Event::End(_)) => {
                // RSS1 alone drops linkless entries; Atom/RSS2 keep entries even without titles.
                return Ok((*kind != FeedType::RSS1 || has_link).then(|| {
                    if declared {
                        publication.or(dublin_core).unwrap_or_default()
                    } else {
                        String::new()
                    }
                }));
            }
            (_, Event::Eof) => bail!("unclosed feed entry"),
            _ => {}
        }
    }
}

fn publication_text(reader: &mut PublicationReader<'_>) -> Result<String> {
    let mut value = String::new();
    let mut nested = false;
    let mut buf = Vec::new();
    let mut skip = Vec::new();
    loop {
        buf.clear();
        match reader.read_event_into(&mut buf)? {
            Event::Text(text) => value.push_str(&text),
            Event::CData(text) => value.push_str(&text),
            Event::GeneralRef(reference) => {
                if let Some(character) = reference.resolve_char_ref()? {
                    value.push(character);
                } else if let Some(resolved) =
                    quick_xml::escape::resolve_predefined_entity(&reference)
                {
                    value.push_str(resolved);
                } else {
                    value.push('&');
                    value.push_str(&reference);
                    value.push(';');
                }
            }
            Event::Start(element) => {
                nested = true;
                reader.read_to_end_into(element.name(), &mut skip)?;
            }
            Event::End(_) => {
                return Ok(if nested {
                    String::new()
                } else {
                    clean_text(&value)
                });
            }
            Event::Eof => bail!("unclosed publication element"),
            Event::Empty(_)
            | Event::Comment(_)
            | Event::Decl(_)
            | Event::PI(_)
            | Event::DocType(_) => {}
        }
    }
}

fn feed_link_has_text(reader: &mut PublicationReader<'_>, end: QName<'_>) -> Result<bool> {
    // Match feed-rs child_as_text: only a leading nonempty text/CDATA/reference creates a link.
    let mut buf = Vec::new();
    let mut skip = Vec::new();
    loop {
        buf.clear();
        let has_text = match reader.read_event_into(&mut buf)? {
            Event::Text(text) if !text.is_empty() => true,
            Event::CData(text) if !text.is_empty() => true,
            Event::GeneralRef(_) => true,
            Event::Start(element) => {
                reader.read_to_end_into(element.name(), &mut skip)?;
                false
            }
            Event::End(_) => return Ok(false),
            Event::Eof => bail!("unclosed RSS link"),
            Event::Empty(_)
            | Event::Text(_)
            | Event::CData(_)
            | Event::Comment(_)
            | Event::Decl(_)
            | Event::PI(_)
            | Event::DocType(_) => continue,
        };
        reader.read_to_end_into(end, &mut buf)?;
        return Ok(has_text);
    }
}

#[derive(Clone, Copy)]
enum RawDateKind {
    Atom,
    Rss,
}

fn element_pattern(name: &str) -> Result<Regex, regex::Error> {
    Regex::new(&format!(
        r"(?is)<(?:[a-z0-9_-]+:)?{name}(?:\s[^>]*)?>(.*?)</(?:[a-z0-9_-]+:)?{name}\s*>"
    ))
}

fn raw_dates(body: &[u8], kind: RawDateKind) -> Result<Vec<String>> {
    static ATOM_PATTERNS: LazyLock<Result<(Regex, Regex), regex::Error>> =
        LazyLock::new(|| Ok((element_pattern("entry")?, element_pattern("updated")?)));
    static RSS_PATTERNS: LazyLock<Result<(Regex, Regex), regex::Error>> =
        LazyLock::new(|| Ok((element_pattern("item")?, element_pattern("pubDate")?)));
    static TAGS: LazyLock<Result<Regex, regex::Error>> =
        LazyLock::new(|| Regex::new(r"(?is)<[^>]+>"));
    let (block_pattern, date_pattern) = match kind {
        RawDateKind::Atom => ATOM_PATTERNS
            .as_ref()
            .map_err(Clone::clone)
            .context("compile Atom date patterns")?,
        RawDateKind::Rss => RSS_PATTERNS
            .as_ref()
            .map_err(Clone::clone)
            .context("compile RSS date patterns")?,
    };
    let tags_pattern = TAGS
        .as_ref()
        .map_err(Clone::clone)
        .context("compile XML tag pattern")?;
    let xml = String::from_utf8_lossy(body);
    Ok(block_pattern
        .captures_iter(&xml)
        .filter_map(|block| block.get(1))
        .map(|contents| child_text(contents.as_str(), date_pattern, tags_pattern))
        .collect())
}

fn child_text(contents: &str, pattern: &Regex, tags: &Regex) -> String {
    pattern
        .captures(contents)
        .and_then(|captures| captures.get(1))
        .map_or_else(String::new, |value| xml_text(value.as_str(), tags))
}

fn xml_text(value: &str, tags: &Regex) -> String {
    let trimmed = value.trim();
    if let Some(cdata) = trimmed
        .strip_prefix("<![CDATA[")
        .and_then(|text| text.strip_suffix("]]>"))
    {
        return clean_text(cdata);
    }
    let without_tags = if trimmed.contains('<') {
        tags.replace_all(trimmed, " ")
    } else {
        Cow::Borrowed(trimmed)
    };
    let decoded = decode_entities(&without_tags, false);
    clean_text(&decoded)
}

const SUMMARY_MAX_CHARS: usize = 240;

fn clean_summary(raw: &str) -> String {
    if raw.contains("news.google.com/rss/articles/") {
        return String::new();
    }
    let stripped = strip_html_tags(raw);
    let decoded = decode_entities(&stripped, true);
    let cleaned = clean_text(&decoded);
    truncate_chars(&cleaned, SUMMARY_MAX_CHARS)
}

fn strip_html_tags(value: &str) -> Cow<'_, str> {
    if !value.contains('<') {
        return Cow::Borrowed(value);
    }
    let mut output = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '<'
            && chars
                .peek()
                .is_some_and(|next| next.is_ascii_alphabetic() || matches!(*next, '/' | '!'))
        {
            let mut closed = false;
            for skipped in chars.by_ref() {
                if skipped == '>' {
                    closed = true;
                    break;
                }
            }
            if closed {
                output.push(' ');
            }
            continue;
        }
        output.push(character);
    }
    Cow::Owned(output)
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    let keep = max_chars.saturating_sub(3);
    let prefix: String = value.chars().take(keep).collect();
    let trimmed = prefix.trim_end();
    format!("{trimmed}...")
}

fn decode_entities(value: &str, allow_html: bool) -> Cow<'_, str> {
    if !value.contains('&') {
        return Cow::Borrowed(value);
    }
    let mut decoded = String::with_capacity(value.len());
    let mut characters = value.chars();
    while let Some(character) = characters.next() {
        if character != '&' {
            decoded.push(character);
            continue;
        }
        let mut reference = String::new();
        let mut terminated = false;
        for candidate in characters.by_ref() {
            if candidate == '&' {
                decoded.push('&');
                decoded.push_str(&reference);
                reference.clear();
                continue;
            }
            if candidate == ';' {
                terminated = true;
                break;
            }
            reference.push(candidate);
        }
        if terminated {
            if let Some(replacement) = decode_reference(&reference, allow_html) {
                decoded.push(replacement);
            } else {
                decoded.push('&');
                decoded.push_str(&reference);
                decoded.push(';');
            }
        } else {
            decoded.push('&');
            decoded.push_str(&reference);
        }
    }
    Cow::Owned(decoded)
}

fn decode_reference(reference: &str, allow_html: bool) -> Option<char> {
    if allow_html {
        match reference {
            "nbsp" => return Some(' '),
            "mdash" => return Some('—'),
            "ndash" => return Some('–'),
            "rsquo" => return Some('’'),
            "lsquo" => return Some('‘'),
            "rdquo" => return Some('”'),
            "ldquo" => return Some('“'),
            "hellip" => return Some('…'),
            _ => {}
        }
    }
    let code = match reference {
        "lt" => return Some('<'),
        "gt" => return Some('>'),
        "quot" => return Some('"'),
        "apos" => return Some('\''),
        "amp" => return Some('&'),
        _ => reference
            .strip_prefix("#x")
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .or_else(|| {
                reference
                    .strip_prefix('#')
                    .and_then(|decimal| decimal.parse::<u32>().ok())
            })?,
    };
    valid_xml_character(code)
        .then_some(code)
        .and_then(char::from_u32)
}

const fn valid_xml_character(code: u32) -> bool {
    matches!(
        code,
        0x9 | 0xA | 0xD | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x1_0000..=0x10_FFFF
    )
}

/// Makes one item deliverable: a title without control characters and an HTTP(S) or empty link.
///
/// The identity keeps the feed's spelling because saved markers match it exactly.
pub(super) fn normalize_item(source: &Source, mut item: FetchedItem) -> Option<FetchedItem> {
    if item.title.chars().any(char::is_control) {
        item.title = clean_text(&item.title.replace(char::is_control, " "));
    }
    if item.title.is_empty() {
        return None;
    }
    if !is_deliverable_link(&item.url) {
        item.url = resolve_link(&source.url, &item.url).unwrap_or_default();
    }
    Some(item)
}

fn resolve_link(base: &str, link: &str) -> Option<String> {
    let resolved = match Url::parse(link) {
        Ok(url) => url,
        Err(_relative) => Url::parse(base).ok()?.join(link).ok()?,
    };
    let resolved = String::from(resolved);
    is_deliverable_link(&resolved).then_some(resolved)
}

/// Whether a link can be delivered as written; an empty link marks a linkless item.
#[must_use]
pub fn is_deliverable_link(link: &str) -> bool {
    if link.is_empty() {
        return true;
    }
    link.strip_prefix("https://")
        .or_else(|| link.strip_prefix("http://"))
        .is_some_and(|rest| {
            !rest.is_empty()
                && !rest.chars().any(|character| {
                    character.is_control()
                        || character.is_whitespace()
                        || matches!(character, '<' | '>')
                })
        })
}

fn clean_text(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for word in value.split_whitespace() {
        if !output.is_empty() {
            output.push(' ');
        }
        output.push_str(word);
    }
    output
}

fn looks_like_html(body: &[u8]) -> bool {
    let trimmed = body
        .strip_prefix(b"\xEF\xBB\xBF")
        .unwrap_or(body)
        .trim_ascii_start();
    starts_with_html_marker(trimmed, b"<!doctype html")
        || starts_with_html_marker(trimmed, b"<html")
}

fn starts_with_html_marker(body: &[u8], marker: &[u8]) -> bool {
    body.split_at_checked(marker.len())
        .is_some_and(|(prefix, rest)| {
            prefix.eq_ignore_ascii_case(marker)
                && rest
                    .first()
                    .is_none_or(|byte| matches!(byte, b'>' | b'/') || byte.is_ascii_whitespace())
        })
}
