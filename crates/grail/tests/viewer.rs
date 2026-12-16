mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::thread;

use common::{commit_empty, grail, init_repo, TempDir};
use grail::json::{self, Value};
use grail::store::Index;
use grail::viewer::ViewerServer;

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
    let repo = temp.join("viewer-repo");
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

fn build(fx: &Fixture) {
    let horizon = HORIZON_TS.to_string();
    let out = grail(
        fx.temp.path(),
        &["build", "viewer-repo", "--horizon", &horizon],
    );
    assert!(
        out.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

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
fn http_server_serves_ui_and_api_endpoints() {
    let fx = fixture("http");
    build(&fx);
    let index_path = grail::store::index_path_for(&fx.repo.canonicalize().unwrap());
    let index = Index::load(&index_path).expect("load index");
    let server = ViewerServer::bind(index).expect("bind viewer");
    let addr = server.local_addr().expect("local addr").to_string();
    thread::spawn(move || {
        let _ = server.run();
    });

    let (status, content_type, html) = fetch(&addr, "/");
    assert_eq!(status, 200);
    assert!(content_type.starts_with("text/html"));
    assert!(html.contains("GRAIL"));
    assert!(html.contains("Measurement coverage"));
    assert!(!html.contains("http://"));
    assert!(!html.contains("https://"));

    let (status, _, css) = fetch(&addr, "/styles.css");
    assert_eq!(status, 200);
    assert!(css.contains(".timeline-track"));

    let (status, content_type, js) = fetch(&addr, "/app.js");
    assert_eq!(status, 200);
    assert!(content_type.contains("javascript"));
    assert!(js.contains("/api/timeline"));
    assert!(js.contains("/api/state"));

    let (status, content_type, body) = fetch(&addr, "/api/index");
    assert_eq!(status, 200);
    assert!(content_type.starts_with("application/json"));
    let index_json = parse_json(&body);
    assert_eq!(as_str(&index_json, "repo"), "viewer-repo");
    assert_eq!(as_i64(&index_json, "horizon_ts"), HORIZON_TS);
    assert_eq!(index_json.get_bool("shallow"), Some(false));
    assert_eq!(index_json.get_bool("empty"), Some(false));
    assert_eq!(as_i64(&index_json, "commit_count"), 3);
    let coverage = index_json.get("coverage").expect("coverage object");
    assert_eq!(coverage.get_bool("measured"), Some(false));
    assert_eq!(coverage.get_i64("measured_anchors"), Some(0));
    assert!(coverage.get_i64("total_anchors").unwrap() > 0);

    let (status, _, body) = fetch(&addr, "/api/timeline?resolution=7d");
    assert_eq!(status, 200);
    let timeline = parse_json(&body);
    assert_eq!(as_str(&timeline, "resolution"), "7d");
    assert_eq!(as_i64(&timeline, "count"), 2);
    let anchors = timeline.get_array("anchors").expect("anchors");
    assert_eq!(anchors.len(), 2);
    assert_eq!(as_str(&anchors[0], "sha"), fx.c2);
    assert_eq!(as_str(&anchors[1], "sha"), fx.c3);
    assert_eq!(anchors[0].get_bool("is_genesis"), Some(true));
    assert_eq!(anchors[0].get_bool("measurement_gap"), Some(true));
    let parents = anchors[1].get_array("parents").expect("parents");
    assert_eq!(parents.len(), 1);
    assert_eq!(parents[0].as_str(), Some(fx.c2.as_str()));
    let bursts = timeline.get_array("bursts").expect("bursts");
    assert_eq!(bursts.len(), 2);
    assert_eq!(as_i64(&bursts[0], "commit_count"), 2);

    let as_of = C1_TS + 10_000;
    let (status, _, body) = fetch(
        &addr,
        &format!("/api/state?as_of={as_of}&resolution=7d&mode=settled"),
    );
    assert_eq!(status, 200);
    let settled = parse_json(&body);
    assert_eq!(as_str(&settled, "mode"), "settled");
    assert_eq!(as_str(&settled, "sha"), fx.c2);
    assert_eq!(as_i64(&settled, "state_ts"), C2_TS);
    assert_eq!(settled.get_bool("measurement_gap"), Some(true));

    let (status, _, body) = fetch(
        &addr,
        &format!("/api/state?as_of={as_of}&resolution=7d&mode=exact"),
    );
    assert_eq!(status, 200);
    let exact = parse_json(&body);
    assert_eq!(as_str(&exact, "mode"), "exact");
    assert_eq!(as_str(&exact, "sha"), fx.c1);
    assert_eq!(as_i64(&exact, "state_ts"), C1_TS);
    assert_eq!(exact.get("period_start"), Some(&Value::Null));

    let (status, _, body) = fetch(&addr, "/api/state?mode=nope");
    assert_eq!(status, 400);
    assert!(parse_json(&body).get_str("error").is_some());
}

#[test]
fn demo_no_open_serves_loopback_viewer() {
    let fx = fixture("demo");
    build(&fx);

    let mut child = Command::new(env!("CARGO_BIN_EXE_grail"))
        .current_dir(fx.temp.path())
        .args(["demo", "--no-open"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn grail demo");

    let stdout = child.stdout.take().expect("demo stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let mut url = None;
    while reader.read_line(&mut line).unwrap_or(0) > 0 {
        if let Some(token) = line
            .split_whitespace()
            .find(|token| token.starts_with("http://127.0.0.1:"))
        {
            url = Some(token.trim_end_matches('/').to_string());
            break;
        }
        line.clear();
    }
    let url = url.expect("demo should print loopback URL");
    let addr = url.strip_prefix("http://").expect("http url");
    let (status, _, body) = fetch(addr, "/api/index");
    assert_eq!(status, 200);
    assert_eq!(as_str(&parse_json(&body), "repo"), "viewer-repo");

    let _ = child.kill();
    let _ = child.wait();
}
