# Runner contract

The installed `siftwire` executable accepts one JSON request per process and
returns one JSON result. Production consumers use this interface, not Rust
implementation modules or direct SQLite access. See the
[request examples](../README.md#configure-your-brief) to get started.

## Invocation

```text
siftwire config [--db path]
siftwire brief [--db path]
```

The `runs list` and `runs show` operator commands provide
[archive reads](run-history.md) for operators. `siftwire automation` starts the
[embedded launcher](automation.md). It is not part of this JSON protocol. Source inspection
and writes use `config.inspect_config` and `config.upsert_source`. There is no
separate `source` command.

Every `config` and `brief` result identifies `runner_protocol` and
`capabilities`. Consumers must require the protocol and capabilities they use
before acting. This checkout uses `siftwire-runner/v6` with `prepared-delivery/v1`,
`sports-updates/v1`, `current-news/v1`, `rss-release-routing/v1`, and
`reader-priorities/v1`. Require `rss-release-routing/v1` before configuring RSS
release sections or URL prefixes, and `reader-priorities/v1` before setting
`reader_priorities`.
The binary release version does not replace capability checks.

## Health & Community

To group health updates apart from News, use one of these RSS source sections:

| Section | Delivery label |
| --- | --- |
| `health_safety` | Safety & enforcement |
| `health_research` | Research & treatments |
| `health_community` | Discussion |

These items share the existing optional allowance. For optional items in
`health_community` and `forums`, collection matches confirmed delivery URLs
regardless of headline or feed date. It also matches known GLP1Forum and
MESO-Rx permalink variants by thread ID. Collection reports
`previously_sent_forum_thread` in `suppressed` and the run archive. Only new
plans use the updated grouping.

## Upgrade from v5

v6 removes the Google News resolver and rejects the retired
`url_canonicalization` source field, including `none`. It also removes
`suppressed_unresolved` from collection results. `max_delivery_items` now limits
optional candidates only; Required items no longer reduce that allowance.
New deliveries separate Releases, Blogs, News, Forums, and Sports in every body.

Update callers, the skill, and the embedded launcher together; v5 selection
inputs do not satisfy v6 admission.

Existing source markers, archived evidence, prepared plans, and delivery history
remain usable; no reset or import is needed. See [storage selection](#storage-selection)
for the supported additive schema upgrade.
Finish pending automation work before upgrading. Old prepared bodies replay
unchanged rather than being rendered again.

## Framing and exits

- Send exactly one JSON object on stdin.
- Non-object JSON, unknown request fields, malformed JSON, and additional JSON
  values are transport failures.
- An exit-0 task result is exactly one JSON object followed by a newline on
  stdout. Exit-1 and exit-2 failures do not produce result JSON.
- Stderr contains diagnostics, never result JSON.
- Exit 0 means the task returned a result. `rejected` identifies domain
  validation and policy refusals even though transport succeeded.
- Exit 1 means decoding, runtime initialization, orchestration, storage, or
  output encoding failed. Per-source fetch failures normally appear in an
  exit-0 brief result.
- Exit 2 means command-line misuse.

The `action` field selects the operation. The runner ignores known request
fields that decode successfully but do not apply to that action. Consumers must
ignore unknown result fields. Adding a result field is compatible.
Removing a field or changing its type or meaning is breaking. Changes to action
names, framing, exits, or retry semantics are also breaking.

## Configuration

### Request fields and actions

A `config` request accepts these fields:

- `action`
- `source` or `sources`
- `key`
- `outlets`
- `max_delivery_items`
- `sports_pre_game_days`
- `sports_post_game_days`
- `sports_timezone`
- `reader_priorities`

The `action` field accepts these values:

| Action                    | Purpose                                                                  |
| ------------------------- | ------------------------------------------------------------------------ |
| `init`                    | Open and initialize the selected database.                               |
| `inspect_config`          | Return runtime configuration, sources, and outlet policies.              |
| `replace_sources`         | Transactionally replace all sources. An empty array clears them.         |
| `upsert_source`           | Add or replace one normalized source.                                    |
| `delete_source`           | Delete one source by key.                                                |
| `replace_outlet_policies` | Transactionally replace all outlet policies. An empty array clears them. |
| `set_brief_options`       | Set optional-item limits, sports windows, the sports time zone, and reader priorities. |

### Results

Config results contain `runner_protocol`, `capabilities`, `rejected`, `paths`,
`source_reporting`, and `summary`. The runner omits
`rejection_reason`, `runtime_config`, `sources`, and `outlets` when empty.
`runtime_config` maps option names to string values.

Mutation results are partial. Source upsert returns the normalized source.
Source deletion returns the remaining source collection. Publisher replacement
returns the normalized publisher collection, and brief-option writes return
runtime configuration. A partial mutation result does not replace an entire
cached configuration.

`source_reporting` is a read-only map keyed by each returned source's key.

### Reporting policies

`source_reporting` has these values:

- `sports`: recurring schedule updates, outside normal candidate slots.
- `required`: eligible new items are required by a release source or an `always`
  threshold.
- `major`: high-threshold candidates for caller judgment.
- `highlights`: medium-threshold candidates for caller judgment.

The runner determines the reporting policy. Reporting metadata is not writable.
New feed thresholds are `always`, `high`, and `medium`. Optional RSS sources use the
[current-news contract](architecture/current-news.md), independent of source
markers. Unselected stories remain eligible while current, not in a durable
backlog.

### Source fields

Source writes support `rss`, `github_release`, and `sports_schedule`. The `rss`
kind auto-detects RSS and Atom documents. Fields are `key`, `label`, `kind`,
`url`, `repo`, `section`, `threshold`, `enabled`,
`outlet_extraction`, `dedup_group`, `priority_rank`, `release_url_prefixes`,
`schedule_format`, `schedule_filter`, and `api_key`. A `github_release` source requires `repo`
as `owner/name` and rejects a nonempty `url`. The runner derives the public
GitHub releases endpoint and reads the latest 100 releases, so prereleases rarely
hide a stable one. Feeds preserve original HTTP(S) links. Relative links resolve
against the source URL, and links that cannot become HTTP(S) are left empty.
Control characters in titles become spaces.
Publisher extraction accepts `none` or `title_suffix`. Section values `releases`,
`blogs`, `forums`, and the [Health & Community values](#health--community)
select dedicated delivery groups. GitHub releases always use Releases by kind;
other normal items use News.

For mixed RSS feeds, `release_url_prefixes` is an optional array of absolute
HTTP(S) directory URLs ending in `/`, without credentials, queries, or fragments.
Prefixes are normalized as URLs, deduplicated, and sorted; URL paths remain
case-sensitive. A matching item URL records section `releases`; other items keep
the source's section. Matching uses the normalized item URL without rewriting
its original link. This changes grouping only, not kind, threshold, freshness,
deduplication, or optional capacity. It does not merge related version posts.
Nonempty prefixes are rejected for non-RSS sources.
A `sports_schedule` source fetches a schedule endpoint and emits recurring
upcoming fixtures and completed results. `schedule_format` selects `espn`,
`espn_scoreboard`, or `riot`. `api_key` carries Riot's public frontend key for
`riot`. See [sports schedules](architecture/schedule-source-adr.md) for the
recurring-update design.

### Sports sources

`schedule_filter` defaults to `all`. Only Riot accepts `standings_top_two`. That
filter emits matches involving teams in the first two standings positions and
includes ties at the second-position boundary. It falls back to schedule
records only when Riot returns no populated standings section. Rankings request
and decode failures fail the source. `espn_scoreboard` sets an ESPN UFC scoreboard
endpoint's `dates` query parameter to the configured sports window, replacing
existing `dates` values while preserving other parameters and the URL fragment. Upcoming events produce one
card-level update. Completed events produce one update per usable bout with the
winner, loser, records, weight class, and provider-supplied round and clock.
Every update links to an ESPN FightCenter page, never the JSON endpoint.

### Brief options

`max_delivery_items` defaults to 7 and limits optional candidates across all
delivery sections together. Required items and sports do not consume this allowance.
`candidate_slots` reports the saved optional allowance for the run.
`sports_pre_game_days` defaults to 7, `sports_post_game_days` defaults to 3, and
`sports_timezone` defaults to the IANA value `America/Chicago`.
`reader_priorities` is free text describing the reader's interests; an empty
string clears it. Brief results include it when set, and the automation selector
receives it with the candidates. `set_brief_options` updates any supplied subset
in one transaction.

### Publisher policies

Outlet policies use `name`, `aliases`, `policy`, `note`, and `enabled`. Notes are
optional metadata, not instructions.
Allow and Watch retain matching items and produce annotations. Unmatched items
also remain. Block excludes matches. New replacement writes reject overlapping
enabled names or aliases under the runner's shared matcher normalization.
Rejection leaves the whole collection intact. Allow and Watch are audit-only;
the automation selector receives neither these annotations nor policy notes.

### Network constraints

Network sources must resolve only to public addresses. The runner checks every
DNS resolution and redirect, disables proxy bypass, and rejects decoded
response bodies beyond the measured 16 MiB tripwire. The measurement receipt is
`receipts/http-response-size.json`.

RSS and GitHub release fetches reuse HTTP `ETag` and `Last-Modified` validators
cached per source and send `If-None-Match` / `If-Modified-Since` conditional
GET requests. When `SIFTWIRE_GITHUB_TOKEN` (or `GITHUB_TOKEN`) is set in the
environment, `github_release` requests send it as a bearer token to
`api.github.com` and never forward it on redirects.

## Briefs

### Request fields and actions

A `brief` request accepts `action`, `dry_run`, `run_id`,
`candidate_indexes`, and `delivery_plan_id`. Caller-supplied `message` is an
unknown request field.

| Action             | Purpose                                                                          |
| ------------------ | -------------------------------------------------------------------------------- |
| `validate`         | Verify that the selected runtime and database open. It does not fetch sources.   |
| `run_brief`        | Fetch configured sources, update permitted state, and return selection evidence. |
| `prepare_delivery` | Validate candidate indexes and persist one immutable rendered delivery plan.     |
| `confirm_delivery` | Idempotently record the exact prepared plan after transport acceptance.          |

`run_brief` defaults to `dry_run: false`. With `dry_run: true`, it still fetches
sources but does not save run evidence, source markers, fetch logs, or health
changes. A successful dry run returns `run_id: "dry-run"`; this run cannot be
prepared for delivery. Opening storage can still initialize the database.
`validate` opens the database but does not test source compatibility or whether
sources can be fetched.

### Results

Every brief result includes `runner_protocol`, `capabilities`, `rejected`,
`paths`, `health_delta`, `candidate_slots`, and `summary`. The other fields depend
on the action:

| Purpose | Fields |
| --- | --- |
| Rejection and run identity | `rejection_reason`, `run_id` |
| Selection | `must_include`, `candidates`, `max_delivery_items`, `reader_priorities` |
| Recent context | `previous_briefs`, `recent_sent`, `delivery_message_scope` |
| Suppression | `suppressed`, `suppressed_recent`, `suppressed_policy` |
| Fetch and health | `fetch_status`, `health_footnote` |
| Sports | `sports_section`, `sports_updates` |
| Prepared delivery | `delivery_plan_id`, `message`, `text`, `html`, `prepared_items` |
| Confirmed delivery | `sent_items`, `deliveries`, `final_answer` |

The runner omits empty strings and collections in these action-dependent fields.
It omits `max_delivery_items` when zero. `candidate_slots` remains present even
when zero.

### Fetch status

Each `fetch_status` row contains `items` and nullable `new_items`. Successful
Required checks retain marker-selected new counts. Successful optional RSS
checks set `new_items` to null and include `current_news` with `since`, `until`,
`eligible_items`, `stale_items`, `undated_items`, and `future_items`. These date
counts cover parsed entries before publisher policy, deduplication, and recent
suppression. Invalid dates join undated entries. Both window endpoints are
inclusive. A failed new check has no selection count or current-news statistics.
Archived `fetch` rows use this same shape. The runner never infers historical
freshness from current configuration.

Optional candidate `summary` values are publisher-provided feed summaries for
editorial research, not verified article contents or prepared delivery prose.
Feed summaries are normalized to plain text (HTML tags stripped, Google News
wrapper summaries dropped, and text capped at 240 characters). The runner omits
absent summaries.

`health_footnote` lists current failed checks and empty feeds, except schedules, as
well as health transitions. A successful empty feed does not establish an
absence of news. Continuing failures remain visible even without a new warning.
The runner records `runtime_config.last_check` for durable collections. It does not
infer a missed run from the gap between checks; monitor the host schedule separately.

### Sports results

`sports_section` is runner-rendered Markdown for inspection. Prepared bodies
already place it after normal items and before the health footnote. Consumers
must not append it again. It does not count against `max_delivery_items`.

ESPN soccer team schedules without an explicit `fixture` query fetch both the
configured results endpoint and its `fixture=true` endpoint. Explicit fixture
queries retain their configured scope. A failure in either required read fails
the source check instead of reporting incomplete coverage as successful.
Known ESPN team schedules use public game pages rather than odds or API links.
Upcoming MMA times are labeled as event starts, not headliner walkout times.

Each structured sports update contains
`source_key`, `source_label`, `status`, `title`, `competition`, `url`, and the
UTC RFC 3339 `starts_at` value. `status` is `upcoming` or `final`. The optional
`images` array contains provider image URLs and labels. SiftWire accepts images
only from `a.espncdn.com` and `static.lolesports.com`. Consumers must treat them
as decorative because mail clients can block remote assets.

Sports updates are separate from `must_include` and `candidates`.
`prepare_delivery` keeps sports outside `max_delivery_items` automatically.

### Prepared delivery

Preparation makes no network requests. It renders saved selection evidence and
run settings, not current configuration.

`candidate_slots` is the maximum number of candidate indexes accepted by
`prepare_delivery`. Candidate indexes are zero-based positions in the returned
`candidates` array. They must be unique and in range. The first successful
`prepare_delivery` call persists the run's only plan. Before confirmation, an
identical retry returns that plan, while different indexes are rejected. The plan's
`message`, `text`, and `html` are complete transport bodies in Markdown, plain
text, and HTML, respectively.
Required items can exceed `max_delivery_items` without reducing `candidate_slots`.
Consumers must send prepared bodies unchanged. Each
`prepared_items` entry includes its source `kind`. Sports evidence remains
auditable but does not enter normal-item recent suppression. Plans retain
`run_item_ids` as strings that link normal prepared items to immutable collection
evidence. Sports updates carry an empty reference list.

### Recent context

`paths.data_dir`, `recent_sent`, aggregate `suppressed`, and `previous_briefs`
remain available. Recent brief context supports editorial selection. Aggregate
suppression includes same-run evidence. Confirmation returns `final_answer`
with the current brief and recorded prior messages.

## State and retries

Durable configuration writes require operator approval.

Durable `run_brief` calls against the same database serialize collection and
evidence publication with a file lock. Unix uses the database inode; Windows uses
a lock sidecar beside the canonical database path so locking cannot block SQLite's
own handle. A waiting call reads configuration and markers after the earlier call
finishes. Process exit releases the lock. Dry runs do not take this lock.

`run_brief` publishes Required latest-seen markers, fetch evidence, health state,
run items, and delivery context in one transaction. Interruption before that
commit changes none of them and leaves only a `running` run row. The commit can
still happen before a caller receives the result. Automatic retry after an interruption or uncertain
outcome is unsafe. The caller saves the result, chooses candidate indexes, and
calls `prepare_delivery`. The prepared plan survives interruption and supplies
complete transport bodies. Only after transport acceptance does the caller
invoke `confirm_delivery` with that plan ID. The runner does not send email.

`delivery_message_scope` is `current_brief_only`. Transport uses the immutable
prepared bodies, not the `final_answer` history wrapper. `confirm_delivery` is
retry-safe with the same database and `delivery_plan_id`. An identical retry
returns the existing delivery. The runner rejects an unknown plan or a supplied
`run_id` that does not match. A delivered run cannot create a new plan.
`record_delivery` is no longer an action. Database corruption or an incomplete
idempotency record remains an exit-1 runtime error. If reading history fails after
confirmation commits, the runner reports exit 1 rather than returning incomplete
history. Repair the storage failure, then retry the same plan; do not resend its
transport bodies. An exit-1 configuration write can also have committed before
a result read or output failure; inspect configuration before retrying.

Result JSON can contain local paths, source URLs, brief text, and delivery
history. Do not treat raw requests or results as telemetry-safe.

## Optional-news admission

Before optional candidates are offered, the runner drops sports headlines with
promotional free-stream or decorated livestream wording, routine sports watch
guides, and optional news URLs
whose decoded query values start with `data:` or `javascript:`. Compatibility
Unicode folding catches common decorated stream headlines. These are narrow
spam signals, not a general classifier or publisher verification. Normal match
reporting and news about streaming remain eligible for editorial judgment.

Exclusions appear in `suppressed` and durable archive dropped rows with reasons
`promotional_livestream`, `sports_watch_guide`, `embedded_loader_url`, or
`source_candidate_cap` (when a source exceeds the per-source candidate cap of 15
for sports or 30 for other sections, retaining the newest items). Publication-window counts
still describe date eligibility before admission. Required feeds, structured
sports schedules, stored delivery plans, and their replay are unchanged.

## Storage selection

Path precedence is explicit `--db`, `SIFTWIRE_DATABASE_PATH`, then the SiftWire
default of `${XDG_DATA_HOME:-~/.local/share}/siftwire/siftwire.sqlite`.
`XDG_DATA_HOME` is honored only when absolute. Newly created database
directories and files are owner-only. Existing explicit parent directories
retain their permissions. All commands that open storage can initialize an empty
database, including inspection and archive reads. Runners with
`rss-release-routing/v1` also transactionally upgrade unmodified schema-1 and
schema-2 databases to schema 3 by adding empty release URL prefix lists (from
schema 1), the HTTP conditional-GET validator cache table, and query indexes.
Existing configuration,
markers, runs, plans, and delivery evidence are retained. Modified or unknown
schemas are rejected before a read/write connection opens. Back up the database
before upgrading; older runners cannot open schema 3, so downgrading requires
the pre-upgrade backup.

Formats predating v0.9.0 remain unsupported; use a fresh database for that
compatibility reset. Keep the old database and matching released runner for
historical reads.
