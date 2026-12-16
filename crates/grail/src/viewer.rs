//! Embedded loopback HTTP viewer for `grail demo`.
//!
//! The viewer ships its HTML, CSS and JavaScript inside the crate and serves
//! them from a `std::net::TcpListener` bound to loopback. It has no external
//! CDN, Node.js or build-time frontend dependencies.
//!
//! HTTP surface:
//! - `GET /` — the single-page viewer UI
//! - `GET /styles.css`, `GET /app.js` — embedded static assets
//! - `GET /api/index` — repository metadata and measurement coverage
//! - `GET /api/timeline?resolution=...` — anchors and bursts
//! - `GET /api/state?as_of=...&resolution=...&mode=...` — settled/exact state
//! - `GET /api/graph?...` — structural graph and measurement provenance
//! - `GET /api/compare?base=...&target=...` — two compatible measurements
//!
//! All API endpoints accept an optional `repo=NAME` query parameter when the
//! index contains more than one repository.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use grail_core::{QueryMode, Resolution};

use crate::json::{self, Value};
use crate::store::{self, Index, MeasurementProvenance, RepositoryIndex};
use crate::time::{epoch_to_iso, parse_time};

const INDEX_HTML: &str = include_str!("../web/index.html");
const STYLES_CSS: &str = include_str!("../web/styles.css");
const APP_JS: &str = include_str!("../web/app.js");

const MAX_REQUEST_BYTES: usize = 64 * 1024;

/// A prepared HTTP response.
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
    pub extra_headers: Vec<(&'static str, &'static str)>,
}

impl HttpResponse {
    fn new(status: u16, content_type: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            content_type,
            body: body.into(),
            extra_headers: Vec::new(),
        }
    }

    fn json(status: u16, value: &Value) -> Self {
        Self::new(
            status,
            "application/json; charset=utf-8",
            json::stringify_compact(value),
        )
    }

    fn error(status: u16, message: impl Into<String>) -> Self {
        let message = message.into();
        Self::json(
            status,
            &json::obj(vec![
                ("error", json::s(&message)),
                ("status", json::i(status as i64)),
            ]),
        )
    }

    fn reason(&self) -> &'static str {
        match self.status {
            200 => "OK",
            204 => "No Content",
            400 => "Bad Request",
            404 => "Not Found",
            405 => "Method Not Allowed",
            500 => "Internal Server Error",
            _ => "Unknown",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
}

impl ApiError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: 400,
            message: message.into(),
        }
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: 404,
            message: message.into(),
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            status: 500,
            message: message.into(),
        }
    }

    fn into_response(self) -> HttpResponse {
        HttpResponse::error(self.status, self.message)
    }
}

/// Loopback HTTP server serving one loaded GRAIL index.
pub struct ViewerServer {
    listener: TcpListener,
    index: Arc<Index>,
}

impl ViewerServer {
    /// Binds an ephemeral loopback port (`127.0.0.1:0`).
    pub fn bind(index: Index) -> Result<Self, String> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .map_err(|e| format!("failed to bind loopback viewer listener: {e}"))?;
        Ok(Self {
            listener,
            index: Arc::new(index),
        })
    }

    /// Binds a specific loopback address. Intended for tests and embedding.
    pub fn bind_addr(index: Index, addr: SocketAddr) -> Result<Self, String> {
        let listener = TcpListener::bind(addr)
            .map_err(|e| format!("failed to bind loopback viewer listener {addr}: {e}"))?;
        Ok(Self {
            listener,
            index: Arc::new(index),
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, String> {
        self.listener
            .local_addr()
            .map_err(|e| format!("failed to read viewer listener address: {e}"))
    }

    pub fn url(&self) -> Result<String, String> {
        let addr = self.local_addr()?;
        Ok(format!("http://{addr}/"))
    }

    /// Serves requests forever (until the process is stopped).
    pub fn run(self) -> Result<(), String> {
        for incoming in self.listener.incoming() {
            match incoming {
                Ok(stream) => {
                    if let Err(err) = handle_connection(&self.index, stream) {
                        eprintln!("warning: viewer request failed: {err}");
                    }
                }
                Err(err) => {
                    eprintln!("warning: viewer accept failed: {err}");
                }
            }
        }
        Ok(())
    }

    /// Serves a single already-accepted connection. Useful for tests.
    pub fn serve_stream(&self, stream: TcpStream) -> Result<(), String> {
        handle_connection(&self.index, stream)
    }
}

/// Runs the viewer loop after loading an index, optionally opening a browser.
pub fn serve_index(index: Index, open_browser: bool) -> Result<(), String> {
    let server = ViewerServer::bind(index)?;
    let url = server.url()?;
    let names = server
        .index
        .repositories
        .iter()
        .map(|r| r.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let label = if names.is_empty() {
        "index".to_string()
    } else {
        names
    };
    println!("grail demo: serving {label} at {url}");
    println!("grail demo: press Ctrl+C to stop");
    let _ = std::io::stdout().flush();

    if open_browser {
        if let Err(err) = open_in_browser(&url) {
            eprintln!("warning: could not open browser automatically: {err}");
            eprintln!("open {url} manually");
        }
    }
    server.run()
}

/// Opens a loopback URL with the platform's default browser, best effort.
pub fn open_in_browser(url: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut c = Command::new("open");
        c.arg(url);
        c
    };
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut c = Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };

    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to launch browser: {e}"))
}

fn handle_connection(index: &Index, mut stream: TcpStream) -> Result<(), String> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    while buffer.len() < MAX_REQUEST_BYTES {
        if buffer.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }

    let request_text = String::from_utf8_lossy(&buffer);
    let request_line = request_text.lines().next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");

    let response = if method.is_empty() {
        HttpResponse::error(400, "malformed HTTP request")
    } else {
        handle_request(index, method, target)
    };

    let head_only = method.eq_ignore_ascii_case("HEAD");
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n",
        response.status,
        response.reason(),
        response.content_type,
        response.body.len()
    );
    for (key, value) in &response.extra_headers {
        head.push_str(key);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");

    stream
        .write_all(head.as_bytes())
        .map_err(|e| format!("failed to write response headers: {e}"))?;
    if !head_only {
        stream
            .write_all(&response.body)
            .map_err(|e| format!("failed to write response body: {e}"))?;
    }
    stream
        .flush()
        .map_err(|e| format!("failed to flush response: {e}"))?;
    Ok(())
}

/// Handles one HTTP request independent of the socket layer.
pub fn handle_request(index: &Index, method: &str, target: &str) -> HttpResponse {
    let upper = method.to_ascii_uppercase();
    if upper != "GET" && upper != "HEAD" {
        let mut response = HttpResponse::error(405, format!("method {method} not allowed"));
        response.extra_headers.push(("Allow", "GET, HEAD"));
        return response;
    }

    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, query),
        None => (target, ""),
    };

    match path {
        "/" | "/index.html" => {
            HttpResponse::new(200, "text/html; charset=utf-8", INDEX_HTML.as_bytes())
        }
        "/styles.css" => HttpResponse::new(200, "text/css; charset=utf-8", STYLES_CSS.as_bytes()),
        "/app.js" => HttpResponse::new(
            200,
            "application/javascript; charset=utf-8",
            APP_JS.as_bytes(),
        ),
        "/favicon.ico" => HttpResponse::new(204, "image/x-icon", Vec::new()),
        "/api/index" => respond(query, |params| index_payload(index, params)),
        "/api/timeline" => respond(query, |params| timeline_payload(index, params)),
        "/api/state" => respond(query, |params| state_payload(index, params)),
        "/api/graph" => respond(query, |params| graph_payload(index, params)),
        "/api/compare" => respond(query, |params| compare_payload(index, params)),
        other if other.starts_with("/api/") => {
            HttpResponse::error(404, format!("unknown API endpoint: {other}"))
        }
        other => HttpResponse::error(404, format!("not found: {other}")),
    }
}

fn respond<F>(query: &str, f: F) -> HttpResponse
where
    F: FnOnce(&BTreeMap<String, String>) -> Result<Value, ApiError>,
{
    let params = match parse_query(query) {
        Ok(params) => params,
        Err(err) => return HttpResponse::error(400, err),
    };
    match f(&params) {
        Ok(value) => HttpResponse::json(200, &value),
        Err(err) => err.into_response(),
    }
}

fn parse_query(query: &str) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_key, raw_value) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        let key = percent_decode(raw_key)?;
        let value = percent_decode(raw_value)?;
        out.insert(key, value);
    }
    Ok(out)
}

fn percent_decode(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= bytes.len() {
                    return Err("invalid percent-encoding in query string".to_string());
                }
                let hi = hex_value(bytes[i + 1])
                    .ok_or_else(|| "invalid percent-encoding in query string".to_string())?;
                let lo = hex_value(bytes[i + 2])
                    .ok_or_else(|| "invalid percent-encoding in query string".to_string())?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| "query string is not valid UTF-8".to_string())
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn select_repo<'a>(
    index: &'a Index,
    params: &BTreeMap<String, String>,
) -> Result<&'a RepositoryIndex, ApiError> {
    if let Some(query) = params
        .get("repo")
        .map(String::as_str)
        .filter(|q| !q.is_empty())
    {
        return index.select_repo(Some(query)).map_err(ApiError::not_found);
    }
    index
        .repositories
        .first()
        .ok_or_else(|| ApiError::not_found("index contains no repositories"))
}

fn opt_i64_value(value: Option<i64>) -> Value {
    match value {
        Some(v) => json::i(v),
        None => json::null(),
    }
}

fn opt_iso_value(value: Option<i64>) -> Value {
    match value {
        Some(v) => json::s(&epoch_to_iso(v)),
        None => json::null(),
    }
}

fn sha_for_revision(repo: &RepositoryIndex, id: grail_core::RevisionId) -> String {
    repo.revision_by_id(id)
        .map(|r| r.sha.clone())
        .unwrap_or_default()
}

fn revisions_json(repo: &RepositoryIndex) -> Value {
    json::arr(
        repo.revisions
            .iter()
            .map(|r| {
                json::obj(vec![
                    ("id", json::i(r.id as i64)),
                    ("revision_id", json::i(r.id as i64)),
                    ("sha", json::s(&r.sha)),
                    ("short", json::s(&store::short_sha(&r.sha))),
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
            .collect(),
    )
}

/// Measurement coverage derived from recorded measurement provenance.
///
/// Missing data is unknown, never zero: anchors without a compatible available
/// measurement are reported as unmeasured gaps.
fn coverage_json(repo: &RepositoryIndex) -> Value {
    let mut by_resolution = BTreeMap::new();
    let mut total_anchors = 0usize;
    let mut total_bursts = 0usize;
    let mut total_measured_anchors = 0usize;

    for resolution in Resolution::ALL {
        let (anchor_shas, bursts, anchors) = match repo.resolution_index(resolution) {
            Some(persisted) => (
                persisted
                    .anchors
                    .iter()
                    .map(|a| a.sha.clone())
                    .collect::<Vec<_>>(),
                persisted.bursts.len(),
                persisted.anchors.len(),
            ),
            None => {
                let core = repo.core_index(resolution);
                (
                    core.anchors()
                        .iter()
                        .map(|a| sha_for_revision(repo, a.revision))
                        .collect::<Vec<_>>(),
                    core.bursts().len(),
                    core.anchors().len(),
                )
            }
        };
        let measured_anchors = anchor_shas
            .iter()
            .filter(|sha| repo.available_measurement_for_commit(sha).is_some())
            .count();
        total_anchors += anchors;
        total_bursts += bursts;
        total_measured_anchors += measured_anchors;
        let ratio = if anchors == 0 {
            0.0
        } else {
            measured_anchors as f64 / anchors as f64
        };
        by_resolution.insert(
            resolution.as_str().to_string(),
            json::obj(vec![
                ("resolution", json::s(resolution.as_str())),
                ("seconds", json::i(resolution.seconds())),
                ("bursts", json::i(bursts as i64)),
                ("anchors", json::i(anchors as i64)),
                ("total_anchors", json::i(anchors as i64)),
                ("measured_anchors", json::i(measured_anchors as i64)),
                (
                    "unmeasured_anchors",
                    json::i((anchors - measured_anchors) as i64),
                ),
                ("coverage", Value::F64(ratio)),
                ("coverage_ratio", Value::F64(ratio)),
                (
                    "complete",
                    json::b(anchors == 0 || measured_anchors == anchors),
                ),
            ]),
        );
    }

    let total_revisions = repo.revisions.len();
    let measured_revisions = repo
        .revisions
        .iter()
        .filter(|r| repo.available_measurement_for_commit(&r.sha).is_some())
        .count();
    let measured = measured_revisions > 0;
    let coverage_ratio = if total_revisions == 0 {
        0.0
    } else {
        measured_revisions as f64 / total_revisions as f64
    };
    let status = if !measured {
        "unmeasured"
    } else if measured_revisions >= total_revisions {
        "measured"
    } else {
        "partial"
    };
    let note = if measured {
        "Structural measurements are recorded for part or all of the timeline; unmeasured anchors are reported as gaps."
    } else {
        "No structural measurement artifacts are recorded in this index; unmeasured anchors are reported as gaps."
    };
    json::obj(vec![
        ("status", json::s(status)),
        ("measured", json::b(measured)),
        ("total_revisions", json::i(total_revisions as i64)),
        ("measured_revisions", json::i(measured_revisions as i64)),
        ("total_anchors", json::i(total_anchors as i64)),
        ("anchors_total", json::i(total_anchors as i64)),
        ("total_bursts", json::i(total_bursts as i64)),
        ("measured_anchors", json::i(total_measured_anchors as i64)),
        (
            "unmeasured_anchors",
            json::i((total_anchors - total_measured_anchors) as i64),
        ),
        ("coverage", Value::F64(coverage_ratio)),
        ("coverage_ratio", Value::F64(coverage_ratio)),
        ("by_resolution", Value::Object(by_resolution)),
        ("note", json::s(note)),
    ])
}

/// Builds the `/api/index` payload for the selected repository.
pub fn index_payload(index: &Index, params: &BTreeMap<String, String>) -> Result<Value, ApiError> {
    let repo = select_repo(index, params)?;
    let coverage = coverage_json(repo);
    let resolutions = json::arr(
        Resolution::ALL
            .iter()
            .map(|resolution| {
                let (anchors, bursts) = match repo.resolution_index(*resolution) {
                    Some(persisted) => (persisted.anchors.len(), persisted.bursts.len()),
                    None => {
                        let core = repo.core_index(*resolution);
                        (core.anchors().len(), core.bursts().len())
                    }
                };
                json::obj(vec![
                    ("resolution", json::s(resolution.as_str())),
                    ("seconds", json::i(resolution.seconds())),
                    ("anchors", json::i(anchors as i64)),
                    ("bursts", json::i(bursts as i64)),
                ])
            })
            .collect(),
    );
    let repositories = json::arr(
        index
            .repositories
            .iter()
            .map(|r| {
                json::obj(vec![
                    ("name", json::s(&r.name)),
                    ("slug", json::s(&r.slug)),
                    ("path", json::s(&r.path)),
                    ("horizon", json::s(&epoch_to_iso(r.horizon_ts))),
                    ("horizon_ts", json::i(r.horizon_ts)),
                    ("shallow", json::b(r.shallow)),
                    ("empty", json::b(r.empty)),
                    (
                        "measured",
                        json::b(
                            r.revisions
                                .iter()
                                .any(|rev| r.available_measurement_for_commit(&rev.sha).is_some()),
                        ),
                    ),
                ])
            })
            .collect(),
    );
    let measurements = json::arr(
        repo.measurements
            .iter()
            .map(|m| crate::gfy::measurement_summary_json(repo, m))
            .collect(),
    );
    let head = match &repo.head_sha {
        Some(sha) => json::s(sha),
        None => json::null(),
    };

    Ok(json::obj(vec![
        ("schema", json::s(&index.schema)),
        ("repo", json::s(&repo.name)),
        ("slug", json::s(&repo.slug)),
        ("path", json::s(&repo.path)),
        ("head_sha", head),
        ("ref", json::s(&repo.ref_name)),
        ("traversal", json::s(&repo.traversal)),
        ("shallow", json::b(repo.shallow)),
        ("empty", json::b(repo.empty)),
        ("horizon", json::s(&epoch_to_iso(repo.horizon_ts))),
        ("horizon_ts", json::i(repo.horizon_ts)),
        ("commit_count", json::i(repo.revisions.len() as i64)),
        ("revision_count", json::i(repo.revisions.len() as i64)),
        ("resolutions", resolutions),
        ("revisions", revisions_json(repo)),
        ("measurements", measurements),
        ("repositories", repositories),
        ("coverage", coverage.clone()),
        ("measurement_coverage", coverage),
    ]))
}

/// Builds the `/api/timeline` payload (anchors and bursts) for a resolution.
pub fn timeline_payload_for(repo: &RepositoryIndex, resolution: Resolution) -> Value {
    let core_index = repo.core_index(resolution);
    let mut bursts = Vec::with_capacity(core_index.bursts().len());
    for (i, burst) in core_index.bursts().iter().enumerate() {
        bursts.push(json::obj(vec![
            ("index", json::i(i as i64)),
            ("started_ts", json::i(burst.started_ts)),
            ("started", json::s(&epoch_to_iso(burst.started_ts))),
            ("ended_ts", json::i(burst.ended_ts)),
            ("ended", json::s(&epoch_to_iso(burst.ended_ts))),
            ("commit_count", json::i(burst.commit_count as i64)),
            ("first_revision", json::i(burst.first_revision.get() as i64)),
            ("last_revision", json::i(burst.last_revision.get() as i64)),
            (
                "first_sha",
                json::s(&sha_for_revision(repo, burst.first_revision)),
            ),
            (
                "last_sha",
                json::s(&sha_for_revision(repo, burst.last_revision)),
            ),
        ]));
    }

    let mut items = Vec::with_capacity(core_index.anchors().len());
    for anchor in core_index.anchors() {
        let sha = sha_for_revision(repo, anchor.revision);
        let commits = core_index
            .bursts()
            .get(anchor.burst_index)
            .map(|b| b.commit_count as i64)
            .unwrap_or(0);
        let revision = repo.revision_by_id(anchor.revision);
        let (author_ts, committer_ts, parents, parent_ids) = match revision {
            Some(rev) => (
                Some(rev.author_ts),
                Some(rev.committer_ts),
                rev.parents.clone(),
                rev.parent_ids.clone(),
            ),
            None => (None, None, Vec::new(), Vec::new()),
        };
        items.push(json::obj(vec![
            ("repo", json::s(&repo.name)),
            ("sha", json::s(&sha)),
            ("short", json::s(&store::short_sha(&sha))),
            ("revision_id", json::i(anchor.revision.get() as i64)),
            ("state", json::s(&epoch_to_iso(anchor.state_ts))),
            ("state_ts", json::i(anchor.state_ts)),
            (
                "period_start",
                json::s(&epoch_to_iso(anchor.period_start_ts)),
            ),
            ("period_start_ts", json::i(anchor.period_start_ts)),
            ("period_end", json::s(&epoch_to_iso(anchor.period_end_ts))),
            ("period_end_ts", json::i(anchor.period_end_ts)),
            ("is_genesis", json::b(anchor.is_genesis)),
            ("burst_index", json::i(anchor.burst_index as i64)),
            ("commits", json::i(commits)),
            ("author_ts", opt_i64_value(author_ts)),
            ("author", opt_iso_value(author_ts)),
            ("committer_ts", opt_i64_value(committer_ts)),
            ("committer", opt_iso_value(committer_ts)),
            (
                "parents",
                json::arr(parents.iter().map(|p| json::s(p)).collect()),
            ),
            (
                "parent_ids",
                json::arr(parent_ids.iter().map(|id| json::i(*id as i64)).collect()),
            ),
            (
                "measured",
                json::b(repo.available_measurement_for_commit(&sha).is_some()),
            ),
            (
                "measurement_gap",
                json::b(repo.available_measurement_for_commit(&sha).is_none()),
            ),
            (
                "measurement",
                repo.available_measurement_for_commit(&sha)
                    .map(|m| crate::gfy::measurement_summary_json(repo, m))
                    .unwrap_or_else(json::null),
            ),
        ]));
    }

    json::obj(vec![
        ("schema", json::s(store::INDEX_SCHEMA)),
        ("repo", json::s(&repo.name)),
        ("slug", json::s(&repo.slug)),
        ("path", json::s(&repo.path)),
        ("shallow", json::b(repo.shallow)),
        ("empty", json::b(repo.empty)),
        ("horizon", json::s(&epoch_to_iso(repo.horizon_ts))),
        ("horizon_ts", json::i(repo.horizon_ts)),
        ("resolution", json::s(resolution.as_str())),
        ("resolution_s", json::i(resolution.seconds())),
        ("count", json::i(items.len() as i64)),
        ("anchors", json::arr(items)),
        ("bursts", json::arr(bursts)),
    ])
}

fn timeline_payload(index: &Index, params: &BTreeMap<String, String>) -> Result<Value, ApiError> {
    let repo = select_repo(index, params)?;
    let resolution_token = params
        .get("resolution")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("7d");
    let resolution =
        Resolution::from_str(resolution_token).map_err(|e| ApiError::bad_request(e.to_string()))?;
    Ok(timeline_payload_for(repo, resolution))
}

/// Builds the `/api/state` payload for a resolved instant.
pub fn state_payload_for(
    repo: &RepositoryIndex,
    as_of: Option<&str>,
    resolution: Resolution,
    mode: QueryMode,
) -> Result<Value, ApiError> {
    let core_index = repo.core_index(resolution);
    let default_as_of = core_index
        .anchors()
        .last()
        .map(|a| a.state_ts)
        .unwrap_or(repo.horizon_ts);
    let as_of_ts = match as_of.map(str::trim).filter(|s| !s.is_empty()) {
        Some(value) => parse_time(value).map_err(ApiError::bad_request)?,
        None => default_as_of,
    };
    let resolved = core_index.resolve(as_of_ts, mode).ok_or_else(|| {
        ApiError::not_found(format!(
            "no {} state for {} at {} (resolution {})",
            mode,
            repo.name,
            epoch_to_iso(as_of_ts),
            resolution
        ))
    })?;
    let revision = repo.revision_by_id(resolved.revision).ok_or_else(|| {
        ApiError::internal(format!(
            "index is missing the SHA mapping for revision {}",
            resolved.revision
        ))
    })?;

    let commits = core_index
        .anchors()
        .iter()
        .find(|a| a.revision == resolved.revision && a.state_ts == resolved.state_ts)
        .and_then(|a| core_index.bursts().get(a.burst_index))
        .map(|b| b.commit_count as i64);

    Ok(json::obj(vec![
        ("schema", json::s(store::INDEX_SCHEMA)),
        ("repo", json::s(&repo.name)),
        ("slug", json::s(&repo.slug)),
        ("path", json::s(&repo.path)),
        ("shallow", json::b(repo.shallow)),
        ("empty", json::b(repo.empty)),
        ("as_of", json::s(&epoch_to_iso(as_of_ts))),
        ("as_of_ts", json::i(as_of_ts)),
        ("resolution", json::s(resolution.as_str())),
        ("resolution_s", json::i(resolution.seconds())),
        ("mode", json::s(resolved.mode.as_str())),
        ("sha", json::s(&revision.sha)),
        ("short", json::s(&store::short_sha(&revision.sha))),
        ("revision_id", json::i(revision.id as i64)),
        ("state", json::s(&epoch_to_iso(resolved.state_ts))),
        ("state_ts", json::i(resolved.state_ts)),
        ("committer", json::s(&epoch_to_iso(revision.committer_ts))),
        ("committer_ts", json::i(revision.committer_ts)),
        ("author", json::s(&epoch_to_iso(revision.author_ts))),
        ("author_ts", json::i(revision.author_ts)),
        (
            "parents",
            json::arr(revision.parents.iter().map(|p| json::s(p)).collect()),
        ),
        (
            "parent_ids",
            json::arr(
                revision
                    .parent_ids
                    .iter()
                    .map(|id| json::i(*id as i64))
                    .collect(),
            ),
        ),
        ("period_start", opt_iso_value(resolved.period_start_ts)),
        ("period_start_ts", opt_i64_value(resolved.period_start_ts)),
        ("period_end", opt_iso_value(resolved.period_end_ts)),
        ("period_end_ts", opt_i64_value(resolved.period_end_ts)),
        ("is_genesis", json::b(resolved.is_genesis)),
        (
            "commits",
            match commits {
                Some(count) => json::i(count),
                None => json::null(),
            },
        ),
        (
            "measured",
            json::b(
                repo.available_measurement_for_commit(&revision.sha)
                    .is_some(),
            ),
        ),
        (
            "measurement_gap",
            json::b(
                repo.available_measurement_for_commit(&revision.sha)
                    .is_none(),
            ),
        ),
        (
            "measurement",
            repo.available_measurement_for_commit(&revision.sha)
                .map(|m| crate::gfy::measurement_summary_json(repo, m))
                .unwrap_or_else(json::null),
        ),
    ]))
}

fn state_payload(index: &Index, params: &BTreeMap<String, String>) -> Result<Value, ApiError> {
    let repo = select_repo(index, params)?;
    let resolution_token = params
        .get("resolution")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("7d");
    let resolution =
        Resolution::from_str(resolution_token).map_err(|e| ApiError::bad_request(e.to_string()))?;
    let mode_token = params
        .get("mode")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("settled");
    let mode = QueryMode::from_str(mode_token).map_err(|e| ApiError::bad_request(e.to_string()))?;
    state_payload_for(
        repo,
        params.get("as_of").map(String::as_str),
        resolution,
        mode,
    )
}

fn parse_resolution_param(params: &BTreeMap<String, String>) -> Result<Resolution, ApiError> {
    let token = params
        .get("resolution")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("7d");
    Resolution::from_str(token).map_err(|e| ApiError::bad_request(e.to_string()))
}

fn parse_mode_param(params: &BTreeMap<String, String>) -> Result<QueryMode, ApiError> {
    let token = params
        .get("mode")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("settled");
    QueryMode::from_str(token).map_err(|e| ApiError::bad_request(e.to_string()))
}

fn insert_fields(mut value: Value, fields: Vec<(&str, Value)>) -> Value {
    if let Value::Object(ref mut map) = value {
        for (key, field) in fields {
            map.insert(key.to_string(), field);
        }
    }
    value
}

fn find_revision_sha(repo: &RepositoryIndex, token: &str) -> Option<String> {
    let token_lower = token.trim().to_ascii_lowercase();
    if token_lower.is_empty() {
        return None;
    }
    if let Some(rev) = repo
        .revisions
        .iter()
        .find(|r| r.sha.eq_ignore_ascii_case(&token_lower))
    {
        return Some(rev.sha.clone());
    }
    if token_lower.len() >= 4 {
        let matches: Vec<&str> = repo
            .revisions
            .iter()
            .filter(|r| r.sha.to_ascii_lowercase().starts_with(&token_lower))
            .map(|r| r.sha.as_str())
            .collect();
        if matches.len() == 1 {
            return Some(matches[0].to_string());
        }
        let measurement_matches: Vec<&str> = repo
            .measurements
            .iter()
            .map(|m| m.cache_key.commit_sha.as_str())
            .filter(|sha| sha.to_ascii_lowercase().starts_with(&token_lower))
            .collect();
        let unique: std::collections::BTreeSet<&str> = measurement_matches.into_iter().collect();
        if unique.len() == 1 {
            return unique.into_iter().next().map(str::to_string);
        }
    }
    None
}

fn graph_payload(index: &Index, params: &BTreeMap<String, String>) -> Result<Value, ApiError> {
    let repo = select_repo(index, params)?;
    let resolution = parse_resolution_param(params)?;
    let mode = parse_mode_param(params)?;
    let digest_token = params
        .get("digest")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let mut selection_fields: Vec<(&str, Value)> = Vec::new();
    let sha = if let Some(token) = params
        .get("sha")
        .or_else(|| params.get("commit"))
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        match find_revision_sha(repo, token) {
            Some(sha) => sha,
            None => {
                return Err(ApiError::not_found(format!(
                    "revision not found in index for {}: {token}",
                    repo.name
                )))
            }
        }
    } else if digest_token.is_some() {
        // The digest selects the measurement (and therefore its commit).
        repo.measurements
            .iter()
            .find(|m| {
                digest_token
                    .as_deref()
                    .map(|d| {
                        m.artifact_digest
                            .as_deref()
                            .map(|a| a.eq_ignore_ascii_case(d))
                            .unwrap_or(false)
                    })
                    .unwrap_or(false)
            })
            .map(|m| m.cache_key.commit_sha.clone())
            .ok_or_else(|| ApiError::not_found("no measurement matches the requested digest"))?
    } else {
        let core_index = repo.core_index(resolution);
        let default_as_of = core_index
            .anchors()
            .last()
            .map(|a| a.state_ts)
            .unwrap_or(repo.horizon_ts);
        let as_of_ts = match params
            .get("as_of")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            Some(value) => parse_time(value).map_err(ApiError::bad_request)?,
            None => default_as_of,
        };
        let resolved = core_index.resolve(as_of_ts, mode).ok_or_else(|| {
            ApiError::not_found(format!(
                "no {} state for {} at {} (resolution {})",
                mode,
                repo.name,
                epoch_to_iso(as_of_ts),
                resolution
            ))
        })?;
        let revision = repo.revision_by_id(resolved.revision).ok_or_else(|| {
            ApiError::internal(format!(
                "index is missing the SHA mapping for revision {}",
                resolved.revision
            ))
        })?;
        selection_fields.push(("resolution", json::s(resolution.as_str())));
        selection_fields.push(("mode", json::s(mode.as_str())));
        selection_fields.push(("as_of", json::s(&epoch_to_iso(as_of_ts))));
        selection_fields.push(("as_of_ts", json::i(as_of_ts)));
        selection_fields.push(("state", json::s(&epoch_to_iso(resolved.state_ts))));
        selection_fields.push(("state_ts", json::i(resolved.state_ts)));
        revision.sha.clone()
    };
    if selection_fields.is_empty() {
        selection_fields.push(("resolution", json::s(resolution.as_str())));
        selection_fields.push(("mode", json::s(mode.as_str())));
    }

    let provenance = if let Some(digest) = &digest_token {
        repo.measurements
            .iter()
            .find(|m| {
                m.is_available()
                    && m.artifact_digest
                        .as_deref()
                        .map(|a| a.eq_ignore_ascii_case(digest))
                        .unwrap_or(false)
            })
            .cloned()
    } else {
        repo.available_measurement_for_commit(&sha).cloned()
    };

    let Some(provenance) = provenance else {
        let status = repo.measurement_status_for_commit(&sha);
        let reason = status.and_then(|m| m.reason.clone()).unwrap_or_else(|| {
            format!(
                "no compatible structural measurement is recorded for {} at {}",
                repo.name, sha
            )
        });
        let payload = crate::gfy::graph_gap_payload_json(repo, &sha, status, Some(&reason));
        return Ok(insert_fields(payload, selection_fields));
    };

    match crate::gfy::locate_artifact_for_index(index, &provenance) {
        Ok((artifact, _dir)) => {
            let payload = crate::gfy::graph_payload_json(repo, &provenance, &artifact);
            Ok(insert_fields(payload, selection_fields))
        }
        Err(err) => {
            let reason = format!("measurement artifact is unavailable on disk: {err}");
            let payload =
                crate::gfy::graph_gap_payload_json(repo, &sha, Some(&provenance), Some(&reason));
            Ok(insert_fields(payload, selection_fields))
        }
    }
}

fn find_compare_measurement(
    index: &Index,
    repo_filter: Option<&RepositoryIndex>,
    token: &str,
) -> Result<(String, MeasurementProvenance), ApiError> {
    let raw = token.trim();
    if raw.is_empty() {
        return Err(ApiError::bad_request("empty measurement reference"));
    }
    let token_lower = raw.to_ascii_lowercase();
    let mut repos: Vec<&RepositoryIndex> = match repo_filter {
        Some(repo) => vec![repo],
        None => index.repositories.iter().collect(),
    };
    // Support `repo@sha` references as well as digest and commit SHA refs.
    let (repo_hint, sha_token) = match raw.rsplit_once('@') {
        Some((repo_name, sha)) if !repo_name.is_empty() && !sha.is_empty() => {
            let hint = repo_name.to_ascii_lowercase();
            repos.retain(|r| {
                r.name.eq_ignore_ascii_case(repo_name) || r.slug.eq_ignore_ascii_case(&hint)
            });
            (Some(repo_name), sha.trim().to_ascii_lowercase())
        }
        _ => (None, token_lower.clone()),
    };
    let _ = repo_hint;

    let mut candidates: Vec<(&RepositoryIndex, &MeasurementProvenance)> = Vec::new();
    for repo in &repos {
        for measurement in &repo.measurements {
            if !measurement.is_available() {
                continue;
            }
            let digest_match = measurement
                .artifact_digest
                .as_deref()
                .map(|d| d.eq_ignore_ascii_case(&sha_token))
                .unwrap_or(false);
            let sha_exact = measurement
                .cache_key
                .commit_sha
                .eq_ignore_ascii_case(&sha_token);
            let sha_prefix = sha_token.len() >= 4
                && sha_token.chars().all(|c| c.is_ascii_hexdigit())
                && measurement
                    .cache_key
                    .commit_sha
                    .to_ascii_lowercase()
                    .starts_with(&sha_token);
            let repo_match = measurement.cache_key.repository.eq_ignore_ascii_case(raw)
                || measurement
                    .cache_key
                    .repository
                    .eq_ignore_ascii_case(&token_lower);
            if digest_match || sha_exact || sha_prefix || repo_match {
                candidates.push((repo, measurement));
            }
        }
    }
    if candidates.is_empty() {
        return Err(ApiError::not_found(format!(
            "no available measurement matches reference {raw}"
        )));
    }
    candidates.sort_by(|(ra, a), (rb, b)| {
        let rank = |m: &MeasurementProvenance| match m.source {
            store::MeasurementSource::VerifiedPublisher => 0u8,
            store::MeasurementSource::LocalBuild => 1,
            _ => 2,
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| ra.name.cmp(&rb.name))
            .then_with(|| a.cache_key.cmp(&b.cache_key))
            .then_with(|| a.artifact_digest.cmp(&b.artifact_digest))
    });
    let (repo, measurement) = candidates[0];
    Ok((repo.name.clone(), measurement.clone()))
}

fn compare_measurement_json(
    provenance: &MeasurementProvenance,
    artifact: &crate::gfy::GraphArtifact,
) -> Value {
    let sha = provenance.cache_key.commit_sha.clone();
    json::obj(vec![
        ("repo", json::s(&provenance.cache_key.repository)),
        ("sha", json::s(&sha)),
        ("short", json::s(&sha.chars().take(8).collect::<String>())),
        ("digest", json::s(&artifact.digest)),
        ("artifact_digest", json::s(&artifact.digest)),
        ("source", json::s(provenance.source.as_str())),
        ("verified", json::b(provenance.verified)),
        (
            "publisher",
            provenance
                .publisher
                .as_deref()
                .map(json::s)
                .unwrap_or_else(json::null),
        ),
        (
            "origin",
            provenance
                .origin
                .as_deref()
                .map(json::s)
                .unwrap_or_else(json::null),
        ),
        (
            "measured_at",
            provenance
                .measured_at_ts
                .map(|ts| json::s(&epoch_to_iso(ts)))
                .unwrap_or_else(json::null),
        ),
        (
            "measured_at_ts",
            provenance
                .measured_at_ts
                .map(json::i)
                .unwrap_or_else(json::null),
        ),
        ("counts", crate::gfy::counts_json(artifact.graph.counts)),
        ("metrics", artifact.metrics.to_json()),
        ("provenance", provenance.to_json()),
        ("measurement", provenance.to_json()),
    ])
}

fn option_delta(target: Option<usize>, base: Option<usize>) -> Value {
    match (target, base) {
        (Some(t), Some(b)) => json::i(t as i64 - b as i64),
        _ => json::null(),
    }
}

fn language_delta(
    target: &Option<std::collections::BTreeMap<String, usize>>,
    base: &Option<std::collections::BTreeMap<String, usize>>,
) -> Value {
    match (target, base) {
        (Some(t), Some(b)) => {
            let mut keys: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
            keys.extend(t.keys().cloned());
            keys.extend(b.keys().cloned());
            let mut map = std::collections::BTreeMap::new();
            for lang in keys {
                let tv = t.get(&lang).copied().unwrap_or(0) as i64;
                let bv = b.get(&lang).copied().unwrap_or(0) as i64;
                map.insert(lang, json::i(tv - bv));
            }
            Value::Object(map)
        }
        _ => json::null(),
    }
}

fn compare_payload(index: &Index, params: &BTreeMap<String, String>) -> Result<Value, ApiError> {
    let repo_param = params
        .get("repo")
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty());
    let repo_filter = match repo_param {
        Some(name) => Some(index.select_repo(Some(name)).map_err(ApiError::not_found)?),
        None => None,
    };
    let base_token = params
        .get("base")
        .or_else(|| params.get("from"))
        .or_else(|| params.get("a"))
        .or_else(|| params.get("left"))
        .or_else(|| params.get("before"))
        .or_else(|| params.get("base_sha"))
        .or_else(|| params.get("digest_a"))
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty());
    let target_token = params
        .get("target")
        .or_else(|| params.get("to"))
        .or_else(|| params.get("b"))
        .or_else(|| params.get("right"))
        .or_else(|| params.get("after"))
        .or_else(|| params.get("target_sha"))
        .or_else(|| params.get("digest_b"))
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty());

    let (base_repo, base_provenance, target_repo, target_provenance) =
        match (base_token, target_token) {
            (Some(base), Some(target)) => {
                let (br, bp) = find_compare_measurement(index, repo_filter, base)?;
                let (tr, tp) = find_compare_measurement(index, repo_filter, target)?;
                (br, bp, tr, tp)
            }
            (None, None) => {
                let repo = match repo_filter {
                    Some(repo) => repo,
                    None => select_repo(index, params)?,
                };
                let mut measured: Vec<(i64, u64, String, MeasurementProvenance)> = Vec::new();
                for revision in &repo.revisions {
                    if let Some(measurement) = repo.available_measurement_for_commit(&revision.sha)
                    {
                        measured.push((
                            revision.committer_ts,
                            revision.id,
                            repo.name.clone(),
                            measurement.clone(),
                        ));
                    }
                }
                measured.sort_by(|a, b| {
                    (a.0, a.1, &a.2, &a.3.cache_key).cmp(&(b.0, b.1, &b.2, &b.3.cache_key))
                });
                measured.dedup_by(|a, b| a.3.cache_key.commit_sha == b.3.cache_key.commit_sha);
                if measured.len() < 2 {
                    return Err(ApiError::bad_request(
                    "comparison requires two compatible recorded measurements for the repository",
                ));
                }
                let base = measured[measured.len() - 2].clone();
                let target = measured[measured.len() - 1].clone();
                (base.2, base.3, target.2, target.3)
            }
            _ => {
                return Err(ApiError::bad_request(
                    "comparison requires both base and target references",
                ))
            }
        };

    let compatible = base_provenance.cache_key.extractor_version
        == target_provenance.cache_key.extractor_version
        && base_provenance.cache_key.rules_hash == target_provenance.cache_key.rules_hash
        && base_provenance.cache_key.graph_format == target_provenance.cache_key.graph_format;
    if !compatible {
        return Err(ApiError::bad_request(format!(
            "incompatible measurements: {} {} {} vs {} {} {}",
            base_provenance.cache_key.extractor_version,
            base_provenance.cache_key.rules_hash,
            base_provenance.cache_key.graph_format,
            target_provenance.cache_key.extractor_version,
            target_provenance.cache_key.rules_hash,
            target_provenance.cache_key.graph_format
        )));
    }

    let (base_artifact, _) = crate::gfy::locate_artifact_for_index(index, &base_provenance)
        .map_err(|e| ApiError::not_found(format!("base measurement artifact unavailable: {e}")))?;
    let (target_artifact, _) = crate::gfy::locate_artifact_for_index(index, &target_provenance)
        .map_err(|e| {
            ApiError::not_found(format!("target measurement artifact unavailable: {e}"))
        })?;

    let base_counts = base_artifact.graph.counts;
    let target_counts = target_artifact.graph.counts;
    let base_metrics = &base_artifact.metrics;
    let target_metrics = &target_artifact.metrics;
    let delta = json::obj(vec![
        (
            "nodes",
            json::i(target_counts.nodes as i64 - base_counts.nodes as i64),
        ),
        (
            "edges",
            json::i(target_counts.edges as i64 - base_counts.edges as i64),
        ),
        (
            "communities",
            json::i(target_counts.communities as i64 - base_counts.communities as i64),
        ),
        (
            "bridges",
            json::i(target_counts.bridges as i64 - base_counts.bridges as i64),
        ),
        (
            "commits",
            option_delta(target_metrics.commits, base_metrics.commits),
        ),
        (
            "files",
            option_delta(target_metrics.files, base_metrics.files),
        ),
        ("loc", option_delta(target_metrics.loc, base_metrics.loc)),
        (
            "languages",
            language_delta(&target_metrics.languages, &base_metrics.languages),
        ),
    ]);

    let mut base_entry = compare_measurement_json(&base_provenance, &base_artifact);
    let mut target_entry = compare_measurement_json(&target_provenance, &target_artifact);
    if let Value::Object(map) = &mut base_entry {
        map.insert("repo_name".to_string(), json::s(&base_repo));
    }
    if let Value::Object(map) = &mut target_entry {
        map.insert("repo_name".to_string(), json::s(&target_repo));
    }

    Ok(json::obj(vec![
        ("schema", json::s("grail-compare-v1")),
        ("compatible", json::b(true)),
        ("base", base_entry),
        ("target", target_entry),
        ("delta", delta.clone()),
        ("deltas", delta),
        (
            "note",
            json::s(
                "Community IDs can change across runs; comparison uses aggregate counts and independent repository metrics. Missing values remain unknown, not zero.",
            ),
        ),
        (
            "compatibility",
            json::obj(vec![
                (
                    "extractor_version",
                    json::s(&base_provenance.cache_key.extractor_version),
                ),
                ("rules_hash", json::s(&base_provenance.cache_key.rules_hash)),
                (
                    "graph_format",
                    json::s(&base_provenance.cache_key.graph_format),
                ),
            ]),
        ),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{GitCommit, GitHistory};
    use crate::store::RepositoryIndex;
    use std::path::PathBuf;

    fn test_index() -> Index {
        let sha = |ch: char| std::iter::repeat(ch).take(40).collect::<String>();
        let c1 = sha('a');
        let c2 = sha('b');
        let c3 = sha('c');
        let history = GitHistory {
            name: "viewer-test".to_string(),
            root: PathBuf::from("/tmp/viewer-test"),
            head_sha: Some(c3.clone()),
            ref_name: "HEAD".to_string(),
            traversal: "git log HEAD (full ancestry)".to_string(),
            shallow: false,
            empty: false,
            commits: vec![
                GitCommit {
                    sha: c1.clone(),
                    committer_ts: 1_600_000_000,
                    author_ts: 1_599_999_900,
                    parents: vec![],
                },
                GitCommit {
                    sha: c2.clone(),
                    committer_ts: 1_600_000_000 + 86_400,
                    author_ts: 1_600_000_000 + 86_400 - 50,
                    parents: vec![c1],
                },
                GitCommit {
                    sha: c3,
                    committer_ts: 1_600_000_000 + 86_400 + 700_000,
                    author_ts: 1_600_000_000 + 86_400 + 700_000 - 25,
                    parents: vec![c2],
                },
            ],
        };
        let horizon = 1_600_000_000 + 86_400 + 900_000;
        Index::new(RepositoryIndex::from_history(&history, horizon))
    }

    fn body_json(response: &HttpResponse) -> Value {
        let text = String::from_utf8(response.body.clone()).expect("utf8 body");
        json::parse(&text).expect("valid json response")
    }

    #[test]
    fn ui_and_assets_are_embedded_without_external_dependencies() {
        let index = test_index();
        let root = handle_request(&index, "GET", "/");
        assert_eq!(root.status, 200);
        assert_eq!(root.content_type, "text/html; charset=utf-8");
        let html = String::from_utf8(root.body.clone()).unwrap();
        assert!(html.contains("Timeline"));
        assert!(!html.contains("http://"));
        assert!(!html.contains("https://"));

        let css = handle_request(&index, "GET", "/styles.css");
        assert_eq!(css.status, 200);
        assert_eq!(css.content_type, "text/css; charset=utf-8");

        let js = handle_request(&index, "GET", "/app.js");
        assert_eq!(js.status, 200);
        assert!(js.content_type.starts_with("application/javascript"));
        let js_text = String::from_utf8(js.body.clone()).unwrap();
        assert!(js_text.contains("/api/index"));
        assert!(js_text.contains("/api/timeline"));
        assert!(js_text.contains("/api/state"));
    }

    #[test]
    fn index_endpoint_reports_metadata_and_coverage() {
        let index = test_index();
        let response = handle_request(&index, "GET", "/api/index");
        assert_eq!(response.status, 200);
        let payload = body_json(&response);
        assert_eq!(payload.get_str("repo"), Some("viewer-test"));
        assert_eq!(payload.get_bool("shallow"), Some(false));
        assert_eq!(payload.get_bool("empty"), Some(false));
        assert_eq!(payload.get_i64("commit_count"), Some(3));
        assert_eq!(
            payload.get_str("horizon"),
            Some(epoch_to_iso(index.repositories[0].horizon_ts).as_str())
        );
        let coverage = payload.get("coverage").expect("coverage");
        assert_eq!(coverage.get_bool("measured"), Some(false));
        assert_eq!(coverage.get_i64("measured_anchors"), Some(0));
        assert!(coverage.get_i64("total_anchors").unwrap() > 0);
        assert!(coverage
            .get_object("by_resolution")
            .unwrap()
            .contains_key("7d"));
    }

    #[test]
    fn timeline_endpoint_serves_anchors_and_bursts_for_resolution() {
        let index = test_index();
        let response = handle_request(&index, "GET", "/api/timeline?resolution=7d");
        assert_eq!(response.status, 200);
        let payload = body_json(&response);
        assert_eq!(payload.get_str("repo"), Some("viewer-test"));
        assert_eq!(payload.get_str("resolution"), Some("7d"));
        assert_eq!(payload.get_i64("resolution_s"), Some(604_800));
        assert_eq!(payload.get_i64("count"), Some(2));
        let anchors = payload.get_array("anchors").expect("anchors");
        assert_eq!(anchors.len(), 2);
        assert_eq!(anchors[0].get_bool("is_genesis"), Some(true));
        assert_eq!(anchors[0].get_bool("measurement_gap"), Some(true));
        assert_eq!(anchors[0].get_bool("measured"), Some(false));
        assert!(anchors[0].get_array("parents").is_some());
        let bursts = payload.get_array("bursts").expect("bursts");
        assert_eq!(bursts.len(), 2);
        assert_eq!(bursts[0].get_i64("commit_count"), Some(2));
        assert_eq!(bursts[0].get_str("last_sha"), anchors[0].get_str("sha"));

        let day = handle_request(&index, "GET", "/api/timeline?resolution=1d");
        let day_payload = body_json(&day);
        assert_eq!(day_payload.get_i64("count"), Some(3));

        let bad = handle_request(&index, "GET", "/api/timeline?resolution=3d");
        assert_eq!(bad.status, 400);
        assert!(body_json(&bad).get_str("error").is_some());
    }

    #[test]
    fn state_endpoint_serves_settled_exact_and_errors() {
        let index = test_index();
        let c1_ts = 1_600_000_000i64;
        let c2_ts = c1_ts + 86_400;
        let as_of = c1_ts + 10_000;

        let settled = handle_request(
            &index,
            "GET",
            &format!("/api/state?as_of={as_of}&resolution=7d&mode=settled"),
        );
        assert_eq!(settled.status, 200);
        let payload = body_json(&settled);
        assert_eq!(payload.get_str("mode"), Some("settled"));
        assert_eq!(payload.get_i64("state_ts"), Some(c2_ts));
        assert_eq!(payload.get_bool("is_genesis"), Some(true));
        assert_eq!(payload.get_i64("commits"), Some(2));
        assert_eq!(payload.get_bool("measurement_gap"), Some(true));

        let exact = handle_request(
            &index,
            "GET",
            &format!("/api/state?as_of={as_of}&resolution=7d&mode=exact"),
        );
        assert_eq!(exact.status, 200);
        let exact_payload = body_json(&exact);
        assert_eq!(exact_payload.get_str("mode"), Some("exact"));
        assert_eq!(exact_payload.get_i64("state_ts"), Some(c1_ts));
        assert_eq!(
            exact_payload
                .get("parents")
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            0
        );
        assert_eq!(exact_payload.get("period_start"), Some(&Value::Null));

        let iso = format!(
            "/api/state?as_of={}&mode=exact",
            epoch_to_iso(as_of).replace(':', "%3A")
        );
        let encoded = handle_request(&index, "GET", &iso);
        assert_eq!(encoded.status, 200);
        assert_eq!(body_json(&encoded).get_i64("state_ts"), Some(c1_ts));

        let bad_mode = handle_request(&index, "GET", "/api/state?mode=fuzzy");
        assert_eq!(bad_mode.status, 400);

        let before = handle_request(
            &index,
            "GET",
            &format!("/api/state?as_of={}&mode=exact", c1_ts - 1),
        );
        assert_eq!(before.status, 404);
        assert!(body_json(&before).get_str("error").is_some());

        let missing_repo = handle_request(&index, "GET", "/api/index?repo=missing");
        assert_eq!(missing_repo.status, 404);
    }

    #[test]
    fn rejects_unsupported_methods_and_unknown_routes() {
        let index = test_index();
        let post = handle_request(&index, "POST", "/api/index");
        assert_eq!(post.status, 405);
        assert!(post
            .extra_headers
            .iter()
            .any(|(k, v)| *k == "Allow" && v.contains("GET")));
        let unknown = handle_request(&index, "GET", "/does-not-exist");
        assert_eq!(unknown.status, 404);
    }
}
