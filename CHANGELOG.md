# Changelog

All notable changes to Auryn are documented here. The format is based on Keep a
Changelog, and this project adheres to Semantic Versioning.

## [v0.3.0] - 2026-12-03

### Added

* Work summaries by day, week, month, project, repository, or provider, with
  text, Markdown, and JSON output. Includes whole-session message totals,
  attributed day counts, and session span labeled as not time worked.
* Interactive work summaries through S and `/summarize [dimension]`, covering
  all filtered results across pages with background aggregation, cancellation,
  scrolling, and partial-snapshot indicators. Completes
  [#18](https://github.com/kevinquillen/auryn/issues/18).
* Shared date, project, and provider selection flags for `list`, `filter`, and
  `search`, alongside the `summarize` command's explicit cached-report mode.
* Disposable SQLite session caching and queryable metadata snapshots, with
  background startup indexing, incremental refresh, and a `cache_enabled`
  configuration setting.
* `AURYN_CONFIG_DIR` and `AURYN_CACHE_DIR` overrides for portable configuration
  and cache locations.

### Performance

* Reuse prepared search fields across interactive queries.
* Stream provider results and cache replay in bounded batches, keeping the
  interface responsive during indexing and avoiding duplicate full lists in
  the indexing worker.
* Aggregate work reports in SQLite without loading conversation previews;
  render only visible group rows in the interactive summary.

### Changed

* Raise the minimum supported Rust version to 1.88 and validate it in CI.
* Bundle SQLite in native release builds across Linux, macOS, and Windows.

### Security

* Restrict cache directory and database permissions on Unix and validate cache
  paths against unsafe links. The index remains local and disposable.

## [v0.2.0]

### Added

* `export` subcommand: write a session's full conversation as Markdown or JSON,
  to stdout or a file.

## [v0.1.1]

* GitHub Copilot CLI provider.

## [v0.1.0]

### Added

* Core models, TOML configuration, and platform path handling.
* Provider plugin system with a normalized session model.
* Claude Code, OpenAI Codex CLI, and Gemini CLI providers.
* Synthetic fake provider for development and architecture validation.
* Ratatui terminal interface: session table, independently scrolling preview
  pane, slash-command framework, help and details overlays, provider cycling,
  and terminal-native color accents.
* Resume hand-off that launches the provider's native CLI attached to the
  terminal and returns its exit code.
* Command-line interface: `list`, `filter`, `search`, `resume`, `doctor`, and
  `config` subcommands, with `--json` output.
* Fuzzy metadata search and substring content search with ranked results.
* Release distribution configuration for GitHub Releases and Homebrew (Scoop
  deferred).

### Fixed

* Codex sessions: injected AGENTS.md and environment context are excluded from
  the session name, count, and preview.
* Gemini sessions: streamed message rewrites are de-duplicated by id, and fork
  lineages created on resume are collapsed in the list.
* Gemini parsing truncates message text at storage time, bounding memory.
* README: clarified that search covers recent preview turns, not the full
  transcript.

### Security

* The resume working directory read from untrusted session files is canonicalized
  and required to be an existing directory before use; otherwise the provider CLI
  launches in the inherited directory rather than an attacker-influenced one.
* `preview_turns` and `max_file_bytes` from configuration are clamped to hard
  ceilings, so a hostile or mistaken config cannot drive heavy CPU or memory use.

### Performance

* Resume builds its command from the already-selected session in the TUI and
  scans only the relevant provider on the command line, avoiding a full re-scan.
