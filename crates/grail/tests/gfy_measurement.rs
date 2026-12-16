mod common;

use std::fs;

use common::{commit_file, grail, init_repo, TempDir};
use grail::manifest::{LockManifest, Manifest};
use grail::store::{self, Index, MeasurementSource};

const T0: i64 = 1_600_000_000;
const DAY: i64 = 86_400;

fn source_repo(temp: &TempDir, name: &str) -> (std::path::PathBuf, String) {
    let repo = temp.join(name);
    init_repo(&repo);
    fs::create_dir_all(repo.join("src")).unwrap();
    let c1 = commit_file(
        &repo,
        "src/lib.rs",
        "pub fn alpha() -> i32 { beta() }\nfn beta() -> i32 { 42 }\n",
        "initial source",
        T0 - 10,
        T0,
    );
    (repo, c1)
}

#[test]
fn local_build_measures_head_and_reuses_snapshot() {
    let temp = TempDir::new("gfy-local-build");
    let (repo, head) = source_repo(&temp, "measured-repo");
    let horizon = (T0 + DAY).to_string();

    let out = grail(
        temp.path(),
        &["build", "measured-repo", "--horizon", &horizon],
    );
    assert!(
        out.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let index_path = store::index_path_for(&repo.canonicalize().unwrap());
    let index = Index::load(&index_path).expect("load index");
    let repo_index = &index.repositories[0];
    let provenance = repo_index
        .available_measurement_for_commit(&head)
        .expect("head measurement recorded");
    assert_eq!(provenance.source, MeasurementSource::LocalBuild);
    assert!(provenance.artifact_digest.as_deref().unwrap_or("").len() == 64);
    let graphs_dir = store::graphs_dir_for_index_path(&index_path);
    let artifact = grail::gfy::load_artifact_for_provenance(&graphs_dir, provenance)
        .expect("load artifact")
        .expect("artifact present");
    assert!(artifact.graph.counts.nodes >= 2);
    assert!(artifact.metrics.files.unwrap_or(0) >= 1);
    assert!(artifact.metrics.loc.unwrap_or(0) >= 2);
    assert!(
        artifact
            .metrics
            .languages
            .as_ref()
            .and_then(|m| m.get("rust"))
            .copied()
            .unwrap_or(0)
            >= 1
    );

    // Rebuilding the same commit/config reuses the compatible snapshot.
    let measured_before = provenance.clone();
    let out = grail(
        temp.path(),
        &["build", "measured-repo", "--horizon", &horizon],
    );
    assert!(out.status.success());
    let index_again = Index::load(&index_path).unwrap();
    let provenance_again = index_again.repositories[0]
        .available_measurement_for_commit(&head)
        .unwrap();
    assert_eq!(provenance_again, &measured_before);
}

#[test]
fn manifest_build_measures_selected_release_and_locked_replay_matches() {
    let temp = TempDir::new("gfy-manifest");
    let (repo, c1) = source_repo(&temp, "release-repo");
    // A later tagged release that must not leak into the earlier horizon.
    let c2 = commit_file(
        &repo,
        "src/lib.rs",
        "pub fn alpha() -> i32 { beta() }\nfn beta() -> i32 { 42 }\npub fn gamma() -> i32 { alpha() }\n",
        "gamma",
        T0 + 10 * DAY - 10,
        T0 + 10 * DAY,
    );
    let manifest_path = temp.join("cohort.toml");
    fs::write(
        &manifest_path,
        r#"
schema = "grail-manifest-v1"
name = "gfy-cohort"
revision_policy = "head"

[measurement]
extractor_version = "gfy-test-1"
rules_hash = "rules-test"
graph_format = "gfy-graph-v1"

[[repos]]
name = "release-repo"
path = "release-repo"
"#,
    )
    .unwrap();
    let horizon = T0 + DAY;
    let out = grail(
        temp.path(),
        &[
            "build",
            "--manifest",
            "cohort.toml",
            "--horizon",
            &horizon.to_string(),
        ],
    );
    assert!(
        out.status.success(),
        "manifest build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lock = LockManifest::load(&temp.join("cohort.lock.json")).unwrap();
    let locked = &lock.repositories[0];
    assert_eq!(locked.sha(), Some(c1.as_str()));
    let provenance = locked
        .measurements
        .iter()
        .find(|m| m.is_available())
        .expect("lock records measurement");
    assert_eq!(provenance.source, MeasurementSource::LocalBuild);
    assert_eq!(provenance.cache_key.repository, "release-repo");
    assert_eq!(provenance.cache_key.commit_sha, c1);
    assert_eq!(provenance.cache_key.extractor_version, "gfy-test-1");
    assert_eq!(provenance.cache_key.rules_hash, "rules-test");
    assert_eq!(provenance.cache_key.graph_format, "gfy-graph-v1");
    assert_eq!(c2.len(), 40);

    let combined_before = Index::load(&temp.join(".grail").join("index.json")).unwrap();
    let combined_repo_before = &combined_before.repositories[0];
    assert!(combined_repo_before
        .available_measurement_for_commit(&c1)
        .is_some());

    let out = grail(temp.path(), &["build", "--locked", "cohort.lock.json"]);
    assert!(
        out.status.success(),
        "locked replay failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let combined_after = Index::load(&temp.join(".grail").join("index.json")).unwrap();
    assert_eq!(
        combined_after.repositories[0].to_json(),
        combined_repo_before.to_json()
    );
    // The selected manifest revision is measured, not the future release.
    assert!(combined_after.repositories[0]
        .available_measurement_for_commit(&c1)
        .is_some());
    assert!(combined_after.repositories[0]
        .available_measurement_for_commit(&c2)
        .is_none());
}

#[test]
fn manifest_quarantines_corrupt_published_artifact_and_falls_back_locally() {
    let temp = TempDir::new("gfy-quarantine");
    let (repo, c1) = source_repo(&temp, "published-repo");
    let bad_dir = temp.join("bad-published");
    let bad_bytes = b"not-a-valid-gfy-graph";
    let digest = grail::hash::sha256_hex(bad_bytes);
    let metadata =
        grail::store::PublisherArtifact::new(&digest, "https://example.test/run/1", true)
            .with_repository("published-repo")
            .with_commit(&c1)
            .with_extractor_version("gfy-test-1")
            .with_rules_hash("rules-test")
            .with_graph_format("gfy-graph-v1")
            .with_publisher("test-workflow");
    grail::gfy::write_published_artifact(&bad_dir, &metadata, bad_bytes).unwrap();

    let manifest_path = temp.join("cohort.toml");
    fs::write(
        &manifest_path,
        r#"
schema = "grail-manifest-v1"
name = "quarantine-cohort"
revision_policy = "head"

[measurement]
extractor_version = "gfy-test-1"
rules_hash = "rules-test"
graph_format = "gfy-graph-v1"

[[repos]]
name = "published-repo"
path = "published-repo"
published_graph = "bad-published"
"#,
    )
    .unwrap();
    let out = grail(
        temp.path(),
        &[
            "build",
            "--manifest",
            "cohort.toml",
            "--horizon",
            &(T0 + DAY).to_string(),
        ],
    );
    assert!(
        out.status.success(),
        "manifest build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lock = LockManifest::load(&temp.join("cohort.lock.json")).unwrap();
    assert!(lock
        .exceptions
        .iter()
        .any(|e| e.kind == "measurement_quarantined"));
    let provenance = lock.repositories[0]
        .measurements
        .iter()
        .find(|m| m.is_available())
        .expect("local fallback recorded");
    assert_eq!(provenance.source, MeasurementSource::LocalBuild);
    assert!(provenance
        .reason
        .as_deref()
        .unwrap_or("")
        .contains("quarantined"));
    let quarantine_dir =
        store::graphs_dir_for_index_path(&store::index_path_for(&repo.canonicalize().unwrap()))
            .join("quarantine");
    assert!(
        quarantine_dir.is_dir(),
        "quarantine evidence should be retained"
    );
    assert!(fs::read_dir(&quarantine_dir).unwrap().next().is_some());
}

#[test]
fn manifest_parses_published_graph_field_round_trip() {
    let manifest = Manifest::parse_str(
        r#"
schema = "grail-manifest-v1"
[[repos]]
name = "repo"
path = "repo"
published_graph = "artifacts/graph.bin"
"#,
    )
    .unwrap();
    assert_eq!(
        manifest.repos[0].published_graph.as_deref(),
        Some("artifacts/graph.bin")
    );
    let regenerated = Manifest::parse_str(&manifest.to_toml()).unwrap();
    assert_eq!(
        regenerated.repos[0].published_graph,
        manifest.repos[0].published_graph
    );
}
