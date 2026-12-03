# ADR-010: Queryable Session Metadata

* Status: accepted
* Date: 2026-12-03

## Context

The preview cache avoids reparsing unchanged conversations, but querying its
serialized sessions still reads preview text. Work summaries and future UI
pagination need filters and counts that operate on small metadata rows.
Counting cache sources directly would include duplicate session IDs and Gemini
forks that Auryn normally hides.

## Decision

Keep the existing source fingerprint and preview cache. Add a separate
`session_metadata` table in the same private SQLite database, with typed IDs,
provider, native ID, name, project path, begin and last-used timestamps, message
count, and source path. Queries do not join preview payloads. The source path
identifies where a future preview loader can retrieve a conversation; it is not
a promise that a mutable preview payload belongs to the same snapshot.

Store timestamps as seconds and nanoseconds. Share the structured `Filter`
between in-memory search and metadata queries. Provider matching is exact.
Project matching uses Rust path component equality, without filesystem
canonicalization, case folding, or resolving symlinks. Persist a normalized
project key for indexed equality. Date ranges are half-open UTC intervals:
`since` is inclusive and `until` is exclusive. The selected date defaults to
last-used, falling back to begin; selecting begin reverses that preference.
Undated sessions remain visible unless a date bound excludes them. Local
calendar parsing and DST boundaries belong to the later reporting command.

Text queries retain existing fuzzy metadata and substring preview matching in
the search layer. Metadata-only queries explicitly reject nonempty text
queries, so they cannot silently change search semantics.

Use indexes for recency, provider, project, combined project/provider, and each
effective date. Constrain the indexed seconds expression directly and apply
nanosecond checks at the boundary. Select a page of IDs from indexes before
retrieving its metadata rows. Limit pages to 1000 rows, and also support
streaming with early termination. Offset pagination remains linear in the
offset, although it skips metadata row retrieval for discarded IDs.

Stage provider results in connection-private temporary tables, in batches of
128 records or approximately 512 KiB of text. Persistent stores use SQLite's
file-backed temporary storage; disabled persistence uses an entirely in-memory
store. Stage no conversation previews. Normalize Gemini lineages first, keeping
the newest last-used timestamp and the first discovered candidate on a tie.
Then deduplicate IDs by recency and name. Give final metadata ordering an ID
tie-breaker for stable pagination when date and name are equal.

Publish only after the provider scan succeeds and cancellation has been checked.
Apply additions, changes, and removals together with the snapshot marker in one
transaction. Update existing rows only when their metadata differs. Failed,
abandoned, or incomplete refreshes leave the previous snapshot intact. A global
revision check prevents an overlapping refresh from replacing a newer completed
snapshot. Publication may encounter ordinary SQLite lock contention and report
failure; it never exposes a partial set of metadata rows.

The snapshot marker records completion time, revision, and session count. An
empty completed snapshot is distinct from an index that has never completed.
Reports can hold a read transaction through `read_snapshot` to keep the marker,
counts, and result queries on the same revision. Individual query methods also
remain available for callers that need just one result.
Only the current configuration scope is retained after successful publication,
matching the disposable source cache. Its revision survives scope changes so
concurrent scans cannot bypass the publication guard.

Use `PRAGMA user_version` for additive metadata schema migrations. The first
migration preserves existing preview cache entries. Reuse the cache's database
permissions, link rejection, defensive mode, and corruption recovery. An
unavailable or unsupported metadata store does not stop progressive UI loading.

## Consequences

Filtering, counting, paging, and streaming metadata do not deserialize previews.
The indexing worker retains bounded metadata batches and SQLite buffers rather
than another history of previews. Temporary storage and normalization still
scale with source count. Normalization and publication run on the worker.
Refreshing currently consumes the existing provider/session stream, including
deserialization of cached previews. The metadata query path does not incur
that work.

This establishes storage and query APIs for work summaries and lazy UI loading;
it does not add a reporting command or switch the UI to database pagination.
The UI still retains its existing session and prepared search state. Existing
CLI commands continue scanning provider files directly.

Metadata remains a disposable index, not a permanent activity ledger. Message
counts describe whole sessions, not messages within a reporting interval. Begin
and last-used timestamps cannot establish time worked or every active day.
Repository detection, report rendering, and calendar grouping are later work.
