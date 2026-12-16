//! Local Git ingestion via the `git` CLI.
//!
//! This module is deliberately outside `grail-core`: it shells out to Git,
//! reads commit identity/timestamps/parents from `HEAD`, records shallow and
//! empty-history status, and maps commit SHAs to opaque
//! [`grail_core::RevisionId`]s deterministically.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use grail_core::RevisionId;

/// One commit read from local Git history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCommit {
    pub sha: String,
    /// Committer timestamp in Unix seconds UTC.
    pub committer_ts: i64,
    /// Author timestamp in Unix seconds UTC.
    pub author_ts: i64,
    pub parents: Vec<String>,
}

/// Ingested local repository history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHistory {
    /// Repository directory name, used as the default repo identity.
    pub name: String,
    /// Canonical repository root path.
    pub root: PathBuf,
    /// Resolved HEAD SHA, absent when the repository has no commits.
    pub head_sha: Option<String>,
    /// Ref whose ancestry was traversed.
    pub ref_name: String,
    /// Human-readable ancestry traversal policy.
    pub traversal: String,
    /// Whether Git reports a shallow repository.
    pub shallow: bool,
    /// Whether HEAD has no commits.
    pub empty: bool,
    /// Commits in deterministic `(committer_ts, sha)` order.
    pub commits: Vec<GitCommit>,
}

impl GitHistory {
    /// Maps each commit SHA to its stable opaque revision ID.
    ///
    /// IDs start at 1 and follow `(committer_ts, sha)` order so the mapping is
    /// deterministic and agrees with `grail-core`'s tie breaking.
    pub fn revision_map(&self) -> BTreeMap<String, RevisionId> {
        map_revision_ids(&self.commits)
    }
}

/// Assigns deterministic revision IDs to commits ordered by
/// `(committer_ts, sha)`.
pub fn map_revision_ids(commits: &[GitCommit]) -> BTreeMap<String, RevisionId> {
    let mut ordered: Vec<&GitCommit> = commits.iter().collect();
    ordered.sort_by(|a, b| (a.committer_ts, a.sha.as_str()).cmp(&(b.committer_ts, b.sha.as_str())));
    let mut map = BTreeMap::new();
    for (i, commit) in ordered.into_iter().enumerate() {
        map.insert(commit.sha.clone(), RevisionId::new(i as u64 + 1));
    }
    map
}

fn run_git(dir: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("failed to run git: {e}"))
}

fn stderr_text(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).trim().to_string()
}

fn repo_root(dir: &Path) -> Result<PathBuf, String> {
    // Works for ordinary and bare repositories via git itself.
    if let Ok(output) = run_git(dir, &["rev-parse", "--show-toplevel"]) {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !text.is_empty() {
                let path = PathBuf::from(text);
                return Ok(path.canonicalize().unwrap_or(path));
            }
        }
    }
    if let Ok(output) = run_git(dir, &["rev-parse", "--absolute-git-dir"]) {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !text.is_empty() {
                let path = PathBuf::from(text);
                return Ok(path.canonicalize().unwrap_or(path));
            }
        }
    }
    Ok(dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()))
}

fn detect_shallow(dir: &Path) -> Result<bool, String> {
    if let Ok(output) = run_git(dir, &["rev-parse", "--is-shallow-repository"]) {
        if output.status.success() {
            let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
            return Ok(value.eq_ignore_ascii_case("true"));
        }
    }
    // Fallback for older Git versions: inspect the shallow file.
    let output = run_git(dir, &["rev-parse", "--git-path", "shallow"])
        .map_err(|e| format!("failed to detect shallow history: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "failed to detect shallow history: {}",
            stderr_text(&output)
        ));
    }
    let raw_path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let shallow_path = PathBuf::from(raw_path);
    let shallow_path = if shallow_path.is_absolute() {
        shallow_path
    } else {
        dir.join(shallow_path)
    };
    match std::fs::metadata(&shallow_path) {
        Ok(meta) => Ok(meta.len() > 0),
        Err(_) => Ok(false),
    }
}

/// Ingests a local Git repository by traversing `HEAD`.
///
/// Empty repositories are reported through [`GitHistory::empty`] rather than
/// treated as an ingestion error. Shallow repositories are flagged through
/// [`GitHistory::shallow`]; callers can surface that the history is
/// incomplete.
pub fn ingest(path: &Path) -> Result<GitHistory, String> {
    ingest_at(path, None)
}

/// Ingests a local Git repository rooted at `rev` (or `HEAD` when `None`).
///
/// Manifest builds use this to ingest the exact selected release commit so
/// later commits on the branch cannot leak into the temporal index.
pub fn ingest_at(path: &Path, rev: Option<&str>) -> Result<GitHistory, String> {
    if !path.exists() {
        return Err(format!(
            "repository path does not exist: {}",
            path.display()
        ));
    }

    let check = run_git(path, &["rev-parse", "--git-dir"])?;
    if !check.status.success() {
        let detail = stderr_text(&check);
        return Err(format!(
            "not a git repository: {}{}",
            path.display(),
            if detail.is_empty() {
                String::new()
            } else {
                format!(" ({detail})")
            }
        ));
    }

    let root = repo_root(path)?;
    let shallow = detect_shallow(path)?;
    let ref_name = rev.unwrap_or("HEAD").to_string();
    let traversal = format!("git log {ref_name} (full ancestry)");

    let head_output = run_git(path, &["rev-parse", "--verify", "--quiet", &ref_name])?;
    let head_sha = if head_output.status.success() {
        let sha = String::from_utf8_lossy(&head_output.stdout)
            .trim()
            .to_string();
        if sha.is_empty() {
            None
        } else {
            Some(sha)
        }
    } else {
        None
    };

    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .filter(|n| !n.is_empty())
        .map(|n| n.strip_suffix(".git").unwrap_or(&n).to_string())
        .unwrap_or_else(|| "repository".to_string());

    let Some(_) = head_sha else {
        return Ok(GitHistory {
            name,
            root,
            head_sha: None,
            ref_name,
            traversal,
            shallow,
            empty: true,
            commits: Vec::new(),
        });
    };

    // Fields: full SHA, committer unix seconds, author unix seconds, parents.
    let fmt = "--format=%H%x1f%ct%x1f%at%x1f%P";
    let log = run_git(path, &["log", fmt, &ref_name])?;
    if !log.status.success() {
        return Err(format!(
            "failed to read git history for {}: {}",
            path.display(),
            stderr_text(&log)
        ));
    }

    let stdout = String::from_utf8_lossy(&log.stdout);
    let mut commits = Vec::new();
    for line in stdout.lines() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('\x1f').collect();
        if fields.len() != 4 {
            return Err(format!("unexpected git log output line: {line:?}"));
        }
        let sha = fields[0].trim().to_string();
        if sha.is_empty() {
            return Err("git log returned an empty commit SHA".to_string());
        }
        let committer_ts = fields[1]
            .trim()
            .parse::<i64>()
            .map_err(|_| format!("invalid committer timestamp for {sha}: {:?}", fields[1]))?;
        let author_ts = fields[2]
            .trim()
            .parse::<i64>()
            .map_err(|_| format!("invalid author timestamp for {sha}: {:?}", fields[2]))?;
        let parents = fields[3]
            .split_whitespace()
            .map(|p| p.to_string())
            .collect();
        commits.push(GitCommit {
            sha,
            committer_ts,
            author_ts,
            parents,
        });
    }

    // Log order is topological; normalize to the temporal contract order.
    commits.sort_by(|a, b| (a.committer_ts, a.sha.as_str()).cmp(&(b.committer_ts, b.sha.as_str())));
    commits.dedup_by(|a, b| a.sha == b.sha);

    Ok(GitHistory {
        name,
        root,
        head_sha,
        ref_name,
        traversal,
        shallow,
        empty: commits.is_empty(),
        commits,
    })
}

/// Resolves a revision expression to a full commit SHA in `path`.
pub fn resolve_commit(path: &Path, rev: &str) -> Result<String, String> {
    let expression = format!("{rev}^{{commit}}");
    let output = run_git(path, &["rev-parse", "--verify", "--quiet", &expression])?;
    if !output.status.success() {
        let detail = stderr_text(&output);
        return Err(format!(
            "cannot resolve revision {rev:?} in {}{}",
            path.display(),
            if detail.is_empty() {
                String::new()
            } else {
                format!(" ({detail})")
            }
        ));
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if sha.is_empty() {
        return Err(format!(
            "cannot resolve revision {rev:?} in {}",
            path.display()
        ));
    }
    Ok(sha)
}

/// Returns the canonical root of a local repository, if `path` is one.
pub fn local_root(path: &Path) -> Result<PathBuf, String> {
    if !path.exists() {
        return Err(format!(
            "repository path does not exist: {}",
            path.display()
        ));
    }
    let check = run_git(path, &["rev-parse", "--git-dir"])?;
    if !check.status.success() {
        let detail = stderr_text(&check);
        return Err(format!(
            "not a git repository: {}{}",
            path.display(),
            if detail.is_empty() {
                String::new()
            } else {
                format!(" ({detail})")
            }
        ));
    }
    repo_root(path)
}

/// Runs a Git command in `dir`, returning stdout on success.
pub fn run_git_text(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = run_git(dir, args)?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed in {}: {}",
            args.join(" "),
            dir.display(),
            stderr_text(&output)
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Returns the committer timestamp for a commit.
pub fn commit_timestamp(path: &Path, rev: &str) -> Result<i64, String> {
    let text = run_git_text(path, &["show", "-s", "--format=%ct", rev])?;
    text.trim()
        .parse::<i64>()
        .map_err(|_| format!("invalid commit timestamp for {rev}: {text:?}"))
}
