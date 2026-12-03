# Work summaries

`auryn summarize` groups discovered sessions into a work report using metadata
from the local SQLite index. It does not call an AI service, read full
transcripts for aggregation, or manage credentials.

```bash
auryn summarize
auryn summarize --last 30d --group-by week
auryn summarize --since 2026-08-01 --until 2026-08-28
auryn summarize --last 90d --group-by project
auryn summarize --last 30d --group-by repo
auryn summarize --last 7d --group-by provider
auryn summarize --format md --out weekly-report.md
auryn summarize --format json | jq '.totals'
auryn summarize --cached --last all --group-by provider
```

The default is the last seven local calendar days, including today, grouped by
day. `--last 4w` selects 28 calendar days including today. `--last all` removes
date bounds and includes undated sessions. Zero, negative, unsupported, or
out-of-range durations fail rather than being silently clamped.

## Selection and dates

`--since`, `--until`, `--last`, `--project`, `--provider`, and `--by` also work on
`list`, `filter`, and `search`. These commands have no default date restriction.

```bash
auryn list --last 30d --provider claude --json
auryn filter "migration" --since 2026-08-01 --project /work/client
auryn search "config" --last 4w --by began
```

Provider and project filters are exact. Use the project path recorded by the
provider, as shown in `auryn list --json`. Path component normalization handles
redundant separators and interior `.` components, but does not resolve symlinks,
expand `~`, or search project names by substring. Text search retains its
existing fuzzy metadata and substring preview matching.

Dates use the machine's local timezone and its historical daylight-saving
rules. A date-only `--since 2026-08-01` includes that day's beginning; a
date-only `--until 2026-08-28` includes the whole final day. Local dates need
not be 24 hours long. A skipped or repeated midnight uses the first existing
instant at or after that boundary. RFC 3339 timestamps use their explicit
offsets: `--since` is inclusive and `--until` is exclusive.

Do not combine `--last` with `--since` or `--until`. An explicit date bound
replaces the summary command's default seven-day window. JSON exposes resolved
UTC boundaries as `range.since` and `range.until_exclusive`.

Every selected session belongs to exactly one bucket, based on last-used time.
`--by began` uses its start time instead. If the selected timestamp is missing,
the other timestamp is used. Undated sessions are excluded by date bounds and
otherwise appear in an explicit undated bucket for calendar groupings.

## Grouping and metrics

The available dimensions are `day`, `week`, `month`, `project`, `repo`,
`provider`, and `none`. Weeks begin on Monday and use ISO week numbering,
including the ISO year at New Year boundaries. Calendar buckets sort
chronologically, with undated sessions last. Other groupings sort by session
count, with stable key ordering for ties.

Each bucket includes session and message counts, distinct project and provider
counts, and the number of attributed calendar days. Totals calculate distinct
projects, providers, and days over the whole selection; distinct counts cannot
generally be summed across buckets. Bucket session and message counts always
sum to the corresponding totals.

`repo` resolves each distinct project and shared ancestor once. It follows
Git's `.git` file and `commondir` pointers to combine linked worktrees with the
main checkout. Nested repositories remain distinct. Git directories with a
nonstandard location use their common directory as the group identity. Missing
or invalid repository information falls back to the project path. A missing
project has its own bucket. Detection reads bounded metadata files and never
invokes Git or executes repository configuration.
Repository identities reflect current filesystem metadata, not a historical
snapshot of the checkout layout.

Messages are lifetime counts for the selected sessions, not messages sent
within the reporting range. `attributed_days` counts the dates chosen by
`--by`, not every day a conversation was active. The span from earliest session
begin to latest use is explicitly not time worked. Reports do not estimate
hours, tokens, costs, or attention.

## Freshness, output, and storage

Normal reports refresh the index before aggregation. Discovery, fingerprint
checks, and parsing new or changed files still take time; unchanged files reuse
the preview cache. Refresh currently deserializes cached session previews one
at a time. Aggregation itself operates only on typed metadata and retains
groups rather than conversation bodies or complete session lists.

`--cached` reads the last completed snapshot without scanning conversation
files. Output includes its indexing timestamp and marks it as cached. A cached
report requires caching to be enabled and a completed snapshot for the current
configuration. Repository grouping can still read Git marker files.

If persistent indexing is unavailable, a normal report retries using an
in-memory metadata index and includes a warning. With `cache_enabled = false`,
reports use memory without opening persistent storage. A provider failure that
prevents a complete refresh fails the command rather than silently reporting
old totals. `--cached` is the explicit way to request a previous snapshot.

Text is the default format. Markdown and JSON use `--format md` and
`--format json`. Output goes to stdout unless `--out` names a file. JSON contains
`range`, `group_by`, `by`, `timezone`, `indexed_at`, `cached`, `totals`, `buckets`,
and `warnings`. JSON excludes previews and per-session lists. Human output
escapes terminal controls and Markdown label syntax. Closed stdout pipes exit
successfully; other write failures return a nonzero status.

The index is disposable. Deleting source conversations and refreshing removes
them from future reports; this is not a permanent activity ledger. The database
permissions and privacy limitations described in `SECURITY.md` still apply.

## Interactive summaries

In the TUI, press S to summarize the current filtered results by day, or use:

```text
/summarize
/summarize week
/summarize project
/summarize repo
/summarize provider
```

All CLI grouping dimensions are supported, including `month` and `none`.
The TUI includes every matching session across all pages, using the same fuzzy
metadata and preview text search as the list. It has no additional seven-day
default: without filters, it summarizes all loaded sessions. Dates use the
system-local timezone and last-used attribution with begin as a fallback.

Reports run on a background worker. While a report builds, Esc or q returns
immediately to the list and cancels the job. Enter in the summary view does
not resume a hidden conversation. The current filter, selected session, and
preview scroll are retained when returning to the list.

Use arrows or j/k to scroll rows, PageUp/PageDown or Ctrl-u/Ctrl-d to scroll a
page, and Home/End or g/G to reach the first/last group. S rebuilds the current
grouping after completion. `/summarize <dimension>` changes the grouping.
Filter commands return to the list; R returns and refreshes conversations.

Each report is a captured snapshot. The view labels reports captured during
indexing or after a failed scan as potentially incomplete. It also indicates
when loaded results change; press S to rebuild. Opening a summary does not
scan conversation files again or refresh the index. Repository grouping can
read bounded Git marker files as described above.

After a successful index, reports aggregate from the saved metadata snapshot,
using matching session IDs and checking its revision. If another Auryn process
changes the index, it falls back to the current loaded results. During indexing,
with caching disabled, or when the saved index is unavailable, only matching
metadata is copied into a private in-memory SQLite store on the worker. Preview
text is never copied into the report job or its temporary store. This fallback
does not persist data when caching is disabled.

Capturing IDs or fallback metadata takes time and memory proportional to the
number of matches. Aggregation runs off the UI thread, and rendering visits
only the visible group rows. Reports retain all aggregate groups, so many
distinct projects still increase report memory. The TUI continues to retain
its session list and search index; this feature does not replace those with
database-backed pagination.

## Performance validation

Run `cargo bench --bench summary` for 10,000, 50,000, and 100,000 sessions, or
set `AURYN_BENCH_SESSIONS` to select a size. Each grouping runs in its own
process. The corpus has bounded previews, shared projects, and one unique
project per three sessions. Measurements include aggregation time, JSON
streaming time, result bucket count, and Linux peak resident memory.

The benchmark seeds the preview cache outside measured processes. It measures
the metadata report path, not source discovery, index refresh, UI state, or
preview search fields. Reports with more distinct groups inherently return
more rows and use more memory. Timings are informational rather than CI
thresholds.

An isolated release-build terminal smoke test with 5,000 synthetic Claude
sessions selected 1,667 preview-only matches. The daily report appeared in about
52 ms; grouping those matches into 1,667 distinct projects took about 57 to
60 ms, with similar timings for saved-index and cache-disabled paths. This
includes event-loop polling and rendering on the test machine, after initial
indexing. Navigation, terminal resize, cancellation, and partial snapshots were
also exercised. Automated tests cover reaching the final row of 70,000 groups
without imposing timing thresholds.
