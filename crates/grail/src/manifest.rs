//! Cohort manifest and frozen lock-manifest support.
//!
//! A cohort manifest (`lodolite.toml`) selects repositories, a revision policy
//! and an observation horizon as data. Building it discovers the selected
//! commit per repository and writes a machine-readable lock manifest with
//! source identity, horizon, selected revisions, tool versions, digests and
//! availability. `--locked` replays that frozen selection without re-running
//! discovery.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use crate::git;
use crate::hash::sha256_hex;
use crate::json::{self, Value};
use crate::store::{Index, MeasurementProvenance, RepositoryIndex};
use crate::time::{epoch_to_iso, now_ts, parse_time};

pub const MANIFEST_SCHEMA: &str = "grail-manifest-v1";
pub const LOCK_SCHEMA: &str = "grail-lock-v1";
pub const DEFAULT_REVISION_POLICY: &str = "highest-stable-release";

/// Minimal TOML value used for parsing and generating cohort manifests.
#[derive(Debug, Clone, PartialEq)]
pub enum TomlValue {
    String(String),
    Integer(i64),
    Float(f64),
    Bool(bool),
    Array(Vec<TomlValue>),
    Table(BTreeMap<String, TomlValue>),
}

impl TomlValue {
    fn as_table(&self) -> Option<&BTreeMap<String, TomlValue>> {
        match self {
            TomlValue::Table(table) => Some(table),
            _ => None,
        }
    }
}

/// Measurement configuration recorded alongside a cohort/lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeasurementConfig {
    pub extractor_version: String,
    pub rules_hash: String,
    pub graph_format: String,
}

impl Default for MeasurementConfig {
    fn default() -> Self {
        Self {
            extractor_version: "unknown".to_string(),
            rules_hash: "default".to_string(),
            graph_format: "grail-graph-v1".to_string(),
        }
    }
}

impl MeasurementConfig {
    fn to_json(&self) -> Value {
        json::obj(vec![
            ("extractor_version", json::s(&self.extractor_version)),
            ("rules_hash", json::s(&self.rules_hash)),
            ("graph_format", json::s(&self.graph_format)),
        ])
    }

    fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "measurement_config: expected object".to_string())?;
        let defaults = Self::default();
        Ok(Self {
            extractor_version: opt_string(obj, &["extractor_version", "extractor"])
                .unwrap_or(defaults.extractor_version),
            rules_hash: opt_string(obj, &["rules_hash", "rules"]).unwrap_or(defaults.rules_hash),
            graph_format: opt_string(obj, &["graph_format", "format"])
                .unwrap_or(defaults.graph_format),
        })
    }
}

/// One repository entry in a cohort manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestRepo {
    pub name: String,
    /// Repository slug (`owner/name` or `name`) for repository entries.
    pub repository: Option<String>,
    pub owner: Option<String>,
    pub host: Option<String>,
    pub url: Option<String>,
    /// Local checkout path, relative to the manifest directory when relative.
    pub path: Option<String>,
    pub packages: Vec<String>,
    /// Explicit rev/tag overrides, if any.
    pub rev: Option<String>,
    pub tag: Option<String>,
    pub release_line: Option<String>,
    pub revision_policy: Option<String>,
    pub allow_fallback: bool,
    /// Optional path to a published gfy artifact (`graph.bin` or descriptor).
    pub published_graph: Option<String>,
}

/// A parsed cohort manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub schema: String,
    pub name: Option<String>,
    pub owner: Option<String>,
    pub host: Option<String>,
    pub horizon_ts: Option<i64>,
    pub release_line: Option<String>,
    pub revision_policy: String,
    pub measurement: MeasurementConfig,
    pub repos: Vec<ManifestRepo>,
}

/// Stable identity of a cohort source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceIdentity {
    /// `repository` for a remote project identity or `local` for a bare path.
    pub kind: String,
    /// Canonical source identity (for example `github.com/owner/name`).
    pub identity: String,
    pub host: Option<String>,
    pub owner: Option<String>,
    /// `owner/name` or `name` for repository entries.
    pub repository: Option<String>,
    pub url: Option<String>,
    /// Local checkout path relative to the manifest/lock directory.
    pub local_path: Option<String>,
}

impl SourceIdentity {
    fn to_json(&self) -> Value {
        json::obj(vec![
            ("kind", json::s(&self.kind)),
            ("identity", json::s(&self.identity)),
            ("host", opt_json_string(&self.host)),
            ("owner", opt_json_string(&self.owner)),
            ("repository", opt_json_string(&self.repository)),
            ("url", opt_json_string(&self.url)),
            ("local_path", opt_json_string(&self.local_path)),
        ])
    }

    fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "source: expected object".to_string())?;
        let identity = opt_string(obj, &["identity", "source_identity"])
            .ok_or_else(|| "source.identity: expected string".to_string())?;
        let local_path = opt_string(obj, &["local_path", "path"]);
        let kind = opt_string(obj, &["kind"]).unwrap_or_else(|| {
            if local_path.is_some() {
                "local"
            } else {
                "repository"
            }
            .to_string()
        });
        Ok(Self {
            kind,
            identity,
            host: opt_string(obj, &["host"]),
            owner: opt_string(obj, &["owner"]),
            repository: opt_string(obj, &["repository", "repo", "slug"]),
            url: opt_string(obj, &["url"]),
            local_path,
        })
    }
}

/// A resolved, frozen commit selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedRevision {
    pub sha: String,
    pub tag: Option<String>,
    pub ref_name: Option<String>,
    pub publication_ts: Option<i64>,
    /// `annotated_tag`, `lightweight_tag`, `explicit`, or `commit_time`.
    pub publication_source: String,
    pub reason: String,
}

impl SelectedRevision {
    fn to_json(&self) -> Value {
        json::obj(vec![
            ("sha", json::s(&self.sha)),
            ("tag", opt_json_string(&self.tag)),
            ("ref", opt_json_string(&self.ref_name)),
            (
                "published_at",
                match self.publication_ts {
                    Some(ts) => json::s(&epoch_to_iso(ts)),
                    None => json::null(),
                },
            ),
            (
                "published_at_ts",
                match self.publication_ts {
                    Some(ts) => json::i(ts),
                    None => json::null(),
                },
            ),
            ("publication_source", json::s(&self.publication_source)),
            ("reason", json::s(&self.reason)),
        ])
    }

    fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "selected_revision: expected object".to_string())?;
        let sha = opt_string(obj, &["sha", "commit", "revision"])
            .ok_or_else(|| "selected_revision.sha: expected string".to_string())?;
        let publication_ts = obj
            .get("published_at_ts")
            .and_then(|v| v.as_i64())
            .or_else(|| {
                obj.get("published_at")
                    .and_then(|v| v.as_str())
                    .and_then(|s| parse_time(s).ok())
            });
        Ok(Self {
            sha,
            tag: opt_string(obj, &["tag"]),
            ref_name: opt_string(obj, &["ref", "ref_name"]),
            publication_ts,
            publication_source: opt_string(obj, &["publication_source"])
                .unwrap_or_else(|| "commit_time".to_string()),
            reason: opt_string(obj, &["reason"]).unwrap_or_default(),
        })
    }
}

/// Availability status recorded for every cohort entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvailabilityStatus {
    Available,
    Unavailable,
    MissingRelease,
    Error,
}

impl AvailabilityStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            AvailabilityStatus::Available => "available",
            AvailabilityStatus::Unavailable => "unavailable",
            AvailabilityStatus::MissingRelease => "missing_release",
            AvailabilityStatus::Error => "error",
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "available" | "ok" | "present" => Ok(AvailabilityStatus::Available),
            "unavailable" | "missing" | "absent" => Ok(AvailabilityStatus::Unavailable),
            "missing_release" | "missing-release" | "no_release" | "no-release" => {
                Ok(AvailabilityStatus::MissingRelease)
            }
            "error" | "failed" => Ok(AvailabilityStatus::Error),
            other => Err(format!("unsupported availability status {other:?}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Availability {
    pub status: AvailabilityStatus,
    pub reason: Option<String>,
}

impl Availability {
    pub fn available() -> Self {
        Self {
            status: AvailabilityStatus::Available,
            reason: None,
        }
    }

    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            status: AvailabilityStatus::Unavailable,
            reason: Some(reason.into()),
        }
    }

    pub fn missing_release(reason: impl Into<String>) -> Self {
        Self {
            status: AvailabilityStatus::MissingRelease,
            reason: Some(reason.into()),
        }
    }

    pub fn error(reason: impl Into<String>) -> Self {
        Self {
            status: AvailabilityStatus::Error,
            reason: Some(reason.into()),
        }
    }

    pub fn is_available(&self) -> bool {
        self.status == AvailabilityStatus::Available
    }

    fn to_json(&self) -> Value {
        json::obj(vec![
            ("status", json::s(self.status.as_str())),
            ("available", json::b(self.is_available())),
            ("reason", opt_json_string(&self.reason)),
        ])
    }
}

/// One repository in a lock manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedRepository {
    pub name: String,
    pub source: SourceIdentity,
    pub availability: Availability,
    pub selected_revision: Option<SelectedRevision>,
    pub packages: Vec<String>,
    /// SHA-256 digest of the persisted logical repository index.
    pub digest: Option<String>,
    pub commit_count: Option<usize>,
    pub shallow: Option<bool>,
    pub empty: Option<bool>,
    /// Measurement provenance recorded for the selected commit.
    pub measurements: Vec<MeasurementProvenance>,
}

impl LockedRepository {
    pub fn sha(&self) -> Option<&str> {
        self.selected_revision.as_ref().map(|s| s.sha.as_str())
    }

    fn to_json(&self) -> Value {
        let selected = self
            .selected_revision
            .as_ref()
            .map(|s| s.to_json())
            .unwrap_or(Value::Null);
        let published_at = self
            .selected_revision
            .as_ref()
            .and_then(|s| s.publication_ts)
            .map(|ts| json::s(&epoch_to_iso(ts)))
            .unwrap_or(Value::Null);
        json::obj(vec![
            ("name", json::s(&self.name)),
            ("source", self.source.to_json()),
            ("source_identity", json::s(&self.source.identity)),
            ("local_path", opt_json_string(&self.source.local_path)),
            ("path", opt_json_string(&self.source.local_path)),
            ("owner", opt_json_string(&self.source.owner)),
            ("host", opt_json_string(&self.source.host)),
            ("repository", opt_json_string(&self.source.repository)),
            ("url", opt_json_string(&self.source.url)),
            ("packages", string_array_json(&self.packages)),
            ("availability", self.availability.to_json()),
            ("available", json::b(self.availability.is_available())),
            ("status", json::s(self.availability.status.as_str())),
            ("selected_revision", selected),
            (
                "selected_sha",
                match self.sha() {
                    Some(sha) => json::s(sha),
                    None => json::null(),
                },
            ),
            (
                "sha",
                match self.sha() {
                    Some(sha) => json::s(sha),
                    None => json::null(),
                },
            ),
            (
                "tag",
                match &self.selected_revision {
                    Some(s) => opt_json_string(&s.tag),
                    None => Value::Null,
                },
            ),
            ("published_at", published_at),
            (
                "digest",
                match &self.digest {
                    Some(digest) => json::s(digest),
                    None => json::null(),
                },
            ),
            (
                "commit_count",
                match self.commit_count {
                    Some(count) => json::i(count as i64),
                    None => json::null(),
                },
            ),
            (
                "shallow",
                match self.shallow {
                    Some(v) => json::b(v),
                    None => json::null(),
                },
            ),
            (
                "empty",
                match self.empty {
                    Some(v) => json::b(v),
                    None => json::null(),
                },
            ),
            (
                "measurement",
                self.measurements
                    .iter()
                    .find(|m| m.is_available())
                    .or_else(|| self.measurements.first())
                    .map(MeasurementProvenance::to_json)
                    .unwrap_or(Value::Null),
            ),
            (
                "measurements",
                json::arr(
                    self.measurements
                        .iter()
                        .map(MeasurementProvenance::to_json)
                        .collect(),
                ),
            ),
        ])
    }

    fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "locked repository: expected object".to_string())?;
        let name = req_string(obj, "name", "repository")?;
        let source = if let Some(source) = obj.get("source") {
            SourceIdentity::from_json(source)?
        } else {
            SourceIdentity {
                kind: if obj.get("local_path").and_then(|v| v.as_str()).is_some()
                    || obj.get("path").and_then(|v| v.as_str()).is_some()
                {
                    "local".to_string()
                } else {
                    "repository".to_string()
                },
                identity: opt_string(obj, &["source_identity", "identity"])
                    .unwrap_or_else(|| name.clone()),
                host: opt_string(obj, &["host"]),
                owner: opt_string(obj, &["owner"]),
                repository: opt_string(obj, &["repository"]),
                url: opt_string(obj, &["url"]),
                local_path: opt_string(obj, &["local_path", "path"]),
            }
        };
        let availability = if let Some(avail) = obj.get("availability") {
            if let Some(aobj) = avail.as_object() {
                let status_text = opt_string(aobj, &["status"])
                    .or_else(|| {
                        obj.get("status")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string())
                    })
                    .unwrap_or_else(|| "available".to_string());
                Availability {
                    status: AvailabilityStatus::parse(&status_text)?,
                    reason: opt_string(aobj, &["reason"]),
                }
            } else if let Some(text) = avail.as_str() {
                Availability {
                    status: AvailabilityStatus::parse(text)?,
                    reason: None,
                }
            } else {
                return Err("repository.availability: expected object or string".to_string());
            }
        } else {
            let status_text = opt_string(obj, &["status"]).unwrap_or_else(|| {
                if obj
                    .get("available")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true)
                {
                    "available".to_string()
                } else {
                    "unavailable".to_string()
                }
            });
            Availability {
                status: AvailabilityStatus::parse(&status_text)?,
                reason: opt_string(obj, &["reason"]),
            }
        };
        let selected_revision = match obj.get("selected_revision") {
            Some(Value::Null) | None => {
                if let Some(sha) = opt_string(obj, &["selected_sha", "sha"]) {
                    Some(SelectedRevision {
                        sha,
                        tag: opt_string(obj, &["tag"]),
                        ref_name: opt_string(obj, &["ref"]),
                        publication_ts: obj
                            .get("published_at")
                            .and_then(|v| v.as_str())
                            .and_then(|s| parse_time(s).ok()),
                        publication_source: opt_string(obj, &["publication_source"])
                            .unwrap_or_else(|| "commit_time".to_string()),
                        reason: opt_string(obj, &["selection_reason"]).unwrap_or_default(),
                    })
                } else {
                    None
                }
            }
            Some(Value::String(sha)) => Some(SelectedRevision {
                sha: sha.clone(),
                tag: opt_string(obj, &["tag"]),
                ref_name: None,
                publication_ts: None,
                publication_source: "commit_time".to_string(),
                reason: String::new(),
            }),
            Some(other) => Some(SelectedRevision::from_json(other)?),
        };
        let packages = obj
            .get("packages")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let commit_count = obj
            .get("commit_count")
            .and_then(|v| v.as_i64())
            .map(|n| n.max(0) as usize);
        let shallow = obj.get("shallow").and_then(|v| v.as_bool());
        let empty = obj.get("empty").and_then(|v| v.as_bool());
        let mut measurements = Vec::new();
        if let Some(arr) = obj.get("measurements").and_then(|v| v.as_array()) {
            for (i, item) in arr.iter().enumerate() {
                measurements.push(
                    MeasurementProvenance::from_json(item)
                        .map_err(|e| format!("repository.measurements[{i}]: {e}"))?,
                );
            }
        } else if let Some(item) = obj.get("measurement") {
            if !matches!(item, Value::Null) {
                measurements.push(
                    MeasurementProvenance::from_json(item)
                        .map_err(|e| format!("repository.measurement: {e}"))?,
                );
            }
        }
        Ok(Self {
            name,
            source,
            availability,
            selected_revision,
            packages,
            digest: opt_nullable_string(obj, "digest"),
            commit_count,
            shallow,
            empty,
            measurements,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockException {
    pub repo: Option<String>,
    pub kind: String,
    pub message: String,
}

impl LockException {
    fn to_json(&self) -> Value {
        json::obj(vec![
            ("repo", opt_json_string(&self.repo)),
            ("kind", json::s(&self.kind)),
            ("message", json::s(&self.message)),
        ])
    }

    fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "exception: expected object".to_string())?;
        Ok(Self {
            repo: opt_string(obj, &["repo", "repository"]),
            kind: opt_string(obj, &["kind"]).unwrap_or_else(|| "exception".to_string()),
            message: opt_string(obj, &["message", "reason"]).unwrap_or_default(),
        })
    }
}

/// Tool versions captured in a lock manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolVersions {
    pub grail_version: String,
    pub gfy_version: Option<String>,
    pub git_version: Option<String>,
}

impl ToolVersions {
    pub fn detect(gfy_version: Option<String>) -> Self {
        let git_version = Command::new("git")
            .arg("--version")
            .output()
            .ok()
            .and_then(|out| {
                if out.status.success() {
                    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    (!text.is_empty()).then_some(text)
                } else {
                    None
                }
            });
        Self {
            grail_version: env!("CARGO_PKG_VERSION").to_string(),
            gfy_version,
            git_version,
        }
    }

    fn to_json(&self) -> Value {
        json::obj(vec![
            ("grail", json::s(&self.grail_version)),
            ("grail_version", json::s(&self.grail_version)),
            ("gfy", opt_json_string(&self.gfy_version)),
            ("gfy_version", opt_json_string(&self.gfy_version)),
            ("git", opt_json_string(&self.git_version)),
            ("git_version", opt_json_string(&self.git_version)),
        ])
    }

    fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "tool_versions: expected object".to_string())?;
        Ok(Self {
            grail_version: opt_string(obj, &["grail_version", "grail"])
                .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string()),
            gfy_version: opt_string(obj, &["gfy_version", "gfy"]),
            git_version: opt_string(obj, &["git_version", "git"]),
        })
    }
}

/// Machine-readable frozen cohort selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockManifest {
    pub schema: String,
    pub manifest_name: Option<String>,
    pub manifest_digest: Option<String>,
    pub horizon_ts: i64,
    pub revision_policy: String,
    pub release_line: Option<String>,
    pub measurement: MeasurementConfig,
    pub tool_versions: ToolVersions,
    pub repositories: Vec<LockedRepository>,
    pub exceptions: Vec<LockException>,
    /// SHA-256 digest of the lock content (with this field omitted).
    pub digest: Option<String>,
}

impl LockManifest {
    pub fn new(manifest: &Manifest, horizon_ts: i64, tool_versions: ToolVersions) -> Self {
        Self {
            schema: LOCK_SCHEMA.to_string(),
            manifest_name: manifest.name.clone(),
            manifest_digest: None,
            horizon_ts,
            revision_policy: manifest.revision_policy.clone(),
            release_line: manifest.release_line.clone(),
            measurement: manifest.measurement.clone(),
            tool_versions,
            repositories: Vec::new(),
            exceptions: Vec::new(),
            digest: None,
        }
    }

    pub fn to_json(&self) -> Value {
        json::obj(vec![
            ("schema", json::s(&self.schema)),
            ("manifest_name", opt_json_string(&self.manifest_name)),
            ("manifest_digest", opt_json_string(&self.manifest_digest)),
            ("horizon", json::s(&epoch_to_iso(self.horizon_ts))),
            ("horizon_ts", json::i(self.horizon_ts)),
            ("revision_policy", json::s(&self.revision_policy)),
            ("release_line", opt_json_string(&self.release_line)),
            ("measurement_config", self.measurement.to_json()),
            ("tool_versions", self.tool_versions.to_json()),
            (
                "repositories",
                json::arr(self.repositories.iter().map(|r| r.to_json()).collect()),
            ),
            (
                "exceptions",
                json::arr(self.exceptions.iter().map(|e| e.to_json()).collect()),
            ),
            ("digest", opt_json_string(&self.digest)),
        ])
    }

    pub fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "lock manifest: expected object".to_string())?;
        let schema = opt_string(obj, &["schema"]).unwrap_or_else(|| LOCK_SCHEMA.to_string());
        if schema != LOCK_SCHEMA && schema != "grail-lock-v1" {
            return Err(format!(
                "unsupported lock schema {schema:?}; expected {LOCK_SCHEMA:?}"
            ));
        }
        let horizon_ts = obj
            .get("horizon_ts")
            .and_then(|v| v.as_i64())
            .or_else(|| {
                obj.get("horizon")
                    .and_then(|v| v.as_str())
                    .and_then(|s| parse_time(s).ok())
            })
            .ok_or_else(|| "lock.horizon_ts: expected integer or UTC horizon".to_string())?;
        let measurement = match obj.get("measurement_config") {
            Some(v) => MeasurementConfig::from_json(v)?,
            None => MeasurementConfig::default(),
        };
        let tool_versions = match obj.get("tool_versions") {
            Some(v) => ToolVersions::from_json(v)?,
            None => ToolVersions::detect(None),
        };
        let repos_value = obj.get("repositories").or_else(|| obj.get("repos"));
        let repos_arr = repos_value
            .and_then(|v| v.as_array())
            .ok_or_else(|| "lock.repositories: expected array".to_string())?;
        let mut repositories = Vec::with_capacity(repos_arr.len());
        for (i, item) in repos_arr.iter().enumerate() {
            repositories.push(
                LockedRepository::from_json(item)
                    .map_err(|e| format!("lock.repositories[{i}]: {e}"))?,
            );
        }
        let mut exceptions = Vec::new();
        if let Some(arr) = obj.get("exceptions").and_then(|v| v.as_array()) {
            for (i, item) in arr.iter().enumerate() {
                exceptions.push(
                    LockException::from_json(item)
                        .map_err(|e| format!("lock.exceptions[{i}]: {e}"))?,
                );
            }
        }
        Ok(Self {
            schema,
            manifest_name: opt_string(obj, &["manifest_name"]),
            manifest_digest: opt_string(obj, &["manifest_digest"]),
            horizon_ts,
            revision_policy: opt_string(obj, &["revision_policy"])
                .unwrap_or_else(|| DEFAULT_REVISION_POLICY.to_string()),
            release_line: opt_string(obj, &["release_line"]),
            measurement,
            tool_versions,
            repositories,
            exceptions,
            digest: opt_string(obj, &["digest"]),
        })
    }

    /// Computes the digest of the lock content with `digest` omitted.
    pub fn compute_digest(&self) -> String {
        let mut copy = self.clone();
        copy.digest = None;
        let text = json::stringify_compact(&copy.to_json());
        sha256_hex(text.as_bytes())
    }

    /// Sets `digest` to the computed content digest.
    pub fn seal(&mut self) {
        self.digest = Some(self.compute_digest());
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read lock manifest {}: {e}", path.display()))?;
        let value = json::parse(&text)
            .map_err(|e| format!("failed to parse lock manifest {}: {e}", path.display()))?;
        Self::from_json(&value)
            .map_err(|e| format!("invalid lock manifest {}: {e}", path.display()))
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
            }
        }
        std::fs::write(path, json::stringify(&self.to_json()))
            .map_err(|e| format!("failed to write lock manifest {}: {e}", path.display()))
    }
}

pub struct ManifestBuildOutcome {
    pub lock: LockManifest,
    pub lock_path: PathBuf,
    pub repositories: Vec<RepositoryIndex>,
    pub warnings: Vec<String>,
}

pub struct LockedBuildOutcome {
    pub lock: LockManifest,
    pub repositories: Vec<RepositoryIndex>,
    pub warnings: Vec<String>,
}

// --- Manifest parsing and generation ---

impl Manifest {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read manifest {}: {e}", path.display()))?;
        Self::parse_str(&text).map_err(|e| format!("invalid manifest {}: {e}", path.display()))
    }

    pub fn parse_str(input: &str) -> Result<Self, String> {
        let value = parse_toml(input)?;
        let root = value
            .as_table()
            .ok_or_else(|| "manifest must be a TOML table".to_string())?;
        let schema = opt_toml_string(root, "schema").unwrap_or_else(|| MANIFEST_SCHEMA.to_string());
        if schema != MANIFEST_SCHEMA && schema != "lodolite-manifest-v1" {
            return Err(format!(
                "unsupported manifest schema {schema:?}; expected {MANIFEST_SCHEMA:?}"
            ));
        }
        let name = opt_toml_string(root, "name").or_else(|| opt_toml_string(root, "cohort"));
        let owner = opt_toml_string(root, "owner");
        let host = opt_toml_string(root, "host");
        let horizon_ts = match opt_toml_string(root, "horizon") {
            Some(text) => Some(parse_time(&text)?),
            None => root.get("horizon_ts").and_then(toml_i64),
        };
        let release_line =
            opt_toml_string(root, "release_line").or_else(|| opt_toml_string(root, "line"));
        let revision_policy = opt_toml_string(root, "revision_policy")
            .or_else(|| opt_toml_string(root, "policy"))
            .or_else(|| opt_toml_string(root, "selection_policy"))
            .unwrap_or_else(|| DEFAULT_REVISION_POLICY.to_string());
        let mut measurement = MeasurementConfig::default();
        if let Some(table) = root
            .get("measurement")
            .or_else(|| root.get("measurement_config"))
            .and_then(TomlValue::as_table)
        {
            if let Some(v) = opt_toml_string(table, "extractor_version")
                .or_else(|| opt_toml_string(table, "extractor"))
            {
                measurement.extractor_version = v;
            }
            if let Some(v) =
                opt_toml_string(table, "rules_hash").or_else(|| opt_toml_string(table, "rules"))
            {
                measurement.rules_hash = v;
            }
            if let Some(v) =
                opt_toml_string(table, "graph_format").or_else(|| opt_toml_string(table, "format"))
            {
                measurement.graph_format = v;
            }
        }
        if let Some(v) = opt_toml_string(root, "extractor_version")
            .or_else(|| opt_toml_string(root, "gfy_version"))
        {
            measurement.extractor_version = v;
        }
        if let Some(v) = opt_toml_string(root, "rules_hash") {
            measurement.rules_hash = v;
        }
        if let Some(v) = opt_toml_string(root, "graph_format") {
            measurement.graph_format = v;
        }

        let repos_value = root
            .get("repos")
            .or_else(|| root.get("repositories"))
            .or_else(|| root.get("sources"));
        let repo_tables: Vec<&BTreeMap<String, TomlValue>> = match repos_value {
            Some(TomlValue::Array(items)) => items
                .iter()
                .map(|item| {
                    item.as_table()
                        .ok_or_else(|| "manifest repo entry must be a table".to_string())
                })
                .collect::<Result<Vec<_>, _>>()?,
            Some(value) => {
                if let Some(table) = value.as_table() {
                    // Support `[repos.name]` style tables as well as arrays.
                    table
                        .values()
                        .collect::<Vec<_>>()
                        .into_iter()
                        .map(|v| {
                            v.as_table()
                                .ok_or_else(|| "manifest repo entry must be a table".to_string())
                        })
                        .collect::<Result<Vec<_>, _>>()?
                } else {
                    return Err("manifest.repos: expected array of tables".to_string());
                }
            }
            None => return Err("manifest has no [[repos]] entries".to_string()),
        };

        let mut repos = Vec::with_capacity(repo_tables.len());
        for (index, table) in repo_tables.into_iter().enumerate() {
            let ctx = format!("repos[{index}]");
            let repository = opt_toml_string(table, "repository")
                .or_else(|| opt_toml_string(table, "repo"))
                .or_else(|| opt_toml_string(table, "slug"));
            let path =
                opt_toml_string(table, "path").or_else(|| opt_toml_string(table, "local_path"));
            let url = opt_toml_string(table, "url").or_else(|| opt_toml_string(table, "git_url"));
            let derived_name = repository
                .as_deref()
                .and_then(|r| r.rsplit('/').next())
                .map(|s| s.trim_end_matches(".git").to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    path.as_deref().and_then(|p| {
                        Path::new(p)
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                    })
                });
            let name = opt_toml_string(table, "name")
                .or_else(|| opt_toml_string(table, "id"))
                .or(derived_name)
                .ok_or_else(|| format!("{ctx}.name: expected repository name"))?;
            let packages = match table.get("packages") {
                Some(TomlValue::String(s)) => vec![s.clone()],
                Some(TomlValue::Array(items)) => items
                    .iter()
                    .map(|item| match item {
                        TomlValue::String(s) => Ok(s.clone()),
                        _ => Err(format!("{ctx}.packages: expected strings")),
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                Some(_) => return Err(format!("{ctx}.packages: expected array of strings")),
                None => opt_toml_string(table, "package")
                    .map(|s| vec![s])
                    .unwrap_or_default(),
            };
            let rev = opt_toml_string(table, "rev")
                .or_else(|| opt_toml_string(table, "revision"))
                .or_else(|| opt_toml_string(table, "ref"))
                .or_else(|| opt_toml_string(table, "commit"))
                .or_else(|| opt_toml_string(table, "branch"));
            let tag = opt_toml_string(table, "tag");
            let allow_fallback = table
                .get("allow_fallback")
                .and_then(toml_bool)
                .unwrap_or(true);
            let published_graph = opt_toml_string(table, "published_graph")
                .or_else(|| opt_toml_string(table, "published_artifact"))
                .or_else(|| opt_toml_string(table, "graph_artifact"));
            if repository.is_none() && path.is_none() {
                return Err(format!(
                    "{ctx}: expected a `path` (local checkout) or `repository`/`url` entry"
                ));
            }
            repos.push(ManifestRepo {
                name,
                repository,
                owner: opt_toml_string(table, "owner"),
                host: opt_toml_string(table, "host"),
                url,
                path,
                packages,
                rev,
                tag,
                release_line: opt_toml_string(table, "release_line"),
                revision_policy: opt_toml_string(table, "revision_policy")
                    .or_else(|| opt_toml_string(table, "policy")),
                allow_fallback,
                published_graph,
            });
        }

        Ok(Self {
            schema,
            name,
            owner,
            host,
            horizon_ts,
            release_line,
            revision_policy,
            measurement,
            repos,
        })
    }

    /// Serializes this manifest back to TOML.
    pub fn to_toml(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "schema = {}", toml_string(&self.schema));
        if let Some(name) = &self.name {
            let _ = writeln!(out, "name = {}", toml_string(name));
        }
        if let Some(owner) = &self.owner {
            let _ = writeln!(out, "owner = {}", toml_string(owner));
        }
        if let Some(host) = &self.host {
            let _ = writeln!(out, "host = {}", toml_string(host));
        }
        if let Some(ts) = self.horizon_ts {
            let _ = writeln!(out, "horizon = {}", toml_string(&epoch_to_iso(ts)));
        }
        if let Some(line) = &self.release_line {
            let _ = writeln!(out, "release_line = {}", toml_string(line));
        }
        let _ = writeln!(
            out,
            "revision_policy = {}",
            toml_string(&self.revision_policy)
        );
        out.push('\n');
        out.push_str("[measurement]\n");
        let _ = writeln!(
            out,
            "extractor_version = {}",
            toml_string(&self.measurement.extractor_version)
        );
        let _ = writeln!(
            out,
            "rules_hash = {}",
            toml_string(&self.measurement.rules_hash)
        );
        let _ = writeln!(
            out,
            "graph_format = {}",
            toml_string(&self.measurement.graph_format)
        );
        for repo in &self.repos {
            out.push_str("\n[[repos]]\n");
            let _ = writeln!(out, "name = {}", toml_string(&repo.name));
            if let Some(repository) = &repo.repository {
                let _ = writeln!(out, "repository = {}", toml_string(repository));
            }
            if let Some(owner) = &repo.owner {
                let _ = writeln!(out, "owner = {}", toml_string(owner));
            }
            if let Some(host) = &repo.host {
                let _ = writeln!(out, "host = {}", toml_string(host));
            }
            if let Some(url) = &repo.url {
                let _ = writeln!(out, "url = {}", toml_string(url));
            }
            if let Some(path) = &repo.path {
                let _ = writeln!(out, "path = {}", toml_string(path));
            }
            if !repo.packages.is_empty() {
                let items: Vec<String> = repo.packages.iter().map(|p| toml_string(p)).collect();
                let _ = writeln!(out, "packages = [{}]", items.join(", "));
            }
            if let Some(rev) = &repo.rev {
                let _ = writeln!(out, "rev = {}", toml_string(rev));
            }
            if let Some(tag) = &repo.tag {
                let _ = writeln!(out, "tag = {}", toml_string(tag));
            }
            if let Some(line) = &repo.release_line {
                let _ = writeln!(out, "release_line = {}", toml_string(line));
            }
            if let Some(policy) = &repo.revision_policy {
                let _ = writeln!(out, "revision_policy = {}", toml_string(policy));
            }
            if !repo.allow_fallback {
                let _ = writeln!(out, "allow_fallback = false");
            }
            if let Some(published) = &repo.published_graph {
                let _ = writeln!(out, "published_graph = {}", toml_string(published));
            }
        }
        out
    }
}

/// Returns the lock manifest path for a cohort manifest (`foo.toml` ->
/// `foo.lock.json`).
pub fn lock_path_for(manifest_path: &Path) -> PathBuf {
    manifest_path.with_extension("lock.json")
}

// --- Manifest build and locked replay ---

pub fn build_from_manifest(
    manifest_path: &Path,
    horizon_override: Option<i64>,
) -> Result<ManifestBuildOutcome, String> {
    let raw = std::fs::read_to_string(manifest_path)
        .map_err(|e| format!("failed to read manifest {}: {e}", manifest_path.display()))?;
    let manifest = Manifest::parse_str(&raw)
        .map_err(|e| format!("invalid manifest {}: {e}", manifest_path.display()))?;
    let manifest_dir = manifest_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .canonicalize()
        .unwrap_or_else(|_| {
            manifest_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf()
        });
    let horizon_ts = horizon_override
        .or(manifest.horizon_ts)
        .unwrap_or_else(now_ts);
    let gfy_version = {
        let candidate = manifest.measurement.extractor_version.clone();
        if candidate == "unknown" || candidate.is_empty() {
            None
        } else {
            Some(candidate)
        }
    };
    let mut lock = LockManifest::new(&manifest, horizon_ts, ToolVersions::detect(gfy_version));
    lock.manifest_digest = Some(sha256_hex(raw.as_bytes()));

    let mut repositories = Vec::new();
    let mut warnings = Vec::new();

    for entry in &manifest.repos {
        let source = source_identity(entry, &manifest, &manifest_dir);
        let result = build_manifest_repo(entry, &manifest, &source, &manifest_dir, horizon_ts);
        match result {
            Ok((locked, repository, exceptions)) => {
                for exception in exceptions {
                    lock.exceptions.push(exception);
                }
                let index_path = crate::store::index_path_for(Path::new(&repository.path));
                Index::save_repository(&index_path, repository.clone())?;
                repositories.push(repository);
                lock.repositories.push(locked);
            }
            Err((availability, reason)) => {
                let status = availability.status.as_str();
                warnings.push(format!("{}: {reason}", entry.name));
                lock.exceptions.push(LockException {
                    repo: Some(entry.name.clone()),
                    kind: status.to_string(),
                    message: reason.clone(),
                });
                lock.repositories.push(LockedRepository {
                    name: entry.name.clone(),
                    source,
                    availability,
                    selected_revision: None,
                    packages: entry.packages.clone(),
                    digest: None,
                    commit_count: None,
                    shallow: None,
                    empty: None,
                    measurements: Vec::new(),
                });
            }
        }
    }

    lock.seal();
    let lock_path = lock_path_for(manifest_path);
    lock.save(&lock_path)?;
    Ok(ManifestBuildOutcome {
        lock,
        lock_path,
        repositories,
        warnings,
    })
}

pub fn replay_locked(lock_path: &Path) -> Result<LockedBuildOutcome, String> {
    let lock = LockManifest::load(lock_path)?;
    let lock_dir = lock_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .canonicalize()
        .unwrap_or_else(|_| {
            lock_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf()
        });
    let mut repositories = Vec::new();
    let mut warnings = Vec::new();

    for locked in &lock.repositories {
        if !locked.availability.is_available() {
            let reason = locked
                .availability
                .reason
                .clone()
                .unwrap_or_else(|| locked.availability.status.as_str().to_string());
            warnings.push(format!("{}: skipped ({reason})", locked.name));
            continue;
        }
        let Some(selected) = &locked.selected_revision else {
            warnings.push(format!(
                "{}: skipped (lock has no selected revision)",
                locked.name
            ));
            continue;
        };
        let Some(candidate) = locked_local_path(locked, &lock_dir) else {
            warnings.push(format!(
                "{}: skipped (lock has no local checkout path for {})",
                locked.name, locked.source.identity
            ));
            continue;
        };
        let root = match git::local_root(&candidate) {
            Ok(root) => root,
            Err(err) => {
                warnings.push(format!("{}: skipped ({err})", locked.name));
                continue;
            }
        };
        match git::resolve_commit(&root, &selected.sha) {
            Ok(resolved) if resolved.eq_ignore_ascii_case(&selected.sha) => {}
            Ok(resolved) => {
                warnings.push(format!(
                    "{}: skipped (selected revision {} resolved to {resolved})",
                    locked.name, selected.sha
                ));
                continue;
            }
            Err(err) => {
                warnings.push(format!("{}: skipped ({err})", locked.name));
                continue;
            }
        }
        let history = match git::ingest_at(&root, Some(&selected.sha)) {
            Ok(history) => history,
            Err(err) => {
                warnings.push(format!("{}: skipped ({err})", locked.name));
                continue;
            }
        };
        let mut repository = RepositoryIndex::from_history(&history, lock.horizon_ts);
        override_repository_identity(&mut repository, &locked.name);
        let graphs_dir = crate::store::graphs_dir_for_index_path(&crate::store::index_path_for(
            Path::new(&repository.path),
        ));
        let options = crate::gfy::MeasureOptions::from_config(
            &locked.name,
            &root,
            &selected.sha,
            &graphs_dir,
            &lock.measurement,
        )
        .with_commit_count(Some(repository.revisions.len()));
        let outcome = crate::gfy::measure_repository_commit(&options);
        if let Some(quarantined) = &outcome.quarantined {
            warnings.push(format!(
                "{}: published measurement quarantined ({})",
                locked.name,
                quarantined
                    .reason
                    .as_deref()
                    .unwrap_or("verification failed")
            ));
        }
        repository.record_measurement(outcome.provenance);
        let built_digest = repository_digest(&repository);
        if let Some(expected) = &locked.digest {
            if !expected.eq_ignore_ascii_case(&built_digest) {
                warnings.push(format!(
                    "{}: rebuilt index digest {built_digest} differs from locked digest {expected}",
                    locked.name
                ));
            }
        }
        let index_path = crate::store::index_path_for(Path::new(&repository.path));
        Index::save_repository(&index_path, repository.clone())?;
        repositories.push(repository);
    }

    Ok(LockedBuildOutcome {
        lock,
        repositories,
        warnings,
    })
}

fn build_manifest_repo(
    entry: &ManifestRepo,
    manifest: &Manifest,
    source: &SourceIdentity,
    manifest_dir: &Path,
    horizon_ts: i64,
) -> Result<(LockedRepository, RepositoryIndex, Vec<LockException>), (Availability, String)> {
    let checkout_path = match resolve_local_path(entry, source, manifest_dir) {
        Ok(path) => path,
        Err(reason) => return Err((Availability::unavailable(reason.clone()), reason)),
    };
    let root = match git::local_root(&checkout_path) {
        Ok(root) => root,
        Err(reason) => return Err((Availability::error(reason.clone()), reason)),
    };
    let mut source = source.clone();
    source.local_path = Some(relative_path_string(&root, manifest_dir));

    let selected = match select_revision(&root, entry, manifest, horizon_ts) {
        Ok(selected) => selected,
        Err((availability, reason)) => return Err((availability, reason)),
    };
    let history = match git::ingest_at(&root, Some(&selected.sha)) {
        Ok(history) => history,
        Err(reason) => return Err((Availability::error(reason.clone()), reason)),
    };
    let mut repository = RepositoryIndex::from_history(&history, horizon_ts);
    override_repository_identity(&mut repository, &entry.name);
    let graphs_dir = crate::store::graphs_dir_for_index_path(&crate::store::index_path_for(&root));
    let published_path = entry.published_graph.as_deref().map(|raw| {
        let candidate = PathBuf::from(raw);
        if candidate.is_absolute() {
            candidate
        } else {
            manifest_dir.join(candidate)
        }
    });
    let options = crate::gfy::MeasureOptions::from_config(
        &entry.name,
        &root,
        &selected.sha,
        &graphs_dir,
        &manifest.measurement,
    )
    .with_published_path(published_path.as_deref())
    .with_commit_count(Some(repository.revisions.len()));
    let outcome = crate::gfy::measure_repository_commit(&options);
    repository.record_measurement(outcome.provenance);

    let mut exceptions = Vec::new();
    if let Some(quarantined) = &outcome.quarantined {
        exceptions.push(LockException {
            repo: Some(entry.name.clone()),
            kind: "measurement_quarantined".to_string(),
            message: quarantined
                .reason
                .clone()
                .unwrap_or_else(|| "published artifact failed verification".to_string()),
        });
    }
    let digest = repository_digest(&repository);
    if selected.publication_source == "commit_time" {
        // Record an explicit exception when a release policy fell back to an
        // untagged commit rather than silently substituting the default branch.
        if entry.tag.is_none() && entry.rev.is_none() {
            let policy = entry
                .revision_policy
                .as_deref()
                .unwrap_or(&manifest.revision_policy);
            if policy.to_ascii_lowercase().contains("release") {
                exceptions.push(LockException {
                    repo: Some(entry.name.clone()),
                    kind: "release_fallback".to_string(),
                    message: selected.reason.clone(),
                });
            }
        }
    }

    let locked = LockedRepository {
        name: entry.name.clone(),
        source,
        availability: Availability::available(),
        selected_revision: Some(selected),
        packages: entry.packages.clone(),
        digest: Some(digest),
        commit_count: Some(repository.revisions.len()),
        shallow: Some(repository.shallow),
        empty: Some(repository.empty),
        measurements: repository.measurements.clone(),
    };
    Ok((locked, repository, exceptions))
}

fn override_repository_identity(repository: &mut RepositoryIndex, name: &str) {
    repository.name = name.to_string();
    repository.slug = name.to_ascii_lowercase();
}

fn repository_digest(repository: &RepositoryIndex) -> String {
    let value = repository.to_json();
    sha256_hex(json::stringify_compact(&value).as_bytes())
}

fn source_identity(
    entry: &ManifestRepo,
    manifest: &Manifest,
    manifest_dir: &Path,
) -> SourceIdentity {
    let host = entry.host.clone().or_else(|| manifest.host.clone());
    let owner = entry.owner.clone().or_else(|| manifest.owner.clone());
    let repository_value = entry
        .repository
        .clone()
        .or_else(|| entry.url.as_deref().and_then(parse_repository_from_url));
    let (mut owner_final, repo_name) = match repository_value.as_deref() {
        Some(value) if value.contains('/') => {
            let trimmed = value.trim_matches('/');
            let (owner_part, repo_part) = trimmed.rsplit_once('/').unwrap_or(("", trimmed));
            (
                Some(owner_part.to_string()).filter(|s| !s.is_empty()),
                repo_part.to_string(),
            )
        }
        Some(value) => (owner.clone(), value.to_string()),
        None => (None, entry.name.clone()),
    };
    if let Some(o) = &owner {
        owner_final = Some(o.clone());
    }
    let has_repository = entry.repository.is_some() || entry.url.is_some();
    if has_repository {
        let effective_host = host.unwrap_or_else(|| "github.com".to_string());
        let slug = match &owner_final {
            Some(o) => format!("{o}/{repo_name}"),
            None => repo_name.clone(),
        };
        let url = entry.url.clone().or_else(|| {
            owner_final
                .as_ref()
                .map(|o| format!("https://{effective_host}/{o}/{repo_name}"))
        });
        let identity = if effective_host.is_empty() {
            slug.clone()
        } else {
            format!("{effective_host}/{slug}")
        };
        SourceIdentity {
            kind: "repository".to_string(),
            identity,
            host: Some(effective_host),
            owner: owner_final,
            repository: Some(slug),
            url,
            local_path: None,
        }
    } else {
        let path_text = entry
            .path
            .as_deref()
            .map(|p| {
                let candidate = PathBuf::from(p);
                let resolved = if candidate.is_absolute() {
                    candidate
                } else {
                    manifest_dir.join(candidate)
                };
                resolved
                    .canonicalize()
                    .unwrap_or(resolved)
                    .display()
                    .to_string()
            })
            .unwrap_or_else(|| entry.name.clone());
        SourceIdentity {
            kind: "local".to_string(),
            identity: path_text,
            host: None,
            owner: None,
            repository: None,
            url: None,
            local_path: None,
        }
    }
}

fn parse_repository_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/');
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    if let Some((_, path)) = trimmed.split_once("://") {
        // Drop host, keep path segments.
        let without_host = path.split_once('/').map(|(_, rest)| rest).unwrap_or(path);
        let parts: Vec<&str> = without_host.split('/').filter(|s| !s.is_empty()).collect();
        if parts.len() >= 2 {
            return Some(format!(
                "{}/{}",
                parts[parts.len() - 2],
                parts[parts.len() - 1]
            ));
        }
    }
    if let Some(rest) = trimmed.strip_prefix("git@") {
        if let Some((_, path)) = rest.split_once(':') {
            let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
            if parts.len() >= 2 {
                return Some(format!(
                    "{}/{}",
                    parts[parts.len() - 2],
                    parts[parts.len() - 1]
                ));
            }
        }
    }
    let parts: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() >= 2 {
        return Some(format!(
            "{}/{}",
            parts[parts.len() - 2],
            parts[parts.len() - 1]
        ));
    }
    None
}

fn resolve_local_path(
    entry: &ManifestRepo,
    source: &SourceIdentity,
    manifest_dir: &Path,
) -> Result<PathBuf, String> {
    if let Some(path_text) = &entry.path {
        let candidate = PathBuf::from(path_text);
        let resolved = if candidate.is_absolute() {
            candidate
        } else {
            manifest_dir.join(candidate)
        };
        if resolved.exists() {
            return Ok(resolved);
        }
        return Err(format!("local path does not exist: {}", resolved.display()));
    }
    // Repository entries may have an available local checkout. Look in a few
    // conventional locations relative to the manifest without touching the
    // network.
    let repo_name = source
        .repository
        .as_deref()
        .and_then(|slug| slug.rsplit('/').next())
        .unwrap_or(&entry.name);
    let mut candidates = vec![
        manifest_dir.join(repo_name),
        manifest_dir.join(&entry.name),
        manifest_dir.join("..").join(repo_name),
        manifest_dir.join("..").join(&entry.name),
    ];
    if let Some(url) = &source.url {
        if let Some(path) = url.strip_prefix("file://") {
            candidates.insert(0, PathBuf::from(path));
        }
    }
    candidates.retain(|p| !p.as_os_str().is_empty());
    for candidate in candidates {
        if candidate.exists() {
            return Ok(candidate);
        }
    }
    Err(format!(
        "no local checkout found for {} (remote acquisition is not available)",
        source.identity
    ))
}

fn locked_local_path(repo: &LockedRepository, lock_dir: &Path) -> Option<PathBuf> {
    if let Some(path_text) = &repo.source.local_path {
        let path = PathBuf::from(path_text);
        return Some(if path.is_absolute() {
            path
        } else {
            lock_dir.join(path)
        });
    }
    let identity = PathBuf::from(&repo.source.identity);
    if identity.exists() {
        return Some(identity);
    }
    None
}

fn relative_path_string(target: &Path, base: &Path) -> String {
    let target = target
        .canonicalize()
        .unwrap_or_else(|_| target.to_path_buf());
    let base = base.canonicalize().unwrap_or_else(|_| base.to_path_buf());
    if let Some(rel) = diff_paths(&target, &base) {
        rel.display().to_string()
    } else {
        target.display().to_string()
    }
}

fn diff_paths(path: &Path, base: &Path) -> Option<PathBuf> {
    let path_comps: Vec<Component<'_>> = path.components().collect();
    let base_comps: Vec<Component<'_>> = base.components().collect();
    if path_comps.first() != base_comps.first() {
        return None;
    }
    let mut common = 0;
    while common < path_comps.len()
        && common < base_comps.len()
        && path_comps[common] == base_comps[common]
    {
        common += 1;
    }
    let mut out = PathBuf::new();
    for comp in &base_comps[common..] {
        match comp {
            Component::Normal(_) => out.push(".."),
            Component::ParentDir => out.push(".."),
            _ => {}
        }
    }
    for comp in &path_comps[common..] {
        out.push(comp.as_os_str());
    }
    Some(out)
}

// --- Revision selection ---

fn select_revision(
    root: &Path,
    entry: &ManifestRepo,
    manifest: &Manifest,
    horizon_ts: i64,
) -> Result<SelectedRevision, (Availability, String)> {
    if let Some(tag) = &entry.tag {
        let sha = git::resolve_commit(root, &format!("refs/tags/{tag}"))
            .or_else(|_| git::resolve_commit(root, tag))
            .map_err(|e| (Availability::unavailable(e.clone()), e))?;
        let (publication_ts, source) = tag_publication(root, tag, &sha);
        if let Some(ts) = publication_ts {
            if ts > horizon_ts {
                let reason = format!(
                    "tag {tag} was published at {} after horizon {}",
                    epoch_to_iso(ts),
                    epoch_to_iso(horizon_ts)
                );
                return Err((Availability::missing_release(reason.clone()), reason));
            }
        }
        return Ok(SelectedRevision {
            sha,
            tag: Some(tag.clone()),
            ref_name: Some(tag.clone()),
            publication_ts,
            publication_source: source,
            reason: format!("explicitly pinned tag {tag}"),
        });
    }
    if let Some(rev) = &entry.rev {
        let sha = git::resolve_commit(root, rev)
            .map_err(|e| (Availability::unavailable(e.clone()), e))?;
        let ts = git::commit_timestamp(root, &sha)
            .map_err(|e| (Availability::unavailable(e.clone()), e))?;
        if ts > horizon_ts {
            let reason = format!(
                "revision {rev} ({sha}) is dated {} after horizon {}",
                epoch_to_iso(ts),
                epoch_to_iso(horizon_ts)
            );
            return Err((Availability::missing_release(reason.clone()), reason));
        }
        return Ok(SelectedRevision {
            sha,
            tag: None,
            ref_name: Some(rev.clone()),
            publication_ts: Some(ts),
            publication_source: "explicit".to_string(),
            reason: format!("explicitly pinned revision {rev}"),
        });
    }

    let policy = entry
        .revision_policy
        .clone()
        .unwrap_or_else(|| manifest.revision_policy.clone());
    let line = entry
        .release_line
        .clone()
        .or_else(|| manifest.release_line.clone());
    let policy_lower = policy.to_ascii_lowercase();
    if policy_lower.contains("release") || policy_lower.contains("semver") {
        if let Some(release) = find_release_tag(root, line.as_deref(), horizon_ts)
            .map_err(|e| (Availability::error(e.clone()), e))?
        {
            return Ok(SelectedRevision {
                sha: release.sha,
                tag: Some(release.tag.clone()),
                ref_name: Some(release.tag.clone()),
                publication_ts: Some(release.publication_ts),
                publication_source: release.publication_source,
                reason: format!(
                    "highest stable release tag in line {} available by horizon {}",
                    line.as_deref().unwrap_or("any"),
                    epoch_to_iso(horizon_ts)
                ),
            });
        }
        let message = format!(
            "no stable release tag{} available by horizon {}",
            line.as_deref()
                .map(|l| format!(" in line {l}"))
                .unwrap_or_default(),
            epoch_to_iso(horizon_ts)
        );
        if !entry.allow_fallback {
            return Err((Availability::missing_release(message.clone()), message));
        }
        let mut selected = select_latest_commit(
            root,
            horizon_ts,
            format!("{message}; fell back to latest commit at or before horizon"),
        )
        .map_err(|reason| (Availability::missing_release(reason.clone()), reason))?;
        selected.publication_source = "commit_time".to_string();
        Ok(selected)
    } else {
        select_latest_commit(
            root,
            horizon_ts,
            format!("latest commit at or before horizon under policy {policy}"),
        )
        .map_err(|reason| (Availability::missing_release(reason.clone()), reason))
    }
}

struct ReleaseTag {
    tag: String,
    sha: String,
    publication_ts: i64,
    publication_source: String,
}

fn find_release_tag(
    root: &Path,
    release_line: Option<&str>,
    horizon_ts: i64,
) -> Result<Option<ReleaseTag>, String> {
    let line = match release_line {
        Some(line) => Some(parse_release_line(line)?),
        None => None,
    };
    let raw = git::run_git_text(root, &["tag", "--list"])?;
    let mut best: Option<((u64, u64, u64), String, ReleaseTag)> = None;
    for tag in raw.lines().map(str::trim).filter(|t| !t.is_empty()) {
        let Some(version) = parse_stable_semver_tag(tag) else {
            continue;
        };
        if let Some((major, minor)) = line {
            if version.0 != major || version.1 != minor {
                continue;
            }
        }
        let sha = match git::resolve_commit(root, &format!("refs/tags/{tag}")) {
            Ok(sha) => sha,
            Err(_) => continue,
        };
        let (publication_ts, publication_source) = tag_publication(root, tag, &sha);
        let Some(ts) = publication_ts else {
            continue;
        };
        if ts > horizon_ts {
            continue;
        }
        let candidate = ReleaseTag {
            tag: tag.to_string(),
            sha,
            publication_ts: ts,
            publication_source,
        };
        let replace = match &best {
            None => true,
            Some((best_version, best_tag, _)) => {
                version > *best_version || (version == *best_version && tag < best_tag.as_str())
            }
        };
        if replace {
            best = Some((version, tag.to_string(), candidate));
        }
    }
    Ok(best.map(|(_, _, release)| release))
}

fn parse_release_line(line: &str) -> Result<(u64, u64), String> {
    let trimmed = line
        .trim()
        .trim_start_matches(|c: char| !c.is_ascii_digit());
    let mut parts = trimmed.split('.');
    let major = parts
        .next()
        .and_then(|p| p.parse::<u64>().ok())
        .ok_or_else(|| format!("invalid release line {line:?}"))?;
    let minor = parts
        .next()
        .and_then(|p| p.parse::<u64>().ok())
        .unwrap_or(0);
    Ok((major, minor))
}

/// Parses a stable semver tag such as `v0.2.0`, `0.2.1` or `ldlt-gpu-v0.2.0`.
/// Returns `None` for prerelease tags and non-version tags.
fn parse_stable_semver_tag(tag: &str) -> Option<(u64, u64, u64)> {
    let bytes = tag.as_bytes();
    let mut found = None;
    for i in 0..bytes.len() {
        let prev_ok = i == 0 || !(bytes[i - 1].is_ascii_digit() || bytes[i - 1] == b'.');
        if !prev_ok {
            continue;
        }
        let mut j = i;
        if bytes.get(j) == Some(&b'v') || bytes.get(j) == Some(&b'V') {
            j += 1;
        }
        let major_start = j;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j == major_start || bytes.get(j) != Some(&b'.') {
            continue;
        }
        let major: u64 = tag[major_start..j].parse().ok()?;
        j += 1;
        let minor_start = j;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j == minor_start || bytes.get(j) != Some(&b'.') {
            continue;
        }
        let minor: u64 = tag[minor_start..j].parse().ok()?;
        j += 1;
        let patch_start = j;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j == patch_start {
            continue;
        }
        let patch: u64 = tag[patch_start..j].parse().ok()?;
        if j == bytes.len() {
            found = Some((major, minor, patch));
        }
    }
    found
}

fn tag_publication(root: &Path, tag: &str, sha: &str) -> (Option<i64>, String) {
    let ref_name = format!("refs/tags/{tag}");
    if let Ok(text) = git::run_git_text(
        root,
        &["for-each-ref", &ref_name, "--format=%(taggerdate:unix)"],
    ) {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            if let Ok(ts) = trimmed.parse::<i64>() {
                if ts > 0 {
                    return (Some(ts), "annotated_tag".to_string());
                }
            }
        }
    }
    match git::commit_timestamp(root, sha) {
        Ok(ts) => (Some(ts), "lightweight_tag".to_string()),
        Err(_) => (None, "lightweight_tag".to_string()),
    }
}

fn select_latest_commit(
    root: &Path,
    horizon_ts: i64,
    reason: String,
) -> Result<SelectedRevision, String> {
    let history = git::ingest(root)?;
    if history.empty {
        return Err("repository has no commits".to_string());
    }
    let candidate = history
        .commits
        .iter()
        .filter(|commit| commit.committer_ts <= horizon_ts)
        .max_by(|a, b| (a.committer_ts, a.sha.as_str()).cmp(&(b.committer_ts, b.sha.as_str())))
        .ok_or_else(|| "no commit exists at or before the horizon".to_string())?;
    Ok(SelectedRevision {
        sha: candidate.sha.clone(),
        tag: None,
        ref_name: Some("HEAD".to_string()),
        publication_ts: Some(candidate.committer_ts),
        publication_source: "commit_time".to_string(),
        reason,
    })
}

// --- JSON helpers ---

fn opt_json_string(value: &Option<String>) -> Value {
    match value {
        Some(value) => json::s(value),
        None => json::null(),
    }
}

fn string_array_json(values: &[String]) -> Value {
    json::arr(values.iter().map(|v| json::s(v)).collect())
}

fn opt_string(obj: &BTreeMap<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(value) = obj.get(*key).and_then(|v| v.as_str()) {
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn opt_nullable_string(obj: &BTreeMap<String, Value>, key: &str) -> Option<String> {
    obj.get(key).and_then(|v| v.as_str()).map(|s| s.to_string())
}

fn req_string(obj: &BTreeMap<String, Value>, key: &str, ctx: &str) -> Result<String, String> {
    opt_string(obj, &[key]).ok_or_else(|| format!("{ctx}.{key}: expected string"))
}

// --- TOML helpers and small TOML parser ---

fn opt_toml_string(table: &BTreeMap<String, TomlValue>, key: &str) -> Option<String> {
    match table.get(key) {
        Some(TomlValue::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn toml_i64(value: &TomlValue) -> Option<i64> {
    match value {
        TomlValue::Integer(n) => Some(*n),
        TomlValue::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn toml_bool(value: &TomlValue) -> Option<bool> {
    match value {
        TomlValue::Bool(b) => Some(*b),
        _ => None,
    }
}

fn toml_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Parses the TOML subset used by GRAIL manifests: scalar values, arrays,
/// inline tables, `[table]` headers and `[[array-of-tables]]` entries.
pub fn parse_toml(input: &str) -> Result<TomlValue, String> {
    let mut parser = TomlParser::new(input);
    parser.parse()
}

struct TomlParser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
    current_path: Vec<(String, Option<usize>)>,
}

impl<'a> TomlParser<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            bytes: text.as_bytes(),
            pos: 0,
            current_path: Vec::new(),
        }
    }

    fn err(&self, message: impl Into<String>) -> String {
        let line = self.text[..self.pos.min(self.text.len())]
            .bytes()
            .filter(|b| *b == b'\n')
            .count()
            + 1;
        format!("TOML line {line}: {}", message.into())
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn skip_inline_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.pos += 1;
        }
    }

    fn skip_comment(&mut self) {
        if self.peek() == Some(b'#') {
            while !matches!(self.peek(), None | Some(b'\n')) {
                self.pos += 1;
            }
        }
    }

    fn skip_ws_and_newlines(&mut self) {
        loop {
            self.skip_inline_ws();
            self.skip_comment();
            match self.peek() {
                Some(b'\n' | b'\r') => self.pos += 1,
                _ => break,
            }
        }
    }

    fn finish_line(&mut self) -> Result<(), String> {
        self.skip_inline_ws();
        self.skip_comment();
        match self.peek() {
            None => Ok(()),
            Some(b'\n') => {
                self.pos += 1;
                Ok(())
            }
            Some(b'\r') => {
                self.pos += 1;
                if self.peek() == Some(b'\n') {
                    self.pos += 1;
                }
                Ok(())
            }
            Some(other) => Err(self.err(format!("unexpected character {:?}", other as char))),
        }
    }

    fn parse(&mut self) -> Result<TomlValue, String> {
        let mut root = BTreeMap::new();
        loop {
            self.skip_ws_and_newlines();
            if self.peek().is_none() {
                break;
            }
            if self.peek() == Some(b'[') {
                self.parse_header(&mut root)?;
                continue;
            }
            let keys = self.parse_key_path()?;
            self.skip_inline_ws();
            if self.bump() != Some(b'=') {
                return Err(self.err("expected '=' after key"));
            }
            self.skip_inline_ws();
            let value = self.parse_value()?;
            self.finish_line()?;
            let table = table_at_mut(&mut root, &self.current_path)?;
            insert_dotted(table, &keys, value)?;
        }
        Ok(TomlValue::Table(root))
    }

    fn parse_header(&mut self, root: &mut BTreeMap<String, TomlValue>) -> Result<(), String> {
        if self.bump() != Some(b'[') {
            return Err(self.err("expected '['"));
        }
        let array_table = if self.peek() == Some(b'[') {
            self.pos += 1;
            true
        } else {
            false
        };
        self.skip_inline_ws();
        let keys = self.parse_key_path()?;
        self.skip_inline_ws();
        if array_table {
            if self.bytes.get(self.pos..self.pos + 2) != Some(b"]]") {
                return Err(self.err("expected ']]' to close array table header"));
            }
            self.pos += 2;
        } else if self.bump() != Some(b']') {
            return Err(self.err("expected ']' to close table header"));
        }
        self.finish_line()?;
        if keys.is_empty() {
            return Err(self.err("empty table header"));
        }
        let mut path: Vec<(String, Option<usize>)> = keys[..keys.len() - 1]
            .iter()
            .map(|k| (k.clone(), None))
            .collect();
        let parent = table_at_mut(root, &path)?;
        let last = keys.last().unwrap().clone();
        if array_table {
            if !parent.contains_key(&last) {
                parent.insert(last.clone(), TomlValue::Array(Vec::new()));
            }
            let entry = parent
                .get_mut(&last)
                .ok_or_else(|| self.err("failed to create array table"))?;
            let TomlValue::Array(items) = entry else {
                return Err(self.err(format!("{last:?} is not an array of tables")));
            };
            items.push(TomlValue::Table(BTreeMap::new()));
            let index = items.len() - 1;
            path.push((last, Some(index)));
            self.current_path = path;
        } else {
            if !parent.contains_key(&last) {
                parent.insert(last.clone(), TomlValue::Table(BTreeMap::new()));
            }
            path.push((last, None));
            // Validate table shape.
            let _ = table_at_mut(root, &path)?;
            self.current_path = path;
        }
        Ok(())
    }

    fn parse_key_path(&mut self) -> Result<Vec<String>, String> {
        let mut keys = Vec::new();
        loop {
            self.skip_inline_ws();
            let key = match self.peek() {
                Some(b'"') => self.parse_basic_string()?,
                Some(b'\'') => self.parse_literal_string()?,
                Some(b) if is_bare_key_byte(b) => {
                    let start = self.pos;
                    while matches!(self.peek(), Some(b) if is_bare_key_byte(b)) {
                        self.pos += 1;
                    }
                    self.text[start..self.pos].to_string()
                }
                _ => return Err(self.err("expected key")),
            };
            keys.push(key);
            self.skip_inline_ws();
            if self.peek() == Some(b'.') {
                self.pos += 1;
                continue;
            }
            break;
        }
        Ok(keys)
    }

    fn parse_value(&mut self) -> Result<TomlValue, String> {
        self.skip_inline_ws();
        match self.peek() {
            Some(b'"') => Ok(TomlValue::String(self.parse_basic_string()?)),
            Some(b'\'') => Ok(TomlValue::String(self.parse_literal_string()?)),
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_inline_table(),
            Some(_) => self.parse_scalar(),
            None => Err(self.err("unexpected end of input while parsing value")),
        }
    }

    fn parse_basic_string(&mut self) -> Result<String, String> {
        if self.bump() != Some(b'"') {
            return Err(self.err("expected '\"'"));
        }
        let mut out = String::new();
        loop {
            let b = self.bump().ok_or_else(|| self.err("unterminated string"))?;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = self.bump().ok_or_else(|| self.err("unterminated escape"))?;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'u' => {
                            let cp = self.parse_hex(4)?;
                            let ch = char::from_u32(cp)
                                .ok_or_else(|| self.err("invalid unicode escape"))?;
                            out.push(ch);
                        }
                        other => {
                            return Err(self.err(format!("invalid escape \\{}", other as char)))
                        }
                    }
                }
                b'\n' | b'\r' => return Err(self.err("newline in basic string")),
                other => {
                    // Preserve UTF-8 bytes by slicing from this char boundary.
                    let start = self.pos - 1;
                    if other < 0x80 {
                        out.push(other as char);
                    } else {
                        let ch = self.text[start..]
                            .chars()
                            .next()
                            .ok_or_else(|| self.err("invalid utf-8"))?;
                        self.pos = start + ch.len_utf8();
                        out.push(ch);
                    }
                }
            }
        }
    }

    fn parse_hex(&mut self, digits: usize) -> Result<u32, String> {
        let mut value = 0u32;
        for _ in 0..digits {
            let b = self
                .bump()
                .ok_or_else(|| self.err("incomplete unicode escape"))?;
            let d = match b {
                b'0'..=b'9' => (b - b'0') as u32,
                b'a'..=b'f' => (b - b'a' + 10) as u32,
                b'A'..=b'F' => (b - b'A' + 10) as u32,
                _ => return Err(self.err("invalid unicode escape")),
            };
            value = value * 16 + d;
        }
        Ok(value)
    }

    fn parse_literal_string(&mut self) -> Result<String, String> {
        if self.bump() != Some(b'\'') {
            return Err(self.err("expected \"'\""));
        }
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b == b'\'' {
                let out = self.text[start..self.pos].to_string();
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\n' || b == b'\r' {
                return Err(self.err("newline in literal string"));
            }
            self.pos += 1;
        }
        Err(self.err("unterminated literal string"))
    }

    fn parse_array(&mut self) -> Result<TomlValue, String> {
        if self.bump() != Some(b'[') {
            return Err(self.err("expected '['"));
        }
        let mut items = Vec::new();
        loop {
            self.skip_ws_and_newlines();
            if self.peek() == Some(b']') {
                self.pos += 1;
                return Ok(TomlValue::Array(items));
            }
            if self.peek().is_none() {
                return Err(self.err("unterminated array"));
            }
            items.push(self.parse_value()?);
            self.skip_ws_and_newlines();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(TomlValue::Array(items));
                }
                _ => return Err(self.err("expected ',' or ']' in array")),
            }
        }
    }

    fn parse_inline_table(&mut self) -> Result<TomlValue, String> {
        if self.bump() != Some(b'{') {
            return Err(self.err("expected '{'"));
        }
        let mut table = BTreeMap::new();
        loop {
            self.skip_ws_and_newlines();
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(TomlValue::Table(table));
            }
            let keys = self.parse_key_path()?;
            self.skip_inline_ws();
            if self.bump() != Some(b'=') {
                return Err(self.err("expected '=' in inline table"));
            }
            self.skip_inline_ws();
            let value = self.parse_value()?;
            insert_dotted(&mut table, &keys, value)?;
            self.skip_ws_and_newlines();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(TomlValue::Table(table));
                }
                _ => return Err(self.err("expected ',' or '}' in inline table")),
            }
        }
    }

    fn parse_scalar(&mut self) -> Result<TomlValue, String> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'}' | b'#') {
                break;
            }
            self.pos += 1;
        }
        if self.pos == start {
            return Err(self.err("expected value"));
        }
        let token = &self.text[start..self.pos];
        match token {
            "true" => Ok(TomlValue::Bool(true)),
            "false" => Ok(TomlValue::Bool(false)),
            _ => {
                let cleaned = token.replace('_', "");
                if let Ok(n) = cleaned.parse::<i64>() {
                    return Ok(TomlValue::Integer(n));
                }
                if let Ok(n) = cleaned.parse::<f64>() {
                    if n.is_finite() {
                        return Ok(TomlValue::Float(n));
                    }
                }
                // Bare date/time tokens are treated as strings for horizon
                // compatibility (TOML local date-times).
                if token.chars().all(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, '-' | '+' | ':' | '.' | 'T' | 'Z')
                }) {
                    Ok(TomlValue::String(token.to_string()))
                } else {
                    Err(self.err(format!("invalid value {token:?}")))
                }
            }
        }
    }
}

fn is_bare_key_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn table_at_mut<'a>(
    root: &'a mut BTreeMap<String, TomlValue>,
    path: &[(String, Option<usize>)],
) -> Result<&'a mut BTreeMap<String, TomlValue>, String> {
    let mut current = root;
    for (key, index) in path {
        if !current.contains_key(key) {
            let initial = if index.is_some() {
                TomlValue::Array(Vec::new())
            } else {
                TomlValue::Table(BTreeMap::new())
            };
            current.insert(key.clone(), initial);
        }
        let entry = current.get_mut(key).unwrap();
        let next = match (entry, index) {
            (TomlValue::Table(table), None) => table,
            (TomlValue::Array(items), Some(i)) => {
                let item = items
                    .get_mut(*i)
                    .ok_or_else(|| format!("TOML path {key}[{i}] out of bounds"))?;
                match item {
                    TomlValue::Table(table) => table,
                    _ => return Err(format!("TOML path {key}[{i}] is not a table")),
                }
            }
            _ => return Err(format!("TOML path {key} has the wrong table/array shape")),
        };
        current = next;
    }
    Ok(current)
}

fn insert_dotted(
    table: &mut BTreeMap<String, TomlValue>,
    keys: &[String],
    value: TomlValue,
) -> Result<(), String> {
    if keys.is_empty() {
        return Err("empty key".to_string());
    }
    if keys.len() == 1 {
        table.insert(keys[0].clone(), value);
        return Ok(());
    }
    let key = &keys[0];
    let entry = table
        .entry(key.clone())
        .or_insert_with(|| TomlValue::Table(BTreeMap::new()));
    let TomlValue::Table(sub) = entry else {
        return Err(format!("key {key:?} is not a table"));
    };
    insert_dotted(sub, &keys[1..], value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_manifest_with_local_and_repository_entries() {
        let text = r#"
schema = "grail-manifest-v1"
name = "sample"
owner = "jpeckenpaugh"
release_line = "0.2"
revision_policy = "highest-stable-release"
horizon = "2026-12-08T07:30:00Z"

[measurement]
extractor_version = "0.4.0"
rules_hash = "rules-v1"
graph_format = "gfy-graph-v1"

[[repos]]
name = "local-repo"
path = "../local-repo"
packages = ["local-crate"]

[[repos]]
name = "remote-repo"
repository = "jpeckenpaugh/remote-repo"
url = "https://github.com/jpeckenpaugh/remote-repo"
rev = "v0.2.0"
"#;
        let manifest = Manifest::parse_str(text).expect("parse manifest");
        assert_eq!(manifest.name.as_deref(), Some("sample"));
        assert_eq!(manifest.release_line.as_deref(), Some("0.2"));
        assert_eq!(
            manifest.horizon_ts,
            Some(parse_time("2026-12-08T07:30:00Z").unwrap())
        );
        assert_eq!(manifest.measurement.extractor_version, "0.4.0");
        assert_eq!(manifest.repos.len(), 2);
        assert_eq!(manifest.repos[0].path.as_deref(), Some("../local-repo"));
        assert_eq!(
            manifest.repos[1].repository.as_deref(),
            Some("jpeckenpaugh/remote-repo")
        );
        assert_eq!(manifest.repos[1].rev.as_deref(), Some("v0.2.0"));

        let regenerated = manifest.to_toml();
        let round_trip = Manifest::parse_str(&regenerated).expect("parse generated TOML");
        assert_eq!(round_trip, manifest);
    }

    #[test]
    fn rejects_manifest_without_repos_or_targets() {
        assert!(Manifest::parse_str("name = \"empty\"\n").is_err());
        let missing_target = r#"
[[repos]]
name = "no-target"
"#;
        assert!(Manifest::parse_str(missing_target).is_err());
    }

    #[test]
    fn lock_manifest_round_trips_through_json() {
        let repo_source = SourceIdentity {
            kind: "repository".to_string(),
            identity: "github.com/jpeckenpaugh/ldlt-gpu".to_string(),
            host: Some("github.com".to_string()),
            owner: Some("jpeckenpaugh".to_string()),
            repository: Some("jpeckenpaugh/ldlt-gpu".to_string()),
            url: Some("https://github.com/jpeckenpaugh/ldlt-gpu".to_string()),
            local_path: Some("../ldlt-gpu".to_string()),
        };
        let selected = SelectedRevision {
            sha: "a".repeat(40),
            tag: Some("v0.2.0".to_string()),
            ref_name: Some("v0.2.0".to_string()),
            publication_ts: Some(1_700_000_000),
            publication_source: "annotated_tag".to_string(),
            reason: "highest stable release".to_string(),
        };
        let mut lock = LockManifest {
            schema: LOCK_SCHEMA.to_string(),
            manifest_name: Some("lodolite".to_string()),
            manifest_digest: Some("b".repeat(64)),
            horizon_ts: 1_700_000_100,
            revision_policy: DEFAULT_REVISION_POLICY.to_string(),
            release_line: Some("0.2".to_string()),
            measurement: MeasurementConfig::default(),
            tool_versions: ToolVersions {
                grail_version: "0.2.0".to_string(),
                gfy_version: Some("0.4.0".to_string()),
                git_version: Some("git version 2.0.0".to_string()),
            },
            repositories: vec![
                LockedRepository {
                    name: "ldlt-gpu".to_string(),
                    source: repo_source,
                    availability: Availability::available(),
                    selected_revision: Some(selected),
                    packages: vec!["ldlt-gpu".to_string()],
                    digest: Some("c".repeat(64)),
                    commit_count: Some(12),
                    shallow: Some(false),
                    empty: Some(false),
                    measurements: Vec::new(),
                },
                LockedRepository {
                    name: "ldlt-missing".to_string(),
                    source: SourceIdentity {
                        kind: "local".to_string(),
                        identity: "/tmp/ldlt-missing".to_string(),
                        host: None,
                        owner: None,
                        repository: None,
                        url: None,
                        local_path: Some("ldlt-missing".to_string()),
                    },
                    availability: Availability::unavailable("local path does not exist"),
                    selected_revision: None,
                    packages: Vec::new(),
                    digest: None,
                    commit_count: None,
                    shallow: None,
                    empty: None,
                    measurements: Vec::new(),
                },
            ],
            exceptions: vec![LockException {
                repo: Some("ldlt-missing".to_string()),
                kind: "unavailable".to_string(),
                message: "local path does not exist".to_string(),
            }],
            digest: None,
        };
        lock.seal();
        assert!(lock.digest.is_some());
        let json_value = lock.to_json();
        let parsed = LockManifest::from_json(&json_value).expect("parse lock JSON");
        assert_eq!(parsed, lock);
        let reparsed_text = json::parse(&json::stringify(&json_value)).unwrap();
        assert_eq!(LockManifest::from_json(&reparsed_text).unwrap(), lock);
    }

    #[test]
    fn parses_semver_tags_and_release_lines() {
        assert_eq!(parse_stable_semver_tag("v0.2.0"), Some((0, 2, 0)));
        assert_eq!(parse_stable_semver_tag("0.2.1"), Some((0, 2, 1)));
        assert_eq!(parse_stable_semver_tag("ldlt-gpu-v0.2.3"), Some((0, 2, 3)));
        assert_eq!(parse_stable_semver_tag("v0.2.0-rc1"), None);
        assert_eq!(parse_stable_semver_tag("release"), None);
        assert_eq!(parse_release_line("v0.2.x").unwrap(), (0, 2));
        assert_eq!(parse_release_line("0.2").unwrap(), (0, 2));
    }
}
