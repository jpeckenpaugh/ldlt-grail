mod common;

use common::{commit_empty, commit_file, init_repo, run_git, run_git_env, TempDir};
use grail::git::ingest;

#[test]
fn ingests_commits_parents_timestamps_and_revision_mapping() {
    let temp = TempDir::new("ingest-merge");
    let repo = temp.join("history-repo");
    init_repo(&repo);

    let c1 = commit_empty(&repo, "root", 1_600_000_000, 1_600_000_100);
    run_git(&repo, &["checkout", "-q", "-b", "feature"]);
    let feature = commit_file(
        &repo,
        "feature.txt",
        "feature\n",
        "feature commit",
        1_600_000_200,
        1_600_000_250,
    );
    run_git(&repo, &["checkout", "-q", "main"]);
    let main = commit_file(
        &repo,
        "main.txt",
        "main\n",
        "main commit",
        1_600_000_300,
        1_600_000_350,
    );

    // Merge commit uses explicit timestamps too.
    run_git_env(
        &repo,
        &["merge", "-q", "--no-ff", "-m", "merge feature", "feature"],
        &[
            ("GIT_AUTHOR_DATE", "@1600000400 +0000"),
            ("GIT_COMMITTER_DATE", "@1600000450 +0000"),
        ],
    );
    let merge = run_git(&repo, &["rev-parse", "HEAD"]).trim().to_string();

    let history = ingest(&repo).expect("ingest repo");
    assert!(!history.empty);
    assert!(!history.shallow);
    assert_eq!(history.name, "history-repo");
    assert_eq!(history.head_sha.as_deref(), Some(merge.as_str()));
    assert_eq!(history.ref_name, "HEAD");
    assert_eq!(history.commits.len(), 4);

    // Commits are sorted by (committer_ts, sha).
    let keys: Vec<(i64, String)> = history
        .commits
        .iter()
        .map(|c| (c.committer_ts, c.sha.clone()))
        .collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted);

    let root = history
        .commits
        .iter()
        .find(|c| c.sha == c1)
        .expect("root commit");
    assert_eq!(root.committer_ts, 1_600_000_100);
    assert_eq!(root.author_ts, 1_600_000_000);
    assert!(root.parents.is_empty());

    let feature_commit = history
        .commits
        .iter()
        .find(|c| c.sha == feature)
        .expect("feature commit");
    assert_eq!(feature_commit.parents, vec![c1.clone()]);
    assert_eq!(feature_commit.author_ts, 1_600_000_200);
    assert_eq!(feature_commit.committer_ts, 1_600_000_250);

    let main_commit = history
        .commits
        .iter()
        .find(|c| c.sha == main)
        .expect("main commit");
    assert_eq!(main_commit.parents, vec![c1.clone()]);

    let merge_commit = history
        .commits
        .iter()
        .find(|c| c.sha == merge)
        .expect("merge commit");
    assert_eq!(merge_commit.parents.len(), 2);
    assert!(merge_commit.parents.contains(&feature));
    assert!(merge_commit.parents.contains(&main));
    assert_eq!(merge_commit.author_ts, 1_600_000_400);
    assert_eq!(merge_commit.committer_ts, 1_600_000_450);

    let map = history.revision_map();
    assert_eq!(map.len(), 4);
    for (index, commit) in history.commits.iter().enumerate() {
        assert_eq!(map[&commit.sha].get(), index as u64 + 1);
    }
}

#[test]
fn detects_empty_repository() {
    let temp = TempDir::new("ingest-empty");
    let repo = temp.join("empty-repo");
    init_repo(&repo);

    let history = ingest(&repo).expect("ingest empty repo");
    assert!(history.empty);
    assert!(!history.shallow);
    assert!(history.head_sha.is_none());
    assert!(history.commits.is_empty());
    assert!(history.revision_map().is_empty());
}

#[test]
fn detects_shallow_clone() {
    let temp = TempDir::new("ingest-shallow");
    let origin = temp.join("origin");
    init_repo(&origin);
    commit_empty(&origin, "one", 1_600_000_000, 1_600_000_000);
    commit_empty(&origin, "two", 1_600_000_100, 1_600_000_100);

    let clone = temp.join("shallow-clone");
    let origin_url = format!("file://{}", origin.display());
    run_git(
        temp.path(),
        &[
            "clone",
            "-q",
            "--depth",
            "1",
            &origin_url,
            clone.to_str().unwrap(),
        ],
    );

    let history = ingest(&clone).expect("ingest shallow clone");
    assert!(history.shallow);
    assert!(!history.empty);
    assert_eq!(history.commits.len(), 1);
    assert!(history.head_sha.is_some());
}

#[test]
fn rejects_non_repository_and_missing_path() {
    let temp = TempDir::new("ingest-invalid");
    let err = ingest(temp.path()).expect_err("plain dir is not a repo");
    assert!(err.contains("not a git repository"), "{err}");

    let missing = temp.join("missing");
    let err = ingest(&missing).expect_err("missing path should fail");
    assert!(err.contains("does not exist"), "{err}");
}
