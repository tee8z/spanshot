//! Compare traces captured before and after a change.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::model::{Child, MarkLevel, SpanNode, TraceRecord};
use crate::render::fmt_us;

/// Separator between span names in a call path.
pub const PATH_SEP: &str = " > ";

/// Thresholds for reporting duration changes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiffOptions {
    /// Minimum per-call change, in microseconds.
    pub min_delta_us: u64,
    /// Minimum ratio between the slower and faster per-call mean.
    pub min_ratio: f64,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            min_delta_us: 1_000,
            min_ratio: 1.5,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PathStats {
    calls: u64,
    errors: u64,
    total_us: u64,
    error_sites: BTreeSet<String>,
    /// Some calls on this path were folded, so its subtree is not recorded.
    folded: bool,
}

impl PathStats {
    fn mean_us(&self) -> u64 {
        self.total_us.checked_div(self.calls).unwrap_or(0)
    }
}

// Names may be empty or contain PATH_SEP. Join only for display.
type Profile<'a> = BTreeMap<Vec<&'a str>, PathStats>;

fn profile(records: &[TraceRecord]) -> Profile<'_> {
    let mut profile = Profile::new();
    for record in records {
        walk(&record.root, &mut Vec::new(), &mut profile);
    }
    profile
}

fn walk<'a>(node: &'a SpanNode, path: &mut Vec<&'a str>, profile: &mut Profile<'a>) {
    path.push(&node.name);
    let stats = profile.entry(path.clone()).or_default();
    stats.calls = stats.calls.saturating_add(1);
    stats.total_us = stats.total_us.saturating_add(node.dur_us);
    for mark in node.marks.iter().filter(|m| m.level == MarkLevel::Error) {
        stats.errors = stats.errors.saturating_add(1);
        stats.error_sites.insert(mark.at.clone());
    }
    for child in &node.children {
        match child {
            Child::Span(span) => walk(span, path, profile),
            Child::Folded(group) => {
                path.push(&group.name);
                let stats = profile.entry(path.clone()).or_default();
                path.pop();
                stats.calls = stats.calls.saturating_add(group.count);
                stats.errors = stats.errors.saturating_add(group.errors);
                stats.total_us = stats.total_us.saturating_add(group.total_us);
                stats.folded = true;
            }
        }
    }
    path.pop();
}

/// Result of [`diff_traces`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraceDiff {
    pub before_traces: usize,
    pub after_traces: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_divergence: Option<Divergence>,
    pub changes: Vec<Change>,
    /// Paths present on one side only because the other side folded them.
    pub hidden_by_folding: usize,
}

impl TraceDiff {
    pub fn is_empty(&self) -> bool {
        self.first_divergence.is_none() && self.changes.is_empty()
    }
}

/// First point where matching root trees differ.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Divergence {
    pub path: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

/// One reported difference. Variants are ordered by importance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Change {
    Errors(ErrorChange),
    Added(PathChange),
    Removed(PathChange),
    Calls(CountChange),
    Duration(DurationChange),
}

impl Change {
    pub fn path(&self) -> &str {
        match self {
            Self::Errors(change) => &change.path,
            Self::Added(change) | Self::Removed(change) => &change.path,
            Self::Calls(change) => &change.path,
            Self::Duration(change) => &change.path,
        }
    }

    /// One compact text line for agents.
    pub fn line(&self) -> String {
        match self {
            Self::Errors(change) => change.line(),
            Self::Added(change) => format!("+ path   {} (×{})", change.path, change.calls),
            Self::Removed(change) => format!("- path   {} (×{})", change.path, change.calls),
            Self::Calls(change) => change.line(),
            Self::Duration(change) => change.line(),
        }
    }

    fn rank(&self) -> u8 {
        match self {
            Self::Errors(change) if change.after >= change.before => 0,
            Self::Errors(_) => 1,
            Self::Added(_) => 2,
            Self::Removed(_) => 3,
            Self::Calls(_) => 4,
            Self::Duration(_) => 5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorChange {
    pub path: String,
    pub before: u64,
    pub after: u64,
    pub new_sites: Vec<String>,
    pub gone_sites: Vec<String>,
}

impl ErrorChange {
    fn line(&self) -> String {
        let sign = match self.after.cmp(&self.before) {
            Ordering::Greater => '+',
            Ordering::Equal => '~',
            Ordering::Less => '-',
        };
        let mut line = format!(
            "{sign} error  {}: {} -> {}",
            self.path, self.before, self.after
        );
        if !self.new_sites.is_empty() {
            line.push_str(&format!(" new at {}", self.new_sites.join(", ")));
        }
        if !self.gone_sites.is_empty() {
            line.push_str(&format!(" gone from {}", self.gone_sites.join(", ")));
        }
        line
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathChange {
    pub path: String,
    pub calls: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CountChange {
    pub path: String,
    pub before: u64,
    pub after: u64,
}

impl CountChange {
    fn line(&self) -> String {
        format!("~ calls  {}: {} -> {}", self.path, self.before, self.after)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurationChange {
    pub path: String,
    pub before_mean_us: u64,
    pub after_mean_us: u64,
}

impl DurationChange {
    fn line(&self) -> String {
        let word = match self.after_mean_us.cmp(&self.before_mean_us) {
            Ordering::Greater => "slower",
            Ordering::Equal => "unchanged",
            Ordering::Less => "faster",
        };
        format!(
            "~ {word} {}: {} -> {} per call",
            self.path,
            fmt_us(self.before_mean_us),
            fmt_us(self.after_mean_us)
        )
    }
}

/// Compare two trace sets.
pub fn diff_traces(
    before: &[TraceRecord],
    after: &[TraceRecord],
    options: DiffOptions,
) -> TraceDiff {
    let (mut entries, hidden_by_folding) = diff_entries(before, after, options);
    entries.sort_by(|(a, _), (b, _)| a.rank().cmp(&b.rank()).then_with(|| a.path().cmp(b.path())));
    let changes = entries.into_iter().map(|(change, _)| change).collect();

    TraceDiff {
        before_traces: before.len(),
        after_traces: after.len(),
        first_divergence: first_divergence(before, after),
        changes,
        hidden_by_folding,
    }
}

fn diff_entries(
    before: &[TraceRecord],
    after: &[TraceRecord],
    options: DiffOptions,
) -> (Vec<(Change, Vec<String>)>, usize) {
    let before_profile = profile(before);
    let after_profile = profile(after);
    let mut entries = Vec::new();
    let mut hidden_by_folding = 0;

    for (path, old) in &before_profile {
        let owned_segs = || path.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        match after_profile.get(path) {
            Some(new) => {
                let mut local = Vec::new();
                compare_path(&path.join(PATH_SEP), old, new, options, &mut local);
                for change in local {
                    entries.push((change, owned_segs()));
                }
            }
            None => match one_sided(path, &after_profile) {
                OneSided::Report => entries.push((
                    Change::Removed(PathChange {
                        path: path.join(PATH_SEP),
                        calls: old.calls,
                    }),
                    owned_segs(),
                )),
                OneSided::HiddenByFolding => hidden_by_folding += 1,
                OneSided::UnderChangedParent => {}
            },
        }
    }
    for (path, new) in &after_profile {
        if before_profile.contains_key(path) {
            continue;
        }
        match one_sided(path, &before_profile) {
            OneSided::Report => entries.push((
                Change::Added(PathChange {
                    path: path.join(PATH_SEP),
                    calls: new.calls,
                }),
                path.iter().map(|s| (*s).to_owned()).collect(),
            )),
            OneSided::HiddenByFolding => hidden_by_folding += 1,
            OneSided::UnderChangedParent => {}
        }
    }
    (entries, hidden_by_folding)
}

fn compare_path(
    path: &str,
    old: &PathStats,
    new: &PathStats,
    options: DiffOptions,
    changes: &mut Vec<Change>,
) {
    if old.errors != new.errors || old.error_sites != new.error_sites {
        changes.push(Change::Errors(ErrorChange {
            path: path.to_owned(),
            before: old.errors,
            after: new.errors,
            new_sites: new
                .error_sites
                .difference(&old.error_sites)
                .cloned()
                .collect(),
            gone_sites: old
                .error_sites
                .difference(&new.error_sites)
                .cloned()
                .collect(),
        }));
    }
    if old.calls != new.calls {
        changes.push(Change::Calls(CountChange {
            path: path.to_owned(),
            before: old.calls,
            after: new.calls,
        }));
    }
    let (before_mean, after_mean) = (old.mean_us(), new.mean_us());
    let (low, high) = (before_mean.min(after_mean), before_mean.max(after_mean));
    let delta_ok = high > low && high - low >= options.min_delta_us;
    #[allow(clippy::cast_precision_loss)]
    let ratio_ok = low == 0 || (high as f64 / low as f64) >= options.min_ratio;
    if delta_ok && ratio_ok {
        changes.push(Change::Duration(DurationChange {
            path: path.to_owned(),
            before_mean_us: before_mean,
            after_mean_us: after_mean,
        }));
    }
}

enum OneSided {
    Report,
    /// An ancestor is folded on the other side, so its subtree is unknown.
    HiddenByFolding,
    /// The parent is itself one-sided; only the topmost path is reported.
    UnderChangedParent,
}

fn one_sided(path: &[&str], other: &Profile<'_>) -> OneSided {
    let parent = &path[..path.len() - 1];
    if !parent.is_empty() && !other.contains_key(parent) {
        return OneSided::UnderChangedParent;
    }
    for depth in 1..=parent.len() {
        if other
            .get(&parent[..depth])
            .is_some_and(|stats| stats.folded)
        {
            return OneSided::HiddenByFolding;
        }
    }
    OneSided::Report
}

/// Structured path segments resolved for viewer highlighting without changing
/// the serialized string paths in [`TraceDiff`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedDiffPaths {
    pub divergence_segments: Option<Vec<String>>,
    pub change_segments: Vec<Option<Vec<String>>>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum ChangeKey {
    Errors {
        path: String,
        before: u64,
        after: u64,
        new_sites: Vec<String>,
        gone_sites: Vec<String>,
    },
    Added {
        path: String,
        calls: u64,
    },
    Removed {
        path: String,
        calls: u64,
    },
    Calls {
        path: String,
        before: u64,
        after: u64,
    },
    Duration {
        path: String,
        before_mean_us: u64,
        after_mean_us: u64,
    },
}

impl ChangeKey {
    fn from_change(change: &Change) -> Self {
        match change {
            Change::Errors(e) => Self::Errors {
                path: e.path.clone(),
                before: e.before,
                after: e.after,
                new_sites: e.new_sites.clone(),
                gone_sites: e.gone_sites.clone(),
            },
            Change::Added(p) => Self::Added {
                path: p.path.clone(),
                calls: p.calls,
            },
            Change::Removed(p) => Self::Removed {
                path: p.path.clone(),
                calls: p.calls,
            },
            Change::Calls(c) => Self::Calls {
                path: c.path.clone(),
                before: c.before,
                after: c.after,
            },
            Change::Duration(d) => Self::Duration {
                path: d.path.clone(),
                before_mean_us: d.before_mean_us,
                after_mean_us: d.after_mean_us,
            },
        }
    }
}

/// Resolve structured path segment lists for `diff` against `before` and `after`
/// using the same `diff_entries` logic (including `one_sided` suppression), with
/// `VecDeque::pop_front` consumption in O((P + C) log P) time and exact 1-to-1
/// mapping even when distinct paths share joined names and change statistics.
pub(crate) fn resolve_diff_paths(
    before: &[TraceRecord],
    after: &[TraceRecord],
    diff: &TraceDiff,
) -> ResolvedDiffPaths {
    let divergence_segments = diff.first_divergence.as_ref().and_then(|expected| {
        first_divergence_with_segments(before, after)
            .filter(|(found, _)| found == expected)
            .map(|(_, segs)| segs)
    });

    // Generate the complete ordered superset of reportable changes across all
    // possible DiffOptions (min_delta_us = 0, min_ratio = 1.0) via the exact
    // same BTreeMap traversal + `one_sided` rules as `diff_traces`.
    let (entries, _) = diff_entries(
        before,
        after,
        DiffOptions {
            min_delta_us: 0,
            min_ratio: 1.0,
        },
    );
    let mut queues: BTreeMap<ChangeKey, VecDeque<Vec<String>>> = BTreeMap::new();
    for (change, segs) in entries {
        queues
            .entry(ChangeKey::from_change(&change))
            .or_default()
            .push_back(segs);
    }

    let change_segments = diff
        .changes
        .iter()
        .map(|change| {
            queues
                .get_mut(&ChangeKey::from_change(change))
                .and_then(VecDeque::pop_front)
        })
        .collect();

    ResolvedDiffPaths {
        divergence_segments,
        change_segments,
    }
}

/// Walk the first root that both sides share, in `before` order.
fn first_divergence(before: &[TraceRecord], after: &[TraceRecord]) -> Option<Divergence> {
    first_divergence_with_segments(before, after).map(|(div, _)| div)
}

fn first_divergence_with_segments(
    before: &[TraceRecord],
    after: &[TraceRecord],
) -> Option<(Divergence, Vec<String>)> {
    let pair = before.iter().find_map(|old| {
        after
            .iter()
            .find(|new| new.root.name == old.root.name)
            .map(|new| (&old.root, &new.root))
    });
    match pair {
        Some((old, new)) => {
            let mut segs = vec![old.name.clone()];
            diverge_children(old, new, &mut segs)
        }
        None => match (before.first(), after.first()) {
            (None, None) => None,
            (old, new) => Some((
                Divergence {
                    path: String::new(),
                    before: old.map(|r| r.root.name.clone()),
                    after: new.map(|r| r.root.name.clone()),
                },
                Vec::new(),
            )),
        },
    }
}

fn describe(child: &Child) -> String {
    match child {
        Child::Span(span) if span.has_error() => format!("{} (error)", span.name),
        Child::Span(span) => span.name.clone(),
        Child::Folded(group) => format!("{} ×{}", group.name, group.count),
    }
}

/// Slots match on name, call count, and whether an error sits beneath them.
/// A slot that is kept in one run and folded in the other still matches when
/// neither holds an error, because that difference is only timing.
fn slot_key(child: &Child) -> (&str, u64, bool) {
    (child.name(), child.calls(), child.has_error())
}

fn diverge_children(
    old: &SpanNode,
    new: &SpanNode,
    segs: &mut Vec<String>,
) -> Option<(Divergence, Vec<String>)> {
    if old.error_count() != new.error_count() {
        return Some((
            Divergence {
                path: segs.join(PATH_SEP),
                before: Some(format!("{} error(s)", old.error_count())),
                after: Some(format!("{} error(s)", new.error_count())),
            },
            segs.clone(),
        ));
    }
    let len = old.children.len().max(new.children.len());
    for index in 0..len {
        let (a, b) = (old.children.get(index), new.children.get(index));
        let same_slot = matches!((a, b), (Some(a), Some(b)) if slot_key(a) == slot_key(b));
        if !same_slot {
            return Some((
                Divergence {
                    path: segs.join(PATH_SEP),
                    before: a.map(describe),
                    after: b.map(describe),
                },
                segs.clone(),
            ));
        }
        if let (Some(Child::Span(a)), Some(Child::Span(b))) = (a, b) {
            segs.push(a.name.clone());
            let found = diverge_children(a, b, segs);
            segs.pop();
            if found.is_some() {
                return found;
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FoldedGroup, Mark};

    fn node(name: &str, dur_us: u64, children: Vec<Child>) -> SpanNode {
        SpanNode {
            name: name.into(),
            target: "t".into(),
            at: None,
            dur_us,
            fields: BTreeMap::new(),
            marks: Vec::new(),
            children,
        }
    }

    fn errored(mut span: SpanNode, at: &str) -> SpanNode {
        span.marks.push(Mark {
            level: MarkLevel::Error,
            at: at.into(),
            target: "t".into(),
            message: None,
        });
        span
    }

    fn folded(name: &str, count: u64, total_us: u64) -> Child {
        Child::Folded(FoldedGroup {
            name: name.into(),
            target: "t".into(),
            count,
            total_us,
            max_us: total_us,
            errors: 0,
        })
    }

    fn rec(root: SpanNode) -> TraceRecord {
        TraceRecord::new(root)
    }

    #[test]
    fn identical_traces_have_no_differences() {
        let trace = vec![rec(node("r", 10, vec![folded("q", 2, 4)]))];
        let diff = diff_traces(&trace, &trace, DiffOptions::default());
        assert!(diff.is_empty(), "{diff:?}");
        assert_eq!(diff.hidden_by_folding, 0);
    }

    #[test]
    fn fixed_error_reports_resolution_and_divergence() {
        let before = vec![rec(node(
            "r",
            10,
            vec![Child::Span(errored(
                node("save", 9_000, vec![]),
                "src/s.rs:4",
            ))],
        ))];
        let after = vec![rec(node("r", 10, vec![folded("save", 1, 50)]))];
        let diff = diff_traces(&before, &after, DiffOptions::default());

        let lines: Vec<String> = diff.changes.iter().map(Change::line).collect();
        assert_eq!(lines[0], "- error  r > save: 1 -> 0 gone from src/s.rs:4");
        assert!(
            lines.iter().any(|l| l.starts_with("~ faster r > save")),
            "{lines:?}"
        );
        assert_eq!(
            diff.first_divergence,
            Some(Divergence {
                path: "r".into(),
                before: Some("save (error)".into()),
                after: Some("save ×1".into()),
            })
        );
    }

    #[test]
    fn new_errors_sort_first_and_name_their_site() {
        let before = vec![rec(node(
            "r",
            10,
            vec![Child::Span(node("a", 6_000, vec![]))],
        ))];
        let after = vec![rec(errored(
            node("r", 10, vec![Child::Span(node("a", 6_000, vec![]))]),
            "src/r.rs:9",
        ))];
        let diff = diff_traces(&before, &after, DiffOptions::default());
        assert_eq!(
            diff.changes[0].line(),
            "+ error  r: 0 -> 1 new at src/r.rs:9"
        );
        assert_eq!(
            diff.first_divergence.unwrap().after.as_deref(),
            Some("1 error(s)")
        );
    }

    #[test]
    fn added_and_removed_report_only_topmost_paths() {
        let before = vec![rec(node(
            "r",
            1,
            vec![Child::Span(node(
                "old",
                6_000,
                vec![Child::Span(node("deep", 6_000, vec![]))],
            ))],
        ))];
        let after = vec![rec(node(
            "r",
            1,
            vec![Child::Span(node("new", 6_000, vec![folded("deep", 2, 2)]))],
        ))];
        let diff = diff_traces(&before, &after, DiffOptions::default());
        let lines: Vec<String> = diff.changes.iter().map(Change::line).collect();
        assert_eq!(lines, ["+ path   r > new (×1)", "- path   r > old (×1)"]);
        assert_eq!(
            diff.first_divergence.unwrap().before.as_deref(),
            Some("old")
        );
    }

    #[test]
    fn paths_unfolded_on_one_side_are_hidden_not_added() {
        let before = vec![rec(node("r", 1, vec![folded("q", 1, 100)]))];
        let after = vec![rec(node(
            "r",
            1,
            vec![Child::Span(node(
                "q",
                100,
                vec![Child::Span(node("conn", 9_000, vec![]))],
            ))],
        ))];
        let diff = diff_traces(&before, &after, DiffOptions::default());
        assert_eq!(diff.hidden_by_folding, 1);
        let reversed = diff_traces(&after, &before, DiffOptions::default());
        assert_eq!(reversed.hidden_by_folding, 1);
        assert!(reversed.changes.is_empty());
        assert!(crate::render::render_diff(&reversed, 5).contains("1 path(s) hidden"));
        assert!(
            diff.changes.iter().all(|c| !matches!(c, Change::Added(_))),
            "{:?}",
            diff.changes
        );
    }

    #[test]
    fn call_counts_and_duration_thresholds() {
        let before = vec![rec(node("r", 1_000, vec![folded("q", 3, 3_000)]))];
        let after = vec![rec(node("r", 1_400, vec![folded("q", 4, 40_000)]))];
        let diff = diff_traces(&before, &after, DiffOptions::default());
        let lines: Vec<String> = diff.changes.iter().map(Change::line).collect();
        assert_eq!(
            lines,
            [
                "~ calls  r > q: 3 -> 4",
                "~ slower r > q: 1.0ms -> 10.0ms per call",
            ]
        );
        assert_eq!(
            diff.first_divergence.unwrap(),
            Divergence {
                path: "r".into(),
                before: Some("q ×3".into()),
                after: Some("q ×4".into()),
            }
        );
    }

    #[test]
    fn new_errors_come_before_resolutions_and_path_changes() {
        let a = node("a", 1, vec![]);
        let z = node("z", 1, vec![]);
        let before = [rec(errored(a.clone(), "old")), rec(z.clone())];
        let after = [rec(a), rec(errored(z, "new")), rec(node("b", 1, vec![]))];
        let diff = diff_traces(&before, &after, DiffOptions::default());
        let paths: Vec<_> = diff.changes.iter().map(Change::path).collect();
        assert_eq!(paths, ["z", "a", "b"]);
    }

    #[test]
    fn moved_error_site_is_neutral_and_sorts_first() {
        let before = vec![rec(errored(node("r", 10, vec![]), "src/a.rs:1"))];
        let after = vec![rec(errored(node("r", 10, vec![]), "src/a.rs:7"))];
        let diff = diff_traces(&before, &after, DiffOptions::default());
        assert_eq!(
            diff.changes[0].line(),
            "~ error  r: 1 -> 1 new at src/a.rs:7 gone from src/a.rs:1"
        );
    }

    #[test]
    fn zero_min_delta_does_not_report_unchanged_durations() {
        let trace = vec![rec(node("r", 0, vec![folded("q", 2, 0)]))];
        let options = DiffOptions {
            min_delta_us: 0,
            ..DiffOptions::default()
        };
        assert!(diff_traces(&trace, &trace, options).is_empty());
    }

    #[test]
    fn errors_inside_folded_groups_are_counted() {
        let before = vec![rec(node("r", 1, vec![folded("q", 3, 3)]))];
        let group = FoldedGroup {
            name: "q".into(),
            target: "t".into(),
            count: 3,
            total_us: 3,
            max_us: 1,
            errors: 2,
        };
        let after = vec![rec(node("r", 1, vec![Child::Folded(group)]))];
        let diff = diff_traces(&before, &after, DiffOptions::default());
        assert_eq!(diff.changes[0].line(), "+ error  r > q: 0 -> 2");
        assert_eq!(
            diff.first_divergence.unwrap().after.as_deref(),
            Some("q ×3")
        );
    }

    #[test]
    fn disjoint_roots_diverge_at_top_level() {
        let before = vec![rec(node("a", 1, vec![]))];
        let after = vec![rec(node("b", 1, vec![]))];
        let diff = diff_traces(&before, &after, DiffOptions::default());
        assert_eq!(
            diff.first_divergence,
            Some(Divergence {
                path: String::new(),
                before: Some("a".into()),
                after: Some("b".into()),
            })
        );
        assert_eq!(
            diff_traces(&[], &[], DiffOptions::default()).first_divergence,
            None
        );
    }

    #[test]
    fn literal_separator_and_empty_root_are_distinct_from_nested_paths() {
        for parent in ["", "r"] {
            let literal = format!("{parent} > x");
            let before = [rec(node(parent, 0, vec![folded("x", 1, 0)]))];
            let after = [before[0].clone(), rec(node(&literal, 0, vec![]))];
            let diff = diff_traces(&before, &after, DiffOptions::default());
            assert_eq!(
                diff.changes,
                [Change::Added(PathChange {
                    path: literal,
                    calls: 1
                })]
            );
        }
    }

    #[test]
    fn duration_lines_describe_the_direction_even_for_manually_constructed_changes() {
        for (after_mean_us, description) in [(99, "faster"), (100, "unchanged"), (101, "slower")] {
            let change = Change::Duration(DurationChange {
                path: "query".into(),
                before_mean_us: 100,
                after_mean_us,
            });
            assert_eq!(
                change.line(),
                format!("~ {description} query: 100us -> {after_mean_us}us per call")
            );
        }
    }

    #[test]
    fn duration_requires_both_thresholds_and_accepts_equality() {
        for (a, b, changed) in [
            (2000, 3000, true),
            (3000, 2000, true),
            (2001, 3001, false),
            (1, 1000, false),
            (0, 1000, true),
        ] {
            let trace = |us| [rec(node("r", us, vec![]))];
            let diff = diff_traces(&trace(a), &trace(b), DiffOptions::default());
            assert_eq!(!diff.is_empty(), changed, "{a} -> {b}");
        }
    }

    #[test]
    fn nested_divergence_reports_the_first_missing_slot() {
        let tree = |children| [rec(node("r", 1, vec![Child::Span(node("a", 2, children))]))];
        let diff = diff_traces(
            &tree(vec![]),
            &tree(vec![folded("b", 3, 6)]),
            DiffOptions::default(),
        );
        assert_eq!(
            diff.first_divergence,
            Some(Divergence {
                path: "r > a".into(),
                before: None,
                after: Some("b ×3".into()),
            })
        );
    }
}
