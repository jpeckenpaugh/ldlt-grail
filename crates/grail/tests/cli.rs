mod common;

use std::fs;

use common::{commit_empty, grail, init_repo, run_git, stdout_json, TempDir};
use grail::json::Value;
use grail::store::{self, Index};
use grail_core::Resolution;

const C1_TS: i64 = 1_600_000_000;
const C2_TS: i64 = C1_TS + 86_400;
const C3_TS: i64 = C2_TS + 700_000;
const HORIZON_TS: i64 = C3_TS + 200_000;

struct Fixture {
    temp: TempDir,
    repo: std::path::PathBuf,
    c1: String,
    c2: String,
    c3: String,
}

fn fixture(label: &str) -> Fixture {
    let temp = TempDir::new(label);
    let repo = temp.join("sample-repo");
    init_repo(&repo);
    let c1 = commit_empty(&repo, "c1", C1_TS - 10, C1_TS);
    let c2 = commit_empty(&repo, "c2", C2_TS - 50, C2_TS);
    let c3 = commit_empty(&repo, "c3", C3_TS - 25, C3_TS);
    Fixture {
        temp,
        repo,
        c1,
        c2,
        c3,
    }
}

fn as_str<'a>(value: &'a Value, key: &str) -> &'a str {
    value
        .get_str(key)
        .unwrap_or_else(|| panic!("missing string field {key} in {value:?}"))
}

fn as_i64(value: &Value, key: &str) -> i64 {
    value
        .get_i64(key)
        .unwrap_or_else(|| panic!("missing integer field {key} in {value:?}"))
}

#[test]
fn build_writes_index_with_metadata_revisions_and_anchors() {
    let fx = fixture("build");
    let horizon = HORIZON_TS.to_string();
    let out = grail(
        fx.temp.path(),
        &["build", "sample-repo", "--horizon", &horizon],
    );
    assert!(
        out.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("3 commits"), "{stdout}");

    let index_path =
        store::index_path_for(&fx.repo.canonicalize().unwrap_or_else(|_| fx.repo.clone()));
    assert!(index_path.is_file(), "missing {}", index_path.display());
    // Also available from the invocation directory.
    assert!(fx.temp.join(".grail").join("index.json").is_file());

    let index = Index::load(&index_path).expect("load index");
    assert_eq!(index.repositories.len(), 1);
    let repo = &index.repositories[0];
    assert_eq!(repo.name, "sample-repo");
    assert_eq!(repo.slug, "sample-repo");
    assert!(!repo.shallow);
    assert!(!repo.empty);
    assert_eq!(repo.horizon_ts, HORIZON_TS);
    assert_eq!(repo.head_sha.as_deref(), Some(fx.c3.as_str()));
    assert_eq!(repo.ref_name, "HEAD");

    assert_eq!(repo.revisions.len(), 3);
    assert_eq!(repo.revisions[0].sha, fx.c1);
    assert_eq!(repo.revisions[1].sha, fx.c2);
    assert_eq!(repo.revisions[2].sha, fx.c3);
    assert_eq!(repo.revisions[0].id, 1);
    assert_eq!(repo.revisions[1].id, 2);
    assert_eq!(repo.revisions[2].id, 3);
    assert_eq!(repo.revisions[1].author_ts, C2_TS - 50);
    assert_eq!(repo.revisions[1].committer_ts, C2_TS);
    assert_eq!(repo.revisions[1].parents, vec![fx.c1.clone()]);
    assert_eq!(repo.revisions[1].parent_ids, vec![1]);
    assert_eq!(repo.revisions[2].parents, vec![fx.c2.clone()]);

    let day7 = repo.resolution_index(Resolution::Day7).expect("7d block");
    assert_eq!(day7.seconds, Resolution::Day7.seconds());
    assert_eq!(day7.bursts.len(), 2);
    assert_eq!(day7.bursts[0].commit_count, 2);
    assert_eq!(day7.bursts[0].first_sha, fx.c1);
    assert_eq!(day7.bursts[0].last_sha, fx.c2);
    assert_eq!(day7.bursts[1].commit_count, 1);
    assert_eq!(day7.anchors.len(), 2);
    assert_eq!(day7.anchors[0].sha, fx.c2);
    assert_eq!(day7.anchors[0].state_ts, C2_TS);
    assert_eq!(day7.anchors[0].period_start_ts, C1_TS);
    assert_eq!(day7.anchors[0].period_end_ts, C3_TS);
    assert!(day7.anchors[0].is_genesis);
    assert_eq!(day7.anchors[1].sha, fx.c3);
    assert_eq!(day7.anchors[1].state_ts, C3_TS);
    assert_eq!(day7.anchors[1].period_start_ts, C3_TS);
    assert_eq!(day7.anchors[1].period_end_ts, HORIZON_TS);
    assert!(!day7.anchors[1].is_genesis);

    let day1 = repo.resolution_index(Resolution::Day1).expect("1d block");
    assert_eq!(day1.anchors.len(), 3);

    // The file on disk is valid JSON with the expected schema.
    let raw = fs::read_to_string(&index_path).unwrap();
    let parsed = grail::json::parse(&raw).unwrap();
    assert_eq!(parsed.get_str("schema"), Some(store::INDEX_SCHEMA));
    assert_eq!(parsed.get_array("repositories").map(|v| v.len()), Some(1));
}

#[test]
fn timeline_queries_persisted_index_in_text_and_json() {
    let fx = fixture("timeline");
    let horizon = HORIZON_TS.to_string();
    assert!(grail(
        fx.temp.path(),
        &["build", "sample-repo", "--horizon", &horizon]
    )
    .status
    .success());

    let out = grail(
        fx.temp.path(),
        &[
            "timeline",
            "--repo",
            "sample-repo",
            "--resolution",
            "7d",
            "--json",
        ],
    );
    let value = stdout_json(&out);
    assert_eq!(as_str(&value, "repo"), "sample-repo");
    assert_eq!(as_str(&value, "resolution"), "7d");
    assert_eq!(as_i64(&value, "resolution_s"), 604_800);
    assert_eq!(as_i64(&value, "horizon_ts"), HORIZON_TS);
    assert_eq!(as_i64(&value, "count"), 2);
    let anchors = value.get_array("anchors").expect("anchors array");
    assert_eq!(anchors.len(), 2);
    assert_eq!(as_str(&anchors[0], "sha"), fx.c2);
    assert_eq!(as_i64(&anchors[0], "state_ts"), C2_TS);
    assert_eq!(as_i64(&anchors[0], "period_start_ts"), C1_TS);
    assert_eq!(as_i64(&anchors[0], "period_end_ts"), C3_TS);
    assert_eq!(anchors[0].get_bool("is_genesis"), Some(true));
    assert_eq!(as_i64(&anchors[0], "commits"), 2);
    assert_eq!(as_i64(&anchors[0], "revision_id"), 2);
    assert_eq!(as_str(&anchors[1], "sha"), fx.c3);
    assert_eq!(anchors[1].get_bool("is_genesis"), Some(false));
    assert_eq!(as_i64(&anchors[1], "commits"), 1);

    // Resolution is derived from persisted revisions.
    let out = grail(
        fx.repo.as_path(),
        &["timeline", "--resolution", "1d", "--json"],
    );
    let value = stdout_json(&out);
    assert_eq!(as_i64(&value, "count"), 3);
    let anchors = value.get_array("anchors").unwrap();
    assert_eq!(
        anchors.iter().map(|a| as_str(a, "sha")).collect::<Vec<_>>(),
        vec![fx.c1.as_str(), fx.c2.as_str(), fx.c3.as_str()]
    );

    // Human-readable output also works from inside the repository.
    let out = grail(fx.repo.as_path(), &["timeline", "--resolution", "7d"]);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains(&fx.c2), "{text}");
    assert!(text.contains(&fx.c3), "{text}");
    assert!(text.contains("commits=2"), "{text}");
}

#[test]
fn state_queries_settled_and_exact_modes() {
    let fx = fixture("state");
    let horizon = HORIZON_TS.to_string();
    assert!(grail(
        fx.temp.path(),
        &["build", "sample-repo", "--horizon", &horizon]
    )
    .status
    .success());

    let as_of = (C1_TS + 10_000).to_string();
    // Settled query inside the opening burst returns the settled anchor (c2).
    let out = grail(
        fx.temp.path(),
        &[
            "state",
            "--repo",
            "sample-repo",
            "--as-of",
            &as_of,
            "--resolution",
            "7d",
            "--mode",
            "settled",
            "--json",
        ],
    );
    let value = stdout_json(&out);
    assert_eq!(as_str(&value, "repo"), "sample-repo");
    assert_eq!(as_str(&value, "mode"), "settled");
    assert_eq!(as_i64(&value, "as_of_ts"), C1_TS + 10_000);
    assert_eq!(as_str(&value, "sha"), fx.c2);
    assert_eq!(as_i64(&value, "state_ts"), C2_TS);
    assert_eq!(as_i64(&value, "period_start_ts"), C1_TS);
    assert_eq!(as_i64(&value, "period_end_ts"), C3_TS);
    assert_eq!(value.get_bool("is_genesis"), Some(true));
    assert_eq!(as_i64(&value, "commits"), 2);

    // Exact query at the same instant must not leak the future settled commit.
    let out = grail(
        fx.temp.path(),
        &[
            "state",
            "--repo",
            "sample-repo",
            "--as-of",
            &as_of,
            "--resolution",
            "7d",
            "--mode",
            "exact",
            "--json",
        ],
    );
    let value = stdout_json(&out);
    assert_eq!(as_str(&value, "mode"), "exact");
    assert_eq!(as_str(&value, "sha"), fx.c1);
    assert_eq!(as_i64(&value, "state_ts"), C1_TS);
    assert_eq!(value.get("period_start"), Some(&Value::Null));
    assert_eq!(value.get("period_end"), Some(&Value::Null));
    assert_eq!(value.get_bool("is_genesis"), Some(false));
    assert_eq!(value.get("commits"), Some(&Value::Null));

    // An ISO-8601 as-of value parses to the same instant.
    let iso = grail::time::epoch_to_iso(C1_TS + 10_000);
    let out = grail(
        fx.temp.path(),
        &[
            "state",
            "--repo",
            "sample-repo",
            "--as-of",
            &iso,
            "--mode",
            "exact",
            "--json",
        ],
    );
    let value = stdout_json(&out);
    assert_eq!(as_str(&value, "sha"), fx.c1);
    assert_eq!(as_str(&value, "as_of"), iso);

    // After the final burst settles, settled mode returns c3.
    let after = (C3_TS + 1).to_string();
    let out = grail(
        fx.temp.path(),
        &[
            "state",
            "--repo",
            "sample-repo",
            "--as-of",
            &after,
            "--resolution",
            "7d",
            "--json",
        ],
    );
    let value = stdout_json(&out);
    assert_eq!(as_str(&value, "sha"), fx.c3);
    assert_eq!(as_i64(&value, "state_ts"), C3_TS);
    assert_eq!(as_i64(&value, "period_end_ts"), HORIZON_TS);
    assert_eq!(value.get_bool("is_genesis"), Some(false));

    // Omitting --as-of resolves the latest settled state.
    let out = grail(
        fx.repo.as_path(),
        &["state", "--repo", "sample-repo", "--json"],
    );
    let value = stdout_json(&out);
    assert_eq!(as_str(&value, "sha"), fx.c3);

    // Human-readable output from inside the repo.
    let out = grail(
        fx.repo.as_path(),
        &["state", "--as-of", &as_of, "--mode", "exact"],
    );
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains(&fx.c1), "{text}");
    assert!(text.contains("exact"), "{text}");

    // Queries before the first commit fail.
    let before = (C1_TS - 1).to_string();
    let out = grail(
        fx.temp.path(),
        &["state", "--as-of", &before, "--mode", "exact", "--json"],
    );
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("no exact state"), "{err}");

    // Unknown repo names fail clearly.
    let out = grail(
        fx.temp.path(),
        &["timeline", "--repo", "missing-repo", "--json"],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("repository not found"));
}

#[test]
fn build_reports_shallow_and_empty_repositories() {
    let temp = TempDir::new("flags");
    let origin = temp.join("origin");
    init_repo(&origin);
    commit_empty(&origin, "one", C1_TS, C1_TS);
    commit_empty(&origin, "two", C2_TS, C2_TS);

    let shallow = temp.join("shallow");
    let origin_url = format!("file://{}", origin.display());
    run_git(
        temp.path(),
        &[
            "clone",
            "-q",
            "--depth",
            "1",
            &origin_url,
            shallow.to_str().unwrap(),
        ],
    );
    let horizon = HORIZON_TS.to_string();
    let out = grail(temp.path(), &["build", "shallow", "--horizon", &horizon]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("shallow"));
    let index_path = store::index_path_for(&shallow.canonicalize().unwrap());
    let index = Index::load(&index_path).unwrap();
    assert!(index.repositories[0].shallow);
    assert!(!index.repositories[0].empty);
    assert_eq!(index.repositories[0].revisions.len(), 1);
    assert_eq!(
        index.repositories[0]
            .resolution_index(Resolution::Day7)
            .unwrap()
            .anchors
            .len(),
        1
    );

    // Empty history builds a valid index with no anchors.
    let empty = temp.join("empty");
    init_repo(&empty);
    let out = grail(temp.path(), &["build", "empty", "--horizon", &horizon]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("empty"));
    let empty_index_path = store::index_path_for(&empty.canonicalize().unwrap());
    let index = Index::load(&empty_index_path).unwrap();
    assert!(index.repositories[0].empty);
    assert!(index.repositories[0].revisions.is_empty());

    let out = grail(
        temp.path(),
        &[
            "timeline",
            "--repo",
            "empty",
            "--resolution",
            "7d",
            "--json",
        ],
    );
    let value = stdout_json(&out);
    assert_eq!(as_i64(&value, "count"), 0);
    assert_eq!(value.get_array("anchors").map(|v| v.len()), Some(0));

    let out = grail(
        temp.path(),
        &["state", "--repo", "empty", "--as-of", &horizon, "--json"],
    );
    assert!(!out.status.success());
}
