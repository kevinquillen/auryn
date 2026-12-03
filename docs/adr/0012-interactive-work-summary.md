# ADR-012: Interactive Work Summary Snapshots

* Status: accepted
* Date: 2026-12-03

## Context

The CLI report in ADR-011 supplies the aggregation engine for issue #18. The
interactive view needs to summarize all current matches without blocking on
aggregation, rescanning conversation files, or changing preview search rules.
The TUI still owns sessions and a prepared search index, including preview text.

## Decision

Add S and `/summarize [dimension]` to open a scrollable report over every
matching session. Preserve the session selection, filters, and preview scroll.
Esc or q closes the report, and Enter cannot resume a hidden session. Capture
the current result set without imposing the CLI's default date range.

Run each report on an independent background worker. After a successful index,
capture matching IDs and the published revision. In one SQLite read transaction,
validate that revision, populate a connection-local temporary ID table, and
aggregate only those IDs with the structured filters. Clear the SQL text filter
because the TUI has already applied fuzzy and preview search. Verify the final
session count against the captured result set.

If the saved index changed or cannot be used, capture matching metadata and
stage it in a private in-memory store on the worker. Use that same path during
indexing and when persistence is disabled. Share canonical metadata staging
and Gemini lineage rules instead of manufacturing sessions with empty previews.
Never rescan source conversations for this view.

Assign each request an identity so late completions cannot replace newer
reports or reopen a closed view. Dropping a worker sets its cancellation token;
SQLite's progress handler and staging checks observe it. Closing the view does
not join the worker. Retain only aggregate buckets after completion and render
only the visible rows, with scrolling represented by `usize`.

Treat reports as snapshots. Label partial scan captures and changed loaded
results, and let S explicitly rebuild. Do not continuously restart aggregation
as background indexing delivers more batches.

## Consequences

Interactive reports preserve list matching semantics across pages and work
without persistent storage. Aggregation and repository resolution run outside
the event loop. Capturing IDs or metadata still requires linear time and memory
in matching sessions; report memory grows with distinct aggregate groups.
Existing UI session and search memory remain unchanged. Database-backed list
pagination and full-conversation search remain separate work.
