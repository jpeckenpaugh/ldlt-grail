mod common;

use std::fs;
use std::path::Path;

use common::{commit_empty, grail, init_repo, run_git, TempDir};
use grail::manifest::{AvailabilityStatus, LockManifest, Manifest};
use grail::store::{self, Index};

const T0: i64 = 1_600_000_000;
const DAY: i64 = 86_400;

fn tagged_repo(temp: &TempDir, name: &str) -> (std::path::PathBuf, String, String) {
    let repo = temp.join(name);
    init_repo(&repo);
    let c1 = commit_empty(&repo, "release 0.2.0", T0 - 10, T0);
    run_git(&repo, &["tag", "v0.2.0"]);
    let c2 = commit_empty(&repo, "release 0.2.1", T0 + 10 * DAY - 10, T0 + 10 * DAY);
    run_git(&repo, &["tag", "v0.2.1"]);
    (repo, c1, c2)
}

#[test]
fn lodolite_manifest_lists_thirteen_seed_repositories() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lodolite.toml");
    let manifest = Manifest::load(&path).expect("load lodolite.toml");
    assert_eq!(manifest.repos.len(), 13);
    let names: Vec<&str> = manifest.repos.iter().map(|r| r.name.as_str()).collect();
    for expected in [
        "ldlt-arm",
        "ldlt-brix",
        "ldlt-fiveseven",
        "ldlt-games",
        "ldlt-gfy",
        "ldlt-gkern",
        "ldlt-gpu",
        "ldlt-kiln",
        "ldlt-limpia-rs",
        "ldlt-npu",
        "ldlt-numrust",
        "ldlt-pacn",
        "ldlt-sql",
    ] {
        assert!(names.contains(&expected), "missing {expected} in {names:?}");
    }
    for repo in &manifest.repos {
        let expected = format!("jpeckenpaugh/{}", repo.name);
        assert_eq!(repo.repository.as_deref(), Some(expected.as_str()));
        assert!(repo
            .repository
            .as_deref()
            .unwrap_or("")
            .starts_with("jpeckenpaugh/ldlt-"));
    }
    assert_eq!(manifest.release_line.as_deref(), Some("0.2"));
    assert_eq!(manifest.revision_policy, "highest-stable-release");
}

#[test]
fn manifest_build_generates_lock_and_locked_replay_matches() {
    let temp = TempDir::new("manifest-roundtrip");
    let repo_a = temp.join("repo-a");
    init_repo(&repo_a);
    let a1 = commit_empty(&repo_a, "a1", T0 - 10, T0);
    let _a_future = commit_empty(&repo_a, "a2 future", T0 + 10 * DAY - 10, T0 + 10 * DAY);

    let repo_b = temp.join("repo-b");
    init_repo(&repo_b);
    let b1 = commit_empty(&repo_b, "b1", T0 + DAY - 10, T0 + DAY);
    let b2 = commit_empty(&repo_b, "b2", T0 + 2 * DAY - 10, T0 + 2 * DAY);

    let manifest_path = temp.join("cohort.toml");
    fs::write(
        &manifest_path,
        r#"
schema = "grail-manifest-v1"
name = "synthetic-cohort"
release_line = "0.2"
revision_policy = "highest-stable-release"

[measurement]
extractor_version = "gfy-test-1"
rules_hash = "rules-test"
graph_format = "gfy-graph-v1"

[[repos]]
name = "repo-a"
path = "repo-a"
packages = ["repo-a-core"]

[[repos]]
name = "repo-b"
path = "repo-b"
"#,
    )
    .unwrap();

    let horizon = T0 + 3 * DAY;
    let horizon_text = horizon.to_string();
    let out = grail(
        temp.path(),
        &[
            "build",
            "--manifest",
            "cohort.toml",
            "--horizon",
            &horizon_text,
        ],
    );
    assert!(
        out.status.success(),
        "manifest build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("2/2 repositories available"), "{stdout}");

    let lock_path = temp.join("cohort.lock.json");
    assert!(lock_path.is_file(), "lock manifest was not generated");
    let lock_text = fs::read_to_string(&lock_path).unwrap();
    let lock = LockManifest::load(&lock_path).expect("load generated lock");
    assert_eq!(lock.schema, grail::manifest::LOCK_SCHEMA);
    assert_eq!(lock.manifest_name.as_deref(), Some("synthetic-cohort"));
    assert_eq!(lock.horizon_ts, horizon);
    assert_eq!(lock.measurement.extractor_version, "gfy-test-1");
    assert_eq!(lock.measurement.rules_hash, "rules-test");
    assert_eq!(lock.tool_versions.grail_version, env!("CARGO_PKG_VERSION"));
    assert!(lock.manifest_digest.as_deref().unwrap_or("").len() == 64);
    assert!(lock.digest.as_deref().unwrap_or("").len() == 64);
    assert_eq!(lock.compute_digest(), lock.digest.clone().unwrap());
    assert_eq!(lock.repositories.len(), 2);

    let locked_a = lock
        .repositories
        .iter()
        .find(|r| r.name == "repo-a")
        .unwrap();
    assert!(locked_a.availability.is_available());
    assert_eq!(locked_a.sha(), Some(a1.as_str()));
    assert_eq!(locked_a.commit_count, Some(1));
    assert_eq!(locked_a.source.kind, "local");
    assert_eq!(locked_a.source.local_path.as_deref(), Some("repo-a"));
    assert_eq!(locked_a.packages, vec!["repo-a-core".to_string()]);
    assert_eq!(locked_a.digest.as_deref().map(|d| d.len()), Some(64));

    let locked_b = lock
        .repositories
        .iter()
        .find(|r| r.name == "repo-b")
        .unwrap();
    assert_eq!(locked_b.sha(), Some(b2.as_str()));
    assert_eq!(locked_b.commit_count, Some(2));

    // No matching release tags: fallback is explicit in exceptions.
    assert!(lock
        .exceptions
        .iter()
        .any(|e| e.kind == "release_fallback" && e.repo.as_deref() == Some("repo-a")));

    // Lock JSON round-trips.
    let parsed = LockManifest::from_json(&lock.to_json()).unwrap();
    assert_eq!(parsed, lock);

    // The combined index is available from the invocation directory.
    let combined = Index::load(&temp.join(".grail").join("index.json")).unwrap();
    assert_eq!(combined.repositories.len(), 2);
    assert_eq!(combined.repositories[0].horizon_ts, horizon);
    let indexed_a = combined
        .repositories
        .iter()
        .find(|r| r.name == "repo-a")
        .unwrap();
    assert_eq!(indexed_a.revisions.len(), 1);
    assert_eq!(indexed_a.revisions[0].sha, a1);
    let per_repo_a = Index::load(&store::index_path_for(&repo_a.canonicalize().unwrap())).unwrap();
    assert_eq!(per_repo_a.repositories[0].name, "repo-a");

    // Replay the frozen selection offline.
    let out = grail(temp.path(), &["build", "--locked", "cohort.lock.json"]);
    assert!(
        out.status.success(),
        "locked replay failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("2/2 repositories available"));
    assert_eq!(fs::read_to_string(&lock_path).unwrap(), lock_text);
    let replayed = Index::load(&temp.join(".grail").join("index.json")).unwrap();
    assert_eq!(replayed.repositories.len(), 2);
    let replayed_a = replayed
        .repositories
        .iter()
        .find(|r| r.name == "repo-a")
        .unwrap();
    assert_eq!(replayed_a.revisions.len(), 1);
    assert_eq!(replayed_a.revisions[0].sha, a1);
    assert_eq!(
        replayed_a.to_json(),
        combined
            .repositories
            .iter()
            .find(|r| r.name == "repo-a")
            .unwrap()
            .to_json()
    );
    assert_eq!(b1.len(), 40);
}

#[test]
fn manifest_selects_highest_stable_release_tag_available_by_horizon() {
    let temp = TempDir::new("manifest-tags");
    let (repo, c1, c2) = tagged_repo(&temp, "tagged-repo");
    let manifest_path = temp.join("releases.toml");
    fs::write(
        &manifest_path,
        r#"
schema = "grail-manifest-v1"
name = "release-cohort"
release_line = "0.2"
revision_policy = "highest-stable-release"

[[repos]]
name = "tagged-repo"
path = "tagged-repo"
"#,
    )
    .unwrap();

    // Horizon falls after v0.2.0 publication but before v0.2.1.
    let horizon = T0 + 5 * DAY;
    let out = grail(
        temp.path(),
        &[
            "build",
            "--manifest",
            "releases.toml",
            "--horizon",
            &horizon.to_string(),
        ],
    );
    assert!(
        out.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lock = LockManifest::load(&temp.join("releases.lock.json")).unwrap();
    let repo_lock = &lock.repositories[0];
    assert!(repo_lock.availability.is_available());
    let selected = repo_lock.selected_revision.as_ref().unwrap();
    assert_eq!(selected.tag.as_deref(), Some("v0.2.0"));
    assert_eq!(selected.sha, c1);
    assert_eq!(selected.publication_ts, Some(T0));
    assert_eq!(repo_lock.commit_count, Some(1));

    // A later horizon selects v0.2.1 and its commit.
    let later = T0 + 20 * DAY;
    let out = grail(
        temp.path(),
        &[
            "build",
            "--manifest",
            "releases.toml",
            "--horizon",
            &later.to_string(),
        ],
    );
    assert!(out.status.success());
    let lock = LockManifest::load(&temp.join("releases.lock.json")).unwrap();
    let selected = lock.repositories[0].selected_revision.as_ref().unwrap();
    assert_eq!(selected.tag.as_deref(), Some("v0.2.1"));
    assert_eq!(selected.sha, c2);
    assert_eq!(lock.repositories[0].commit_count, Some(2));
    // Ensure the later commit is not leaked into the earlier replay.
    let out = grail(temp.path(), &["build", "--locked", "releases.lock.json"]);
    assert!(out.status.success());
    let index = Index::load(&store::index_path_for(&repo.canonicalize().unwrap())).unwrap();
    assert_eq!(index.repositories[0].revisions.last().unwrap().sha, c2);
}

#[test]
fn manifest_records_repository_identity_unavailable_entries_and_local_override() {
    let temp = TempDir::new("manifest-sources");
    let repo = temp.join("ldlt-local");
    init_repo(&repo);
    let c1 = commit_empty(&repo, "c1", T0 - 10, T0);

    let manifest_path = temp.join("cohort.toml");
    fs::write(
        &manifest_path,
        r#"
schema = "grail-manifest-v1"
name = "sources"
owner = "jpeckenpaugh"
host = "github.com"
revision_policy = "head"

[[repos]]
name = "ldlt-local"
repository = "jpeckenpaugh/ldlt-local"
url = "https://github.com/jpeckenpaugh/ldlt-local"

[[repos]]
name = "ldlt-unavailable"
repository = "jpeckenpaugh/ldlt-unavailable"
url = "https://github.com/jpeckenpaugh/ldlt-unavailable"
path = "does-not-exist"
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
        "build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("ldlt-unavailable"), "{stderr}");
    let lock = LockManifest::load(&temp.join("cohort.lock.json")).unwrap();
    assert_eq!(lock.repositories.len(), 2);
    let found = lock
        .repositories
        .iter()
        .find(|r| r.name == "ldlt-local")
        .unwrap();
    assert!(found.availability.is_available());
    assert_eq!(found.sha(), Some(c1.as_str()));
    assert_eq!(found.source.kind, "repository");
    assert_eq!(found.source.identity, "github.com/jpeckenpaugh/ldlt-local");
    assert_eq!(
        found.source.repository.as_deref(),
        Some("jpeckenpaugh/ldlt-local")
    );
    assert_eq!(found.source.local_path.as_deref(), Some("ldlt-local"));

    let unavailable = lock
        .repositories
        .iter()
        .find(|r| r.name == "ldlt-unavailable")
        .unwrap();
    assert_eq!(
        unavailable.availability.status,
        AvailabilityStatus::Unavailable
    );
    assert!(!unavailable.availability.is_available());
    assert!(unavailable.selected_revision.is_none());
    assert!(unavailable.digest.is_none());
    assert_eq!(lock.exceptions.len(), 1);

    // Locked replay skips unavailable entries with a warning but still builds
    // the available repository.
    let out = grail(temp.path(), &["build", "--locked", "cohort.lock.json"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("1/2 repositories available"));
    let index = Index::load(&temp.join(".grail").join("index.json")).unwrap();
    assert_eq!(index.repositories.len(), 1);
    assert_eq!(index.repositories[0].name, "ldlt-local");
}
