# Configuration

Auryn reads a single TOML configuration file. Every setting has a default, so a
missing file is never an error; a malformed file is a hard error so you can fix
it rather than run with wrong settings.

## Location

The file lives in the platform configuration directory, resolved with
`directories::ProjectDirs`:

| Platform | Path |
| --- | --- |
| Linux | `~/.config/auryn/config.toml` |
| macOS | `~/Library/Application Support/Auryn/config.toml` |
| Windows | `%APPDATA%\Auryn\config.toml` |

Print the exact path with:

```bash
auryn config path
```

## Managing the file

```bash
auryn config path    # print the config file path
auryn config print   # print the effective configuration as TOML
auryn config init    # write a default config file if none exists
auryn config edit    # open the config file in $EDITOR (or $VISUAL)
```

## Settings

```toml
# Persist session metadata and bounded previews for faster interactive startup.
cache_enabled = true

# Number of recent conversational turns kept per session preview.
preview_turns = 6

# Maximum bytes Auryn will read from any single session file. Files larger than
# this are skipped. Default is 16 MiB.
max_file_bytes = 16777216

[providers.claude]
enabled = true
# Optional override for the scan root. When unset, the platform default is used.
# root = "/custom/path/to/.claude/projects"

[providers.codex]
enabled = true
# root = "/custom/path/to/.codex/sessions"

[providers.gemini]
enabled = true
# root = "/custom/path/to/.gemini/tmp"
```

Unknown keys are tolerated, so a configuration written by a newer version of
Auryn does not break an older one.

`preview_turns` and `max_file_bytes` are clamped to hard ceilings when the
configuration is loaded (100 turns and 256 MiB respectively), so an unreasonable
value cannot drive heavy CPU or memory use during scanning.

## Session cache

Interactive startup and refresh run indexing on a background worker. Cached
sessions appear first, and new or changed conversations are added in batches.
Unchanged conversation files are not reparsed. Provider supporting files, such
as Copilot's `workspace.yaml` and Gemini's `.project_root`, are also checked for
changes. Parser versions, configuration, and resolved provider roots separate
cache entries. Deleted sources are removed after indexing confirms they no
longer exist. A cached session can briefly be stale while refresh is running.

Cached rows and parsed sessions reach the UI in bounded batches. The indexing
worker does not retain a second complete session list. The UI still loads all
session summaries and previews into memory for browsing and search.

Successful indexing also publishes a separate metadata snapshot in the same
database. It supports provider, exact project path, and date queries without
reading previews. An interrupted or incomplete scan leaves the last completed
snapshot intact. This is the foundation for reporting and database pagination;
those user-facing features are not enabled yet. See
`docs/adr/0010-queryable-session-metadata.md` for the storage and filter rules.

The SQLite database lives in the platform cache directory:

| Platform | Default path |
| --- | --- |
| Linux | `~/.cache/auryn/sessions.sqlite3` |
| macOS | `~/Library/Caches/Auryn/sessions.sqlite3` |
| Windows | `%LOCALAPPDATA%\Auryn\cache\sessions.sqlite3` |

Linux honors `XDG_CACHE_HOME`. The cache contains session metadata, source paths,
file fingerprints, and bounded conversation previews. It does not contain full
transcript copies. Preview content may still include secrets pasted into a
conversation; see `SECURITY.md` for the access limitations.

Set `cache_enabled = false` to prevent reading or writing this database. The UI
still indexes in the background. Disabling caching does not erase an existing
cache. To remove cached content, close all Auryn instances and delete the Auryn
cache directory shown above. A later launch recreates it if caching is enabled.
Deleting cache files does not guarantee secure erasure from backups or storage.

A missing, corrupt, or older cache without recency columns is rebuilt. If the
cache cannot be opened or updated, Auryn continues scanning without persistence
and shows a status message. Listing, searching, resume, and export continue
reading provider files directly. `summarize` refreshes the index first, or reads
its completed snapshot when explicitly requested with `--cached`.

## Environment overrides

`AURYN_CONFIG_DIR` selects the directory containing `config.toml`.
`AURYN_CACHE_DIR` selects the directory containing `sessions.sqlite3`. Nonempty
values override platform defaults on every supported OS; empty values are
ignored. The same cache permissions and link checks still apply. These are
useful for isolated test runs, separate profiles, and nonstandard installs.

For testing and non-standard installs, the scan root for each provider can be
overridden by an environment variable. The variable takes effect only when the
configuration does not set an explicit `root`.

| Variable | Effect |
| --- | --- |
| `AURYN_CLAUDE_DIR` | Claude scan root |
| `AURYN_CODEX_DIR` | Codex scan root |
| `AURYN_GEMINI_DIR` | Gemini scan root |
| `AURYN_FAKE` | When truthy, registers the synthetic fake provider |
| `AURYN_FAKE_DIR` | Directory of fake-provider session fixtures |

The fake provider is for development. It is registered only when `AURYN_FAKE` is
set, or as a fallback when no real provider is available.
