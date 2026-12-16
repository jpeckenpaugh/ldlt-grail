mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::thread;

use common::{commit_file, grail, init_repo, TempDir};
use grail::json::{self, Value};
use grail::manifest::MeasurementConfig;
use grail::store::{Index, MeasurementProvenance};
use grail::viewer::ViewerServer;

const C1_TS: i64 = 1_600_000_000;
const C2_TS: i64 = C1_TS + 86_400;
const C3_TS: i64 = C2_TS + 700_000;
const C4_TS: i64 = C3_TS + 10_000;
const HORIZON_TS: i64 = C4_TS + 200_000;

fn fetch(addr: &str, target: &str) -> (u16, String, String) {
    let mut stream = TcpStream::connect(addr).expect("connect to viewer");
    write!(
        stream,
        "GET {target} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .expect("write request");
    stream.flush().unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read response");
    let (headers, body) = raw.split_once("\r\n\r\n").expect("http response");
    let status = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .expect("status code");
    let content_type = headers
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            if key.eq_ignore_ascii_case("content-type") {
                Some(value.trim().to_string())
            } else {
                None
            }
        })
        .unwrap_or_default();
    (status, content_type, body.to_string())
}

fn parse_json(body: &str) -> Value {
    json::parse(body).expect("valid JSON response")
}

struct GraphFixture {
    temp: TempDir,
    index_path: std::path::PathBuf,
    c1: String,
    c2: String,
    c3: String,
    c4: String,
    base_provenance: MeasurementProvenance,
    target_provenance: MeasurementProvenance,
    incompatible_provenance: MeasurementProvenance,
}

fn build_fixture(label: &str) -> GraphFixture {
    let temp = TempDir::new(label);
    let repo = temp.join("graph-repo");
    init_repo(&repo);
    std::fs::create_dir_all(repo.join("src")).unwrap();
    let c1 = commit_file(
        &repo,
        "src/lib.rs",
        "pub fn alpha() -> i32 { 1 }\n",
        "c1",
        C1_TS - 10,
        C1_TS,
    );
    let c2 = commit_file(
        &repo,
        "src/lib.rs",
        "pub fn alpha() -> i32 { 1 }\npub fn beta() -> i32 { alpha() }\n",
        "c2",
        C2_TS - 50,
        C2_TS,
    );
    let c3 = commit_file(
        &repo,
        "src/lib.rs",
        "pub fn alpha() -> i32 { 1 }\npub fn beta() -> i32 { alpha() }\npub fn gamma() -> i32 { beta() }\n",
        "c3",
        C3_TS - 25,
        C3_TS,
    );
    std::fs::create_dir_all(repo.join("extra")).unwrap();
    let c4 = commit_file(
        &repo,
        "extra/delta.rs",
        "pub fn delta() -> i32 { 4 }\n",
        "c4",
        C4_TS - 25,
        C4_TS,
    );
    let out = grail(
        temp.path(),
        &["build", "graph-repo", "--horizon", &HORIZON_TS.to_string()],
    );
    assert!(
        out.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let index_path = grail::store::index_path_for(&repo.canonicalize().unwrap());
    let mut index = Index::load(&index_path).expect("load index");
    let repo_index = &mut index.repositories[0];
    let config = MeasurementConfig {
        extractor_version: grail::gfy::default_measurement_config().extractor_version,
        rules_hash: grail::gfy::default_measurement_config().rules_hash,
        graph_format: grail::gfy::default_measurement_config().graph_format,
    };
    let graphs_dir = grail::store::graphs_dir_for_index_path(&index_path);
    let root = repo.canonicalize().unwrap();

    // Measure c1 as the historical base measurement.
    let base_options =
        grail::gfy::MeasureOptions::from_config(&repo_index.name, &root, &c1, &graphs_dir, &config)
            .with_commit_count(Some(2));
    let base_outcome = grail::gfy::measure_repository_commit(&base_options);
    repo_index.record_measurement(base_outcome.provenance.clone());

    // Measure c3 with the default configuration as the target measurement.
    let target_options =
        grail::gfy::MeasureOptions::from_config(&repo_index.name, &root, &c3, &graphs_dir, &config)
            .with_commit_count(Some(3));
    let target_outcome = grail::gfy::measure_repository_commit(&target_options);
    repo_index.record_measurement(target_outcome.provenance.clone());
    let target_provenance = target_outcome.provenance;

    // Drop the CLI's default c4 measurement and record an incompatible one.
    repo_index
        .measurements
        .retain(|m| m.cache_key.commit_sha != c4);
    let incompatible_config = MeasurementConfig {
        rules_hash: "other-rules".to_string(),
        ..config
    };
    let incompatible_options = grail::gfy::MeasureOptions::from_config(
        &repo_index.name,
        &root,
        &c4,
        &graphs_dir,
        &incompatible_config,
    )
    .with_commit_count(Some(4));
    let incompatible_outcome = grail::gfy::measure_repository_commit(&incompatible_options);
    repo_index.record_measurement(incompatible_outcome.provenance.clone());

    index.save(&index_path).unwrap();
    GraphFixture {
        temp,
        index_path,
        c1,
        c2,
        c3,
        c4,
        base_provenance: base_outcome.provenance,
        target_provenance,
        incompatible_provenance: incompatible_outcome.provenance,
    }
}

#[test]
fn graph_and_compare_endpoints_serve_measurements_gaps_and_errors() {
    let fx = build_fixture("graph-viewer");
    assert!(fx.temp.path().is_dir());
    assert!(fx.base_provenance.is_available());
    assert!(fx.target_provenance.is_available());
    let index = Index::load(&fx.index_path).unwrap();
    let server = ViewerServer::bind(index).expect("bind viewer");
    let addr = server.local_addr().expect("local addr").to_string();
    thread::spawn(move || {
        let _ = server.run();
    });

    // Bundled UI exposes graph and comparison views without external assets.
    let (status, _, html) = fetch(&addr, "/");
    assert_eq!(status, 200);
    assert!(html.contains("Structural graph"));
    assert!(html.contains("Measurement comparison"));
    assert!(!html.contains("http://"));
    assert!(!html.contains("https://"));
    let (status, _, js) = fetch(&addr, "/app.js");
    assert_eq!(status, 200);
    assert!(js.contains("/api/graph"));
    assert!(js.contains("/api/compare"));
    let (status, _, css) = fetch(&addr, "/styles.css");
    assert_eq!(status, 200);
    assert!(css.contains(".graph-panel"));

    // Measured anchor returns graph nodes, edges, communities and provenance.
    let (status, content_type, body) =
        fetch(&addr, &format!("/api/graph?repo=graph-repo&sha={}", fx.c3));
    assert_eq!(status, 200);
    assert!(content_type.starts_with("application/json"));
    let graph = parse_json(&body);
    assert_eq!(graph.get_bool("measured"), Some(true));
    assert_eq!(graph.get_bool("measurement_gap"), Some(false));
    assert_eq!(graph.get_str("sha"), Some(fx.c3.as_str()));
    assert_eq!(graph.get_str("source"), Some("local_build"));
    assert!(graph.get("counts").unwrap().get_i64("nodes").unwrap() >= 2);
    assert!(!graph.get_array("nodes").unwrap().is_empty());
    assert!(!graph.get_array("communities").unwrap().is_empty());
    assert!(graph.get("graph").unwrap().get_array("nodes").is_some());
    assert!(graph.get_str("digest").unwrap().len() == 64);

    // Unmeasured anchor reports an explicit gap (unknown, not zero).
    let (status, _, body) = fetch(&addr, &format!("/api/graph?repo=graph-repo&sha={}", fx.c2));
    assert_eq!(status, 200);
    let gap = parse_json(&body);
    assert_eq!(gap.get_bool("measured"), Some(false));
    assert_eq!(gap.get_bool("measurement_gap"), Some(true));
    assert_eq!(gap.get_str("status"), Some("missing"));
    assert_eq!(gap.get("counts"), Some(&Value::Null));
    assert!(gap.get_array("nodes").unwrap().is_empty());

    // Timeline/state and index coverage reflect recorded measurements.
    let (status, _, body) = fetch(&addr, "/api/index?repo=graph-repo");
    assert_eq!(status, 200);
    let index_json = parse_json(&body);
    let coverage = index_json.get("coverage").unwrap();
    assert_eq!(coverage.get_bool("measured"), Some(true));
    assert!(coverage.get_i64("measured_anchors").unwrap() > 0);
    assert!(!index_json.get_array("measurements").unwrap().is_empty());

    // Compatible comparison returns independent metric deltas.
    let (status, _, body) = fetch(
        &addr,
        &format!(
            "/api/compare?repo=graph-repo&base={}&target={}",
            fx.c1, fx.c3
        ),
    );
    assert_eq!(status, 200);
    let compare = parse_json(&body);
    assert_eq!(compare.get_bool("compatible"), Some(true));
    let base = compare.get("base").unwrap();
    let target = compare.get("target").unwrap();
    assert_eq!(base.get_str("sha"), Some(fx.c1.as_str()));
    assert_eq!(target.get_str("sha"), Some(fx.c3.as_str()));
    assert_eq!(base.get_str("source"), Some("local_build"));
    let delta = compare.get("delta").unwrap();
    let base_nodes = base.get("counts").unwrap().get_i64("nodes").unwrap();
    let target_nodes = target.get("counts").unwrap().get_i64("nodes").unwrap();
    assert_eq!(delta.get_i64("nodes"), Some(target_nodes - base_nodes));
    assert!(delta.get("files").is_some());
    assert!(delta.get("loc").is_some());
    assert!(delta.get("commits").is_some());

    // Incompatible extraction configuration is rejected.
    assert!(fx.incompatible_provenance.is_available());
    let (status, _, body) = fetch(
        &addr,
        &format!(
            "/api/compare?repo=graph-repo&base={}&target={}",
            fx.c1, fx.c4
        ),
    );
    assert_eq!(status, 400);
    assert!(parse_json(&body)
        .get_str("error")
        .unwrap_or("")
        .contains("incompatible"));

    // Missing references surface explicit errors.
    let (status, _, _) = fetch(
        &addr,
        "/api/compare?repo=graph-repo&base=deadbeef&target=cafebabe",
    );
    assert_eq!(status, 404);
    let (status, _, _) = fetch(&addr, "/api/graph?repo=graph-repo&sha=deadbeef");
    assert_eq!(status, 404);

    let _ = fx.temp.path();
}
