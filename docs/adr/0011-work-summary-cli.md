# ADR-011: Work Summary CLI

* Status: accepted
* Date: 2026-12-03

## Context

Issue #18 proposes work reports by calendar period, project, repository, or
provider. ADR-010 established canonical queryable metadata without preview
payloads. Reports should use that index and keep memory proportional to their
result groups rather than loading every conversation into Rust collections.

## Decision

Add a `summarize` CLI command with text, Markdown, and JSON output, to stdout or
a named file. Share structured date, provider, and project selection with
`list`, `filter`, and `search`. Preserve existing search scoring and listing
output. Leave the interactive summary view for a separate PR.

Aggregate counts and distinct sets in SQLite. Register connection-local scalar
functions for local calendar dates and calendar bucket starts; use Chrono's
system-local historical timezone rules rather than applying today's offset to
older dates. Reporting queries and their snapshot marker share a read
transaction. Keep only aggregate groups in Rust and stream their output.

Attribute each session once using last-used, with begin as a fallback. Allow
`--by began` to reverse that preference. Default summaries cover the last seven
local calendar days including today. Date-only upper bounds include that date
through its next local boundary; timestamp upper bounds remain exclusive.
Weeks begin Monday and use ISO week years. Calendar conversion handles skipped
and repeated midnights using the first existing instant at the boundary.

Expose whole-session message totals and attributed day counts. Label lifecycle
span as not time worked. Do not claim per-period message activity, hours,
tokens, cost, or every active day from session-level timestamps.

Normal reports refresh first. `--cached` explicitly requests the last completed
metadata snapshot without reading conversation files. Reports show completion
time and freshness mode. Unavailable persistence triggers a fresh in-memory
retry, respecting disabled caching. If provider failures prevent a complete
report, fail instead of serving an old snapshot implicitly.

Repository grouping resolves distinct projects and caches ancestor lookups.
Follow bounded `.git` and `commondir` files to identify linked worktrees, without
executing Git or repository configuration. Fall back to the project path when
repository metadata is missing or invalid. Repository grouping may read Git
markers even in cached mode.

Add optional `AURYN_CONFIG_DIR` and `AURYN_CACHE_DIR` directory overrides for
portable test isolation and nonstandard installs. Preserve existing platform
defaults and database security checks. Add `chrono-tz` only as a development
dependency for portable DST tests; normal binaries use the existing Chrono
local-time support.

## Consequences

The CLI can report across providers with consistent filters and no model calls.
Aggregation avoids preview reads and full session lists. Refresh still uses
the existing bounded provider/cache scan path and may dominate command latency
for large histories. Cached reports expose that tradeoff explicitly.

Result memory grows with distinct groups, including high-cardinality project
or repository reports. The database remains a disposable index rather than an
archive. The UI's session ownership and memory use are unchanged in this PR.
