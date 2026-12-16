//! Portable temporal state machine for GRAIL.
//!
//! This crate contains no Git I/O, networking or storage code. Hosts map their
//! native revision identifiers (for example commit SHAs) to [`RevisionId`]s and
//! supply commit timestamps in Unix seconds UTC.
//!
//! The burst and anchor rules follow GRAIL's decisions:
//! - commits are ordered by `(committer_ts, revision_id)` (D001);
//! - a gap `>= resolution` starts a new burst (D002);
//! - each burst settles into one anchor at its last commit (D003);
//! - anchor periods tile, including the opening burst (D004).

#![forbid(unsafe_code)]

use std::fmt;
use std::str::FromStr;

/// Opaque integer revision identifier assigned by the host.
///
/// The host owns the mapping between these IDs and native Git identities
/// (commit SHAs, refs and ancestry traversal policy).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RevisionId(pub u64);

impl RevisionId {
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

impl From<u64> for RevisionId {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl fmt::Display for RevisionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// One revision observed at a point in time (Unix seconds UTC).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Revision {
    pub id: RevisionId,
    /// Commit time used for ordering and burst detection (D001).
    pub committer_ts: i64,
    /// Author time retained alongside committer time (D001).
    pub author_ts: i64,
}

impl Revision {
    pub const fn new(id: RevisionId, committer_ts: i64, author_ts: i64) -> Self {
        Self {
            id,
            committer_ts,
            author_ts,
        }
    }
}

/// The supported user-facing burst resolutions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Resolution {
    Hour1,
    Day1,
    Day2,
    Day7,
    Day30,
    Day90,
}

impl Resolution {
    pub const ALL: [Resolution; 6] = [
        Resolution::Hour1,
        Resolution::Day1,
        Resolution::Day2,
        Resolution::Day7,
        Resolution::Day30,
        Resolution::Day90,
    ];

    /// Resolution length in seconds.
    pub const fn seconds(self) -> i64 {
        match self {
            Resolution::Hour1 => 3_600,
            Resolution::Day1 => 86_400,
            Resolution::Day2 => 172_800,
            Resolution::Day7 => 604_800,
            Resolution::Day30 => 2_592_000,
            Resolution::Day90 => 7_776_000,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Resolution::Hour1 => "1h",
            Resolution::Day1 => "1d",
            Resolution::Day2 => "2d",
            Resolution::Day7 => "7d",
            Resolution::Day30 => "30d",
            Resolution::Day90 => "90d",
        }
    }
}

impl fmt::Display for Resolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseResolutionError(pub String);

impl fmt::Display for ParseResolutionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unsupported resolution {:?}; expected one of: 1h, 1d, 2d, 7d, 30d, 90d",
            self.0
        )
    }
}

impl std::error::Error for ParseResolutionError {}

impl FromStr for Resolution {
    type Err = ParseResolutionError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "1h" => Ok(Resolution::Hour1),
            "1d" => Ok(Resolution::Day1),
            "2d" => Ok(Resolution::Day2),
            "7d" => Ok(Resolution::Day7),
            "30d" => Ok(Resolution::Day30),
            "90d" => Ok(Resolution::Day90),
            other => Err(ParseResolutionError(other.to_string())),
        }
    }
}

/// How a query resolves an instant in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QueryMode {
    /// Selects the settled anchor whose tiling period contains the instant.
    /// Inside the opening burst this can postdate the requested instant (D004).
    Settled,
    /// Selects the latest eligible revision at or before the instant under the
    /// host's recorded traversal policy. It never selects a later revision.
    Exact,
}

impl QueryMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            QueryMode::Settled => "settled",
            QueryMode::Exact => "exact",
        }
    }
}

impl fmt::Display for QueryMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseQueryModeError(pub String);

impl fmt::Display for ParseQueryModeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unsupported query mode {:?}; expected one of: settled, exact",
            self.0
        )
    }
}

impl std::error::Error for ParseQueryModeError {}

impl FromStr for QueryMode {
    type Err = ParseQueryModeError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "settled" => Ok(QueryMode::Settled),
            "exact" => Ok(QueryMode::Exact),
            other => Err(ParseQueryModeError(other.to_string())),
        }
    }
}

/// A contiguous group of revisions whose consecutive gaps are below the
/// resolution. A new burst starts when the gap is `>= resolution` (D002).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Burst {
    pub started_ts: i64,
    pub ended_ts: i64,
    pub commit_count: usize,
    pub first_revision: RevisionId,
    pub last_revision: RevisionId,
}

/// The settled state at the end of a burst. Periods tile time (D003, D004).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Anchor {
    pub revision: RevisionId,
    /// Burst end, when the anchor's state settled.
    pub state_ts: i64,
    /// Inclusive start of the period this anchor covers.
    pub period_start_ts: i64,
    /// Exclusive end of the period this anchor covers.
    pub period_end_ts: i64,
    pub is_genesis: bool,
    pub burst_index: usize,
}

/// Result of resolving an instant in a given query mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedState {
    pub mode: QueryMode,
    pub as_of_ts: i64,
    pub revision: RevisionId,
    /// Commit time for exact queries, anchor settle time for settled queries.
    pub state_ts: i64,
    pub period_start_ts: Option<i64>,
    pub period_end_ts: Option<i64>,
    pub is_genesis: bool,
}

/// Temporal index for one repository at one resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemporalIndex {
    resolution: Resolution,
    horizon_ts: i64,
    revisions: Vec<Revision>,
    bursts: Vec<Burst>,
    anchors: Vec<Anchor>,
}

impl TemporalIndex {
    /// Builds bursts and anchors from host-supplied revisions.
    ///
    /// Revisions are ordered by `(committer_ts, id)` so tie breaking is stable
    /// regardless of input order.
    pub fn build(revisions: &[Revision], resolution: Resolution, horizon_ts: i64) -> Self {
        let mut ordered = revisions.to_vec();
        ordered.sort_by_key(|r| (r.committer_ts, r.id));

        let bursts = build_bursts(&ordered, resolution.seconds());
        let anchors = build_anchors(&bursts, &ordered, horizon_ts);

        Self {
            resolution,
            horizon_ts,
            revisions: ordered,
            bursts,
            anchors,
        }
    }

    pub const fn resolution(&self) -> Resolution {
        self.resolution
    }

    pub const fn horizon_ts(&self) -> i64 {
        self.horizon_ts
    }

    /// Revisions in deterministic chronological order.
    pub fn revisions(&self) -> &[Revision] {
        &self.revisions
    }

    pub fn bursts(&self) -> &[Burst] {
        &self.bursts
    }

    pub fn anchors(&self) -> &[Anchor] {
        &self.anchors
    }

    /// Resolves `as_of_ts` in the requested mode.
    pub fn resolve(&self, as_of_ts: i64, mode: QueryMode) -> Option<ResolvedState> {
        match mode {
            QueryMode::Settled => self.query_settled(as_of_ts),
            QueryMode::Exact => self.query_exact(as_of_ts),
        }
    }

    /// Returns the settled anchor whose period contains `as_of_ts`.
    pub fn query_settled(&self, as_of_ts: i64) -> Option<ResolvedState> {
        let anchor = self
            .anchors
            .iter()
            .find(|a| a.period_start_ts <= as_of_ts && as_of_ts < a.period_end_ts)?;

        Some(ResolvedState {
            mode: QueryMode::Settled,
            as_of_ts,
            revision: anchor.revision,
            state_ts: anchor.state_ts,
            period_start_ts: Some(anchor.period_start_ts),
            period_end_ts: Some(anchor.period_end_ts),
            is_genesis: anchor.is_genesis,
        })
    }

    /// Returns the latest revision at or before `as_of_ts`.
    pub fn query_exact(&self, as_of_ts: i64) -> Option<ResolvedState> {
        let revision = self
            .revisions
            .iter()
            .rev()
            .find(|r| r.committer_ts <= as_of_ts)?;

        Some(ResolvedState {
            mode: QueryMode::Exact,
            as_of_ts,
            revision: revision.id,
            state_ts: revision.committer_ts,
            period_start_ts: None,
            period_end_ts: None,
            is_genesis: false,
        })
    }
}

fn build_bursts(ordered: &[Revision], resolution_s: i64) -> Vec<Burst> {
    if ordered.is_empty() {
        return Vec::new();
    }

    let mut bursts = Vec::new();
    let mut start = 0usize;

    for i in 1..ordered.len() {
        let gap = ordered[i].committer_ts - ordered[i - 1].committer_ts;
        if gap >= resolution_s {
            bursts.push(close_burst(&ordered[start..i]));
            start = i;
        }
    }
    bursts.push(close_burst(&ordered[start..]));

    bursts
}

fn close_burst(group: &[Revision]) -> Burst {
    let first = group[0];
    let last = group[group.len() - 1];
    Burst {
        started_ts: first.committer_ts,
        ended_ts: last.committer_ts,
        commit_count: group.len(),
        first_revision: first.id,
        last_revision: last.id,
    }
}

fn build_anchors(bursts: &[Burst], ordered: &[Revision], horizon_ts: i64) -> Vec<Anchor> {
    if bursts.is_empty() {
        return Vec::new();
    }
    let first_commit_ts = ordered[0].committer_ts;
    let mut anchors = Vec::with_capacity(bursts.len());

    for (i, burst) in bursts.iter().enumerate() {
        let state_ts = burst.ended_ts;
        let period_start_ts = if i == 0 { first_commit_ts } else { state_ts };
        let period_end_ts = if i + 1 < bursts.len() {
            bursts[i + 1].ended_ts
        } else if horizon_ts > state_ts {
            horizon_ts
        } else {
            state_ts + 1
        };

        anchors.push(Anchor {
            revision: burst.last_revision,
            state_ts,
            period_start_ts,
            period_end_ts,
            is_genesis: i == 0,
            burst_index: i,
        });
    }

    anchors
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rev(id: u64, ts: i64) -> Revision {
        Revision::new(RevisionId(id), ts, ts)
    }

    #[test]
    fn resolutions_expose_expected_seconds_and_tokens() {
        let expected = [
            (Resolution::Hour1, "1h", 3_600),
            (Resolution::Day1, "1d", 86_400),
            (Resolution::Day2, "2d", 172_800),
            (Resolution::Day7, "7d", 604_800),
            (Resolution::Day30, "30d", 2_592_000),
            (Resolution::Day90, "90d", 7_776_000),
        ];
        for (resolution, token, seconds) in expected {
            assert_eq!(resolution.as_str(), token);
            assert_eq!(resolution.seconds(), seconds);
            assert_eq!(token.parse::<Resolution>().unwrap(), resolution);
        }
        assert_eq!(" 7D ".parse::<Resolution>().unwrap(), Resolution::Day7);
        assert!("3d".parse::<Resolution>().is_err());
        assert!("1w".parse::<Resolution>().is_err());
    }

    #[test]
    fn query_modes_parse_and_label() {
        assert_eq!("settled".parse::<QueryMode>().unwrap(), QueryMode::Settled);
        assert_eq!("EXACT".parse::<QueryMode>().unwrap(), QueryMode::Exact);
        assert_eq!(QueryMode::Settled.as_str(), "settled");
        assert_eq!(QueryMode::Exact.as_str(), "exact");
        assert!("latest".parse::<QueryMode>().is_err());
    }

    #[test]
    fn equal_threshold_gap_starts_a_new_burst() {
        let revisions = [rev(1, 0), rev(2, 3_599), rev(3, 3_599 + 3_600)];
        let index = TemporalIndex::build(&revisions, Resolution::Hour1, 10_000);

        assert_eq!(index.bursts().len(), 2);
        assert_eq!(index.bursts()[0].commit_count, 2);
        assert_eq!(index.bursts()[0].started_ts, 0);
        assert_eq!(index.bursts()[0].ended_ts, 3_599);
        assert_eq!(index.bursts()[1].commit_count, 1);
        assert_eq!(index.bursts()[1].started_ts, 7_199);
    }

    #[test]
    fn gap_below_threshold_stays_in_one_burst() {
        let revisions = [rev(1, 0), rev(2, 3_599)];
        let index = TemporalIndex::build(&revisions, Resolution::Hour1, 10_000);
        assert_eq!(index.bursts().len(), 1);
        assert_eq!(index.anchors().len(), 1);
        assert_eq!(index.anchors()[0].revision, RevisionId(2));
    }

    #[test]
    fn anchors_are_last_commit_of_each_burst_and_periods_tile() {
        let revisions = [
            rev(3, 20_000),
            rev(1, 0), // unsorted input
            rev(2, 1_000),
            rev(4, 120_000),
        ];
        let index = TemporalIndex::build(&revisions, Resolution::Day1, 200_000);

        assert_eq!(index.revisions()[0].id, RevisionId(1));
        assert_eq!(index.bursts().len(), 2);
        assert_eq!(index.anchors().len(), 2);

        let a0 = index.anchors()[0];
        assert_eq!(a0.revision, RevisionId(3));
        assert_eq!(a0.state_ts, 20_000);
        assert_eq!(a0.period_start_ts, 0);
        assert_eq!(a0.period_end_ts, 120_000);
        assert!(a0.is_genesis);

        let a1 = index.anchors()[1];
        assert_eq!(a1.revision, RevisionId(4));
        assert_eq!(a1.period_start_ts, 120_000);
        assert_eq!(a1.period_end_ts, 200_000);
        assert!(!a1.is_genesis);
    }

    #[test]
    fn opening_burst_settled_query_returns_settled_state() {
        let revisions = [rev(1, 1_000), rev(2, 5_000)];
        let index = TemporalIndex::build(&revisions, Resolution::Day1, 10_000);

        // Query inside the opening burst still returns the burst's settled state.
        let state = index.query_settled(2_000).unwrap();
        assert_eq!(state.mode, QueryMode::Settled);
        assert_eq!(state.revision, RevisionId(2));
        assert_eq!(state.state_ts, 5_000);
        assert_eq!(state.period_start_ts, Some(1_000));
        assert_eq!(state.period_end_ts, Some(10_000));
        assert!(state.is_genesis);

        // Exact query does not leak the future commit.
        let exact = index.query_exact(2_000).unwrap();
        assert_eq!(exact.mode, QueryMode::Exact);
        assert_eq!(exact.revision, RevisionId(1));
        assert_eq!(exact.state_ts, 1_000);
        assert_eq!(exact.period_start_ts, None);
    }

    #[test]
    fn settled_period_boundaries_are_half_open() {
        let revisions = [rev(1, 0), rev(2, 100_000 + 86_400)];
        let index = TemporalIndex::build(&revisions, Resolution::Day1, 300_000);

        // The first period runs until the next anchor settles, not until the
        // next burst starts.
        assert_eq!(index.query_settled(0).unwrap().revision, RevisionId(1));
        assert_eq!(
            index.query_settled(186_400 - 1).unwrap().revision,
            RevisionId(1)
        );
        // period_end is exclusive: at the next anchor's settle time it applies.
        assert_eq!(
            index.query_settled(186_400).unwrap().revision,
            RevisionId(2)
        );
        assert!(index.query_settled(-1).is_none());
        assert!(index.query_settled(300_000).is_none());
    }

    #[test]
    fn exact_query_selects_latest_revision_at_or_before_instant() {
        let revisions = [rev(1, 0), rev(2, 50), rev(3, 50), rev(4, 101)];
        let index = TemporalIndex::build(&revisions, Resolution::Day1, 1_000);

        assert!(index.query_exact(-1).is_none());
        assert_eq!(index.query_exact(0).unwrap().revision, RevisionId(1));
        // Equal timestamps use the higher revision id deterministically.
        assert_eq!(index.query_exact(50).unwrap().revision, RevisionId(3));
        assert_eq!(index.query_exact(100).unwrap().revision, RevisionId(3));
        assert_eq!(index.query_exact(101).unwrap().revision, RevisionId(4));
    }

    #[test]
    fn empty_repository_has_no_states() {
        let index = TemporalIndex::build(&[], Resolution::Day7, 1_000);
        assert!(index.bursts().is_empty());
        assert!(index.anchors().is_empty());
        assert!(index.resolve(0, QueryMode::Settled).is_none());
        assert!(index.resolve(0, QueryMode::Exact).is_none());
    }

    #[test]
    fn horizon_not_after_last_settle_gives_non_empty_last_period() {
        let revisions = [rev(1, 500)];
        let index = TemporalIndex::build(&revisions, Resolution::Day1, 500);
        assert_eq!(index.anchors()[0].period_end_ts, 501);
        assert_eq!(index.query_settled(500).unwrap().revision, RevisionId(1));
    }
}
