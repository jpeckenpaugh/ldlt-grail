# ldlt-grail

**GRAIL — Git Repository Anchor Index Layer** is a deterministic temporal index
for Git. Point it at a local repository or a cohort of repositories, choose an
observation horizon, and inspect how the code settled over time.

**Live web demo:** <https://grail.lodolite.net/>

The Rust workspace contains a portable temporal state machine and a native host
with a CLI, persistent index, structural measurement orchestration, and an
embedded browser viewer. Git history is read with Git plumbing only; project
code is never executed. Measurements are attributed to an immutable commit,
extractor version, rules hash, and graph format, and missing data is reported as
unknown rather than zero.

## Install

Requires Rust (2021 edition) and `git` on `PATH`.

```sh
cargo install grail
```

From a checkout of this repository, you can also install the workspace binary
directly:

```sh
cargo install --path crates/grail
```

## Quickstart

```sh
grail build .
grail demo
```

`grail build .` walks the repository's history (committer time, UTC), writes a
temporal index to `PATH/.grail/index.json`, and measures the HEAD commit's
structural graph with gfy. `grail demo` loads the nearest `.grail/index.json`
from the current directory upward, serves the embedded viewer on a loopback
port, and opens the browser. Use `grail demo --no-open` to skip opening it.

## How anchors work

- Commits are ordered by committer time (UTC), with author time retained.
- A gap greater than or equal to the chosen resolution starts a new **burst**.
- Each burst settles into one **anchor** at its last commit.
- Anchor periods tile the timeline, including the opening burst. Change the
  resolution at any time: `1h`, `1d`, `2d`, `7d`, `30d`, or `90d`.

Two query modes are available: `settled` selects the anchor whose period
contains the requested instant (a settled anchor may postdate that instant
inside the opening burst), while `exact` selects the latest revision at or
before the instant.

## Cohort manifests

Manifests select a cohort of repositories and a revision policy, and record the
result as a frozen lock file for reproducible replay. The repository includes
the reference Lodolite v0.2.x cohort manifest [`lodolite.toml`](lodolite.toml)
and its frozen baseline [`lodolite.lock.json`](lodolite.lock.json).

Build the cohort at an explicit UTC observation horizon:

```sh
grail build --manifest lodolite.toml --horizon 2026-12-08T07:30:00Z
```

This writes a frozen lock manifest next to the cohort manifest
(`NAME.toml` → `NAME.lock.json`) recording the horizon, selected revisions,
measurement configuration, digests, availability, and exceptions, and writes
the combined index to `.grail/index.json`.

Replay the frozen selection offline from the lock manifest:

```sh
grail build --locked lodolite.lock.json
```

`--locked` cannot be combined with `--manifest`, a local path, or `--horizon`.
Repository entries resolve to local Git checkouts next to the manifest (or explicit
`path` entries); remote acquisition is not available, so missing checkouts are
recorded as unavailable and skipped with a warning on replay.

## Timeline and state queries

`timeline` and `state` read the nearest `.grail/index.json` from the current
directory upward.

List anchors for a repository at a resolution:

```sh
grail timeline --repo ldlt-gpu --resolution 7d
grail timeline --repo ldlt-gpu --resolution 7d --json
```

Resolve the state of a repository at a UTC instant:

```sh
grail state --repo ldlt-gpu --as-of 2026-12-08T07:30:00Z --mode settled
grail state --repo ldlt-gpu --as-of 2026-12-08T07:30:00Z --mode exact --json
```

`--resolution` defaults to `7d` and `--mode` defaults to `settled`. Both
commands support compact `--json` output. Run `grail --help` for the complete
command surface.

## Viewer and live demo

`grail demo` serves the viewer embedded in the crate from a loopback
`127.0.0.1` listener with no CDN, Node.js, or frontend build step. It exposes
the index over read-only HTTP endpoints (`/api/index`, `/api/timeline`,
`/api/state`, `/api/graph`, and `/api/compare`) alongside the HTML, CSS, and
JavaScript assets.

The live static demo at <https://grail.lodolite.net/> is built from
[`crates/grail/web/`](crates/grail/web/) and the committed
[`demo-index.json`](crates/grail/web/demo-index.json), and is deployed to GitHub
Pages by [`.github/workflows/pages.yml`](.github/workflows/pages.yml).

## Measurement

The host links `gfy-core` and `gfy-parse` directly for structural graph
extraction; it does not shell out to a separate gfy executable. For each pinned
commit it:

1. reuses a compatible verified local snapshot from `.grail/graphs/` when one
   exists;
2. otherwise verifies a published artifact (if supplied) and quarantines
   corrupt, mismatched, or unprovenanced inputs explicitly; then
3. builds locally from the Git object database without running project code.

Local builds and verified publisher artifacts are recorded as distinct sources
with their digests, cache keys, and timestamps.

## Workspace layout

```text
crates/grail-core/   portable temporal state machine: revisions, bursts,
                     anchors, resolutions, settled/exact queries
crates/grail/        native host and CLI: Git ingestion, JSON index and graph
                     store, cohort manifests/locks, gfy measurement,
                     embedded loopback viewer (web assets under crates/grail/web)
lodolite.toml        reference Lodolite v0.2.x cohort manifest
lodolite.lock.json   frozen T0 baseline selection and digests
grail-livive-net/    submodule: existing Python/Rust GRAIL implementation kept
                     as the behavioral reference
```

`grail-core` has no Git I/O, networking, or storage code: hosts map native
revision identifiers to opaque integer revision IDs and supply commit
timestamps in Unix seconds UTC. `grail` owns Git ingestion, persistence, cohort
builds, measurement orchestration, and serving. Both crates use
`#![forbid(unsafe_code)]`.

## Build and test

```sh
cargo fmt --all -- --check
cargo check --workspace --all-targets
cargo test --workspace
```

## License

MIT.
