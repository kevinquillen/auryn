# ADR-009: Incremental Session Cache and Background Indexing

* Status: accepted
* Date: 2026-12-02

## Context

Interactive startup parsed every discovered conversation before initializing
the terminal. Refresh repeated that work on the UI thread. Both operations
became slower as conversation history grew, even when most files were unchanged.

## Decision

Initialize and draw the UI before starting a single indexing worker. Load the
last cached snapshot on that worker, then discover sources and reuse summaries
whose file fingerprints match. Parse new or changed sources, prioritizing
recent files within provider discovery. Include supporting metadata files in
fingerprints and separate entries by parser version, settings, and provider
roots. Check fingerprints before and after parsing to avoid persisting a
summary while its source is changing.

Use SQLite with bundled SQLite for portable builds. Persist only normalized
metadata and bounded previews, retaining existing search behavior. Batch writes
in transactions and bound the result channel so indexing cannot enqueue
unlimited UI updates. Preserve filters, selection, and preview scroll as batches
arrive. Apply normal sorting, deduplication, and Gemini fork collapsing to both
cached snapshots and refreshed results. Quit and resume request cancellation
without waiting for indexing to finish.

Remove entries only when their source is confirmed missing. Rebuild missing or
corrupt databases, and fall back to scanning if the cache is unavailable. CLI
commands continue scanning source files directly. Persistent caching can be
disabled with `cache_enabled = false`.

## Security

The database belongs to Auryn and is never written into provider directories.
Restrict its directory and database permissions on Unix, reject links, bind SQL
parameters, and disable trusted schema. There is no listener or network service.
The cache is unencrypted and cannot protect against another process running as
the user or an administrator. Bounded previews may contain sensitive text;
document this and provide an option to disable persistence.

## Consequences

The UI becomes available before parsing finishes, and warm scans parse only
changed sources. Directory discovery and file metadata checks still grow with
history size. Cached sessions may be temporarily stale until refresh completes.
File watchers and append-offset parsing are deferred until measurements justify
their additional lifecycle and format-specific complexity.
