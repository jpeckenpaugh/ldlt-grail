#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(label: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "grail-test-{}-{}-{}",
            std::process::id(),
            label,
            id
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub fn run_git(dir: &Path, args: &[&str]) -> String {
    run_git_env(dir, args, &[])
}

pub fn run_git_env(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> String {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Grail Tester")
        .env("GIT_AUTHOR_EMAIL", "grail@example.com")
        .env("GIT_COMMITTER_NAME", "Grail Tester")
        .env("GIT_COMMITTER_EMAIL", "grail@example.com");
    for (key, value) in envs {
        cmd.env(key, value);
    }
    let out = cmd.output().expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed ({})\nstdout: {}\nstderr: {}",
        args,
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

pub fn init_repo(path: &Path) {
    fs::create_dir_all(path).expect("create repo dir");
    run_git(path, &["init", "-q", "-b", "main"]);
    run_git(path, &["config", "user.name", "Grail Tester"]);
    run_git(path, &["config", "user.email", "grail@example.com"]);
    run_git(path, &["config", "commit.gpgsign", "false"]);
}

pub fn commit_empty(path: &Path, message: &str, author_ts: i64, committer_ts: i64) -> String {
    let author = format!("@{author_ts} +0000");
    let committer = format!("@{committer_ts} +0000");
    run_git_env(
        path,
        &["commit", "-q", "--allow-empty", "-m", message],
        &[
            ("GIT_AUTHOR_DATE", &author),
            ("GIT_COMMITTER_DATE", &committer),
        ],
    );
    run_git(path, &["rev-parse", "HEAD"]).trim().to_string()
}

pub fn commit_file(
    path: &Path,
    file: &str,
    contents: &str,
    message: &str,
    author_ts: i64,
    committer_ts: i64,
) -> String {
    fs::write(path.join(file), contents).expect("write file");
    run_git(path, &["add", file]);
    let author = format!("@{author_ts} +0000");
    let committer = format!("@{committer_ts} +0000");
    run_git_env(
        path,
        &["commit", "-q", "-m", message],
        &[
            ("GIT_AUTHOR_DATE", &author),
            ("GIT_COMMITTER_DATE", &committer),
        ],
    );
    run_git(path, &["rev-parse", "HEAD"]).trim().to_string()
}

pub fn grail(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_grail"))
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run grail")
}

pub fn stdout_json(output: &Output) -> grail::json::Value {
    assert!(
        output.status.success(),
        "grail failed: {}\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    grail::json::parse(&text).expect("valid JSON output")
}
