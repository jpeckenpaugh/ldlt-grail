//! GRAIL native host and CLI.

use std::env;
use std::path::Path;
use std::process::ExitCode;

use grail_core::{QueryMode, Resolution};

use grail::json::{self, Value};
use grail::store::{self, Index, RepositoryIndex};
use grail::time::{epoch_to_date, epoch_to_iso, parse_time};

const HELP: &str = "\
GRAIL — Git Repository Anchor Index Layer

Usage:
  grail build [PATH] [--manifest FILE] [--horizon UTC] [--locked LOCK]
  grail demo [--no-open]
  grail timeline [--repo NAME] [--resolution RES] [--json]
  grail state [--repo NAME] [--as-of UTC] [--resolution RES] [--mode MODE] [--json]
  grail --help

Resolutions: 1h, 1d, 2d, 7d, 30d, 90d (default: 7d)
Query modes: settled, exact (default: settled)

Local builds write PATH/.grail/index.json. Manifest builds write a frozen
lock manifest next to the cohort manifest (NAME.toml -> NAME.lock.json) and
--locked replays the recorded selection. `timeline` and `state` read the
nearest .grail/index.json from the current directory upward.
";

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Help,
    Build(BuildArgs),
    Demo(DemoArgs),
    Timeline(TimelineArgs),
    State(StateArgs),
}

#[derive(Debug, Default, PartialEq, Eq)]
struct BuildArgs {
    path: Option<String>,
    manifest: Option<String>,
    horizon: Option<String>,
    locked: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct DemoArgs {
    no_open: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct TimelineArgs {
    repo: Option<String>,
    resolution: Resolution,
    json: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct StateArgs {
    repo: Option<String>,
    as_of: Option<String>,
    resolution: Resolution,
    mode: QueryMode,
    json: bool,
}

impl Default for TimelineArgs {
    fn default() -> Self {
        Self {
            repo: None,
            resolution: Resolution::Day7,
            json: false,
        }
    }
}

impl Default for StateArgs {
    fn default() -> Self {
        Self {
            repo: None,
            as_of: None,
            resolution: Resolution::Day7,
            mode: QueryMode::Settled,
            json: false,
        }
    }
}

fn parse_args<I>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = String>,
{
    let mut iter = args.into_iter();
    let Some(subcommand) = iter.next() else {
        return Ok(Command::Help);
    };

    match subcommand.as_str() {
        "-h" | "--help" | "help" => Ok(Command::Help),
        "build" => parse_build(iter),
        "demo" => parse_demo(iter),
        "timeline" => parse_timeline(iter),
        "state" => parse_state(iter),
        other => Err(format!("unknown subcommand: {other}")),
    }
}

fn next_value<I>(iter: &mut I, flag: &str) -> Result<String, String>
where
    I: Iterator<Item = String>,
{
    iter.next()
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn parse_build<I>(mut iter: I) -> Result<Command, String>
where
    I: Iterator<Item = String>,
{
    let mut out = BuildArgs::default();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--manifest" => out.manifest = Some(next_value(&mut iter, "--manifest")?),
            "--horizon" => out.horizon = Some(next_value(&mut iter, "--horizon")?),
            "--locked" => out.locked = Some(next_value(&mut iter, "--locked")?),
            value if value.starts_with('-') => {
                return Err(format!("unknown build option: {value}"));
            }
            value => {
                if out.path.is_some() {
                    return Err(format!("unexpected extra build path: {value}"));
                }
                out.path = Some(value.to_string());
            }
        }
    }
    Ok(Command::Build(out))
}

fn parse_demo<I>(mut iter: I) -> Result<Command, String>
where
    I: Iterator<Item = String>,
{
    let mut out = DemoArgs::default();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--no-open" => out.no_open = true,
            other => return Err(format!("unknown demo option: {other}")),
        }
    }
    Ok(Command::Demo(out))
}

fn parse_timeline<I>(mut iter: I) -> Result<Command, String>
where
    I: Iterator<Item = String>,
{
    let mut out = TimelineArgs::default();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--repo" => out.repo = Some(next_value(&mut iter, "--repo")?),
            "--resolution" => {
                let value = next_value(&mut iter, "--resolution")?;
                let parsed: Resolution = value
                    .parse()
                    .map_err(|e: grail_core::ParseResolutionError| e.to_string())?;
                out.resolution = parsed;
            }
            "--json" => out.json = true,
            other => return Err(format!("unknown timeline option: {other}")),
        }
    }
    Ok(Command::Timeline(out))
}

fn parse_state<I>(mut iter: I) -> Result<Command, String>
where
    I: Iterator<Item = String>,
{
    let mut out = StateArgs::default();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--repo" => out.repo = Some(next_value(&mut iter, "--repo")?),
            "--as-of" => out.as_of = Some(next_value(&mut iter, "--as-of")?),
            "--resolution" => {
                let value = next_value(&mut iter, "--resolution")?;
                let parsed: Resolution = value
                    .parse()
                    .map_err(|e: grail_core::ParseResolutionError| e.to_string())?;
                out.resolution = parsed;
            }
            "--mode" => {
                let value = next_value(&mut iter, "--mode")?;
                let parsed: QueryMode = value
                    .parse()
                    .map_err(|e: grail_core::ParseQueryModeError| e.to_string())?;
                out.mode = parsed;
            }
            "--json" => out.json = true,
            other => return Err(format!("unknown state option: {other}")),
        }
    }
    Ok(Command::State(out))
}

fn run(command: Command) -> Result<(), String> {
    match command {
        Command::Help => {
            print!("{HELP}");
            Ok(())
        }
        Command::Build(args) => run_build(args),
        Command::Demo(args) => run_demo(args),
        Command::Timeline(args) => run_timeline(args),
        Command::State(args) => run_state(args),
    }
}

fn save_combined_index(repositories: &[RepositoryIndex]) -> Result<(), String> {
    if repositories.is_empty() {
        return Ok(());
    }
    let cwd = env::current_dir().map_err(|e| format!("failed to get current directory: {e}"))?;
    let cwd = cwd.canonicalize().unwrap_or(cwd);
    let mut index = Index::empty();
    index.repositories = repositories.to_vec();
    let path = store::index_path_for(&cwd);
    index.save(&path)?;
    for repo in repositories {
        let repo_index = store::index_path_for(Path::new(&repo.path));
        store::sync_graph_store(&repo_index, &path)?;
    }
    Ok(())
}

fn run_build(args: BuildArgs) -> Result<(), String> {
    if args.locked.is_some() && (args.manifest.is_some() || args.path.is_some()) {
        return Err(
            "--locked cannot be combined with --manifest or a local repository path".to_string(),
        );
    }
    if args.manifest.is_some() && args.path.is_some() {
        return Err("--manifest cannot be combined with a local repository path".to_string());
    }
    if let Some(lock_path) = args.locked {
        if args.horizon.is_some() {
            return Err(
                "--horizon cannot override the frozen horizon in --locked replay".to_string(),
            );
        }
        let path = Path::new(&lock_path);
        let outcome = grail::manifest::replay_locked(path)?;
        for warning in &outcome.warnings {
            eprintln!("warning: {warning}");
        }
        save_combined_index(&outcome.repositories)?;
        println!(
            "replayed locked cohort {}: {}/{} repositories available, horizon {} -> {}",
            lock_path,
            outcome.repositories.len(),
            outcome.lock.repositories.len(),
            epoch_to_iso(outcome.lock.horizon_ts),
            path.display()
        );
        return Ok(());
    }
    if let Some(manifest_path) = args.manifest {
        let horizon_override = match args.horizon.as_deref() {
            Some(value) => Some(parse_time(value)?),
            None => None,
        };
        let path = Path::new(&manifest_path);
        let outcome = grail::manifest::build_from_manifest(path, horizon_override)?;
        for warning in &outcome.warnings {
            eprintln!("warning: {warning}");
        }
        save_combined_index(&outcome.repositories)?;
        println!(
            "built cohort manifest {}: {}/{} repositories available, horizon {} -> lock {}",
            manifest_path,
            outcome.repositories.len(),
            outcome.lock.repositories.len(),
            epoch_to_iso(outcome.lock.horizon_ts),
            outcome.lock_path.display()
        );
        return Ok(());
    }
    let target = args.path.unwrap_or_else(|| ".".to_string());
    let horizon_ts = store::parse_horizon(args.horizon.as_deref(), grail::time::now_ts())?;
    let (index_path, repository, history) = store::build_and_save(Path::new(&target), horizon_ts)?;

    // When invoked from outside the repository, also make the index available
    // to queries run from the invocation directory.
    if let Ok(cwd) = env::current_dir() {
        let cwd = cwd.canonicalize().unwrap_or(cwd);
        if cwd != history.root && !cwd.starts_with(&history.root) {
            let cwd_path = store::index_path_for(&cwd);
            if let Err(err) = Index::save_repository(&cwd_path, repository.clone()) {
                eprintln!(
                    "warning: failed to update working-directory index {}: {err}",
                    cwd_path.display()
                );
            } else if let Err(err) = store::sync_graph_store(&index_path, &cwd_path) {
                eprintln!(
                    "warning: failed to mirror graph artifacts into {}: {err}",
                    cwd_path.display()
                );
            }
        }
    }

    let anchors = repository
        .resolution_index(Resolution::Day7)
        .map(|r| r.anchors.len())
        .unwrap_or(0);
    let mut flags = Vec::new();
    if repository.shallow {
        flags.push("shallow");
    }
    if repository.empty {
        flags.push("empty");
    }
    let flag_text = if flags.is_empty() {
        String::new()
    } else {
        format!(" [{}]", flags.join(","))
    };
    println!(
        "built {} at {}: {} commits, {} anchors (7d), horizon {}{} -> {}",
        repository.name,
        repository.path,
        repository.revisions.len(),
        anchors,
        epoch_to_iso(repository.horizon_ts),
        flag_text,
        index_path.display()
    );
    if repository.shallow {
        eprintln!(
            "warning: {} has shallow history; the index only covers available commits",
            repository.name
        );
    }
    if repository.empty {
        eprintln!(
            "warning: {} has empty history (no commits on HEAD)",
            repository.name
        );
    }
    Ok(())
}

fn load_index() -> Result<Index, String> {
    let cwd = env::current_dir().map_err(|e| format!("failed to get current directory: {e}"))?;
    let path = store::find_index_path(&cwd)?;
    Index::load(&path)
}

fn run_demo(args: DemoArgs) -> Result<(), String> {
    let index = load_index()?;
    if index.repositories.is_empty() {
        return Err("index contains no repositories; run 'grail build <path>' first".to_string());
    }
    grail::viewer::serve_index(index, !args.no_open)
}

fn sha_for_revision(repo: &RepositoryIndex, id: grail_core::RevisionId) -> String {
    repo.revision_by_id(id)
        .map(|r| r.sha.clone())
        .unwrap_or_default()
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

fn run_timeline(args: TimelineArgs) -> Result<(), String> {
    let store_index = load_index()?;
    let repo = store_index.select_repo(args.repo.as_deref())?;
    let core_index = repo.core_index(args.resolution);

    if args.json {
        let mut items = Vec::with_capacity(core_index.anchors().len());
        for anchor in core_index.anchors() {
            let sha = sha_for_revision(repo, anchor.revision);
            let commits = core_index
                .bursts()
                .get(anchor.burst_index)
                .map(|b| b.commit_count as i64)
                .unwrap_or(0);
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
            ]));
        }
        let payload = json::obj(vec![
            ("schema", json::s(store::INDEX_SCHEMA)),
            ("repo", json::s(&repo.name)),
            ("slug", json::s(&repo.slug)),
            ("path", json::s(&repo.path)),
            ("shallow", json::b(repo.shallow)),
            ("empty", json::b(repo.empty)),
            ("horizon", json::s(&epoch_to_iso(repo.horizon_ts))),
            ("horizon_ts", json::i(repo.horizon_ts)),
            ("resolution", json::s(args.resolution.as_str())),
            ("resolution_s", json::i(args.resolution.seconds())),
            ("count", json::i(items.len() as i64)),
            ("anchors", json::arr(items)),
        ]);
        print!("{}", json::stringify_compact(&payload));
        println!();
    } else {
        for anchor in core_index.anchors() {
            let sha = sha_for_revision(repo, anchor.revision);
            let commits = core_index
                .bursts()
                .get(anchor.burst_index)
                .map(|b| b.commit_count)
                .unwrap_or(0);
            let mark = if anchor.is_genesis { "*" } else { " " };
            println!(
                "{} {} .. {}  settled {}  {}  commits={}  {}",
                mark,
                epoch_to_date(anchor.period_start_ts),
                epoch_to_date(anchor.period_end_ts),
                epoch_to_date(anchor.state_ts),
                sha,
                commits,
                repo.name
            );
        }
    }
    Ok(())
}

fn run_state(args: StateArgs) -> Result<(), String> {
    let store_index = load_index()?;
    let repo = store_index.select_repo(args.repo.as_deref())?;
    let core_index = repo.core_index(args.resolution);
    let default_as_of = core_index
        .anchors()
        .last()
        .map(|a| a.state_ts)
        .unwrap_or(repo.horizon_ts);
    let as_of_ts = match args.as_of.as_deref() {
        Some(value) => parse_time(value)?,
        None => default_as_of,
    };
    let resolved = core_index.resolve(as_of_ts, args.mode).ok_or_else(|| {
        format!(
            "no {} state for {} at {} (resolution {})",
            args.mode,
            repo.name,
            epoch_to_iso(as_of_ts),
            args.resolution
        )
    })?;
    let revision = repo.revision_by_id(resolved.revision).ok_or_else(|| {
        format!(
            "index is missing the SHA mapping for revision {}",
            resolved.revision
        )
    })?;

    let commits = core_index
        .anchors()
        .iter()
        .find(|a| a.revision == resolved.revision && a.state_ts == resolved.state_ts)
        .and_then(|a| core_index.bursts().get(a.burst_index))
        .map(|b| b.commit_count as i64);

    if args.json {
        let payload = json::obj(vec![
            ("schema", json::s(store::INDEX_SCHEMA)),
            ("repo", json::s(&repo.name)),
            ("slug", json::s(&repo.slug)),
            ("path", json::s(&repo.path)),
            ("shallow", json::b(repo.shallow)),
            ("empty", json::b(repo.empty)),
            ("as_of", json::s(&epoch_to_iso(as_of_ts))),
            ("as_of_ts", json::i(as_of_ts)),
            ("resolution", json::s(args.resolution.as_str())),
            ("resolution_s", json::i(args.resolution.seconds())),
            ("mode", json::s(resolved.mode.as_str())),
            ("sha", json::s(&revision.sha)),
            ("short", json::s(&store::short_sha(&revision.sha))),
            ("revision_id", json::i(revision.id as i64)),
            ("state", json::s(&epoch_to_iso(resolved.state_ts))),
            ("state_ts", json::i(resolved.state_ts)),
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
        ]);
        print!("{}", json::stringify_compact(&payload));
        println!();
    } else {
        println!(
            "{} @ {} -> {} ({}, state {})",
            repo.name,
            epoch_to_iso(as_of_ts),
            revision.sha,
            resolved.mode,
            epoch_to_iso(resolved.state_ts)
        );
        match (resolved.period_start_ts, resolved.period_end_ts) {
            (Some(start), Some(end)) => {
                println!("period: {} .. {}", epoch_to_iso(start), epoch_to_iso(end));
            }
            _ => println!("period: exact revision"),
        }
        println!("genesis: {}", resolved.is_genesis);
        if let Some(count) = commits {
            println!("commits: {count}");
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let parsed = parse_args(env::args().skip(1));
    match parsed {
        Ok(Command::Help) => {
            print!("{HELP}");
            ExitCode::SUCCESS
        }
        Ok(command) => match run(command) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Err(err) => {
            eprintln!("error: {err}\n\n{HELP}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Command, String> {
        parse_args(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn parses_build_variants() {
        assert_eq!(
            parse(&["build", "."]).unwrap(),
            Command::Build(BuildArgs {
                path: Some(".".into()),
                ..Default::default()
            })
        );
        assert_eq!(
            parse(&[
                "build",
                "--manifest",
                "lodolite.toml",
                "--horizon",
                "2026-12-06T00:00:00Z"
            ])
            .unwrap(),
            Command::Build(BuildArgs {
                path: None,
                manifest: Some("lodolite.toml".into()),
                horizon: Some("2026-12-06T00:00:00Z".into()),
                locked: None,
            })
        );
        assert!(parse(&["build", "--locked", "lodolite.lock.json"]).is_ok());
    }

    #[test]
    fn parses_demo_flags() {
        assert_eq!(
            parse(&["demo", "--no-open"]).unwrap(),
            Command::Demo(DemoArgs { no_open: true })
        );
    }

    #[test]
    fn parses_timeline_and_state() {
        assert_eq!(
            parse(&[
                "timeline",
                "--repo",
                "ldlt-gpu",
                "--resolution",
                "7d",
                "--json"
            ])
            .unwrap(),
            Command::Timeline(TimelineArgs {
                repo: Some("ldlt-gpu".into()),
                resolution: Resolution::Day7,
                json: true,
            })
        );
        assert_eq!(
            parse(&[
                "state",
                "--repo",
                "ldlt-gpu",
                "--as-of",
                "2026-12-06T00:00:00Z",
                "--mode",
                "exact",
                "--json",
            ])
            .unwrap(),
            Command::State(StateArgs {
                repo: Some("ldlt-gpu".into()),
                as_of: Some("2026-12-06T00:00:00Z".into()),
                resolution: Resolution::Day7,
                mode: QueryMode::Exact,
                json: true,
            })
        );
    }

    #[test]
    fn rejects_unknown_subcommand_and_option() {
        assert!(parse(&["frobnicate"]).is_err());
        assert!(parse(&["state", "--mode", "fuzzy"]).is_err());
        assert!(parse(&["timeline", "--resolution", "3d"]).is_err());
    }
}
