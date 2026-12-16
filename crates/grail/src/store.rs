//! JSON persistence for built GRAIL temporal indexes.
//!
//! The index file stores the host-side repository metadata, the commit-to-
//! revision mapping, and the built bursts/anchors for every supported
//! resolution. Queries reconstruct the portable `grail-core` state machine
//! from the persisted revisions and horizon.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use grail_core::{Anchor, Burst, Resolution, Revision, RevisionId, TemporalIndex};

use crate::git::{self, GitHistory};
use crate::json::{self, Value};
use crate::time::{epoch_to_iso, parse_time};

pub const INDEX_SCHEMA: &str = "grail-index-v1";
pub const INDEX_DIR: &str = ".grail";
pub const INDEX_FILE: &str = "index.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedRevision {
    pub id: u64,
    pub sha: String,
    pub committer_ts: i64,
    pub author_ts: i64,
    pub parents: Vec<String>,
    pub parent_ids: Vec<u64>,
}

impl PersistedRevision {
    pub fn revision_id(&self) -> RevisionId {
        RevisionId::new(self.id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedBurst {
    pub started_ts: i64,
    pub ended_ts: i64,
    pub commit_count: usize,
    pub first_revision: u64,
    pub last_revision: u64,
    pub first_sha: String,
    pub last_sha: String,
}

impl PersistedBurst {
    pub fn from_core(burst: &Burst, shas: &BTreeMap<u64, &str>) -> Self {
        Self {
            started_ts: burst.started_ts,
            ended_ts: burst.ended_ts,
            commit_count: burst.commit_count,
            first_revision: burst.first_revision.get(),
            last_revision: burst.last_revision.get(),
            first_sha: shas
                .get(&burst.first_revision.get())
                .copied()
                .unwrap_or_default()
                .to_string(),
            last_sha: shas
                .get(&burst.last_revision.get())
                .copied()
                .unwrap_or_default()
                .to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedAnchor {
    pub revision_id: u64,
    pub sha: String,
    pub state_ts: i64,
    pub period_start_ts: i64,
    pub period_end_ts: i64,
    pub is_genesis: bool,
    pub burst_index: usize,
}

impl PersistedAnchor {
    pub fn from_core(anchor: &Anchor, shas: &BTreeMap<u64, &str>) -> Self {
        Self {
            revision_id: anchor.revision.get(),
            sha: shas
                .get(&anchor.revision.get())
                .copied()
                .unwrap_or_default()
                .to_string(),
            state_ts: anchor.state_ts,
            period_start_ts: anchor.period_start_ts,
            period_end_ts: anchor.period_end_ts,
            is_genesis: anchor.is_genesis,
            burst_index: anchor.burst_index,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedResolution {
    pub resolution: Resolution,
    pub seconds: i64,
    pub bursts: Vec<PersistedBurst>,
    pub anchors: Vec<PersistedAnchor>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryIndex {
    pub name: String,
    pub slug: String,
    pub path: String,
    pub head_sha: Option<String>,
    pub ref_name: String,
    pub traversal: String,
    pub shallow: bool,
    pub empty: bool,
    pub horizon_ts: i64,
    pub revisions: Vec<PersistedRevision>,
    pub resolutions: Vec<PersistedResolution>,
}

impl RepositoryIndex {
    /// Builds the persisted temporal index for one ingested repository.
    pub fn from_history(history: &GitHistory, horizon_ts: i64) -> Self {
        let revision_map = history.revision_map();
        let id_to_sha: BTreeMap<u64, String> = revision_map
            .iter()
            .map(|(sha, id)| (id.get(), sha.clone()))
            .collect();

        let revisions: Vec<PersistedRevision> = history
            .commits
            .iter()
            .map(|commit| {
                let id = revision_map[&commit.sha];
                let parent_ids = commit
                    .parents
                    .iter()
                    .filter_map(|p| revision_map.get(p).map(|id| id.get()))
                    .collect();
                PersistedRevision {
                    id: id.get(),
                    sha: commit.sha.clone(),
                    committer_ts: commit.committer_ts,
                    author_ts: commit.author_ts,
                    parents: commit.parents.clone(),
                    parent_ids,
                }
            })
            .collect();

        let core_revisions: Vec<Revision> = revisions
            .iter()
            .map(|r| Revision::new(RevisionId::new(r.id), r.committer_ts, r.author_ts))
            .collect();
        let sha_lookup: BTreeMap<u64, &str> = id_to_sha
            .iter()
            .map(|(id, sha)| (*id, sha.as_str()))
            .collect();

        let resolutions = Resolution::ALL
            .iter()
            .map(|resolution| {
                let index = TemporalIndex::build(&core_revisions, *resolution, horizon_ts);
                PersistedResolution {
                    resolution: *resolution,
                    seconds: resolution.seconds(),
                    bursts: index
                        .bursts()
                        .iter()
                        .map(|b| PersistedBurst::from_core(b, &sha_lookup))
                        .collect(),
                    anchors: index
                        .anchors()
                        .iter()
                        .map(|a| PersistedAnchor::from_core(a, &sha_lookup))
                        .collect(),
                }
            })
            .collect();

        let slug = history.name.to_ascii_lowercase();
        Self {
            name: history.name.clone(),
            slug,
            path: history.root.display().to_string(),
            head_sha: history.head_sha.clone(),
            ref_name: history.ref_name.clone(),
            traversal: history.traversal.clone(),
            shallow: history.shallow,
            empty: history.empty || revisions.is_empty(),
            horizon_ts,
            revisions,
            resolutions,
        }
    }

    /// Reconstructs `grail-core` revisions from the persisted mapping.
    pub fn core_revisions(&self) -> Vec<Revision> {
        let mut revisions: Vec<Revision> = self
            .revisions
            .iter()
            .map(|r| Revision::new(RevisionId::new(r.id), r.committer_ts, r.author_ts))
            .collect();
        revisions.sort_by_key(|r| (r.committer_ts, r.id));
        revisions
    }

    /// Rebuilds the portable temporal index for a resolution.
    pub fn core_index(&self, resolution: Resolution) -> TemporalIndex {
        TemporalIndex::build(&self.core_revisions(), resolution, self.horizon_ts)
    }

    pub fn revision_by_id(&self, id: RevisionId) -> Option<&PersistedRevision> {
        self.revisions.iter().find(|r| r.id == id.get())
    }

    pub fn revision_by_sha(&self, sha: &str) -> Option<&PersistedRevision> {
        self.revisions.iter().find(|r| r.sha == sha)
    }

    pub fn resolution_index(&self, resolution: Resolution) -> Option<&PersistedResolution> {
        self.resolutions.iter().find(|r| r.resolution == resolution)
    }

    fn to_json(&self) -> Value {
        let revisions = self
            .revisions
            .iter()
            .map(|r| {
                json::obj(vec![
                    ("id", json::i(r.id as i64)),
                    ("revision_id", json::i(r.id as i64)),
                    ("sha", json::s(&r.sha)),
                    ("committer_ts", json::i(r.committer_ts)),
                    ("committer", json::s(&epoch_to_iso(r.committer_ts))),
                    ("author_ts", json::i(r.author_ts)),
                    ("author", json::s(&epoch_to_iso(r.author_ts))),
                    (
                        "parents",
                        json::arr(r.parents.iter().map(|p| json::s(p)).collect()),
                    ),
                    (
                        "parent_ids",
                        json::arr(r.parent_ids.iter().map(|id| json::i(*id as i64)).collect()),
                    ),
                ])
            })
            .collect();

        let resolutions = self
            .resolutions
            .iter()
            .map(|res| {
                let bursts = res
                    .bursts
                    .iter()
                    .map(|b| {
                        json::obj(vec![
                            ("started_ts", json::i(b.started_ts)),
                            ("started", json::s(&epoch_to_iso(b.started_ts))),
                            ("ended_ts", json::i(b.ended_ts)),
                            ("ended", json::s(&epoch_to_iso(b.ended_ts))),
                            ("commit_count", json::i(b.commit_count as i64)),
                            ("first_revision", json::i(b.first_revision as i64)),
                            ("last_revision", json::i(b.last_revision as i64)),
                            ("first_sha", json::s(&b.first_sha)),
                            ("last_sha", json::s(&b.last_sha)),
                        ])
                    })
                    .collect();
                let anchors = res
                    .anchors
                    .iter()
                    .map(|a| {
                        json::obj(vec![
                            ("revision_id", json::i(a.revision_id as i64)),
                            ("sha", json::s(&a.sha)),
                            ("short", json::s(&short_sha(&a.sha))),
                            ("state_ts", json::i(a.state_ts)),
                            ("state", json::s(&epoch_to_iso(a.state_ts))),
                            ("period_start_ts", json::i(a.period_start_ts)),
                            ("period_start", json::s(&epoch_to_iso(a.period_start_ts))),
                            ("period_end_ts", json::i(a.period_end_ts)),
                            ("period_end", json::s(&epoch_to_iso(a.period_end_ts))),
                            ("is_genesis", json::b(a.is_genesis)),
                            ("burst_index", json::i(a.burst_index as i64)),
                        ])
                    })
                    .collect();
                json::obj(vec![
                    ("resolution", json::s(res.resolution.as_str())),
                    ("seconds", json::i(res.seconds)),
                    ("bursts", json::arr(bursts)),
                    ("anchors", json::arr(anchors)),
                ])
            })
            .collect();

        let head_sha = match &self.head_sha {
            Some(sha) => json::s(sha),
            None => json::null(),
        };
        json::obj(vec![
            ("name", json::s(&self.name)),
            ("slug", json::s(&self.slug)),
            ("path", json::s(&self.path)),
            ("head_sha", head_sha),
            ("ref", json::s(&self.ref_name)),
            ("traversal", json::s(&self.traversal)),
            ("shallow", json::b(self.shallow)),
            ("empty", json::b(self.empty)),
            ("horizon_ts", json::i(self.horizon_ts)),
            ("horizon", json::s(&epoch_to_iso(self.horizon_ts))),
            ("revisions", json::arr(revisions)),
            ("resolutions", json::arr(resolutions)),
        ])
    }

    fn from_json(value: &Value, ctx: &str) -> Result<Self, String> {
        let obj = expect_object(value, ctx)?;
        let name = req_string(obj, "name", ctx)?;
        let slug = opt_string(obj, "slug").unwrap_or_else(|| name.to_ascii_lowercase());
        let path = req_string(obj, "path", ctx)?;
        let head_sha = opt_nullable_string(obj, "head_sha", ctx)?;
        let ref_name = opt_string(obj, "ref").unwrap_or_else(|| "HEAD".to_string());
        let traversal = opt_string(obj, "traversal")
            .unwrap_or_else(|| "git log HEAD (full ancestry)".to_string());
        let shallow = req_bool(obj, "shallow", ctx)?;
        let empty = req_bool(obj, "empty", ctx)?;
        let horizon_ts = req_i64(obj, "horizon_ts", ctx)?;

        let revisions_arr = req_array(obj, "revisions", ctx)?;
        let mut revisions = Vec::with_capacity(revisions_arr.len());
        for (i, item) in revisions_arr.iter().enumerate() {
            let rctx = format!("{ctx}.revisions[{i}]");
            let robj = expect_object(item, &rctx)?;
            let id = req_u64(robj, "id", &rctx)?;
            let sha = req_string(robj, "sha", &rctx)?;
            let committer_ts = req_i64(robj, "committer_ts", &rctx)?;
            let author_ts = req_i64(robj, "author_ts", &rctx)?;
            let parents = string_array(robj, "parents", &rctx)?;
            let parent_ids = u64_array(robj, "parent_ids", &rctx)?;
            revisions.push(PersistedRevision {
                id,
                sha,
                committer_ts,
                author_ts,
                parents,
                parent_ids,
            });
        }

        let resolutions_arr = req_array(obj, "resolutions", ctx)?;
        let mut resolutions = Vec::with_capacity(resolutions_arr.len());
        for (i, item) in resolutions_arr.iter().enumerate() {
            let rctx = format!("{ctx}.resolutions[{i}]");
            let robj = expect_object(item, &rctx)?;
            let res_token = req_string(robj, "resolution", &rctx)?;
            let resolution =
                Resolution::from_str(&res_token).map_err(|e| format!("{rctx}.resolution: {e}"))?;
            let seconds = opt_i64(robj, "seconds").unwrap_or_else(|| resolution.seconds());
            let bursts_arr = req_array(robj, "bursts", &rctx)?;
            let mut bursts = Vec::with_capacity(bursts_arr.len());
            for (j, b) in bursts_arr.iter().enumerate() {
                let bctx = format!("{rctx}.bursts[{j}]");
                let bobj = expect_object(b, &bctx)?;
                bursts.push(PersistedBurst {
                    started_ts: req_i64(bobj, "started_ts", &bctx)?,
                    ended_ts: req_i64(bobj, "ended_ts", &bctx)?,
                    commit_count: req_usize(bobj, "commit_count", &bctx)?,
                    first_revision: req_u64(bobj, "first_revision", &bctx)?,
                    last_revision: req_u64(bobj, "last_revision", &bctx)?,
                    first_sha: opt_string(bobj, "first_sha").unwrap_or_default(),
                    last_sha: opt_string(bobj, "last_sha").unwrap_or_default(),
                });
            }
            let anchors_arr = req_array(robj, "anchors", &rctx)?;
            let mut anchors = Vec::with_capacity(anchors_arr.len());
            for (j, a) in anchors_arr.iter().enumerate() {
                let actx = format!("{rctx}.anchors[{j}]");
                let aobj = expect_object(a, &actx)?;
                anchors.push(PersistedAnchor {
                    revision_id: req_u64(aobj, "revision_id", &actx)?,
                    sha: req_string(aobj, "sha", &actx)?,
                    state_ts: req_i64(aobj, "state_ts", &actx)?,
                    period_start_ts: req_i64(aobj, "period_start_ts", &actx)?,
                    period_end_ts: req_i64(aobj, "period_end_ts", &actx)?,
                    is_genesis: req_bool(aobj, "is_genesis", &actx)?,
                    burst_index: req_usize(aobj, "burst_index", &actx)?,
                });
            }
            resolutions.push(PersistedResolution {
                resolution,
                seconds,
                bursts,
                anchors,
            });
        }

        Ok(Self {
            name,
            slug,
            path,
            head_sha,
            ref_name,
            traversal,
            shallow,
            empty,
            horizon_ts,
            revisions,
            resolutions,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    pub schema: String,
    pub repositories: Vec<RepositoryIndex>,
}

impl Index {
    pub fn new(repository: RepositoryIndex) -> Self {
        Self {
            schema: INDEX_SCHEMA.to_string(),
            repositories: vec![repository],
        }
    }

    pub fn empty() -> Self {
        Self {
            schema: INDEX_SCHEMA.to_string(),
            repositories: Vec::new(),
        }
    }

    /// Inserts or replaces a repository (matching by name or canonical path).
    pub fn upsert(&mut self, repository: RepositoryIndex) {
        if let Some(existing) = self
            .repositories
            .iter_mut()
            .find(|r| r.name == repository.name || r.path == repository.path)
        {
            *existing = repository;
        } else {
            self.repositories.push(repository);
        }
    }

    pub fn select_repo(&self, query: Option<&str>) -> Result<&RepositoryIndex, String> {
        match query {
            Some(query) => {
                let q = query.trim();
                if let Some(repo) = self
                    .repositories
                    .iter()
                    .find(|r| r.name == q || r.slug == q.to_ascii_lowercase() || r.path == q)
                {
                    return Ok(repo);
                }
                if let Some(repo) = self.repositories.iter().find(|r| {
                    r.name.eq_ignore_ascii_case(q)
                        || r.slug.eq_ignore_ascii_case(q)
                        || Path::new(&r.path)
                            .file_name()
                            .map(|n| n.to_string_lossy().eq_ignore_ascii_case(q))
                            .unwrap_or(false)
                }) {
                    return Ok(repo);
                }
                Err(format!("repository not found in index: {query}"))
            }
            None => match self.repositories.as_slice() {
                [] => Err(
                    "index contains no repositories; run 'grail build <path>' first".to_string(),
                ),
                [only] => Ok(only),
                _ => {
                    let names: Vec<&str> =
                        self.repositories.iter().map(|r| r.name.as_str()).collect();
                    Err(format!(
                        "multiple repositories in index ({}); specify --repo NAME",
                        names.join(", ")
                    ))
                }
            },
        }
    }

    pub fn to_json(&self) -> Value {
        json::obj(vec![
            ("schema", json::s(&self.schema)),
            (
                "repositories",
                json::arr(self.repositories.iter().map(|r| r.to_json()).collect()),
            ),
        ])
    }

    pub fn from_json(value: &Value) -> Result<Self, String> {
        let obj = expect_object(value, "index")?;
        let schema = req_string(obj, "schema", "index")?;
        if schema != INDEX_SCHEMA {
            return Err(format!(
                "unsupported index schema {schema:?}; expected {INDEX_SCHEMA:?}"
            ));
        }
        let repos = req_array(obj, "repositories", "index")?;
        let mut repositories = Vec::with_capacity(repos.len());
        for (i, item) in repos.iter().enumerate() {
            repositories.push(RepositoryIndex::from_json(
                item,
                &format!("index.repositories[{i}]"),
            )?);
        }
        Ok(Self {
            schema,
            repositories,
        })
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read index {}: {e}", path.display()))?;
        let value = json::parse(&text)
            .map_err(|e| format!("failed to parse index {}: {e}", path.display()))?;
        Self::from_json(&value).map_err(|e| format!("invalid index {}: {e}", path.display()))
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
        }
        let data = json::stringify(&self.to_json());
        let tmp = path.with_file_name(format!(
            "{}.tmp-{}",
            path.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| INDEX_FILE.to_string()),
            std::process::id()
        ));
        std::fs::write(&tmp, data)
            .map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, path)
            .map_err(|e| format!("failed to replace {}: {e}", path.display()))?;
        Ok(())
    }

    /// Saves this repository into an existing index at `path`, preserving
    /// other repositories, or creates a new index.
    pub fn save_repository(path: &Path, repository: RepositoryIndex) -> Result<(), String> {
        let mut index = if path.exists() {
            match Self::load(path) {
                Ok(index) => index,
                Err(_) => Self::empty(),
            }
        } else {
            Self::empty()
        };
        index.upsert(repository);
        index.save(path)
    }
}

/// Returns `<repo>/.grail/index.json`.
pub fn index_path_for(repo_root: &Path) -> PathBuf {
    repo_root.join(INDEX_DIR).join(INDEX_FILE)
}

/// Finds the nearest `.grail/index.json` at or above `start`.
pub fn find_index_path(start: &Path) -> Result<PathBuf, String> {
    if let Ok(explicit) = std::env::var("GRAIL_INDEX") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!(
            "GRAIL_INDEX does not point to a file: {}",
            path.display()
        ));
    }
    let mut dir = start
        .canonicalize()
        .map_err(|e| format!("failed to resolve {}: {e}", start.display()))?;
    loop {
        let candidate = dir.join(INDEX_DIR).join(INDEX_FILE);
        if candidate.is_file() {
            return Ok(candidate);
        }
        if !dir.pop() {
            break;
        }
    }
    Err(format!(
        "no GRAIL index found from {} upward; run 'grail build <path>' first",
        start.display()
    ))
}

/// Ingests `repo_path`, builds its temporal index, and writes it to the
/// repository-local store.
pub fn build_and_save(
    repo_path: &Path,
    horizon_ts: i64,
) -> Result<(PathBuf, RepositoryIndex, GitHistory), String> {
    let history = git::ingest(repo_path)?;
    let repository = RepositoryIndex::from_history(&history, horizon_ts);
    let index_path = index_path_for(&history.root);
    Index::save_repository(&index_path, repository.clone())?;
    Ok((index_path, repository, history))
}

pub fn short_sha(sha: &str) -> String {
    sha.chars().take(8).collect()
}

/// Formatting helper for human-readable timestamps used in CLI output.
pub fn iso_or_unknown(ts: Option<i64>) -> String {
    match ts {
        Some(ts) => epoch_to_iso(ts),
        None => "unknown".to_string(),
    }
}

/// Parse a horizon argument, returning `fallback` when absent.
pub fn parse_horizon(value: Option<&str>, fallback: i64) -> Result<i64, String> {
    match value {
        Some(text) => parse_time(text),
        None => Ok(fallback),
    }
}

// --- JSON decoding helpers ---

type JsonObject = BTreeMap<String, Value>;

fn expect_object<'a>(value: &'a Value, ctx: &str) -> Result<&'a JsonObject, String> {
    value
        .as_object()
        .ok_or_else(|| format!("{ctx}: expected object"))
}

fn req_string(obj: &JsonObject, key: &str, ctx: &str) -> Result<String, String> {
    obj.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("{ctx}.{key}: expected string"))
}

fn opt_string(obj: &JsonObject, key: &str) -> Option<String> {
    obj.get(key).and_then(|v| v.as_str()).map(|s| s.to_string())
}

fn opt_nullable_string(obj: &JsonObject, key: &str, ctx: &str) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("{ctx}.{key}: expected string or null")),
    }
}

fn req_i64(obj: &JsonObject, key: &str, ctx: &str) -> Result<i64, String> {
    obj.get(key)
        .and_then(|v| v.as_i64())
        .ok_or_else(|| format!("{ctx}.{key}: expected integer"))
}

fn opt_i64(obj: &JsonObject, key: &str) -> Option<i64> {
    obj.get(key).and_then(|v| v.as_i64())
}

fn req_u64(obj: &JsonObject, key: &str, ctx: &str) -> Result<u64, String> {
    let value = req_i64(obj, key, ctx)?;
    if value < 0 {
        return Err(format!("{ctx}.{key}: expected non-negative integer"));
    }
    Ok(value as u64)
}

fn req_usize(obj: &JsonObject, key: &str, ctx: &str) -> Result<usize, String> {
    req_u64(obj, key, ctx).map(|v| v as usize)
}

fn req_bool(obj: &JsonObject, key: &str, ctx: &str) -> Result<bool, String> {
    obj.get(key)
        .and_then(|v| v.as_bool())
        .ok_or_else(|| format!("{ctx}.{key}: expected boolean"))
}

fn req_array<'a>(obj: &'a JsonObject, key: &str, ctx: &str) -> Result<&'a [Value], String> {
    obj.get(key)
        .and_then(|v| v.as_array())
        .map(|v| v.as_slice())
        .ok_or_else(|| format!("{ctx}.{key}: expected array"))
}

fn string_array(obj: &JsonObject, key: &str, ctx: &str) -> Result<Vec<String>, String> {
    let arr = req_array(obj, key, ctx)?;
    arr.iter()
        .map(|v| {
            v.as_str()
                .map(|s| s.to_string())
                .ok_or_else(|| format!("{ctx}.{key}: expected array of strings"))
        })
        .collect()
}

fn u64_array(obj: &JsonObject, key: &str, ctx: &str) -> Result<Vec<u64>, String> {
    let arr = req_array(obj, key, ctx)?;
    arr.iter()
        .map(|v| match v.as_i64() {
            Some(n) if n >= 0 => Ok(n as u64),
            _ => Err(format!(
                "{ctx}.{key}: expected array of non-negative integers"
            )),
        })
        .collect()
}

/// Helper used by tests or callers that want a compact single-line preview.
pub fn describe_repository(repo: &RepositoryIndex) -> String {
    let mut out = String::new();
    let _ = write!(
        out,
        "{}: {} commits, {} revisions, shallow={}, empty={}, horizon={}",
        repo.name,
        repo.revisions.len(),
        repo.revisions.len(),
        repo.shallow,
        repo.empty,
        epoch_to_iso(repo.horizon_ts)
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::GitCommit;

    fn history(commits: Vec<GitCommit>) -> GitHistory {
        GitHistory {
            name: "test-repo".to_string(),
            root: PathBuf::from("/tmp/test-repo"),
            head_sha: commits.last().map(|c| c.sha.clone()),
            ref_name: "HEAD".to_string(),
            traversal: "git log HEAD (full ancestry)".to_string(),
            shallow: false,
            empty: commits.is_empty(),
            commits,
        }
    }

    #[test]
    fn builds_and_round_trips_index_json() {
        let commits = vec![
            GitCommit {
                sha: "a".repeat(40),
                committer_ts: 1_000,
                author_ts: 900,
                parents: vec![],
            },
            GitCommit {
                sha: "b".repeat(40),
                committer_ts: 2_000,
                author_ts: 1_900,
                parents: vec!["a".repeat(40)],
            },
        ];
        let history = history(commits);
        let repo = RepositoryIndex::from_history(&history, 10_000);
        assert_eq!(repo.revisions.len(), 2);
        assert_eq!(repo.revisions[1].parents, vec!["a".repeat(40)]);
        assert_eq!(repo.revisions[1].parent_ids, vec![1]);
        let day = repo.resolution_index(Resolution::Day1).unwrap();
        assert_eq!(day.anchors.len(), 1);
        assert_eq!(day.anchors[0].sha, "b".repeat(40));

        let index = Index::new(repo);
        let parsed = Index::from_json(&index.to_json()).unwrap();
        assert_eq!(parsed, index);

        let path = std::env::temp_dir().join(format!(
            "grail-store-test-{}/.grail/index.json",
            std::process::id()
        ));
        index.save(&path).unwrap();
        let loaded = Index::load(&path).unwrap();
        assert_eq!(loaded, index);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }
}
