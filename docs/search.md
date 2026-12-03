# Search and filtering

Search is a first-class feature and runs entirely in memory over the scanned
sessions. See `docs/adr/0005-search-strategy.md`.

## How matching works

A query is split into whitespace-separated terms, and matching is conjunctive:
every term must match. Each term is matched two ways:

* Session metadata (name, provider, project path) is matched fuzzily, so short
  or mistyped queries still find a title. The fuzzy score ranks the best title
  matches first.
* Conversation content (the preview turns) is matched as a case-insensitive
  substring, which is equivalent to grep and avoids the noise of fuzzy
  subsequence matches across large transcripts.

A term that matches metadata contributes its fuzzy score; a term that matches
only content contributes a floor score. Results are ranked best first, so title
matches sort above content-only matches. With no query, results keep their
recency order.

All matching is case-insensitive.

The TUI prepares metadata and lowercase preview text when sessions load, then
reuses those fields across queries. Background batches and refreshed snapshots
update searchable fields only when their source values change and remove entries
for sessions dropped from the list. Query terms are prepared once per search;
empty and provider-only filters preserve incoming order without scoring or sorting.
The prepared fields add an in-memory copy of preview text and metadata and do
not expand what is persisted in SQLite. Search still covers bounded previews.

## Command line

```bash
auryn filter "open tasks"
auryn search "config"        # alias for filter
auryn filter "drpl" --json   # fuzzy: matches a "Drupal" title
auryn list --last 30d --provider claude --json
auryn filter "migration" --since 2026-08-01 --project /work/client
```

`list`, `filter`, and `search` share date, exact provider, and exact project
selection with `summarize`. They retain their unrestricted date range when no
date flag is supplied. `--by began` selects by start time instead of last-used.
See `docs/summarize.md` for local calendar boundaries, inclusive date-only
`--until`, exclusive timestamp bounds, and duration syntax. Structured flags
compose with the existing fuzzy and preview text matching rules.

## In the TUI

Press `/` to open the command line, then type a slash command:

```text
/filter <text>      filter by text
/provider <name>    show only one provider (or "all")
/clear              clear all filters
/refresh            rebuild the session index
/summarize [group]   summarize every matching session across all pages
/help               toggle help
```

A `/` entry whose first word is not a known command is treated as a quick filter,
so `/drupal` filters by "drupal". Press P to cycle the provider filter directly.

Press Enter to apply the query, with the best matches first.

Press S for a daily summary of the current results. `/summarize` also accepts
`day`, `week`, `month`, `project`, `repo`, `provider`, or `none`. The report
includes every match, including preview-only text matches, rather than just
the visible page. See `docs/summarize.md` for summary navigation and freshness.

## Future work

Regular expressions, boolean queries, and a persistent full-text index are
possible future enhancements behind the same search API.

## Measuring performance

Run `cargo bench --bench search` to compare preparing fields per query with
reusing the interactive index over 10,000 synthetic sessions. The benchmark
checks result parity and reports index preparation time and average query time.
Set `AURYN_BENCH_SESSIONS` to change the session count. Timings are informational;
automated tests check behavior without timing thresholds.

Run `cargo bench --bench history` to measure 50,000 sessions loaded as a cached
snapshot and through batches with an active text filter. Each scenario runs in a
separate process and reports JSON with loading time, query time, the slowest
filtered update, and resident and peak resident memory on Linux. Memory readings
are `null` on platforms without `/proc/self/status`. `AURYN_BENCH_SESSIONS` also
controls this benchmark's session count.

Total loading time includes constructing the synthetic sessions. Snapshot
preparation and per-batch timings isolate session-state updates.

The history benchmark holds one session corpus plus its prepared search fields.
It checks that incoming and changed conversations update the active filter.
These measurements cover the UI's session and search state; they exclude file
parsing, SQLite buffers, background-worker batches, and terminal rendering, so
they are not a bound on the complete application's peak memory usage.

Run `cargo bench --bench cache` to compare collecting an entire SQLite snapshot
with streaming the same cached rows. It seeds 50,000 summaries outside the
measured processes, checks session and preview byte totals, and reports replay
time and Linux peak resident memory for each scenario. Set
`AURYN_BENCH_SESSIONS` to change the history size. This isolates cache replay;
it excludes UI state, prepared search fields, file discovery, and parsing.

Run `cargo bench --bench metadata` to measure metadata indexing and queries over
10,000, 50,000, and 100,000 sessions. It seeds preview payloads outside the
measured processes, then measures initial and unchanged metadata refreshes,
streaming, selective date counts, combined project/provider counts, unique
project lookups, and first and deep pages. The corpus mixes shared projects
with one distinct project per three sessions. Each scenario runs separately and
reports Linux peak resident memory. `AURYN_BENCH_SESSIONS` overrides the dataset
sizes. Metadata queries
exclude preview payloads; refresh timing includes constructing synthetic
sessions and staging their metadata, but excludes provider discovery, file
parsing, and preview cache writes. SQL query-plan tests verify indexed searches;
benchmark timings are informational rather than CI thresholds.
