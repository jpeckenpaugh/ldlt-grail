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
use crate::hash::sha256_hex;
use crate::json::{self, Value};
use crate::time::{epoch_to_iso, parse_time};

pub const INDEX_SCHEMA: &str = "grail-index-v1";
pub const INDEX_DIR: &str = ".grail";
pub const INDEX_FILE: &str = "index.json";
pub const MEASUREMENT_SCHEMA: &str = "grail-measurement-v1";

/// Cache key for one structural measurement artifact.
///
/// A measurement is compatible only when repository identity, immutable commit
/// SHA, extractor version, rules/configuration hash and graph format all agree.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MeasurementCacheKey {
    pub repository: String,
    pub commit_sha: String,
    pub extractor_version: String,
    pub rules_hash: String,
    pub graph_format: String,
}

impl MeasurementCacheKey {
    pub fn new(
        repository: impl Into<String>,
        commit_sha: impl Into<String>,
        extractor_version: impl Into<String>,
        rules_hash: impl Into<String>,
        graph_format: impl Into<String>,
    ) -> Self {
        Self {
            repository: repository.into(),
            commit_sha: commit_sha.into(),
            extractor_version: extractor_version.into(),
            rules_hash: rules_hash.into(),
            graph_format: graph_format.into(),
        }
    }

    /// Stable human-readable join of all key components.
    pub fn canonical_string(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            self.repository,
            self.commit_sha,
            self.extractor_version,
            self.rules_hash,
            self.graph_format
        )
    }

    /// Hex SHA-256 of the canonical cache key string.
    pub fn digest(&self) -> String {
        sha256_hex(self.canonical_string().as_bytes())
    }

    pub fn to_json(&self) -> Value {
        json::obj(vec![
            ("repository", json::s(&self.repository)),
            ("repo", json::s(&self.repository)),
            ("repo_identity", json::s(&self.repository)),
            ("commit_sha", json::s(&self.commit_sha)),
            ("sha", json::s(&self.commit_sha)),
            ("extractor_version", json::s(&self.extractor_version)),
            ("rules_hash", json::s(&self.rules_hash)),
            ("graph_format", json::s(&self.graph_format)),
        ])
    }

    pub fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "cache_key: expected object".to_string())?;
        let repository = key_string(obj, &["repository", "repo", "repo_identity", "identity"])
            .ok_or_else(|| "cache_key.repository: expected string".to_string())?;
        let commit_sha = key_string(obj, &["commit_sha", "sha", "commit", "revision"])
            .ok_or_else(|| "cache_key.commit_sha: expected string".to_string())?;
        let extractor_version = key_string(obj, &["extractor_version", "extractor"])
            .ok_or_else(|| "cache_key.extractor_version: expected string".to_string())?;
        let rules_hash = key_string(obj, &["rules_hash", "rules"])
            .ok_or_else(|| "cache_key.rules_hash: expected string".to_string())?;
        let graph_format = key_string(obj, &["graph_format", "format"])
            .ok_or_else(|| "cache_key.graph_format: expected string".to_string())?;
        Ok(Self {
            repository,
            commit_sha,
            extractor_version,
            rules_hash,
            graph_format,
        })
    }
}

impl std::fmt::Display for MeasurementCacheKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.canonical_string())
    }
}

/// Origin and verification status of a measurement artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MeasurementSource {
    /// A publisher artifact whose digest, format, provenance, repository and
    /// revision were verified before acceptance.
    VerifiedPublisher,
    /// A graph built locally from the pinned commit without running project code.
    LocalBuild,
    /// No compatible measurement is available.
    Missing,
    /// An artifact failed validation and is retained only as quarantined evidence.
    Quarantined,
}

pub type MeasurementOrigin = MeasurementSource;
pub type MeasurementStatus = MeasurementSource;

impl MeasurementSource {
    pub fn as_str(self) -> &'static str {
        match self {
            MeasurementSource::VerifiedPublisher => "verified_publisher",
            MeasurementSource::LocalBuild => "local_build",
            MeasurementSource::Missing => "missing",
            MeasurementSource::Quarantined => "quarantined",
        }
    }

    pub fn is_available(self) -> bool {
        matches!(
            self,
            MeasurementSource::VerifiedPublisher | MeasurementSource::LocalBuild
        )
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "verified_publisher" | "verified-publisher" | "publisher" | "verified" => {
                Ok(MeasurementSource::VerifiedPublisher)
            }
            "local_build" | "local-build" | "local" => Ok(MeasurementSource::LocalBuild),
            "missing" | "absent" | "unmeasured" => Ok(MeasurementSource::Missing),
            "quarantined" | "quarantine" | "rejected" => Ok(MeasurementSource::Quarantined),
            other => Err(format!(
                "unsupported measurement source {other:?}; expected verified_publisher, local_build, missing or quarantined"
            )),
        }
    }
}

impl std::fmt::Display for MeasurementSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Provenance record joining a measurement cache key to its origin, digest and
/// verification outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeasurementProvenance {
    pub cache_key: MeasurementCacheKey,
    pub source: MeasurementSource,
    pub artifact_digest: Option<String>,
    pub publisher: Option<String>,
    pub origin: Option<String>,
    pub verified: bool,
    pub measured_at_ts: Option<i64>,
    pub reason: Option<String>,
}

impl MeasurementProvenance {
    pub fn verified_publisher(
        cache_key: MeasurementCacheKey,
        artifact_digest: impl Into<String>,
    ) -> Self {
        Self {
            cache_key,
            source: MeasurementSource::VerifiedPublisher,
            artifact_digest: Some(artifact_digest.into()),
            publisher: None,
            origin: None,
            verified: true,
            measured_at_ts: None,
            reason: None,
        }
    }

    pub fn local_build(cache_key: MeasurementCacheKey, artifact_digest: impl Into<String>) -> Self {
        Self {
            cache_key,
            source: MeasurementSource::LocalBuild,
            artifact_digest: Some(artifact_digest.into()),
            publisher: None,
            origin: None,
            verified: false,
            measured_at_ts: None,
            reason: None,
        }
    }

    pub fn missing(cache_key: MeasurementCacheKey) -> Self {
        Self {
            cache_key,
            source: MeasurementSource::Missing,
            artifact_digest: None,
            publisher: None,
            origin: None,
            verified: false,
            measured_at_ts: None,
            reason: None,
        }
    }

    pub fn quarantined(cache_key: MeasurementCacheKey, reason: impl Into<String>) -> Self {
        Self {
            cache_key,
            source: MeasurementSource::Quarantined,
            artifact_digest: None,
            publisher: None,
            origin: None,
            verified: false,
            measured_at_ts: None,
            reason: Some(reason.into()),
        }
    }

    pub fn with_publisher(mut self, publisher: impl Into<String>) -> Self {
        self.publisher = Some(publisher.into());
        self
    }

    pub fn with_origin(mut self, origin: impl Into<String>) -> Self {
        self.origin = Some(origin.into());
        self
    }

    pub fn with_measured_at(mut self, ts: i64) -> Self {
        self.measured_at_ts = Some(ts);
        self
    }

    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    pub fn is_available(&self) -> bool {
        self.source.is_available() && self.artifact_digest.is_some()
    }

    pub fn is_verified_publisher(&self) -> bool {
        self.source == MeasurementSource::VerifiedPublisher
    }

    pub fn is_local_build(&self) -> bool {
        self.source == MeasurementSource::LocalBuild
    }

    pub fn is_missing(&self) -> bool {
        self.source == MeasurementSource::Missing
    }

    pub fn is_quarantined(&self) -> bool {
        self.source == MeasurementSource::Quarantined
    }

    /// Accepts a publisher artifact only after checking format, digest,
    /// provenance origin, repository, revision and measurement configuration.
    pub fn accept_publisher(
        cache_key: MeasurementCacheKey,
        artifact: &PublisherArtifact,
        expected_digest: &str,
    ) -> Self {
        let mut problems = Vec::new();
        if expected_digest.trim().is_empty() {
            problems.push("missing expected digest".to_string());
        }
        if !artifact.digest.eq_ignore_ascii_case(expected_digest.trim()) {
            problems.push(format!(
                "digest mismatch (artifact {} != expected {})",
                artifact.digest, expected_digest
            ));
        }
        if !artifact.origin_verified || artifact.origin.as_deref().unwrap_or("").trim().is_empty() {
            problems.push(
                "unverified publisher provenance (a checksum alone does not establish origin)"
                    .to_string(),
            );
        }
        match artifact.repository.as_deref() {
            Some(repo) if identities_match(repo, &cache_key.repository) => {}
            Some(repo) => problems.push(format!(
                "repository mismatch (artifact {repo} != expected {})",
                cache_key.repository
            )),
            None => problems.push("artifact does not declare a repository".to_string()),
        }
        match artifact.commit_sha.as_deref() {
            Some(sha) if sha.eq_ignore_ascii_case(&cache_key.commit_sha) => {}
            Some(sha) => problems.push(format!(
                "revision mismatch (artifact {sha} != expected {})",
                cache_key.commit_sha
            )),
            None => problems.push("artifact does not declare a commit revision".to_string()),
        }
        match artifact.graph_format.as_deref() {
            Some(format) if format == cache_key.graph_format => {}
            Some(format) => problems.push(format!(
                "graph format mismatch (artifact {format} != expected {})",
                cache_key.graph_format
            )),
            None => problems.push("artifact does not declare a graph format".to_string()),
        }
        match artifact.extractor_version.as_deref() {
            Some(version) if version == cache_key.extractor_version => {}
            Some(version) => problems.push(format!(
                "extractor version mismatch (artifact {version} != expected {})",
                cache_key.extractor_version
            )),
            None => problems.push("artifact does not declare an extractor version".to_string()),
        }
        match artifact.rules_hash.as_deref() {
            Some(rules) if rules == cache_key.rules_hash => {}
            Some(rules) => problems.push(format!(
                "rules hash mismatch (artifact {rules} != expected {})",
                cache_key.rules_hash
            )),
            None => problems.push("artifact does not declare a rules hash".to_string()),
        }

        if problems.is_empty() {
            MeasurementProvenance::verified_publisher(
                cache_key,
                artifact.digest.to_ascii_lowercase(),
            )
            .with_publisher(
                artifact
                    .publisher
                    .clone()
                    .unwrap_or_else(|| "publisher".to_string()),
            )
            .with_origin(artifact.origin.clone().unwrap_or_default())
        } else {
            let mut provenance = MeasurementProvenance::quarantined(cache_key, problems.join("; "))
                .with_reason(problems.join("; "))
                .with_origin_opt(artifact.origin.clone());
            if !artifact.digest.is_empty() {
                provenance.artifact_digest = Some(artifact.digest.to_ascii_lowercase());
            }
            provenance
        }
    }

    fn with_origin_opt(mut self, origin: Option<String>) -> Self {
        if let Some(origin) = origin {
            self.origin = Some(origin);
        }
        self
    }

    pub fn to_json(&self) -> Value {
        json::obj(vec![
            ("schema", json::s(MEASUREMENT_SCHEMA)),
            ("cache_key", self.cache_key.to_json()),
            ("source", json::s(self.source.as_str())),
            ("verified", json::b(self.verified)),
            (
                "artifact_digest",
                match &self.artifact_digest {
                    Some(v) => json::s(v),
                    None => json::null(),
                },
            ),
            (
                "publisher",
                match &self.publisher {
                    Some(v) => json::s(v),
                    None => json::null(),
                },
            ),
            (
                "origin",
                match &self.origin {
                    Some(v) => json::s(v),
                    None => json::null(),
                },
            ),
            (
                "measured_at_ts",
                match self.measured_at_ts {
                    Some(ts) => json::i(ts),
                    None => json::null(),
                },
            ),
            (
                "measured_at",
                match self.measured_at_ts {
                    Some(ts) => json::s(&epoch_to_iso(ts)),
                    None => json::null(),
                },
            ),
            (
                "reason",
                match &self.reason {
                    Some(v) => json::s(v),
                    None => json::null(),
                },
            ),
        ])
    }

    pub fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "measurement provenance: expected object".to_string())?;
        let cache_key = match obj.get("cache_key") {
            Some(key_value) => MeasurementCacheKey::from_json(key_value)?,
            None => MeasurementCacheKey::from_json(value)
                .map_err(|_| "measurement provenance: missing cache_key".to_string())?,
        };
        let source_text = key_string(obj, &["source", "status", "origin_kind"])
            .ok_or_else(|| "measurement provenance.source: expected string".to_string())?;
        let source = MeasurementSource::parse(&source_text)?;
        let artifact_digest = opt_key_string(obj, &["artifact_digest", "digest"]);
        let publisher = opt_key_string(obj, &["publisher"]);
        let origin = opt_key_string(obj, &["origin", "provenance"]);
        let verified = obj
            .get("verified")
            .and_then(|v| v.as_bool())
            .unwrap_or(source == MeasurementSource::VerifiedPublisher);
        let measured_at_ts = obj
            .get("measured_at_ts")
            .and_then(|v| v.as_i64())
            .or_else(|| {
                obj.get("measured_at")
                    .and_then(|v| v.as_str())
                    .and_then(|s| parse_time(s).ok())
            });
        let reason = opt_key_string(obj, &["reason", "quarantine_reason"]);
        Ok(Self {
            cache_key,
            source,
            artifact_digest,
            publisher,
            origin,
            verified,
            measured_at_ts,
            reason,
        })
    }
}

/// Claimed publisher artifact metadata subject to verification.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PublisherArtifact {
    pub digest: String,
    pub repository: Option<String>,
    pub commit_sha: Option<String>,
    pub extractor_version: Option<String>,
    pub rules_hash: Option<String>,
    pub graph_format: Option<String>,
    pub publisher: Option<String>,
    pub origin: Option<String>,
    pub origin_verified: bool,
}

impl PublisherArtifact {
    pub fn new(
        digest: impl Into<String>,
        origin: impl Into<String>,
        origin_verified: bool,
    ) -> Self {
        Self {
            digest: digest.into(),
            origin: Some(origin.into()),
            origin_verified,
            ..Self::default()
        }
    }

    pub fn with_repository(mut self, repository: impl Into<String>) -> Self {
        self.repository = Some(repository.into());
        self
    }

    pub fn with_commit(mut self, commit_sha: impl Into<String>) -> Self {
        self.commit_sha = Some(commit_sha.into());
        self
    }

    pub fn with_extractor_version(mut self, version: impl Into<String>) -> Self {
        self.extractor_version = Some(version.into());
        self
    }

    pub fn with_rules_hash(mut self, rules_hash: impl Into<String>) -> Self {
        self.rules_hash = Some(rules_hash.into());
        self
    }

    pub fn with_graph_format(mut self, graph_format: impl Into<String>) -> Self {
        self.graph_format = Some(graph_format.into());
        self
    }

    pub fn with_publisher(mut self, publisher: impl Into<String>) -> Self {
        self.publisher = Some(publisher.into());
        self
    }

    pub fn verify(
        &self,
        cache_key: &MeasurementCacheKey,
        expected_digest: &str,
    ) -> MeasurementProvenance {
        MeasurementProvenance::accept_publisher(cache_key.clone(), self, expected_digest)
    }
}

/// Verifies publisher artifact metadata against a cache key.
pub fn verify_publisher_artifact(
    cache_key: &MeasurementCacheKey,
    artifact: &PublisherArtifact,
    expected_digest: &str,
) -> MeasurementProvenance {
    MeasurementProvenance::accept_publisher(cache_key.clone(), artifact, expected_digest)
}

/// Chooses a compatible artifact: verified publisher first, then a local build.
/// Otherwise reports missing or quarantined evidence explicitly.
pub fn resolve_measurement(
    cache_key: MeasurementCacheKey,
    publisher: Option<(&PublisherArtifact, &str)>,
    local_build_digest: Option<&str>,
) -> MeasurementProvenance {
    if let Some((artifact, expected_digest)) = publisher {
        let provenance =
            MeasurementProvenance::accept_publisher(cache_key.clone(), artifact, expected_digest);
        if provenance.is_available() {
            return provenance;
        }
        if let Some(digest) = local_build_digest {
            let mut local = MeasurementProvenance::local_build(cache_key, digest);
            local.reason = provenance
                .reason
                .map(|r| format!("publisher artifact quarantined: {r}; used local build"));
            return local;
        }
        return provenance;
    }
    if let Some(digest) = local_build_digest {
        return MeasurementProvenance::local_build(cache_key, digest);
    }
    MeasurementProvenance::missing(cache_key)
}

fn identities_match(a: &str, b: &str) -> bool {
    let norm = |s: &str| {
        let mut value = s.trim().to_ascii_lowercase();
        for prefix in ["https://", "http://", "git@", "ssh://git@"] {
            if let Some(rest) = value.strip_prefix(prefix) {
                value = rest.to_string();
                break;
            }
        }
        if let Some(rest) = value.strip_prefix("github.com:") {
            value = format!("github.com/{rest}");
        }
        if let Some(rest) = value.strip_suffix(".git") {
            value = rest.to_string();
        }
        while let Some(rest) = value.strip_suffix('/') {
            value = rest.to_string();
        }
        value
    };
    let (a, b) = (norm(a), norm(b));
    if a == b {
        return true;
    }
    a.ends_with(&format!("/{b}")) || b.ends_with(&format!("/{a}"))
}

fn key_string(obj: &BTreeMap<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(value) = obj.get(*key).and_then(|v| v.as_str()) {
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn opt_key_string(obj: &BTreeMap<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        match obj.get(*key) {
            Some(Value::String(s)) => return Some(s.clone()),
            Some(Value::Null) | None => {}
            Some(_) => {}
        }
    }
    None
}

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
    pub measurements: Vec<MeasurementProvenance>,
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
            measurements: Vec::new(),
        }
    }

    /// Builds a measurement cache key bound to this repository identity.
    pub fn measurement_key(
        &self,
        commit_sha: &str,
        extractor_version: &str,
        rules_hash: &str,
        graph_format: &str,
    ) -> MeasurementCacheKey {
        MeasurementCacheKey::new(
            self.name.clone(),
            commit_sha.to_string(),
            extractor_version.to_string(),
            rules_hash.to_string(),
            graph_format.to_string(),
        )
    }

    /// Looks up a recorded measurement for an exact cache key.
    pub fn measurement_for(
        &self,
        cache_key: &MeasurementCacheKey,
    ) -> Option<&MeasurementProvenance> {
        self.measurements.iter().find(|m| &m.cache_key == cache_key)
    }

    /// Looks up an available (verified publisher or local build) measurement.
    pub fn available_measurement_for(
        &self,
        cache_key: &MeasurementCacheKey,
    ) -> Option<&MeasurementProvenance> {
        self.measurement_for(cache_key).filter(|m| m.is_available())
    }

    /// Finds the best available measurement for an immutable commit SHA.
    ///
    /// Verified publisher artifacts are preferred over local builds; ties are
    /// broken deterministically by digest and cache key.
    pub fn available_measurement_for_commit(&self, sha: &str) -> Option<&MeasurementProvenance> {
        let mut candidates: Vec<&MeasurementProvenance> = self
            .measurements
            .iter()
            .filter(|m| m.is_available() && m.cache_key.commit_sha.eq_ignore_ascii_case(sha))
            .collect();
        candidates.sort_by(|a, b| {
            let rank = |m: &MeasurementProvenance| match m.source {
                MeasurementSource::VerifiedPublisher => 0u8,
                MeasurementSource::LocalBuild => 1,
                MeasurementSource::Quarantined => 2,
                MeasurementSource::Missing => 3,
            };
            rank(a)
                .cmp(&rank(b))
                .then_with(|| a.cache_key.cmp(&b.cache_key))
                .then_with(|| a.artifact_digest.cmp(&b.artifact_digest))
        });
        candidates.into_iter().next()
    }

    /// Finds any recorded measurement provenance (including quarantined or
    /// missing evidence) for an immutable commit SHA.
    pub fn measurement_status_for_commit(&self, sha: &str) -> Option<&MeasurementProvenance> {
        self.measurements
            .iter()
            .filter(|m| m.cache_key.commit_sha.eq_ignore_ascii_case(sha))
            .min_by(|a, b| {
                let rank = |m: &MeasurementProvenance| match m.source {
                    MeasurementSource::VerifiedPublisher => 0u8,
                    MeasurementSource::LocalBuild => 1,
                    MeasurementSource::Quarantined => 2,
                    MeasurementSource::Missing => 3,
                };
                rank(a)
                    .cmp(&rank(b))
                    .then_with(|| a.cache_key.cmp(&b.cache_key))
            })
    }

    /// Records or replaces measurement provenance for its cache key.
    pub fn record_measurement(&mut self, provenance: MeasurementProvenance) {
        if let Some(existing) = self
            .measurements
            .iter_mut()
            .find(|m| m.cache_key == provenance.cache_key)
        {
            *existing = provenance;
        } else {
            self.measurements.push(provenance);
            self.measurements
                .sort_by(|a, b| a.cache_key.cmp(&b.cache_key));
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

    pub fn to_json(&self) -> Value {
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
            (
                "measurements",
                json::arr(self.measurements.iter().map(|m| m.to_json()).collect()),
            ),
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

        let mut measurements = Vec::new();
        if let Some(measurements_arr) = obj.get("measurements").and_then(|v| v.as_array()) {
            for (i, item) in measurements_arr.iter().enumerate() {
                measurements.push(
                    MeasurementProvenance::from_json(item)
                        .map_err(|e| format!("{ctx}.measurements[{i}]: {e}"))?,
                );
            }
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
            measurements,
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

/// Returns the graph artifact store directory adjacent to an index file.
pub fn graphs_dir_for_index_path(index_path: &Path) -> PathBuf {
    index_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("graphs")
}

/// Mirrors graph artifacts from one index store to another so a combined
/// viewer index retains the digests it references.
pub fn sync_graph_store(source_index_path: &Path, dest_index_path: &Path) -> Result<(), String> {
    let source = graphs_dir_for_index_path(source_index_path);
    let dest = graphs_dir_for_index_path(dest_index_path);
    if source == dest || !source.is_dir() {
        return Ok(());
    }
    copy_dir_recursive(&source, &dest)
}

fn copy_dir_recursive(source: &Path, dest: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dest)
        .map_err(|e| format!("failed to create {}: {e}", dest.display()))?;
    let entries = std::fs::read_dir(source)
        .map_err(|e| format!("failed to read {}: {e}", source.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("failed to read directory entry: {e}"))?;
        let path = entry.path();
        let target = dest.join(entry.file_name());
        if path.is_dir() {
            copy_dir_recursive(&path, &target)?;
        } else if path.is_file() {
            std::fs::copy(&path, &target).map_err(|e| {
                format!(
                    "failed to copy {} to {}: {e}",
                    path.display(),
                    target.display()
                )
            })?;
        }
    }
    Ok(())
}

/// Ingests `repo_path`, builds its temporal index, measures the current HEAD
/// with gfy (reusing a compatible local snapshot/published artifact or falling
/// back to a local pinned-commit build), and writes the repository-local store.
pub fn build_and_save(
    repo_path: &Path,
    horizon_ts: i64,
) -> Result<(PathBuf, RepositoryIndex, GitHistory), String> {
    let history = git::ingest(repo_path)?;
    let mut repository = RepositoryIndex::from_history(&history, horizon_ts);
    let index_path = index_path_for(&history.root);
    if let Some(head_sha) = repository.head_sha.clone() {
        let graphs_dir = graphs_dir_for_index_path(&index_path);
        let config = crate::gfy::default_measurement_config();
        let options = crate::gfy::MeasureOptions::from_config(
            &repository.name,
            &history.root,
            &head_sha,
            &graphs_dir,
            &config,
        )
        .with_commit_count(Some(repository.revisions.len()));
        let outcome = crate::gfy::measure_repository_commit(&options);
        repository.record_measurement(outcome.provenance);
    }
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

    #[test]
    fn measurement_cache_key_joins_identity_commit_extractor_rules_and_format() {
        let key = MeasurementCacheKey::new(
            "github.com/jpeckenpaugh/ldlt-gpu",
            "a".repeat(40),
            "gfy-0.4.0",
            "rules-sha256",
            "gfy-graph-v1",
        );
        assert_eq!(
            key.canonical_string(),
            format!(
                "github.com/jpeckenpaugh/ldlt-gpu|{}|gfy-0.4.0|rules-sha256|gfy-graph-v1",
                "a".repeat(40)
            )
        );
        assert_eq!(key.digest().len(), 64);

        let mut changed = key.clone();
        changed.commit_sha = "b".repeat(40);
        assert_ne!(changed.digest(), key.digest());
        let mut changed_rules = key.clone();
        changed_rules.rules_hash = "other-rules".to_string();
        assert_ne!(changed_rules.digest(), key.digest());
        let mut changed_format = key.clone();
        changed_format.graph_format = "gfy-graph-v2".to_string();
        assert_ne!(changed_format.digest(), key.digest());

        let parsed = MeasurementCacheKey::from_json(&key.to_json()).unwrap();
        assert_eq!(parsed, key);
    }

    #[test]
    fn measurement_provenance_distinguishes_origins_and_persists() {
        let key = MeasurementCacheKey::new(
            "test-repo",
            "a".repeat(40),
            "0.4.0",
            "rules-v1",
            "gfy-graph-v1",
        );

        let verified = MeasurementProvenance::verified_publisher(key.clone(), "1".repeat(64))
            .with_publisher("ldlt-gpu-graph-index")
            .with_origin("https://github.com/jpeckenpaugh/ldlt-gpu/actions/runs/1")
            .with_measured_at(1_700_000_000);
        assert!(verified.is_available());
        assert!(verified.is_verified_publisher());
        assert!(verified.verified);
        assert_eq!(
            MeasurementProvenance::from_json(&verified.to_json()).unwrap(),
            verified
        );

        let local = MeasurementProvenance::local_build(key.clone(), "2".repeat(64));
        assert!(local.is_available());
        assert!(local.is_local_build());
        assert!(!local.verified);
        assert_eq!(
            MeasurementProvenance::from_json(&local.to_json()).unwrap(),
            local
        );

        let missing = MeasurementProvenance::missing(key.clone());
        assert!(!missing.is_available());
        assert!(missing.is_missing());
        assert_eq!(
            MeasurementProvenance::from_json(&missing.to_json()).unwrap(),
            missing
        );

        let quarantined = MeasurementProvenance::quarantined(key.clone(), "digest mismatch");
        assert!(!quarantined.is_available());
        assert!(quarantined.is_quarantined());
        assert_eq!(
            MeasurementProvenance::from_json(&quarantined.to_json()).unwrap(),
            quarantined
        );

        // Recording provenance in the repository index round-trips with it.
        let commits = vec![GitCommit {
            sha: "a".repeat(40),
            committer_ts: 1_000,
            author_ts: 900,
            parents: vec![],
        }];
        let mut repo = RepositoryIndex::from_history(&history(commits), 10_000);
        let repo_key = repo.measurement_key(&"a".repeat(40), "0.4.0", "rules-v1", "gfy-graph-v1");
        assert_eq!(repo_key.repository, "test-repo");
        repo.record_measurement(verified.clone());
        assert_eq!(repo.measurement_for(&repo_key), Some(&verified));
        assert_eq!(repo.available_measurement_for(&repo_key), Some(&verified));
        let index = Index::new(repo);
        let parsed = Index::from_json(&index.to_json()).unwrap();
        assert_eq!(parsed, index);
        assert_eq!(parsed.repositories[0].measurements, vec![verified]);
    }

    #[test]
    fn publisher_artifacts_are_verified_and_quarantined_on_failure() {
        let sha = "a".repeat(40);
        let key = MeasurementCacheKey::new(
            "github.com/jpeckenpaugh/ldlt-gpu",
            sha.clone(),
            "gfy-0.4.0",
            "rules-v1",
            "gfy-graph-v1",
        );
        let expected_digest = "d".repeat(64);
        let valid = PublisherArtifact::new(&expected_digest, "https://example.test/run/1", true)
            .with_repository("jpeckenpaugh/ldlt-gpu")
            .with_commit(&sha)
            .with_extractor_version("gfy-0.4.0")
            .with_rules_hash("rules-v1")
            .with_graph_format("gfy-graph-v1")
            .with_publisher("ldlt-gpu graph-index workflow");

        let accepted = verify_publisher_artifact(&key, &valid, &expected_digest);
        assert!(accepted.is_verified_publisher());
        assert!(accepted.is_available());
        assert!(accepted.verified);
        assert_eq!(
            accepted.artifact_digest.as_deref(),
            Some(expected_digest.as_str())
        );
        assert_eq!(
            accepted.publisher.as_deref(),
            Some("ldlt-gpu graph-index workflow")
        );
        assert_eq!(
            accepted.origin.as_deref(),
            Some("https://example.test/run/1")
        );

        // A matching checksum without a verified origin is not sufficient.
        let mut checksum_only = valid.clone();
        checksum_only.origin_verified = false;
        let rejected = checksum_only.verify(&key, &expected_digest);
        assert!(rejected.is_quarantined());
        assert!(!rejected.is_available());
        assert!(rejected
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("unverified publisher provenance"));

        // Corrupt bytes (digest mismatch) are quarantined.
        let corrupt = valid.verify(&key, &"e".repeat(64));
        assert!(corrupt.is_quarantined());
        assert!(corrupt
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("digest mismatch"));

        // Wrong repository or revision is quarantined.
        let mut wrong_repo = valid.clone();
        wrong_repo.repository = Some("github.com/jpeckenpaugh/other".to_string());
        let rejected = wrong_repo.verify(&key, &expected_digest);
        assert!(rejected.is_quarantined());
        assert!(rejected
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("repository mismatch"));

        let mut wrong_rev = valid.clone();
        wrong_rev.commit_sha = Some("b".repeat(40));
        let rejected = wrong_rev.verify(&key, &expected_digest);
        assert!(rejected.is_quarantined());
        assert!(rejected
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("revision mismatch"));

        // Missing historical graph falls back explicitly to local build or missing.
        let local = resolve_measurement(key.clone(), None, Some(&"f".repeat(64)));
        assert!(local.is_local_build());
        assert!(local.is_available());
        let missing = resolve_measurement(key.clone(), None, None);
        assert!(missing.is_missing());
        assert!(!missing.is_available());
        let recovered = resolve_measurement(
            key,
            Some((&checksum_only, &expected_digest)),
            Some(&"f".repeat(64)),
        );
        assert!(recovered.is_local_build());
        assert!(recovered
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("quarantined"));
    }
}
