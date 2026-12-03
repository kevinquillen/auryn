# Release and packaging

Auryn is distributed as prebuilt binaries on GitHub Releases, with Homebrew as a
secondary channel for macOS and Linux. Scoop is deferred. See
`docs/adr/0006-release-distribution.md`.

## Target platforms

Each release publishes archives for:

* macOS ARM64 (`aarch64-apple-darwin`)
* macOS x86_64 (`x86_64-apple-darwin`)
* Linux x86_64 (`x86_64-unknown-linux-musl`)
* Linux ARM64 (`aarch64-unknown-linux-musl`)
* Windows x86_64 (`x86_64-pc-windows-msvc`)

The Linux targets use musl, so the binaries are statically linked and run on any
distribution regardless of its glibc version. Linux targets build on native
x86_64 and ARM64 runners with `musl-tools`; `musl-gcc` compiles bundled SQLite
and Rust's bundled `rust-lld` links Auryn with its self-contained musl runtime.
macOS targets also use runners matching their architecture. Unix archives are
`tar.gz`, Windows archives are `zip`. Each archive
has a matching `.sha256` checksum file.

## Cutting a release

The tag is the trigger, and `Cargo.toml` is the source of truth for the version.
The release workflow's `verify` job fails if the tag does not match the
`Cargo.toml` version, so the two can never drift and a binary whose `--version`
disagrees with the release tag can never ship.

`main` is protected against direct commits, so the version bump goes through a
pull request; only the tag is pushed directly, which branch protection does not
restrict.

1. On a branch, bump the `version` in `Cargo.toml`, run `cargo check` to update
   the package version in `Cargo.lock`, and move the relevant `CHANGELOG.md`
   entries into a new dated section. Commit both Cargo files and the changelog,
   then open a pull request and merge it.
2. Tag the merged commit on `main` and push the tag:

   ```bash
   git checkout main && git pull
   git tag v0.1.0
   git push origin v0.1.0
   ```

Pushing a `v*` tag triggers `.github/workflows/release.yml`, which verifies the
version, builds every target, attaches the archives and checksums to a GitHub
Release, publishes the Homebrew formula, and publishes the crate to crates.io.
The formula version and download URLs derive from the tag automatically; no
manual editing of the formula is required.

## Continuous integration

`.github/workflows/ci.yml` runs on pushes and pull requests: formatting check,
clippy, and the test suite on Linux, macOS, and Windows. A separate job runs all
test targets with Rust 1.88.0 and the committed lockfile to verify the minimum
supported version declared in `Cargo.toml`. Release builds continue using stable
Rust. CI also builds all five
release targets using `.github/actions/build-release`, the same composite action
used by the release workflow. That action builds the optimized binary, runs the
SQLite cache integration tests on the target, runs `--version`, and checks that
Linux binaries have no dynamic interpreter or shared-library dependencies.

## Source of truth

The hand-maintained `.github/workflows/release.yml` is the single source of truth
for releases. It verifies the version, builds every target, publishes the GitHub
Release, publishes the Homebrew formula, and publishes the crate to crates.io,
without any extra tooling.

cargo-dist is an alternative that generates an equivalent workflow and publishes
a Homebrew formula from `Cargo.toml` metadata. It is not configured in this
repository. To adopt it instead, install cargo-dist, run `dist init` (which adds
its config and generates the workflow), and remove the hand-maintained workflow
and the formula template so there is one source of truth.

## crates.io

The crate is published to crates.io by the `publish-crate` job in `release.yml`,
so `cargo install auryn` works without a local checkout. One-time setup:

* Create a crates.io account and an API token (Account Settings, API Tokens).
  Scope it to publishing; after the first publish you can restrict it to the
  `auryn` crate.
* Add the token as a secret named `CARGO_TOKEN`. The job runs in a `crates.io`
  GitHub environment, so add it there (or as a repository secret); you can also
  require a reviewer on that environment to gate publishing.

The first release claims the `auryn` name, and each version is published once, so
a tag whose version was already published will fail the publish step.

## Homebrew

The Homebrew formula installs the macOS and Linux archives from the GitHub
Release, from a tap repository named `kevinquillen/homebrew-tap`. One tap repo
holds the formulas for any number of projects, in `Formula/`.

The formula is published automatically by the `publish-homebrew` job in
`release.yml`. On each release it reads the checksums the build jobs produced,
fills the version and the four SHA-256 values into `packaging/homebrew/auryn.rb`,
and commits the result to the tap. Two one-time prerequisites:

* Create the public repo `kevinquillen/homebrew-tap`.
* Add a secret named `HOMEBREW_TAP_TOKEN` to this repository: a fine-grained
  Personal Access Token scoped to only `homebrew-tap` with `Contents: write`.
  The default `GITHUB_TOKEN` cannot push to a separate repository, so this
  cross-repo token is required.

Prerelease tags (any tag containing a hyphen, such as `v0.0.0-test1`) skip the
formula publish, so they can be used to dry-run the build without touching the
tap.

```bash
brew install kevinquillen/tap/auryn
```

## Windows

Windows users download the `.zip` from the GitHub Release and put `auryn.exe` on
their `PATH`. When the cargo-dist flow is used, the PowerShell installer offers a
one-line install.

## Scoop (deferred)

Scoop support is deferred. It would require a separately maintained bucket
repository (for example `kevinquillen/scoop-bucket`), and cargo-dist does not
publish Scoop manifests, so the manifest would be updated per release. A future
template is kept in `packaging/scoop/auryn.json`. If added later, install is:

```powershell
scoop bucket add kevinquillen https://github.com/kevinquillen/scoop-bucket
scoop install auryn
```

WinGet is an alternative worth considering instead of Scoop, since it ships with
Windows and reaches all users.
