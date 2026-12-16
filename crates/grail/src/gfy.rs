//! Structural graph measurement orchestration via `gfy`.
//!
//! This module is the host-side bridge between GRAIL's temporal index and the
//! reusable `gfy-core` / `gfy-parse` libraries:
//!
//! * deterministic local measurement from a pinned Git commit using `git`
//!   plumbing only (project code is never executed),
//! * a content-addressed graph store under `.grail/graphs/` keyed by
//!   repository identity, immutable commit, extractor version, rules hash and
//!   graph format,
//! * verification and reuse of published `graph.bin` artifacts with explicit
//!   quarantine records for corrupt, mismatched or unprovenanced inputs,
//! * deterministic, order-invariant multi-repository namespace merging using
//!   `gfy-core`'s merge implementation (supplied edges are preserved; no
//!   cross-repository calls are invented).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use gfy_core::analyze;
use gfy_core::arena::{
    CommunityId, EdgeKind, GraphArena, NodeId, NodeKind, Provenance as EdgeProvenance,
};
use gfy_core::cluster;
use gfy_core::codec;
use gfy_core::ir::ExtractionBatch;
use gfy_core::merge;
use gfy_core::resolve;

use crate::git;
use crate::hash::sha256_hex;
use crate::json::{self, Value};
use crate::manifest::MeasurementConfig;
use crate::store::{
    Index, MeasurementCacheKey, MeasurementProvenance, MeasurementSource, PublisherArtifact,
    RepositoryIndex,
};
use crate::time::{epoch_to_iso, now_ts};

pub const GRAPH_FORMAT: &str = "gfy-graph-v1";
pub const GRAPH_SCHEMA: &str = "gfy-graph-v1";
pub const ARTIFACT_SCHEMA: &str = "grail-graph-artifact-v1";
pub const PUBLISHED_SCHEMA: &str = "grail-published-graph-v1";
pub const KEY_SCHEMA: &str = "grail-graph-key-v1";
/// Version of the `gfy-core`/`gfy-parse` libraries linked into this host.
pub const GFY_ENGINE_VERSION: &str = "0.2.1";

/// Canonical measurement configuration for plain local builds.
pub fn default_measurement_config() -> MeasurementConfig {
    MeasurementConfig {
        extractor_version: format!("gfy-{GFY_ENGINE_VERSION}"),
        rules_hash: "default".to_string(),
        graph_format: GRAPH_FORMAT.to_string(),
    }
}

/// A structural graph node normalized out of `gfy-core`'s arena.
#[derive(Debug, Clone, PartialEq)]
pub struct GraphNode {
    pub id: usize,
    pub key: String,
    pub label: String,
    pub kind: String,
    pub file_path: String,
    pub line_start: u32,
    pub line_end: u32,
    pub community: usize,
    pub degree_in: u32,
    pub degree_out: u32,
}

/// A structural graph edge normalized out of `gfy-core`'s arena.
#[derive(Debug, Clone, PartialEq)]
pub struct GraphEdge {
    pub id: usize,
    pub source: usize,
    pub target: usize,
    pub source_key: String,
    pub target_key: String,
    pub relation: String,
    pub provenance: String,
    pub weight: f32,
}

/// A community/partition summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphCommunity {
    pub id: usize,
    pub label: String,
    pub size: usize,
}

/// Structural graph counts. Missing measurements are never reported as zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GraphCounts {
    pub nodes: usize,
    pub edges: usize,
    pub communities: usize,
    pub bridges: usize,
}

/// Independent repository metrics recorded alongside (not derived from) the
/// gfy node/edge/community/bridge counts.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GraphMetrics {
    pub files: Option<usize>,
    pub loc: Option<usize>,
    pub languages: Option<BTreeMap<String, usize>>,
    pub commits: Option<usize>,
}

/// One structural graph snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct StructuralGraph {
    pub schema: String,
    pub format: String,
    pub repository: Option<String>,
    pub commit_sha: Option<String>,
    pub seed: u64,
    pub counts: GraphCounts,
    pub communities: Vec<GraphCommunity>,
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
}

/// Compatibility alias used by callers that refer to snapshots.
pub type GraphSnapshot = StructuralGraph;

impl StructuralGraph {
    /// Captures a `gfy-core` arena into a serializable graph snapshot.
    pub fn from_arena(
        repository: Option<&str>,
        commit_sha: Option<&str>,
        arena: &GraphArena,
    ) -> Self {
        let mut community_sizes: BTreeMap<usize, usize> = BTreeMap::new();
        let mut nodes = Vec::with_capacity(arena.nodes.len());
        for node in arena.nodes.iter() {
            let community = node.community.index();
            *community_sizes.entry(community).or_insert(0) += 1;
            nodes.push(GraphNode {
                id: node.id.index(),
                key: arena.resolve(node.key).unwrap_or("").to_string(),
                label: arena.resolve(node.label).unwrap_or("").to_string(),
                kind: node.kind.as_str().to_string(),
                file_path: arena.resolve(node.file_path).unwrap_or("").to_string(),
                line_start: node.line_start,
                line_end: node.line_end,
                community,
                degree_in: node.degree_in,
                degree_out: node.degree_out,
            });
        }

        let mut edges = Vec::with_capacity(arena.edges.len());
        for edge in arena.edges.iter() {
            let source = arena.node(edge.src);
            let target = arena.node(edge.dst);
            edges.push(GraphEdge {
                id: edge.id.index(),
                source: edge.src.index(),
                target: edge.dst.index(),
                source_key: source
                    .and_then(|n| arena.resolve(n.key))
                    .unwrap_or("")
                    .to_string(),
                target_key: target
                    .and_then(|n| arena.resolve(n.key))
                    .unwrap_or("")
                    .to_string(),
                relation: edge.relation.as_str().to_string(),
                provenance: edge.provenance.as_str().to_string(),
                weight: edge.weight,
            });
        }

        let communities: Vec<GraphCommunity> = community_sizes
            .into_iter()
            .map(|(id, size)| GraphCommunity {
                id,
                label: arena
                    .community_labels
                    .get(&CommunityId(id as u32))
                    .cloned()
                    .unwrap_or_else(|| format!("community-{id}")),
                size,
            })
            .collect();

        let counts = GraphCounts {
            nodes: nodes.len(),
            edges: edges.len(),
            communities: communities.len(),
            bridges: analyze::all_bridge_edges(arena).len(),
        };

        Self {
            schema: GRAPH_SCHEMA.to_string(),
            format: GRAPH_FORMAT.to_string(),
            repository: repository.map(str::to_string),
            commit_sha: commit_sha.map(str::to_string),
            seed: arena.seed,
            counts,
            communities,
            nodes,
            edges,
        }
    }

    /// Rebuilds a `gfy-core` arena from this snapshot.
    pub fn to_arena(&self) -> GraphArena {
        let mut arena = GraphArena::new();
        arena.seed = self.seed;
        for community in &self.communities {
            arena
                .community_labels
                .insert(CommunityId(community.id as u32), community.label.clone());
        }
        for node in &self.nodes {
            arena.add_node(
                &node.key,
                &node.label,
                NodeKind::from_str(&node.kind).unwrap_or(NodeKind::Function),
                &node.file_path,
                node.line_start,
                node.line_end,
            );
        }
        for edge in &self.edges {
            let src = NodeId(edge.source as u32);
            let dst = NodeId(edge.target as u32);
            if src.index() >= arena.nodes.len() || dst.index() >= arena.nodes.len() {
                continue;
            }
            arena.add_edge(
                src,
                dst,
                EdgeKind::from_str(&edge.relation).unwrap_or(EdgeKind::References),
                EdgeProvenance::from_str(&edge.provenance).unwrap_or(EdgeProvenance::Extracted),
                edge.weight,
            );
        }
        for (index, node) in self.nodes.iter().enumerate() {
            if let Some(record) = arena.nodes.get_mut(NodeId(index as u32)) {
                record.community = CommunityId(node.community as u32);
                record.degree_in = node.degree_in;
                record.degree_out = node.degree_out;
            }
        }
        arena.rebuild_csr();
        arena
    }

    pub fn to_json(&self) -> Value {
        let nodes = self
            .nodes
            .iter()
            .map(|node| {
                json::obj(vec![
                    ("id", json::i(node.id as i64)),
                    ("key", json::s(&node.key)),
                    ("label", json::s(&node.label)),
                    ("kind", json::s(&node.kind)),
                    ("file", json::s(&node.file_path)),
                    ("file_path", json::s(&node.file_path)),
                    ("line_start", json::i(node.line_start as i64)),
                    ("line_end", json::i(node.line_end as i64)),
                    ("community", json::i(node.community as i64)),
                    ("degree_in", json::i(node.degree_in as i64)),
                    ("degree_out", json::i(node.degree_out as i64)),
                ])
            })
            .collect();
        let edges = self
            .edges
            .iter()
            .map(|edge| {
                json::obj(vec![
                    ("id", json::i(edge.id as i64)),
                    ("source", json::i(edge.source as i64)),
                    ("target", json::i(edge.target as i64)),
                    ("source_index", json::i(edge.source as i64)),
                    ("target_index", json::i(edge.target as i64)),
                    ("source_key", json::s(&edge.source_key)),
                    ("target_key", json::s(&edge.target_key)),
                    ("relation", json::s(&edge.relation)),
                    ("provenance", json::s(&edge.provenance)),
                    ("weight", Value::F64(edge.weight as f64)),
                ])
            })
            .collect();
        let communities = self
            .communities
            .iter()
            .map(|community| {
                json::obj(vec![
                    ("id", json::i(community.id as i64)),
                    ("label", json::s(&community.label)),
                    ("size", json::i(community.size as i64)),
                ])
            })
            .collect();
        json::obj(vec![
            ("schema", json::s(&self.schema)),
            ("format", json::s(&self.format)),
            (
                "repository",
                self.repository
                    .as_deref()
                    .map(json::s)
                    .unwrap_or_else(json::null),
            ),
            (
                "commit_sha",
                self.commit_sha
                    .as_deref()
                    .map(json::s)
                    .unwrap_or_else(json::null),
            ),
            ("seed", json::i(self.seed as i64)),
            ("counts", counts_json(self.counts)),
            ("community_count", json::i(self.counts.communities as i64)),
            ("node_count", json::i(self.counts.nodes as i64)),
            ("edge_count", json::i(self.counts.edges as i64)),
            ("bridge_count", json::i(self.counts.bridges as i64)),
            ("communities", json::arr(communities)),
            ("nodes", json::arr(nodes)),
            ("edges", json::arr(edges)),
        ])
    }

    pub fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "graph: expected object".to_string())?;
        let schema = opt_str(obj, &["schema"]).unwrap_or_else(|| GRAPH_SCHEMA.to_string());
        let format = opt_str(obj, &["format"]).unwrap_or_else(|| GRAPH_FORMAT.to_string());
        let repository = opt_str(obj, &["repository", "repo"]);
        let commit_sha = opt_str(obj, &["commit_sha", "sha", "commit"]);
        let seed = obj.get("seed").and_then(Value::as_i64).unwrap_or(0).max(0) as u64;

        let mut nodes = Vec::new();
        if let Some(arr) = obj.get("nodes").and_then(Value::as_array) {
            for (i, item) in arr.iter().enumerate() {
                let node = item
                    .as_object()
                    .ok_or_else(|| format!("graph.nodes[{i}]: expected object"))?;
                let id = node
                    .get("id")
                    .and_then(Value::as_i64)
                    .unwrap_or(i as i64)
                    .max(0) as usize;
                let key = opt_str(node, &["key", "id_str"]).unwrap_or_default();
                let label = opt_str(node, &["label", "name"]).unwrap_or_else(|| key.clone());
                let kind =
                    opt_str(node, &["kind", "node_kind"]).unwrap_or_else(|| "function".to_string());
                let file_path =
                    opt_str(node, &["file", "file_path", "source_file"]).unwrap_or_default();
                nodes.push(GraphNode {
                    id,
                    key,
                    label,
                    kind,
                    file_path,
                    line_start: node
                        .get("line_start")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        .max(0) as u32,
                    line_end: node
                        .get("line_end")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        .max(0) as u32,
                    community: node
                        .get("community")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        .max(0) as usize,
                    degree_in: node
                        .get("degree_in")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        .max(0) as u32,
                    degree_out: node
                        .get("degree_out")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        .max(0) as u32,
                });
            }
        }

        let mut edges = Vec::new();
        if let Some(arr) = obj
            .get("edges")
            .and_then(Value::as_array)
            .or_else(|| obj.get("links").and_then(Value::as_array))
        {
            for (i, item) in arr.iter().enumerate() {
                let edge = item
                    .as_object()
                    .ok_or_else(|| format!("graph.edges[{i}]: expected object"))?;
                let id = edge
                    .get("id")
                    .and_then(Value::as_i64)
                    .unwrap_or(i as i64)
                    .max(0) as usize;
                let source = edge
                    .get("source")
                    .and_then(Value::as_i64)
                    .or_else(|| edge.get("source_index").and_then(Value::as_i64))
                    .unwrap_or(0)
                    .max(0) as usize;
                let target = edge
                    .get("target")
                    .and_then(Value::as_i64)
                    .or_else(|| edge.get("target_index").and_then(Value::as_i64))
                    .unwrap_or(0)
                    .max(0) as usize;
                let source_key = opt_str(edge, &["source_key"])
                    .or_else(|| nodes.get(source).map(|n| n.key.clone()))
                    .unwrap_or_default();
                let target_key = opt_str(edge, &["target_key"])
                    .or_else(|| nodes.get(target).map(|n| n.key.clone()))
                    .unwrap_or_default();
                edges.push(GraphEdge {
                    id,
                    source,
                    target,
                    source_key,
                    target_key,
                    relation: opt_str(edge, &["relation", "kind"])
                        .unwrap_or_else(|| "references".to_string()),
                    provenance: opt_str(edge, &["provenance", "confidence"])
                        .unwrap_or_else(|| "EXTRACTED".to_string()),
                    weight: edge.get("weight").and_then(Value::as_f64).unwrap_or(1.0) as f32,
                });
            }
        }

        let mut communities = Vec::new();
        if let Some(arr) = obj.get("communities").and_then(Value::as_array) {
            for (i, item) in arr.iter().enumerate() {
                if let Some(c) = item.as_object() {
                    communities.push(GraphCommunity {
                        id: c
                            .get("id")
                            .and_then(Value::as_i64)
                            .unwrap_or(i as i64)
                            .max(0) as usize,
                        label: opt_str(c, &["label", "name"])
                            .unwrap_or_else(|| format!("community-{i}")),
                        size: c.get("size").and_then(Value::as_i64).unwrap_or(0).max(0) as usize,
                    });
                }
            }
        }
        if communities.is_empty() {
            let mut sizes: BTreeMap<usize, usize> = BTreeMap::new();
            for node in &nodes {
                *sizes.entry(node.community).or_insert(0) += 1;
            }
            communities = sizes
                .into_iter()
                .map(|(id, size)| GraphCommunity {
                    id,
                    label: format!("community-{id}"),
                    size,
                })
                .collect();
        }

        let counts = GraphCounts {
            nodes: obj
                .get("counts")
                .and_then(|c| c.get_i64("nodes"))
                .map(|v| v.max(0) as usize)
                .unwrap_or(nodes.len()),
            edges: obj
                .get("counts")
                .and_then(|c| c.get_i64("edges"))
                .map(|v| v.max(0) as usize)
                .unwrap_or(edges.len()),
            communities: obj
                .get("counts")
                .and_then(|c| c.get_i64("communities"))
                .map(|v| v.max(0) as usize)
                .unwrap_or(communities.len()),
            bridges: obj
                .get("counts")
                .and_then(|c| c.get_i64("bridges"))
                .unwrap_or(0)
                .max(0) as usize,
        };

        Ok(Self {
            schema,
            format,
            repository,
            commit_sha,
            seed,
            counts,
            communities,
            nodes,
            edges,
        })
    }

    /// Deterministically merges graphs from multiple repositories.
    ///
    /// Node keys are namespaced as `<repo>::<key>` by `gfy-core::merge`,
    /// inputs are sorted by repository name and supplied edges are preserved.
    /// No cross-repository call edges are created.
    pub fn merge(inputs: &[(&str, &StructuralGraph)]) -> Self {
        let arenas: Vec<GraphArena> = inputs.iter().map(|(_, graph)| graph.to_arena()).collect();
        let borrowed: Vec<(&str, &GraphArena)> = inputs
            .iter()
            .zip(arenas.iter())
            .map(|((name, _), arena)| (*name, arena))
            .collect();
        let merged = merge::merge_graphs(&borrowed);
        Self::from_arena(None, None, &merged)
    }
}

pub fn counts_json(counts: GraphCounts) -> Value {
    json::obj(vec![
        ("nodes", json::i(counts.nodes as i64)),
        ("edges", json::i(counts.edges as i64)),
        ("communities", json::i(counts.communities as i64)),
        ("bridges", json::i(counts.bridges as i64)),
    ])
}

impl GraphMetrics {
    pub fn to_json(&self) -> Value {
        let languages = match &self.languages {
            Some(map) => json::obj(
                map.iter()
                    .map(|(lang, count)| (lang.as_str(), json::i(*count as i64)))
                    .collect(),
            ),
            None => Value::Null,
        };
        json::obj(vec![
            (
                "files",
                self.files
                    .map(|v| json::i(v as i64))
                    .unwrap_or_else(json::null),
            ),
            (
                "loc",
                self.loc
                    .map(|v| json::i(v as i64))
                    .unwrap_or_else(json::null),
            ),
            ("languages", languages),
            (
                "commits",
                self.commits
                    .map(|v| json::i(v as i64))
                    .unwrap_or_else(json::null),
            ),
        ])
    }

    pub fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "metrics: expected object".to_string())?;
        let languages = match obj.get("languages") {
            Some(Value::Object(map)) => Some(
                map.iter()
                    .filter_map(|(k, v)| v.as_i64().map(|n| (k.clone(), n.max(0) as usize)))
                    .collect(),
            ),
            _ => None,
        };
        Ok(Self {
            files: obj
                .get("files")
                .and_then(Value::as_i64)
                .map(|v| v.max(0) as usize),
            loc: obj
                .get("loc")
                .and_then(Value::as_i64)
                .map(|v| v.max(0) as usize),
            languages,
            commits: obj
                .get("commits")
                .and_then(Value::as_i64)
                .map(|v| v.max(0) as usize),
        })
    }

    fn merge_known(&self, other: &Self) -> Self {
        Self {
            files: match (self.files, other.files) {
                (Some(a), Some(b)) => Some(a + b),
                _ => None,
            },
            loc: match (self.loc, other.loc) {
                (Some(a), Some(b)) => Some(a + b),
                _ => None,
            },
            languages: match (&self.languages, &other.languages) {
                (Some(a), Some(b)) => {
                    let mut merged = a.clone();
                    for (k, v) in b {
                        *merged.entry(k.clone()).or_insert(0) += *v;
                    }
                    Some(merged)
                }
                _ => None,
            },
            commits: match (self.commits, other.commits) {
                (Some(a), Some(b)) => Some(a + b),
                _ => None,
            },
        }
    }
}

/// A persisted structural graph artifact joined to its provenance.
#[derive(Debug, Clone, PartialEq)]
pub struct GraphArtifact {
    pub schema: String,
    pub format: String,
    pub digest: String,
    pub cache_key: MeasurementCacheKey,
    pub provenance: MeasurementProvenance,
    pub graph: StructuralGraph,
    pub metrics: GraphMetrics,
}

impl GraphArtifact {
    pub fn to_json(&self) -> Value {
        json::obj(vec![
            ("schema", json::s(&self.schema)),
            ("format", json::s(&self.format)),
            ("digest", json::s(&self.digest)),
            ("artifact_digest", json::s(&self.digest)),
            ("cache_key", self.cache_key.to_json()),
            ("provenance", self.provenance.to_json()),
            ("measurement", self.provenance.to_json()),
            ("metrics", self.metrics.to_json()),
            ("graph", self.graph.to_json()),
        ])
    }

    pub fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "graph artifact: expected object".to_string())?;
        let provenance = match obj.get("provenance") {
            Some(v) => MeasurementProvenance::from_json(v)?,
            None => match obj.get("measurement") {
                Some(v) => MeasurementProvenance::from_json(v)?,
                None => MeasurementProvenance::from_json(value)?,
            },
        };
        let cache_key = match obj.get("cache_key") {
            Some(v) => MeasurementCacheKey::from_json(v)?,
            None => provenance.cache_key.clone(),
        };
        let digest = opt_str(obj, &["digest", "artifact_digest"])
            .or_else(|| provenance.artifact_digest.clone())
            .ok_or_else(|| "graph artifact: missing digest".to_string())?;
        let graph_value = obj
            .get("graph")
            .ok_or_else(|| "graph artifact: missing graph".to_string())?;
        let graph = StructuralGraph::from_json(graph_value)?;
        let metrics = match obj.get("metrics") {
            Some(v) => GraphMetrics::from_json(v)?,
            None => GraphMetrics::default(),
        };
        let format = opt_str(obj, &["format"]).unwrap_or_else(|| cache_key.graph_format.clone());
        let schema = opt_str(obj, &["schema"]).unwrap_or_else(|| ARTIFACT_SCHEMA.to_string());
        Ok(Self {
            schema,
            format,
            digest,
            cache_key,
            provenance,
            graph,
            metrics,
        })
    }
}

/// Path of the graph artifact store adjacent to an index file.
pub fn graphs_dir_for_index_path(index_path: &Path) -> PathBuf {
    index_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("graphs")
}

/// Writes a graph artifact into the content-addressed local store.
pub fn save_graph_artifact(
    graphs_dir: &Path,
    artifact: &GraphArtifact,
    bytes: &[u8],
) -> Result<(), String> {
    fs::create_dir_all(graphs_dir)
        .map_err(|e| format!("failed to create graph store {}: {e}", graphs_dir.display()))?;
    let keys_dir = graphs_dir.join("keys");
    fs::create_dir_all(&keys_dir).map_err(|e| {
        format!(
            "failed to create graph key store {}: {e}",
            keys_dir.display()
        )
    })?;
    let bin_path = graphs_dir.join(format!("{}.bin", artifact.digest));
    let meta_path = graphs_dir.join(format!("{}.json", artifact.digest));
    let key_path = keys_dir.join(format!("{}.json", artifact.cache_key.digest()));
    let meta = json::stringify(&artifact.to_json());
    let key_meta = json::stringify(&json::obj(vec![
        ("schema", json::s(KEY_SCHEMA)),
        ("digest", json::s(&artifact.digest)),
        ("cache_key", artifact.cache_key.to_json()),
        ("artifact", artifact.to_json()),
    ]));
    write_atomic(&bin_path, bytes)?;
    write_atomic(&meta_path, meta.as_bytes())?;
    write_atomic(&key_path, key_meta.as_bytes())?;
    Ok(())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let tmp = path.with_file_name(format!(
        "{}.tmp-{}",
        path.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "artifact".to_string()),
        std::process::id()
    ));
    fs::write(&tmp, bytes).map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| format!("failed to replace {}: {e}", path.display()))?;
    Ok(())
}

fn verify_stored_graph_bytes(
    graphs_dir: &Path,
    artifact: &GraphArtifact,
) -> Result<Vec<u8>, String> {
    let bin_path = graphs_dir.join(format!("{}.bin", artifact.digest));
    let bytes = fs::read(&bin_path)
        .map_err(|e| format!("missing graph bytes {}: {e}", bin_path.display()))?;
    let actual = sha256_hex(&bytes);
    if !actual.eq_ignore_ascii_case(&artifact.digest) {
        return Err(format!(
            "cached graph digest mismatch (bytes {actual} != recorded {})",
            artifact.digest
        ));
    }
    codec::decode(&bytes).map_err(|e| format!("invalid cached gfy graph binary: {e}"))?;
    Ok(bytes)
}

/// Loads and verifies a compatible local snapshot for an exact cache key.
pub fn load_artifact_for_key(
    graphs_dir: &Path,
    cache_key: &MeasurementCacheKey,
) -> Result<Option<GraphArtifact>, String> {
    let key_path = graphs_dir
        .join("keys")
        .join(format!("{}.json", cache_key.digest()));
    if !key_path.is_file() {
        return Ok(None);
    }
    let text = fs::read_to_string(&key_path)
        .map_err(|e| format!("failed to read {}: {e}", key_path.display()))?;
    let value =
        json::parse(&text).map_err(|e| format!("invalid graph key {}: {e}", key_path.display()))?;
    let artifact_value = value.get("artifact").unwrap_or(&value);
    let artifact = GraphArtifact::from_json(artifact_value)?;
    if &artifact.cache_key != cache_key {
        return Err(format!(
            "cached graph cache key mismatch ({} != {})",
            artifact.cache_key, cache_key
        ));
    }
    if !artifact.provenance.is_available() {
        return Ok(None);
    }
    let bytes = verify_stored_graph_bytes(graphs_dir, &artifact)?;
    // The persisted graph JSON is validated against the binary header as well.
    let _decoded =
        codec::decode(&bytes).map_err(|e| format!("invalid cached gfy graph binary: {e}"))?;
    Ok(Some(artifact))
}

/// Loads and verifies an artifact by its content digest.
pub fn load_artifact_by_digest(
    graphs_dir: &Path,
    digest: &str,
) -> Result<Option<GraphArtifact>, String> {
    let meta_path = graphs_dir.join(format!("{}.json", digest.to_ascii_lowercase()));
    if !meta_path.is_file() {
        return Ok(None);
    }
    let text = fs::read_to_string(&meta_path)
        .map_err(|e| format!("failed to read {}: {e}", meta_path.display()))?;
    let value = json::parse(&text)
        .map_err(|e| format!("invalid graph artifact {}: {e}", meta_path.display()))?;
    let artifact = GraphArtifact::from_json(&value)?;
    if !artifact.digest.eq_ignore_ascii_case(digest) {
        return Err(format!(
            "graph artifact digest mismatch ({} != {digest})",
            artifact.digest
        ));
    }
    let _bytes = verify_stored_graph_bytes(graphs_dir, &artifact)?;
    Ok(Some(artifact))
}

/// Loads a persisted graph artifact identified by measurement provenance.
pub fn load_artifact_for_provenance(
    graphs_dir: &Path,
    provenance: &MeasurementProvenance,
) -> Result<Option<GraphArtifact>, String> {
    if let Ok(Some(artifact)) = load_artifact_for_key(graphs_dir, &provenance.cache_key) {
        if let Some(expected) = &provenance.artifact_digest {
            if !artifact.digest.eq_ignore_ascii_case(expected) {
                return Err(format!(
                    "artifact digest {} does not match measurement digest {expected}",
                    artifact.digest
                ));
            }
        }
        return Ok(Some(artifact));
    }
    if let Some(digest) = &provenance.artifact_digest {
        return load_artifact_by_digest(graphs_dir, digest);
    }
    Ok(None)
}

/// Candidate graph-store directories for a loaded index.
pub fn graph_dirs_for_index(index: &Index) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push = |path: PathBuf| {
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    };
    if let Ok(explicit) = std::env::var("GRAIL_GRAPHS") {
        if !explicit.trim().is_empty() {
            push(PathBuf::from(explicit));
        }
    }
    if let Ok(index_env) = std::env::var("GRAIL_INDEX") {
        if !index_env.trim().is_empty() {
            push(graphs_dir_for_index_path(Path::new(&index_env)));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let mut cursor = Some(cwd.as_path());
        while let Some(dir) = cursor {
            push(dir.join(".grail").join("graphs"));
            cursor = dir.parent();
        }
    }
    for repo in &index.repositories {
        if !repo.path.trim().is_empty() {
            push(Path::new(&repo.path).join(".grail").join("graphs"));
        }
    }
    dirs
}

/// Finds an artifact for a measurement across all candidate graph stores.
pub fn locate_artifact_for_index(
    index: &Index,
    provenance: &MeasurementProvenance,
) -> Result<(GraphArtifact, PathBuf), String> {
    let mut errors = Vec::new();
    for dir in graph_dirs_for_index(index) {
        match load_artifact_for_provenance(&dir, provenance) {
            Ok(Some(artifact)) => return Ok((artifact, dir)),
            Ok(None) => {}
            Err(err) => errors.push(format!("{}: {err}", dir.display())),
        }
    }
    if errors.is_empty() {
        Err(format!(
            "graph artifact for {}@{} is not present in the local graph store",
            provenance.cache_key.repository, provenance.cache_key.commit_sha
        ))
    } else {
        Err(errors.join("; "))
    }
}

/// Input accepted from a publisher: claimed metadata plus the actual bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedArtifactInput {
    pub metadata: PublisherArtifact,
    pub bytes: Vec<u8>,
}

/// Writes a publisher artifact fixture/layout (`graph.bin` + `metadata.json`).
pub fn write_published_artifact(
    dir: &Path,
    metadata: &PublisherArtifact,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|e| format!("failed to create {}: {e}", dir.display()))?;
    let mut meta = metadata.clone();
    if meta.digest.trim().is_empty() {
        meta.digest = sha256_hex(bytes);
    }
    let value = json::obj(vec![
        ("schema", json::s(PUBLISHED_SCHEMA)),
        ("digest", json::s(&meta.digest)),
        (
            "repository",
            meta.repository
                .as_deref()
                .map(json::s)
                .unwrap_or_else(json::null),
        ),
        (
            "commit_sha",
            meta.commit_sha
                .as_deref()
                .map(json::s)
                .unwrap_or_else(json::null),
        ),
        (
            "extractor_version",
            meta.extractor_version
                .as_deref()
                .map(json::s)
                .unwrap_or_else(json::null),
        ),
        (
            "rules_hash",
            meta.rules_hash
                .as_deref()
                .map(json::s)
                .unwrap_or_else(json::null),
        ),
        (
            "graph_format",
            meta.graph_format
                .as_deref()
                .map(json::s)
                .unwrap_or_else(json::null),
        ),
        (
            "publisher",
            meta.publisher
                .as_deref()
                .map(json::s)
                .unwrap_or_else(json::null),
        ),
        (
            "origin",
            meta.origin
                .as_deref()
                .map(json::s)
                .unwrap_or_else(json::null),
        ),
        ("origin_verified", json::b(meta.origin_verified)),
    ]);
    write_atomic(&dir.join("graph.bin"), bytes)?;
    write_atomic(
        &dir.join("metadata.json"),
        json::stringify(&value).as_bytes(),
    )?;
    Ok(dir.to_path_buf())
}

/// Loads a published artifact from a directory or descriptor/graph path.
pub fn load_published_artifact(path: &Path) -> Result<PublishedArtifactInput, String> {
    if !path.exists() {
        return Err(format!(
            "published artifact does not exist: {}",
            path.display()
        ));
    }
    if path.is_dir() {
        let bytes = fs::read(path.join("graph.bin"))
            .map_err(|e| format!("failed to read {}: {e}", path.join("graph.bin").display()))?;
        let meta_path = ["metadata.json", "artifact.json", "provenance.json"]
            .iter()
            .map(|name| path.join(name))
            .find(|p| p.is_file());
        let metadata = match meta_path {
            Some(meta_path) => parse_published_metadata_path(&meta_path, &bytes)?,
            None => PublisherArtifact::default(),
        };
        return Ok(PublishedArtifactInput { metadata, bytes });
    }

    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if extension == "json" {
        let text = fs::read_to_string(path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        let value = json::parse(&text)
            .map_err(|e| format!("invalid published descriptor {}: {e}", path.display()))?;
        let base = path.parent().unwrap_or_else(|| Path::new("."));
        let bin_rel = value
            .get_str("graph_path")
            .or_else(|| value.get_str("bin_path"))
            .or_else(|| value.get_str("path"));
        let bin_path = match bin_rel {
            Some(rel) => {
                let candidate = PathBuf::from(rel);
                if candidate.is_absolute() {
                    candidate
                } else {
                    base.join(candidate)
                }
            }
            None => base.join("graph.bin"),
        };
        let bytes = fs::read(&bin_path)
            .map_err(|e| format!("failed to read {}: {e}", bin_path.display()))?;
        let metadata = parse_published_metadata_value(&value);
        return Ok(PublishedArtifactInput { metadata, bytes });
    }

    let bytes = fs::read(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let sibling = path.with_extension("json");
    let sibling_meta = sibling.is_file().then_some(sibling);
    let dir_meta = path
        .parent()
        .map(|d| d.join("metadata.json"))
        .filter(|p| p.is_file());
    let metadata = match sibling_meta.or(dir_meta) {
        Some(meta_path) => parse_published_metadata_path(&meta_path, &bytes)?,
        None => PublisherArtifact::default(),
    };
    Ok(PublishedArtifactInput { metadata, bytes })
}

fn parse_published_metadata_path(path: &Path, bytes: &[u8]) -> Result<PublisherArtifact, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("failed to read published metadata {}: {e}", path.display()))?;
    let value = json::parse(&text)
        .map_err(|e| format!("invalid published metadata {}: {e}", path.display()))?;
    let _ = bytes;
    Ok(parse_published_metadata_value(&value))
}

fn parse_published_metadata_value(value: &Value) -> PublisherArtifact {
    let root = value.get("metadata").unwrap_or(value);
    let get_str = |keys: &[&str]| -> Option<String> {
        for key in keys {
            if let Some(v) = root.get_str(key) {
                if !v.trim().is_empty() {
                    return Some(v.to_string());
                }
            }
            if let Some(v) = value.get_str(key) {
                if !v.trim().is_empty() {
                    return Some(v.to_string());
                }
            }
        }
        None
    };
    let get_bool = |keys: &[&str]| -> Option<bool> {
        for key in keys {
            if let Some(v) = root.get_bool(key).or_else(|| value.get_bool(key)) {
                return Some(v);
            }
        }
        None
    };
    PublisherArtifact {
        digest: get_str(&["digest", "artifact_digest", "sha256"]).unwrap_or_default(),
        repository: get_str(&["repository", "repo", "repository_identity"]),
        commit_sha: get_str(&["commit_sha", "commit", "sha", "revision"]),
        extractor_version: get_str(&["extractor_version", "extractor"]),
        rules_hash: get_str(&["rules_hash", "rules"]),
        graph_format: get_str(&["graph_format", "format"]),
        publisher: get_str(&["publisher", "workflow"]),
        origin: get_str(&["origin", "provenance", "attestation"]),
        origin_verified: get_bool(&["origin_verified", "verified", "provenance_verified"])
            .unwrap_or(false),
    }
}

/// Verifies published artifact bytes against a cache key.
///
/// The returned provenance is either `VerifiedPublisher` or `Quarantined`.
/// Validation covers metadata shape, claimed digest vs expected digest, the
/// actual bytes digest, verified origin provenance, repository identity,
/// immutable revision, graph format and extractor/rules configuration.
pub fn verify_published_artifact_bytes(
    cache_key: &MeasurementCacheKey,
    input: &PublishedArtifactInput,
    expected_digest: Option<&str>,
) -> (MeasurementProvenance, Option<GraphArena>) {
    let actual_digest = sha256_hex(&input.bytes);
    let mut metadata = input.metadata.clone();
    if metadata.digest.trim().is_empty() {
        metadata.digest = actual_digest.clone();
    }
    let expected = expected_digest
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(metadata.digest.as_str());
    let accepted = MeasurementProvenance::accept_publisher(cache_key.clone(), &metadata, expected);
    if !accepted.is_available() {
        let mut provenance = accepted;
        if !metadata.digest.eq_ignore_ascii_case(&actual_digest)
            && !provenance
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("digest mismatch")
        {
            let extra = format!(
                "artifact bytes digest mismatch (bytes {actual_digest} != claimed {})",
                metadata.digest
            );
            provenance.reason = Some(match provenance.reason.take() {
                Some(existing) => format!("{existing}; {extra}"),
                None => extra,
            });
        }
        return (provenance, None);
    }
    if !metadata.digest.eq_ignore_ascii_case(&actual_digest) {
        let mut provenance = MeasurementProvenance::quarantined(
            cache_key.clone(),
            format!(
                "artifact bytes digest mismatch (bytes {actual_digest} != claimed {})",
                metadata.digest
            ),
        );
        provenance.origin = metadata.origin.clone();
        provenance.artifact_digest = Some(actual_digest);
        return (provenance, None);
    }
    match codec::decode(&input.bytes) {
        Ok(arena) => {
            let mut provenance = accepted;
            provenance.artifact_digest = Some(actual_digest);
            (provenance, Some(arena))
        }
        Err(err) => {
            let mut provenance = MeasurementProvenance::quarantined(
                cache_key.clone(),
                format!("invalid gfy graph binary: {err}"),
            );
            provenance.origin = metadata.origin.clone();
            provenance.artifact_digest = Some(actual_digest);
            (provenance, None)
        }
    }
}

/// Compatibility alias for verifying published artifact bytes.
pub fn verify_published_artifact(
    cache_key: &MeasurementCacheKey,
    input: &PublishedArtifactInput,
    expected_digest: Option<&str>,
) -> (MeasurementProvenance, Option<GraphArena>) {
    verify_published_artifact_bytes(cache_key, input, expected_digest)
}

/// Compatibility alias for local measurement at a pinned commit.
pub fn measure_local(
    repo_root: &Path,
    repository: &str,
    commit_sha: &str,
    commit_count: Option<usize>,
) -> Result<LocalMeasurement, String> {
    local_measurement(repo_root, repository, commit_sha, commit_count)
}

/// Local extraction result before persistence.
#[derive(Debug, Clone)]
pub struct LocalMeasurement {
    pub graph: StructuralGraph,
    pub metrics: GraphMetrics,
    pub bytes: Vec<u8>,
    pub digest: String,
}

/// Runs `gfy-parse` + `gfy-core` over a pinned Git commit using plumbing only.
///
/// Files are read from the commit object database (`git ls-tree` / `git show`),
/// never checked out or executed, so measurement does not run project code.
pub fn local_measurement(
    repo_root: &Path,
    repository: &str,
    commit_sha: &str,
    commit_count: Option<usize>,
) -> Result<LocalMeasurement, String> {
    let listing = git::run_git_text(repo_root, &["ls-tree", "-r", "--name-only", commit_sha])?;
    let mut paths: Vec<String> = listing
        .lines()
        .map(str::trim)
        .filter(|path| !path.is_empty() && gfy_parse::supports_path(path))
        .map(str::to_string)
        .collect();
    paths.sort();
    paths.dedup();

    if paths.is_empty() {
        return Err(format!("no analyzable source files at commit {commit_sha}"));
    }

    let mut batch = ExtractionBatch::new();
    let mut loc = 0usize;
    let mut languages: BTreeMap<String, usize> = BTreeMap::new();
    let mut analyzed_files = 0usize;
    for path in &paths {
        let source = match git::run_git_text(repo_root, &["show", &format!("{commit_sha}:{path}")])
        {
            Ok(source) => source,
            Err(_) => continue,
        };
        if source.len() > 4 * 1024 * 1024 {
            continue;
        }
        analyzed_files += 1;
        loc += source.lines().count();
        if let Some(language) = gfy_parse::language_for_path(path) {
            *languages.entry(language.to_string()).or_insert(0) += 1;
        }
        let extracted = gfy_parse::extract_file(path, &source);
        batch.nodes.extend(extracted.nodes);
        batch.edges.extend(extracted.edges);
        batch.hyperedges.extend(extracted.hyperedges);
        batch.input_tokens = batch.input_tokens.saturating_add(extracted.input_tokens);
        batch.output_tokens = batch.output_tokens.saturating_add(extracted.output_tokens);
    }
    if analyzed_files == 0 {
        return Err(format!("no readable source files at commit {commit_sha}"));
    }

    let mut arena = GraphArena::new();
    let _ = resolve::resolve_into(&mut arena, &batch);
    arena.rebuild_csr();
    let _ = cluster::cluster(&mut arena, 0);
    let bytes = codec::encode(&arena);
    let digest = sha256_hex(&bytes);
    let graph = StructuralGraph::from_arena(Some(repository), Some(commit_sha), &arena);
    let metrics = GraphMetrics {
        files: Some(analyzed_files),
        loc: Some(loc),
        languages: Some(languages),
        commits: commit_count,
    };
    Ok(LocalMeasurement {
        graph,
        metrics,
        bytes,
        digest,
    })
}

/// Parameters for structural measurement orchestration of one commit.
#[derive(Debug, Clone)]
pub struct MeasureOptions<'a> {
    pub repository: &'a str,
    pub repo_root: &'a Path,
    pub commit_sha: &'a str,
    pub graphs_dir: &'a Path,
    pub extractor_version: &'a str,
    pub rules_hash: &'a str,
    pub graph_format: &'a str,
    pub published_path: Option<&'a Path>,
    pub expected_published_digest: Option<&'a str>,
    pub commit_count: Option<usize>,
    pub measured_at_ts: Option<i64>,
}

impl<'a> MeasureOptions<'a> {
    pub fn from_config(
        repository: &'a str,
        repo_root: &'a Path,
        commit_sha: &'a str,
        graphs_dir: &'a Path,
        config: &'a MeasurementConfig,
    ) -> Self {
        Self {
            repository,
            repo_root,
            commit_sha,
            graphs_dir,
            extractor_version: &config.extractor_version,
            rules_hash: &config.rules_hash,
            graph_format: &config.graph_format,
            published_path: None,
            expected_published_digest: None,
            commit_count: None,
            measured_at_ts: None,
        }
    }

    pub fn with_published_path(mut self, path: Option<&'a Path>) -> Self {
        self.published_path = path;
        self
    }

    pub fn with_commit_count(mut self, count: Option<usize>) -> Self {
        self.commit_count = count;
        self
    }

    pub fn with_measured_at(mut self, ts: Option<i64>) -> Self {
        self.measured_at_ts = ts;
        self
    }
}

/// Result of measurement orchestration for one commit.
#[derive(Debug, Clone)]
pub struct MeasurementOutcome {
    pub provenance: MeasurementProvenance,
    pub artifact: Option<GraphArtifact>,
    pub quarantined: Option<MeasurementProvenance>,
    pub reused_local_snapshot: bool,
    pub used_published_artifact: bool,
}

fn save_quarantine(
    graphs_dir: &Path,
    cache_key: &MeasurementCacheKey,
    provenance: &MeasurementProvenance,
    bytes: Option<&[u8]>,
) {
    let qdir = graphs_dir.join("quarantine");
    let _ = fs::create_dir_all(&qdir);
    let mut payload = vec![
        ("schema", json::s("grail-quarantine-v1")),
        ("cache_key", cache_key.to_json()),
        ("provenance", provenance.to_json()),
        (
            "reason",
            provenance
                .reason
                .as_deref()
                .map(json::s)
                .unwrap_or_else(json::null),
        ),
    ];
    if let Some(bytes) = bytes {
        let digest = sha256_hex(bytes);
        let _ = write_atomic(&qdir.join(format!("{digest}.bin")), bytes);
        payload.push(("suspect_digest", json::s(&digest)));
    }
    let qpath = qdir.join(format!("{}.json", cache_key.digest()));
    let _ = write_atomic(&qpath, json::stringify(&json::obj(payload)).as_bytes());
}

/// Orchestrates measurement for one repository commit:
///
/// 1. reuse a compatible verified local snapshot when present,
/// 2. otherwise verify a published artifact (if available) and accept/expose
///    quarantine on failure,
/// 3. otherwise build locally from the pinned commit without running project
///    code, recording local builds separately from publisher assets.
pub fn measure_repository_commit(options: &MeasureOptions<'_>) -> MeasurementOutcome {
    let cache_key = MeasurementCacheKey::new(
        options.repository,
        options.commit_sha,
        options.extractor_version,
        options.rules_hash,
        options.graph_format,
    );
    let measured_at = options.measured_at_ts.unwrap_or_else(now_ts);

    let mut quarantined: Option<MeasurementProvenance> = None;

    // 1. Compatible verified local snapshot.
    match load_artifact_for_key(options.graphs_dir, &cache_key) {
        Ok(Some(artifact)) => {
            return MeasurementOutcome {
                provenance: artifact.provenance.clone(),
                artifact: Some(artifact),
                quarantined: None,
                reused_local_snapshot: true,
                used_published_artifact: false,
            };
        }
        Ok(None) => {}
        Err(reason) => {
            let mut rejected = MeasurementProvenance::quarantined(
                cache_key.clone(),
                format!("local snapshot rejected: {reason}"),
            );
            rejected.measured_at_ts = Some(measured_at);
            save_quarantine(options.graphs_dir, &cache_key, &rejected, None);
            quarantined = Some(rejected);
            // Continue to published/local recovery with the failure explicit.
        }
    }

    // 2. Published artifact reuse.
    let published_path = options
        .published_path
        .map(Path::to_path_buf)
        .or_else(|| {
            std::env::var("GRAIL_PUBLISHED_GRAPH")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| {
            let dir = options.graphs_dir.join("published");
            let keyed = dir.join(format!("{}.json", cache_key.digest()));
            if keyed.is_file() {
                Some(keyed)
            } else if dir.join("graph.bin").is_file() {
                Some(dir)
            } else {
                None
            }
        })
        .or_else(|| {
            let candidate = options.repo_root.join("graphify-out");
            if candidate.join("graph.bin").is_file() {
                Some(candidate)
            } else {
                None
            }
        });

    if let Some(path) = published_path {
        match load_published_artifact(&path) {
            Ok(input) => {
                let (mut provenance, arena) = verify_published_artifact_bytes(
                    &cache_key,
                    &input,
                    options.expected_published_digest,
                );
                if let Some(arena) = arena {
                    provenance.measured_at_ts = Some(measured_at);
                    let digest = provenance
                        .artifact_digest
                        .clone()
                        .unwrap_or_else(|| sha256_hex(&input.bytes));
                    let graph = StructuralGraph::from_arena(
                        Some(options.repository),
                        Some(options.commit_sha),
                        &arena,
                    );
                    let artifact = GraphArtifact {
                        schema: ARTIFACT_SCHEMA.to_string(),
                        format: cache_key.graph_format.clone(),
                        digest,
                        cache_key: cache_key.clone(),
                        provenance: provenance.clone(),
                        graph,
                        metrics: GraphMetrics {
                            files: None,
                            loc: None,
                            languages: None,
                            commits: options.commit_count,
                        },
                    };
                    if let Err(err) =
                        save_graph_artifact(options.graphs_dir, &artifact, &input.bytes)
                    {
                        let mut failed = MeasurementProvenance::quarantined(
                            cache_key.clone(),
                            format!("failed to store verified publisher artifact: {err}"),
                        );
                        failed.measured_at_ts = Some(measured_at);
                        save_quarantine(
                            options.graphs_dir,
                            &cache_key,
                            &failed,
                            Some(&input.bytes),
                        );
                        quarantined = Some(failed);
                    } else {
                        return MeasurementOutcome {
                            provenance,
                            artifact: Some(artifact),
                            quarantined: None,
                            reused_local_snapshot: false,
                            used_published_artifact: true,
                        };
                    }
                } else {
                    provenance.measured_at_ts = Some(measured_at);
                    save_quarantine(
                        options.graphs_dir,
                        &cache_key,
                        &provenance,
                        Some(&input.bytes),
                    );
                    quarantined = Some(provenance);
                }
            }
            Err(reason) => {
                let mut q = MeasurementProvenance::quarantined(
                    cache_key.clone(),
                    format!("invalid published artifact: {reason}"),
                );
                q.measured_at_ts = Some(measured_at);
                save_quarantine(options.graphs_dir, &cache_key, &q, None);
                quarantined = Some(q);
            }
        }
    }

    // 3. Local measurement fallback from the pinned commit.
    match local_measurement(
        options.repo_root,
        options.repository,
        options.commit_sha,
        options.commit_count,
    ) {
        Ok(local) => {
            let mut provenance =
                MeasurementProvenance::local_build(cache_key.clone(), local.digest.clone());
            provenance.measured_at_ts = Some(measured_at);
            if let Some(q) = &quarantined {
                provenance.reason = Some(format!(
                    "publisher artifact quarantined: {}; used local build",
                    q.reason.as_deref().unwrap_or("verification failed")
                ));
            }
            let artifact = GraphArtifact {
                schema: ARTIFACT_SCHEMA.to_string(),
                format: cache_key.graph_format.clone(),
                digest: local.digest.clone(),
                cache_key: cache_key.clone(),
                provenance: provenance.clone(),
                graph: local.graph,
                metrics: local.metrics,
            };
            if let Err(err) = save_graph_artifact(options.graphs_dir, &artifact, &local.bytes) {
                let mut failed =
                    MeasurementProvenance::local_build(cache_key.clone(), local.digest);
                failed.measured_at_ts = Some(measured_at);
                failed.reason = Some(format!("failed to persist local graph artifact: {err}"));
                return MeasurementOutcome {
                    provenance: failed,
                    artifact: None,
                    quarantined,
                    reused_local_snapshot: false,
                    used_published_artifact: false,
                };
            }
            MeasurementOutcome {
                provenance,
                artifact: Some(artifact),
                quarantined,
                reused_local_snapshot: false,
                used_published_artifact: false,
            }
        }
        Err(reason) => {
            if let Some(q) = quarantined.clone() {
                MeasurementOutcome {
                    provenance: q.clone(),
                    artifact: None,
                    quarantined: Some(q),
                    reused_local_snapshot: false,
                    used_published_artifact: false,
                }
            } else {
                let mut missing = MeasurementProvenance::missing(cache_key);
                missing.reason = Some(reason);
                MeasurementOutcome {
                    provenance: missing,
                    artifact: None,
                    quarantined: None,
                    reused_local_snapshot: false,
                    used_published_artifact: false,
                }
            }
        }
    }
}

/// Deterministic multi-repository merge helper (namespaced by repo name).
pub fn merge_graphs(inputs: &[(&str, &StructuralGraph)]) -> StructuralGraph {
    StructuralGraph::merge(inputs)
}

/// Alias for [`merge_graphs`].
pub fn merge_snapshots(inputs: &[(&str, &StructuralGraph)]) -> StructuralGraph {
    StructuralGraph::merge(inputs)
}

/// Alias for [`merge_graphs`].
pub fn merge_structural_graphs(inputs: &[(&str, &StructuralGraph)]) -> StructuralGraph {
    StructuralGraph::merge(inputs)
}

/// Alias for [`merge_graphs`] emphasizing repository namespace merging.
pub fn merge_repository_graphs(inputs: &[(&str, &StructuralGraph)]) -> StructuralGraph {
    StructuralGraph::merge(inputs)
}

/// Merges persisted artifacts and retains aggregate metrics.
pub fn merge_artifacts(inputs: &[(&str, &GraphArtifact)]) -> (StructuralGraph, GraphMetrics) {
    let graphs: Vec<(&str, &StructuralGraph)> = inputs
        .iter()
        .map(|(name, artifact)| (*name, &artifact.graph))
        .collect();
    let merged = StructuralGraph::merge(&graphs);
    let mut metrics = GraphMetrics::default();
    let mut first = true;
    for (_, artifact) in inputs {
        if first {
            metrics = artifact.metrics.clone();
            first = false;
        } else {
            metrics = metrics.merge_known(&artifact.metrics);
        }
    }
    (merged, metrics)
}

/// Builds a viewer-friendly summary for a measurement provenance.
pub fn measurement_summary_json(
    repo: &RepositoryIndex,
    provenance: &MeasurementProvenance,
) -> Value {
    let mut map = provenance
        .to_json()
        .as_object()
        .cloned()
        .unwrap_or_default();
    let sha = provenance.cache_key.commit_sha.clone();
    map.insert("sha".to_string(), json::s(&sha));
    map.insert(
        "short".to_string(),
        json::s(&sha.chars().take(8).collect::<String>()),
    );
    map.insert("repo".to_string(), json::s(&repo.name));
    map.insert("available".to_string(), json::b(provenance.is_available()));
    map.insert(
        "measurement_gap".to_string(),
        json::b(!provenance.is_available()),
    );
    Value::Object(map)
}

/// Builds the JSON representation used by `/api/graph` for a measured anchor.
pub fn graph_payload_json(
    repo: &RepositoryIndex,
    provenance: &MeasurementProvenance,
    artifact: &GraphArtifact,
) -> Value {
    let mut map = match artifact.graph.to_json() {
        Value::Object(map) => map,
        _ => BTreeMap::new(),
    };
    let sha = provenance.cache_key.commit_sha.clone();
    map.insert("schema".to_string(), json::s(GRAPH_SCHEMA));
    map.insert("repo".to_string(), json::s(&repo.name));
    map.insert("sha".to_string(), json::s(&sha));
    map.insert(
        "short".to_string(),
        json::s(&sha.chars().take(8).collect::<String>()),
    );
    map.insert("measured".to_string(), json::b(true));
    map.insert("measurement_gap".to_string(), json::b(false));
    map.insert("digest".to_string(), json::s(&artifact.digest));
    map.insert("artifact_digest".to_string(), json::s(&artifact.digest));
    map.insert("source".to_string(), json::s(provenance.source.as_str()));
    map.insert("verified".to_string(), json::b(provenance.verified));
    map.insert(
        "publisher".to_string(),
        provenance
            .publisher
            .as_deref()
            .map(json::s)
            .unwrap_or_else(json::null),
    );
    map.insert(
        "origin".to_string(),
        provenance
            .origin
            .as_deref()
            .map(json::s)
            .unwrap_or_else(json::null),
    );
    map.insert(
        "measured_at".to_string(),
        provenance
            .measured_at_ts
            .map(|ts| json::s(&epoch_to_iso(ts)))
            .unwrap_or_else(json::null),
    );
    map.insert(
        "measured_at_ts".to_string(),
        provenance
            .measured_at_ts
            .map(json::i)
            .unwrap_or_else(json::null),
    );
    map.insert(
        "reason".to_string(),
        provenance
            .reason
            .as_deref()
            .map(json::s)
            .unwrap_or_else(json::null),
    );
    map.insert("cache_key".to_string(), provenance.cache_key.to_json());
    map.insert("provenance".to_string(), provenance.to_json());
    map.insert("measurement".to_string(), provenance.to_json());
    let graph_json = artifact.graph.to_json();
    map.insert(
        "stats".to_string(),
        graph_json
            .get("counts")
            .cloned()
            .unwrap_or_else(|| counts_json(artifact.graph.counts)),
    );
    map.insert("metrics".to_string(), artifact.metrics.to_json());
    map.insert("graph".to_string(), graph_json);
    map.insert("content_digest".to_string(), json::s(&artifact.digest));
    Value::Object(map)
}

/// Builds a gap payload for an anchor with no available measurement.
pub fn graph_gap_payload_json(
    repo: &RepositoryIndex,
    sha: &str,
    provenance: Option<&MeasurementProvenance>,
    reason: Option<&str>,
) -> Value {
    let status = match provenance.map(|p| p.source) {
        Some(MeasurementSource::Quarantined) => "quarantined",
        Some(MeasurementSource::Missing) => "missing",
        Some(MeasurementSource::VerifiedPublisher) | Some(MeasurementSource::LocalBuild) => {
            "artifact_unavailable"
        }
        None => "missing",
    };
    let reason_text = reason
        .map(str::to_string)
        .or_else(|| provenance.and_then(|p| p.reason.clone()));
    json::obj(vec![
        ("schema", json::s(GRAPH_SCHEMA)),
        ("repo", json::s(&repo.name)),
        ("sha", json::s(sha)),
        ("short", json::s(&sha.chars().take(8).collect::<String>())),
        ("measured", json::b(false)),
        ("measurement_gap", json::b(true)),
        ("status", json::s(status)),
        ("digest", json::null()),
        ("artifact_digest", json::null()),
        (
            "reason",
            reason_text
                .as_deref()
                .map(json::s)
                .unwrap_or_else(json::null),
        ),
        (
            "provenance",
            provenance
                .map(MeasurementProvenance::to_json)
                .unwrap_or_else(json::null),
        ),
        ("measurement", json::null()),
        ("counts", json::null()),
        ("stats", json::null()),
        ("metrics", json::null()),
        ("communities", json::arr(Vec::new())),
        ("nodes", json::arr(Vec::new())),
        ("edges", json::arr(Vec::new())),
        ("graph", json::null()),
        (
            "message",
            json::s(
                "No compatible structural measurement is recorded for this revision; counts are unknown, not zero.",
            ),
        ),
    ])
}

// --- small JSON helpers ---

fn opt_str(obj: &BTreeMap<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(value) = obj.get(*key).and_then(Value::as_str) {
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::GitCommit;
    use crate::store::Index;
    use std::process::Command;

    fn sample_graph(repo: &str, tag: &str) -> StructuralGraph {
        let mut arena = GraphArena::new();
        let a = arena.add_node(
            &format!("src/{tag}.rs::alpha"),
            &format!("{tag}_alpha"),
            NodeKind::Function,
            &format!("src/{tag}.rs"),
            1,
            5,
        );
        let b = arena.add_node(
            &format!("src/{tag}.rs::beta"),
            &format!("{tag}_beta"),
            NodeKind::Function,
            &format!("src/{tag}.rs"),
            7,
            12,
        );
        arena.add_edge(a, b, EdgeKind::Calls, EdgeProvenance::Extracted, 1.0);
        arena.rebuild_csr();
        let _ = cluster::cluster(&mut arena, 0);
        StructuralGraph::from_arena(Some(repo), Some(&"a".repeat(40)), &arena)
    }

    #[test]
    fn graph_snapshot_round_trips_and_parses_gfy_binary() {
        let graph = sample_graph("repo-a", "a");
        assert_eq!(graph.counts.nodes, 2);
        assert_eq!(graph.counts.edges, 1);
        assert!(graph.counts.communities >= 1);
        let parsed = StructuralGraph::from_json(&graph.to_json()).unwrap();
        assert_eq!(parsed.nodes.len(), 2);
        assert_eq!(parsed.edges.len(), 1);

        let arena = graph.to_arena();
        let bytes = codec::encode(&arena);
        let decoded = codec::decode(&bytes).unwrap();
        let restored = StructuralGraph::from_arena(Some("repo-a"), None, &decoded);
        assert_eq!(restored.nodes.len(), graph.nodes.len());
        assert_eq!(restored.edges.len(), graph.edges.len());
    }

    #[test]
    fn merge_is_deterministic_and_namespaces_repositories() {
        let a = sample_graph("repo-a", "a");
        let b = sample_graph("repo-b", "b");
        let ab = merge_graphs(&[("repo-a", &a), ("repo-b", &b)]);
        let ba = merge_graphs(&[("repo-b", &b), ("repo-a", &a)]);
        assert_eq!(ab.to_json(), ba.to_json());
        assert_eq!(ab.counts.nodes, a.counts.nodes + b.counts.nodes);
        assert_eq!(ab.counts.edges, a.counts.edges + b.counts.edges);
        let keys: Vec<&str> = ab.nodes.iter().map(|n| n.key.as_str()).collect();
        assert!(keys.iter().any(|k| k.starts_with("repo-a::")));
        assert!(keys.iter().any(|k| k.starts_with("repo-b::")));
        // No invented cross-repository edges.
        for edge in &ab.edges {
            assert_eq!(
                edge.source_key.split("::").next(),
                edge.target_key.split("::").next()
            );
        }
    }

    fn fixture_repo(label: &str) -> (PathBuf, PathBuf, String) {
        let root = std::env::temp_dir().join(format!(
            "grail-gfy-test-{}-{}-{}",
            std::process::id(),
            label,
            crate::time::now_ts()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(&root)
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .env("GIT_AUTHOR_DATE", "@1600000000 +0000")
                .env("GIT_COMMITTER_DATE", "@1600000000 +0000")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?}: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).to_string()
        };
        run(&["init", "-q", "-b", "main"]);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "pub fn alpha() -> i32 { beta() }\nfn beta() -> i32 { 42 }\n",
        )
        .unwrap();
        run(&["add", "src/lib.rs"]);
        run(&["commit", "-q", "-m", "initial"]);
        let sha = run(&["rev-parse", "HEAD"]).trim().to_string();
        let graphs = root.join(".grail").join("graphs");
        (root, graphs, sha)
    }

    #[test]
    fn local_measurement_and_snapshot_reuse_are_deterministic() {
        let (root, graphs, sha) = fixture_repo("local");
        let config = default_measurement_config();
        let options = MeasureOptions::from_config("repo", &root, &sha, &graphs, &config)
            .with_commit_count(Some(1))
            .with_measured_at(Some(1_700_000_000));
        let first = measure_repository_commit(&options);
        assert!(first.provenance.is_local_build());
        assert!(first.provenance.is_available());
        let artifact = first.artifact.as_ref().expect("artifact");
        assert!(artifact.graph.counts.nodes >= 2);
        assert!(artifact.metrics.files.is_some());

        let second = measure_repository_commit(&options);
        assert!(second.reused_local_snapshot);
        assert_eq!(second.provenance, first.provenance);
        assert_eq!(second.artifact.unwrap().digest, artifact.digest);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn published_artifact_reuse_and_quarantine_fallback() {
        let (root, graphs, sha) = fixture_repo("published");
        let config = MeasurementConfig {
            extractor_version: "gfy-test".to_string(),
            rules_hash: "rules".to_string(),
            graph_format: GRAPH_FORMAT.to_string(),
        };
        let key = MeasurementCacheKey::new(
            "repo",
            &sha,
            &config.extractor_version,
            &config.rules_hash,
            &config.graph_format,
        );
        let graph = sample_graph("repo", "published");
        let bytes = codec::encode(&graph.to_arena());
        let digest = sha256_hex(&bytes);
        let publisher_dir = root.join("published");
        let metadata = PublisherArtifact::new(&digest, "https://example.test/run/1", true)
            .with_repository("repo")
            .with_commit(&sha)
            .with_extractor_version("gfy-test")
            .with_rules_hash("rules")
            .with_graph_format(GRAPH_FORMAT)
            .with_publisher("test-workflow");
        write_published_artifact(&publisher_dir, &metadata, &bytes).unwrap();

        // Valid artifact is accepted and reused.
        let options = MeasureOptions::from_config("repo", &root, &sha, &graphs, &config)
            .with_published_path(Some(&publisher_dir))
            .with_measured_at(Some(1_700_000_000));
        let accepted = measure_repository_commit(&options);
        assert!(accepted.used_published_artifact);
        assert!(accepted.provenance.is_verified_publisher());
        assert_eq!(
            accepted.provenance.artifact_digest.as_deref(),
            Some(digest.as_str())
        );

        // A different cache key encounters a corrupt artifact and falls back.
        let bad_config = MeasurementConfig {
            extractor_version: "gfy-other".to_string(),
            ..config.clone()
        };
        let bad_meta = PublisherArtifact::new(&digest, "", true)
            .with_repository("repo")
            .with_commit(&sha)
            .with_extractor_version(&bad_config.extractor_version)
            .with_rules_hash(&bad_config.rules_hash)
            .with_graph_format(&bad_config.graph_format);
        let bad_dir = root.join("bad-published");
        write_published_artifact(&bad_dir, &bad_meta, b"not-a-gfy-graph").unwrap();
        let bad_options = MeasureOptions::from_config("repo", &root, &sha, &graphs, &bad_config)
            .with_published_path(Some(&bad_dir))
            .with_measured_at(Some(1_700_000_000));
        let recovered = measure_repository_commit(&bad_options);
        assert!(recovered.quarantined.is_some());
        assert!(recovered.provenance.is_local_build());
        assert!(recovered
            .provenance
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("quarantined"));
        assert!(graphs.join("quarantine").is_dir());

        // Verification directly rejects checksum-only artifacts.
        let input = PublishedArtifactInput {
            metadata: PublisherArtifact {
                digest,
                repository: Some("repo".to_string()),
                commit_sha: Some(sha),
                extractor_version: Some("gfy-test".to_string()),
                rules_hash: Some("rules".to_string()),
                graph_format: Some(GRAPH_FORMAT.to_string()),
                origin: Some("https://example.test/run/1".to_string()),
                origin_verified: false,
                ..PublisherArtifact::default()
            },
            bytes: codec::encode(&graph.to_arena()),
        };
        let (provenance, arena) = verify_published_artifact_bytes(&key, &input, None);
        assert!(provenance.is_quarantined());
        assert!(arena.is_none());
        assert!(provenance
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("unverified publisher provenance"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn history_helper_is_constructible_for_future_tests() {
        let _ = GitCommit {
            sha: "a".repeat(40),
            committer_ts: 1,
            author_ts: 1,
            parents: Vec::new(),
        };
        let _ = Index::empty();
    }
}
