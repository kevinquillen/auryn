# Security Policy

## Security model

Auryn is a local-first, read-only session browser. Its security posture is
documented in `docs/adr/0007-security-model.md`. In summary, Auryn:

* never accesses provider credential stores or transmits credentials or API keys
* never modifies provider configuration or session files
* never transmits or proxies session data
* treats every session file as untrusted input: it bounds file sizes, validates
  parsed data, and skips malformed content rather than trusting it
* never executes commands found inside session metadata
* spawns provider commands argument by argument, never through a shell

Auryn reads provider session storage only. It does not write to any
provider-owned path.

## Local session cache

The interactive browser stores session metadata and bounded conversation
previews in a disposable SQLite database in the user's platform cache
directory. Conversation text may include pasted secrets, so this database
should be treated as sensitive. Full transcripts are read from provider files
only when requested for export.

On Unix, Auryn creates or restricts the cache directory to `0700` and the database
to `0600`, rejects symbolic links for the cache directory and database, and
rejects databases with multiple hard links or ownership different from the
cache directory. On Windows, access depends on the account directory's inherited
ACLs. SQLite queries use bound parameters, defensive mode is enabled, trusted
schema is disabled, and Auryn does not enable extension loading or expose a
database network service.

The cache is not encrypted. Programs running under the same account, root or
administrators, and anyone able to read an unlocked disk or backup may be able
to read it. Filesystem permissions are not a defense against a compromised user
account. Use full-disk encryption for protection of a powered-off device, and
set `cache_enabled = false` if conversation previews should not be persisted.
Disabling caching leaves existing files in place; removal instructions are in
`docs/configuration.md`.

## Reporting a vulnerability

If you discover a security issue, please report it privately rather than opening
a public issue. Use GitHub's private vulnerability reporting for this repository
(Security tab, Report a vulnerability), or contact the maintainer directly.

Please include:

* a description of the issue and its impact
* steps to reproduce, or a proof of concept
* affected version or commit

You can expect an acknowledgement within a few days. Please give a reasonable
amount of time for a fix before any public disclosure.

## Supported versions

Auryn is pre-1.0. Security fixes are applied to the latest release.
