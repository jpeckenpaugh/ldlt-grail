# GRAIL — Git Repository Anchor Index Layer

Development brief for `ldlt-grail` · Rust package and executable `grail` · Target v0.2.0

## Product decision

Build a general-purpose temporal index for Git. Anyone should be able to point GRAIL at a local repository, a third-party project or a collection of repositories and explore how the software evolved. Ship a working web viewer inside the crate. Use gfy to measure code structure at selected revisions.

**Ship v0.2.0 when GRAIL can show the current Lodolite v0.2.x release family at one recorded point in time.** A developer must be able to reproduce that view, replace the repository list and get the same experience on unrelated code.

Keep all subsequent releases within **v0.2.x**. Use v0.2.1 if a patch is warranted. Keep patch releases compatible with the public API and existing artifacts. Defer incompatible changes for an explicit decision. The GRAIL version, each measured release and the gfy engine version are independent.

## What the first user should see

Open the viewer and see which projects were included, the UTC observation horizon, each selected release and whether its measurements are complete. Select `ldlt-gpu`, inspect its release commit and structural measurements, then open its graph. Move backward along its timeline. If the selected anchor has no structural measurement, show that gap and offer a way to measure it. Returning to the baseline restores the original graph.

The same workflow should work on a developer's own repository without a GitHub account, a hosted service, a Lodolite taxonomy or a publishing workflow when the source is local.

## Preserve the separation of responsibilities

| Component | Responsibility |
|---|---|
| [Existing GRAIL](https://github.com/jpeckenpaugh/grail-livive-net) | Behavioral reference, existing portfolio deployment and prospective consumer. Preserve the Python builder and Rust reader for comparison. |
| `ldlt-grail` | Choose repositories, revisions and observation times. Compile timelines, coordinate measurements, retain evidence and serve queries. |
| [ldlt-gfy](https://github.com/jpeckenpaugh/ldlt-gfy) | Extract symbols and relationships, encode graphs, cluster, query and merge snapshots. Remain usable independently. |
| Lodolite reference manifest | Supply the initial cohort and selection policy as data. Keep owner names, branding, categories and aliases outside the engine. |

GRAIL already detects runtime, provider, deployment and data relationships. Preserve that evidence where available. Reuse gfy for source structure. Keep a deployment fact, a declared dependency and a resolved symbol reference distinguishable in every projection.

## Establish T₀, the first measured baseline

T₀ is a common observation horizon across independently released repositories. Releases need not share a date or patch number. A live build discovers what is current. A replay uses the frozen selection.

1. Capture one explicit UTC horizon before discovery. Inventory public `jpeckenpaugh/ldlt-*` repositories and map workspace members to package identities. Start from the 13 repositories in the [gfy network manifest](https://github.com/jpeckenpaugh/ldlt-gfy/blob/main/web/snapshots/manifest.json).
2. For the reference build, select the highest stable published GitHub release in the v0.2.x line available by that horizon per repository. Record publication time, tag and peeled commit SHA. Check the actual release inventory. A tag alone does not establish publication.
3. Record Cargo package names, manifest versions and crates.io versions separately where applicable. Flag mismatches, missing publications, tags without releases and additional eligible repositories. Include eligible additions and report exclusions. Never silently substitute the default branch or equate a repository with one crate.
4. Freeze the selection in a machine-readable lock manifest. Include source identity, horizon, revision policy, selected revisions, measurement configuration, tool versions, digests and availability. Archive or retain the referenced artifacts for offline replay.
5. Build the temporal index and measure each selected release commit, even if a burst would otherwise collapse it into another anchor. Compose the network from those exact snapshots. Publish coverage and exceptions alongside the result.

Initial reference repositories, all under `jpeckenpaugh`:

| | | |
|---|---|---|
| ldlt-arm | ldlt-brix | ldlt-fiveseven |
| ldlt-games | ldlt-gfy | ldlt-gkern |
| ldlt-gpu | ldlt-kiln | ldlt-limpia-rs |
| ldlt-npu | ldlt-numrust | ldlt-pacn |
| ldlt-sql | | |

The earlier gfy explorer showed 25,435 nodes, 60,979 edges and 636 communities. Use those figures for investigation only. Updated releases or measurement rules can legitimately change them. Verify the inputs before comparing counts.

## Time and evidence contract

- Follow the [original decisions](https://github.com/jpeckenpaugh/grail-livive-net/blob/main/docs/DECISIONS.md). Use committer time in UTC, retain author time, define stable tie breaking and record the ref and ancestry traversal policy. Report shallow, empty or incomplete histories.
- Support the existing 1h, 1d, 2d, 7d, 30d and 90d resolutions. A gap greater than or equal to the resolution separates bursts. The last commit of a burst represents the settled state. Preserve opening-period behavior and test boundaries against the existing implementation.
- Label **settled** and **exact** queries. A settled representative can postdate the requested instant in the opening burst. An exact query selects an eligible revision at or before the instant under the recorded traversal policy. Git timestamps alone cannot prove when a commit became public.
- Keep release publication time, commit time, query time and measurement time separate. In release mode, never display a release before its publication. A later reconstruction of an older revision must retain its actual measurement provenance.
- Join a measurement to repository identity and immutable commit, with extractor version, rules/configuration hash and graph format in the cache key. Multiple anchors can reuse one compatible artifact. Keep graph bytes outside the timeline and reference them by digest.
- Record change in commits, files, languages and LOC independently from gfy node, edge, community and bridge counts. Compare compatible measurements only. Missing data is unknown, never zero. Community IDs can change across runs.

## Integrate gfy as a measurement tool

For each requested revision, reuse a compatible verified local snapshot first. Otherwise look for a published release graph from the [reusable workflow](https://github.com/jpeckenpaugh/ldlt-gfy/blob/main/.github/workflows/graph-index.yml), as adopted by [ldlt-gpu](https://github.com/jpeckenpaugh/ldlt-gpu/blob/main/.github/workflows/graph-index.yml).

Validate format, digest, provenance, repository and revision before accepting a publisher artifact. A checksum alone does not establish origin. Surface verification failures and quarantine suspect artifacts. If the graph is absent, build locally from the pinned source without running project code. Record local builds separately from verified publisher assets. Make any recovery from failed verification explicit.

Use deterministic gfy merging and repository namespaces. The [merge implementation](https://github.com/jpeckenpaugh/ldlt-gfy/blob/main/crates/gfy-core/src/merge.rs) preserves supplied edges. A merged graph alone does not establish cross-repository calls. Render dependency evidence separately and explain its source.

Historical Git indexing and current release measurements are required for v0.2.0. Full structural backfill of every historical anchor can follow. Expose measurement coverage at every time selection.

## Implementation direction

- **grail-core** — Prefer a portable Rust temporal state machine with integer revision identifiers and host-owned Git identity mappings. Keep Git I/O, networking and storage outside the algorithm.
- **grail** — Native host and CLI for local Git and remote acquisition, cohort builds, persistence, gfy orchestration, deterministic export and loopback HTTP serving. Keep building separate from read-only querying. Use the existing SQLite and canonical JSON contracts as a compatibility reference.
- **gfy integration** — Reuse gfy-core and gfy-parse where appropriate. The current gfy CLI is a binary. Factor reusable orchestration into a library if necessary so one installation supports local measurement. Avoid a second parser or an undocumented external executable dependency.
- **Viewer** — Follow [gfy demo](https://github.com/jpeckenpaugh/ldlt-gfy/blob/main/crates/gfy/src/demo.rs). Embed HTML, styles, JavaScript and any Wasm in the packaged crate. Serve the selected index locally with no CDN, Node.js installation or frontend build at runtime. Keep the reference dataset replaceable. A separate Wasm crate is optional.
- **Exports** — Keep a versioned manifest and portable read-only export. Normalize ordering and hash logical content separately from incidental run metadata. Preserve [GRAIL's agent contract](https://github.com/jpeckenpaugh/grail-livive-net/blob/main/docs/AGENT_CONTRACT.md) around freshness, scope and reproducible queries.

### Proposed command surface

Treat these as user journeys. Document the final syntax and ship the reference manifest with a discoverable way to obtain it.

```sh
cargo install grail
grail build .
grail demo
```

```sh
grail build --manifest lodolite.toml --horizon <UTC-instant>
grail build --locked lodolite.lock.json
grail timeline --repo ldlt-gpu --resolution 7d
grail state --repo ldlt-gpu --as-of <UTC-instant> --mode exact --json
grail demo --no-open
```

The viewer should share one selection across overview, timeline, repository detail, network, structural graph and comparison. Show the selected SHA, release, provenance and coverage. Permit an offline user to inspect all materialized observations. Offer comparison when two compatible measurements exist. Keep acquisition and index writes explicit.

## Delivery and acceptance

**Foundation — v0.1.0 or internal development milestone.** Prove single-repository ingestion, temporal parity, deterministic export, a real gfy measurement and a bundled viewer. Test a third-party repository early to catch owner-specific assumptions.

**v0.2.0 — release gate.** Deliver the Rust package, viewer, reference manifest, frozen baseline, coverage report, reproducible build instructions and tests. Target crates.io package name `grail` after confirming availability. Validate from the packaged archive in a clean environment.

- [ ] Install once, build a local repository and inspect it offline with no external assets.
- [ ] Resolve the current v0.2.x cohort at T₀. Account for every seed repository and every discovered candidate. Report any unmeasured eligible release as incomplete.
- [ ] Inspect the combined network and each measured release. Trace a displayed value to its source SHA, graph digest and measurement origin.
- [ ] Demonstrate published graph reuse and local fallback. Test a corrupt or mismatched artifact and a missing historical graph.
- [ ] Scrub time without leaking future releases or silently carrying current measurements backward. Test the opening burst, equal-threshold gaps, merges and shallow history.
- [ ] Replay the frozen baseline offline from retained inputs. Reorder the cohort and confirm identical logical fingerprints. Confirm CLI and viewer agree.
- [ ] Replace the Lodolite manifest with unrelated repositories and repeat without source changes.

**Compatible follow-up within v0.2.x.** Prioritize incremental refresh, historical graph backfill, structural diffs, community evolution, architecture shifts and reusable publication workflows. Add GRAIL itself as a measured participant when it qualifies. Keep the original T₀ replayable as the ecosystem grows.
