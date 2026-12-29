//! The dependency graph behind the queue, and where each waiting issue's
//! chain of blockers ends.
//!
//! issuewright writes the graph into `status.json` at every poll. `issuewright watch`
//! and `issuewright status` read it to show which issue holds which others back,
//! and which of those chains won't move until you act.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::github::IssueBrief;
use crate::model::*;
use crate::scheduler::{Plan, Policy, Standing, Verdict, blocker_done, judge};

type Key = (String, u64);
/// What an issue waits on: another issue, or a stage that issue has yet to
/// reach.
type Id = (Key, Option<Stage>);
/// The waiting issues right below `of` that `seen` doesn't have yet.
type Children<'a> = dyn Fn(&BTreeSet<Id>, &BTreeSet<Id>) -> Vec<Id> + 'a;

/// One issue in the graph: a `dispatch:*` issue, or a blocker of one.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Node {
    pub issue: IssueRef,
    pub title: String,
    pub state: IssueState,
    /// Its `dispatch:*` labels and `status:blocked`.
    pub labels: Vec<String>,
    /// Done as a blocker (`blocker_done`).
    pub done: bool,
    #[serde(default)]
    pub epic: Option<IssueRef>,
    /// Known for `dispatch:*` issues only; empty for the others.
    #[serde(default)]
    pub blockers: Vec<IssueRef>,
    /// Those of its blockers that are done but haven't reached the stage this
    /// issue waits for.
    #[serde(default)]
    pub unreached: Vec<Unreached>,
    /// Why issuewright couldn't look this blocker up.
    #[serde(default)]
    pub unresolved: Option<String>,
    /// An epic whose sub-issues wait because it has no design issue.
    #[serde(default)]
    pub lacks_design: bool,
    /// Its progress, when it is an epic.
    #[serde(default)]
    pub progress: Option<Progress>,
}

/// A done blocker that hasn't reached a stage yet.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Unreached {
    pub issue: IssueRef,
    pub title: String,
    pub stage: Stage,
    pub state: StageState,
}

/// How far an epic is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub total: u64,
    pub closed: u64,
    /// Goes on without you: a sub-issue (of a sub-epic, too) is released or in
    /// flight, or all are closed and the epic check comes next.
    pub moving: bool,
}

impl Progress {
    pub fn all_closed(&self) -> bool {
        self.closed >= self.total
    }
}

/// An open issue with sub-issues.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EpicNode {
    pub issue: IssueRef,
    pub title: String,
    /// The epic it is itself a sub-issue of.
    #[serde(default)]
    pub parent: Option<IssueRef>,
    pub progress: Progress,
}

/// The open epics among `briefs`, with what `snap` knows of their sub-issues.
pub fn epics<'a>(
    snap: &Snapshot,
    briefs: impl IntoIterator<Item = &'a IssueBrief>,
) -> Vec<EpicNode> {
    let briefs: Vec<&IssueBrief> = briefs
        .into_iter()
        .filter(|b| b.state == IssueState::Open && b.sub_issues > 0)
        .collect();
    let parents: BTreeMap<Key, Key> = briefs
        .iter()
        .filter_map(|b| Some((b.r.key(), b.parent.as_ref()?.key())))
        .collect();
    // Every epic above something that moves on its own.
    let mut moving: BTreeSet<Key> = BTreeSet::new();
    let moves = |s: &IssueStatus| {
        s.state == IssueState::Open
            && !s.has_label(NEEDS_INPUT)
            && !s.has_label(STATUS_BLOCKED)
            && ALL_LABELS.iter().any(|l| s.has_label(l))
    };
    let from_issues = snap
        .issues
        .iter()
        .filter(|i| i.sub_issue_count == 0 && !i.lacks_design && moves(&i.status))
        .filter_map(|i| i.parent.as_ref().map(IssueRef::key));
    let all_closed = briefs
        .iter()
        .filter(|b| {
            b.open_sub_issues() == 0 && !b.has_label(NEEDS_INPUT) && !b.has_label(STATUS_BLOCKED)
        })
        .map(|b| b.r.key());
    for start in from_issues.chain(all_closed) {
        let mut at = Some(start);
        while let Some(k) = at {
            at = parents.get(&k).cloned();
            if !moving.insert(k) {
                break;
            }
        }
    }
    briefs
        .iter()
        .map(|b| EpicNode {
            issue: b.r.clone(),
            title: b.title.clone(),
            parent: b.parent.clone(),
            progress: Progress {
                total: b.sub_issues,
                closed: b.sub_issues_closed,
                moving: moving.contains(&b.r.key()),
            },
        })
        .collect()
}

impl Node {
    pub fn has(&self, l: &str) -> bool {
        self.labels.iter().any(|x| x.eq_ignore_ascii_case(l))
    }

    /// Ready, otherwise unhindered, and waiting on a blocker: the scheduler
    /// passes it over until its blockers are done.
    fn waits(&self, open_blockers: bool) -> bool {
        open_blockers
            && self.has(READY)
            && !self.has(STATUS_BLOCKED)
            && !ALL_LABELS.iter().any(|l| *l != READY && self.has(l))
    }
}

/// The graph of `snap`'s `dispatch:*` issues and their blockers.
pub fn build(snap: &Snapshot, policy: &Policy, epics: &[EpicNode]) -> Vec<Node> {
    let progress: BTreeMap<Key, Progress> =
        epics.iter().map(|e| (e.issue.key(), e.progress)).collect();
    // Blockers carry no parent of their own in the snapshot.
    let parent: BTreeMap<Key, &IssueRef> = snap
        .epics
        .values()
        .flat_map(|e| e.sub_issues.iter().map(|s| (s.r.key(), &e.status.r)))
        .collect();
    let keep = |labels: &[String]| {
        labels
            .iter()
            .filter(|l| l.starts_with("dispatch:") || l.eq_ignore_ascii_case(STATUS_BLOCKED))
            .cloned()
            .collect()
    };
    let node = |s: &IssueStatus| Node {
        issue: s.r.clone(),
        title: s.title.clone(),
        state: s.state,
        labels: keep(&s.labels),
        done: blocker_done(s, policy),
        epic: parent.get(&s.r.key()).map(|p| (*p).clone()),
        blockers: vec![],
        unreached: vec![],
        unresolved: None,
        lacks_design: false,
        progress: progress.get(&s.r.key()).copied(),
    };
    let mut out: BTreeMap<Key, Node> = BTreeMap::new();
    for i in &snap.issues {
        let mut n = node(&i.status);
        n.epic = i.parent.clone();
        n.blockers = i.blockers();
        // `blockers` never names the parent; here the epic itself is what
        // the issue waits on.
        n.blockers
            .extend(i.parent.clone().filter(|_| i.lacks_design));
        if i.status.has_label(READY) {
            n.unreached = unreached(i, snap, policy);
        }
        out.insert(i.r().key(), n);
    }
    for p in &snap.prs {
        out.entry(p.status.r.key())
            .or_insert_with(|| node(&p.status));
    }
    let wanted: Vec<IssueRef> = out.values().flat_map(|n| n.blockers.clone()).collect();
    for b in wanted {
        if out.contains_key(&b.key()) {
            continue;
        }
        let unresolved = |why: &str| Node {
            issue: b.clone(),
            title: String::new(),
            state: IssueState::Open,
            labels: vec![],
            done: false,
            epic: None,
            blockers: vec![],
            unreached: vec![],
            unresolved: Some(why.to_string()),
            lacks_design: false,
            progress: None,
        };
        let n = match (snap.unresolved.get(&b.key()), snap.status(&b)) {
            (Some(why), _) => unresolved(why),
            (None, Some(s)) => node(s),
            (None, None) => unresolved("not found"),
        };
        out.insert(b.key(), n);
    }
    for i in snap.issues.iter().filter(|i| i.lacks_design) {
        if let Some(n) = i.parent.as_ref().and_then(|p| out.get_mut(&p.key())) {
            n.lacks_design = true;
        }
    }
    out.into_values().collect()
}

fn unreached(i: &Issue, snap: &Snapshot, policy: &Policy) -> Vec<Unreached> {
    let mut out = Vec::new();
    for d in i.dependencies() {
        if let Standing::Unreached(stages) = judge(&d, snap, policy) {
            let title = snap.status(&d.r).map(|s| s.title.clone());
            out.extend(stages.into_iter().map(|(stage, state)| Unreached {
                issue: d.r.clone(),
                title: title.clone().unwrap_or_default(),
                stage,
                state,
            }));
        }
    }
    out
}

/// Where a chain of blockers ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum End {
    /// A session or GitHub works on it.
    Moving(String),
    /// Ready with nothing in its way; with the reason when it still waits
    /// for a slot or the epic limit.
    Queued(Option<String>),
    NeedsInput,
    /// `status:blocked`.
    Parked,
    /// An open epic; it's done once its sub-issues are.
    Epic(Progress),
    /// Ready, but the scheduler skips it.
    Skipped(String),
    /// Open without a `dispatch:*` label: nothing starts it.
    Unowned,
    /// Closed as not planned or duplicate: it will never be done.
    Dead,
    Unresolvable(String),
    /// An epic without a design issue, which its sub-issues wait for.
    NoDesign,
    /// Merged, but not in a release or not deployed yet.
    Rollout(Stage, StageState),
    /// Whether it's released or deployed can't be determined.
    Undetermined(Stage, StageState),
    /// Ready issues that wait on each other.
    Cycle(Vec<IssueRef>),
}

impl End {
    /// Moves on without you.
    pub fn flows(&self) -> bool {
        match self {
            End::Moving(_) | End::Queued(_) | End::Rollout(..) => true,
            End::Epic(p) => p.moving,
            _ => false,
        }
    }

    /// A one-character sign for the kind of end.
    pub fn mark(&self) -> &'static str {
        match self {
            End::Moving(_) => "●",
            End::Epic(p) if p.moving => "●",
            End::Queued(_) => "◌",
            End::Rollout(..) => "◔",
            End::NeedsInput => "?",
            End::Parked | End::Skipped(_) | End::Epic(_) => "‖",
            End::Unowned
            | End::Dead
            | End::Unresolvable(_)
            | End::Undetermined(..)
            | End::NoDesign
            | End::Cycle(_) => "✖",
        }
    }

    pub fn describe(&self) -> String {
        match self {
            End::Moving(l) => l.clone(),
            End::Queued(None) => "ready, starts at the next free slot".into(),
            End::Queued(Some(w)) => format!("ready, waits: {w}"),
            End::NeedsInput => format!("{NEEDS_INPUT}: waits for your answer"),
            End::Parked => format!("{STATUS_BLOCKED}: parked by hand"),
            End::Epic(p) => format!(
                "epic, {}/{} sub-issues done{}",
                p.closed,
                p.total,
                if p.moving {
                    ""
                } else {
                    ": none of the open ones moves on its own"
                }
            ),
            End::Skipped(s) => format!("ready but skipped: {s}"),
            End::Unowned => "open without a dispatch:* label: nothing will start it".into(),
            End::Dead => "closed as not planned: never counts as done".into(),
            End::Unresolvable(w) => format!("can't be looked up ({w})"),
            End::NoDesign => format!("epic without a design: needs a {TYPE_DESIGN} sub-issue"),
            End::Rollout(stage, state) | End::Undetermined(stage, state) => state.describe(*stage),
            End::Cycle(m) => format!(
                "deadlock: {} wait on each other",
                m.iter().map(IssueRef::short).collect::<Vec<_>>().join(", ")
            ),
        }
    }
}

/// One waiting issue under the end it waits on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    /// Tree guides, like `│  └─ `.
    pub guide: String,
    pub issue: IssueRef,
    pub title: String,
    /// Its other open blockers, besides the one it's drawn under.
    pub with: Vec<IssueRef>,
    /// The other ends it waits on too.
    pub also: Vec<IssueRef>,
}

/// A chain end that holds ready issues back.
#[derive(Clone, Debug)]
pub struct Stall {
    /// The end; a cycle's lowest member.
    pub at: IssueRef,
    pub title: String,
    pub end: End,
    /// Issues waiting on it, directly or through others.
    pub tree: Vec<Line>,
    /// How many distinct issues wait on it.
    pub held: usize,
}

/// Every chain end that holds a ready issue back, those that need you first,
/// then by how many issues each holds.
pub fn analyze(nodes: &[Node], plan: &Plan) -> Vec<Stall> {
    let by_key: BTreeMap<Key, &Node> = nodes.iter().map(|n| (n.issue.key(), n)).collect();
    let verdict: BTreeMap<Key, &Verdict> = plan
        .entries
        .iter()
        .map(|e| (e.issue.key(), &e.verdict))
        .collect();

    let stages: BTreeMap<Id, &Unreached> = nodes
        .iter()
        .flat_map(|n| &n.unreached)
        .map(|u| ((u.issue.key(), Some(u.stage)), u))
        .collect();
    let named = |id: &Id| -> (IssueRef, String) {
        match stages.get(id) {
            Some(u) => (u.issue.clone(), u.title.clone()),
            None => (by_key[&id.0].issue.clone(), by_key[&id.0].title.clone()),
        }
    };

    // Edges from a waiting issue to its open blockers, and to the stages the
    // done ones haven't reached.
    let edges: BTreeMap<Id, Vec<Id>> = nodes
        .iter()
        .map(|n| {
            let open: Vec<Id> = n
                .blockers
                .iter()
                .map(IssueRef::key)
                .filter(|k| by_key.get(k).is_some_and(|b| !b.done))
                .map(|k| (k, None))
                .chain(n.unreached.iter().map(|u| (u.issue.key(), Some(u.stage))))
                .collect();
            let out = if n.waits(!open.is_empty()) {
                open
            } else {
                vec![]
            };
            ((n.issue.key(), None), out)
        })
        .chain(stages.keys().map(|id| (id.clone(), vec![])))
        .collect();
    let reach = |from: &Id| -> BTreeSet<Id> {
        let mut seen = BTreeSet::new();
        let mut todo: Vec<&Id> = edges[from].iter().collect();
        while let Some(k) = todo.pop() {
            if seen.insert(k.clone()) {
                todo.extend(edges[k].iter());
            }
        }
        seen
    };
    let reaches: BTreeMap<Id, BTreeSet<Id>> = edges.keys().map(|k| (k.clone(), reach(k))).collect();

    // The end a node stands for: its cycle's lowest member, or itself.
    let cycle_of = |k: &Id| -> Option<Vec<Id>> {
        reaches[k].contains(k).then(|| {
            reaches[k]
                .iter()
                .filter(|c| reaches[*c].contains(k))
                .cloned()
                .collect()
        })
    };
    let end_id = |k: &Id| -> Option<Id> {
        match cycle_of(k) {
            Some(members) => members.into_iter().next(),
            None if edges[k].is_empty() => Some(k.clone()),
            None => None,
        }
    };

    // The ends each waiting issue waits on.
    let mut ends_of: BTreeMap<Id, BTreeSet<Id>> = BTreeMap::new();
    for (k, e) in &edges {
        if e.is_empty() {
            continue;
        }
        let ends = reaches[k].iter().filter_map(end_id).collect();
        ends_of.insert(k.clone(), ends);
    }
    let all_ends: BTreeSet<Id> = ends_of.values().flatten().cloned().collect();

    let mut out: Vec<Stall> = all_ends
        .into_iter()
        .map(|id| {
            let members: BTreeSet<Id> = cycle_of(&id)
                .map(|m| m.into_iter().collect())
                .unwrap_or_else(|| [id.clone()].into());
            let (at, title) = named(&id);
            let end = if let Some(u) = stages.get(&id) {
                match u.state {
                    StageState::Unknown(_) => End::Undetermined(u.stage, u.state.clone()),
                    _ => End::Rollout(u.stage, u.state.clone()),
                }
            } else if members.len() > 1 || edges[&id].contains(&id) {
                End::Cycle(members.iter().map(|k| named(k).0).collect())
            } else {
                classify(by_key[&id.0], verdict.get(&id.0).copied())
            };
            let dependents: BTreeSet<Id> = ends_of
                .iter()
                .filter(|(k, ends)| ends.contains(&id) && !members.contains(*k))
                .map(|(k, _)| k.clone())
                .collect();
            let mut tree = Vec::new();
            let mut seen = members.clone();
            let line = |k: &Id, under: &BTreeSet<Id>| {
                let (issue, title) = named(k);
                let with = edges[k]
                    .iter()
                    .filter(|b| !under.contains(*b))
                    .map(|b| named(b).0)
                    .collect();
                let also = ends_of[k]
                    .iter()
                    .filter(|e| **e != id)
                    .map(|e| named(e).0)
                    .collect();
                Line {
                    guide: String::new(),
                    issue,
                    title,
                    with,
                    also,
                }
            };
            let children = |of: &BTreeSet<Id>, seen: &BTreeSet<Id>| -> Vec<Id> {
                dependents
                    .iter()
                    .filter(|w| !seen.contains(*w) && edges[*w].iter().any(|b| of.contains(b)))
                    .cloned()
                    .collect()
            };
            // Depth-first, each issue once, under the first blocker that
            // leads to it.
            fn walk(
                at: Vec<Id>,
                under: &BTreeSet<Id>,
                prefix: &str,
                seen: &mut BTreeSet<Id>,
                tree: &mut Vec<Line>,
                children: &Children,
                line: &dyn Fn(&Id, &BTreeSet<Id>) -> Line,
            ) {
                let at: Vec<Id> = at.into_iter().filter(|k| seen.insert(k.clone())).collect();
                for (i, k) in at.iter().enumerate() {
                    let last = i + 1 == at.len();
                    tree.push(Line {
                        guide: format!("{prefix}{}", if last { "└─ " } else { "├─ " }),
                        ..line(k, under)
                    });
                    let here: BTreeSet<Id> = [k.clone()].into();
                    let next = children(&here, seen);
                    let deeper = format!("{prefix}{}", if last { "   " } else { "│  " });
                    walk(next, &here, &deeper, seen, tree, children, line);
                }
            }
            let first = children(&members, &seen);
            walk(first, &members, "", &mut seen, &mut tree, &children, &line);
            Stall {
                at,
                title,
                end,
                held: dependents.len(),
                tree,
            }
        })
        .collect();
    out.sort_by(|a, b| {
        (a.end.flows(), std::cmp::Reverse(a.held), a.at.key()).cmp(&(
            b.end.flows(),
            std::cmp::Reverse(b.held),
            b.at.key(),
        ))
    });
    out
}

/// How much work there is, by who it waits on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Backlog {
    /// Ready, nothing in their way: they start as slots free up.
    pub qualified: usize,
    /// Ready, waiting only on blockers that move on their own.
    pub behind_moving: usize,
    /// Ready, waiting on at least one blocker that won't move until you act.
    pub held: usize,
    /// `dispatch:needs-input`: waiting for your answer.
    pub needs_input: usize,
    /// Ready but `status:blocked`.
    pub parked: usize,
    /// A session or GitHub works on them: running, in CI, in review, merging.
    pub in_flight: usize,
}

impl Backlog {
    /// Issues that get done without you: what's qualified, and what waits
    /// only on work in flight.
    pub fn unattended(&self) -> usize {
        self.qualified + self.behind_moving
    }
}

/// The backlog of the plan and graph of one poll.
pub fn backlog(nodes: &[Node], plan: &Plan) -> Backlog {
    let stalls = analyze(nodes, plan);
    let held: BTreeSet<Key> = stalls
        .iter()
        .filter(|s| !s.end.flows())
        .flat_map(|s| s.tree.iter().map(|l| l.issue.key()))
        .collect();
    let mut b = Backlog::default();
    for e in &plan.entries {
        if matches!(e.verdict, Verdict::Skipped(_)) {
            continue;
        }
        if !waits(nodes, &e.issue) {
            b.qualified += 1;
        } else if held.contains(&e.issue.key()) {
            b.held += 1;
        } else {
            b.behind_moving += 1;
        }
    }
    for n in nodes.iter().filter(|n| n.state == IssueState::Open) {
        if n.has(NEEDS_INPUT) {
            b.needs_input += 1;
        } else if n.has(READY) && n.has(STATUS_BLOCKED) {
            b.parked += 1;
        } else if [RUNNING, CI, REVIEW, CHANGES, APPROVED, MERGING]
            .iter()
            .any(|l| n.has(l))
        {
            b.in_flight += 1;
        }
    }
    b
}

/// Whether the issue waits on an open blocker, as the scheduler sees it.
pub fn waits(nodes: &[Node], r: &IssueRef) -> bool {
    let open = |b: &IssueRef| nodes.iter().any(|n| n.issue.key() == b.key() && !n.done);
    nodes
        .iter()
        .find(|n| n.issue.key() == r.key())
        .is_some_and(|n| n.waits(!n.unreached.is_empty() || n.blockers.iter().any(open)))
}

fn classify(n: &Node, verdict: Option<&Verdict>) -> End {
    if let Some(why) = &n.unresolved {
        return End::Unresolvable(why.clone());
    }
    if n.lacks_design {
        return End::NoDesign;
    }
    if n.state == IssueState::ClosedOther {
        return End::Dead;
    }
    if n.has(NEEDS_INPUT) {
        return End::NeedsInput;
    }
    if n.has(STATUS_BLOCKED) {
        return End::Parked;
    }
    if let Some(l) = [RUNNING, CI, REVIEW, CHANGES, APPROVED, MERGING]
        .iter()
        .find(|l| n.has(l))
    {
        return End::Moving(l.to_string());
    }
    if let Some(p) = n.progress {
        return End::Epic(p);
    }
    if n.has(READY) {
        return match verdict {
            Some(Verdict::Waiting(w)) => End::Queued(Some(w.clone())),
            Some(Verdict::Skipped(s)) => End::Skipped(s.clone()),
            _ => End::Queued(None),
        };
    }
    End::Unowned
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(number: u64, labels: &[&str], blockers: &[u64]) -> Node {
        Node {
            issue: IssueRef::new("acme/app", number),
            title: format!("t{number}"),
            state: IssueState::Open,
            labels: labels.iter().map(|l| l.to_string()).collect(),
            done: false,
            epic: None,
            blockers: blockers
                .iter()
                .map(|b| IssueRef::new("acme/app", *b))
                .collect(),
            unreached: vec![],
            unresolved: None,
            lacks_design: false,
            progress: None,
        }
    }

    fn nums(s: &Stall) -> Vec<u64> {
        s.tree.iter().map(|l| l.issue.number).collect()
    }

    #[test]
    fn chain_ends_at_the_issue_a_session_works_on() {
        let g = [
            n(1, &[RUNNING], &[]),
            n(2, &[READY], &[1]),
            n(3, &[READY], &[2]),
            n(4, &[READY], &[1]),
        ];
        let s = analyze(&g, &Plan::default());
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].at.number, 1);
        assert_eq!(s[0].end, End::Moving(RUNNING.into()));
        assert_eq!(s[0].held, 3);
        assert_eq!(nums(&s[0]), [2, 3, 4]);
        assert_eq!(s[0].tree[1].guide, "│  └─ ");
        assert!(s[0].tree.iter().all(|l| l.with.is_empty()));
        assert_eq!(s[0].tree[2].guide, "└─ ");
    }

    #[test]
    fn unowned_and_dead_blockers_come_first() {
        let mut dead = n(9, &[], &[]);
        dead.state = IssueState::ClosedOther;
        let g = [
            n(1, &[RUNNING], &[]),
            n(2, &[READY], &[1]),
            n(3, &[READY], &[1]),
            n(5, &[], &[]),
            n(6, &[READY], &[5]),
            dead,
            n(10, &[READY], &[9]),
        ];
        let s = analyze(&g, &Plan::default());
        let ends: Vec<_> = s.iter().map(|s| (s.at.number, s.end.flows())).collect();
        assert_eq!(ends, [(5, false), (9, false), (1, true)]);
        assert_eq!(s[0].end, End::Unowned);
        assert_eq!(s[1].end, End::Dead);
    }

    #[test]
    fn ready_issues_waiting_on_each_other_are_a_deadlock() {
        let g = [
            n(1, &[READY], &[2]),
            n(2, &[READY], &[1]),
            n(3, &[READY], &[2]),
        ];
        let s = analyze(&g, &Plan::default());
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].at.number, 1);
        assert!(matches!(&s[0].end, End::Cycle(m) if m.len() == 2));
        assert!(!s[0].end.flows());
        assert_eq!(nums(&s[0]), [3]);
        assert_eq!(s[0].held, 1);
    }

    #[test]
    fn an_issue_drawn_under_one_blocker_names_its_others() {
        let g = [
            n(1, &[RUNNING], &[]),
            n(2, &[READY], &[1]),
            n(3, &[READY], &[1]),
            n(4, &[READY], &[2, 3]),
        ];
        let s = analyze(&g, &Plan::default());
        assert_eq!(nums(&s[0]), [2, 4, 3]);
        assert_eq!(s[0].tree[1].with, [IssueRef::new("acme/app", 3)]);
    }

    #[test]
    fn done_blockers_hold_nothing_back() {
        let mut done = n(1, &[], &[]);
        done.done = true;
        let g = [done, n(2, &[READY], &[1])];
        assert!(analyze(&g, &Plan::default()).is_empty());
        assert!(!waits(&g, &IssueRef::new("acme/app", 2)));
    }

    #[test]
    fn an_issue_waiting_on_two_ends_names_the_other() {
        let g = [
            n(1, &[RUNNING], &[]),
            n(2, &[NEEDS_INPUT], &[]),
            n(3, &[READY], &[1, 2]),
        ];
        let s = analyze(&g, &Plan::default());
        assert_eq!(s[0].at.number, 2);
        assert_eq!(s[0].tree[0].also, [IssueRef::new("acme/app", 1)]);
        assert_eq!(s[1].tree[0].also, [IssueRef::new("acme/app", 2)]);
    }

    #[test]
    fn backlog_splits_ready_work_by_what_it_waits_on() {
        let g = [
            n(1, &[RUNNING], &[]),
            n(2, &[READY], &[1]),
            n(3, &[READY], &[2]),
            n(4, &[NEEDS_INPUT], &[]),
            n(5, &[READY], &[1, 4]),
            n(6, &[READY], &[]),
            n(7, &[READY, STATUS_BLOCKED], &[]),
        ];
        let entry = |k: u64, v: Verdict| crate::scheduler::Entry {
            issue: IssueRef::new("acme/app", k),
            title: String::new(),
            epic: None,
            verdict: v,
            unlocks: 0,
        };
        let waiting = || Verdict::Waiting("waiting on".into());
        let plan = Plan {
            entries: vec![
                entry(6, Verdict::Claim),
                entry(2, waiting()),
                entry(3, waiting()),
                entry(5, waiting()),
                entry(7, Verdict::Skipped("labeled status:blocked".into())),
            ],
            ..Plan::default()
        };
        let b = backlog(&g, &plan);
        assert_eq!(
            b,
            Backlog {
                qualified: 1,
                behind_moving: 2,
                held: 1,
                needs_input: 1,
                parked: 1,
                in_flight: 1,
            }
        );
        assert_eq!(b.unattended(), 3);
    }

    #[test]
    fn a_ready_blocker_that_waits_for_a_slot_still_flows() {
        let g = [n(1, &[READY], &[]), n(2, &[READY], &[1])];
        let plan = Plan {
            entries: vec![crate::scheduler::Entry {
                issue: IssueRef::new("acme/app", 1),
                title: "t1".into(),
                epic: None,
                verdict: Verdict::Waiting("no free slot".into()),
                unlocks: 0,
            }],
            ..Plan::default()
        };
        let s = analyze(&g, &plan);
        assert_eq!(s[0].end, End::Queued(Some("no free slot".into())));
        assert!(s[0].end.flows());
    }

    #[test]
    fn a_stage_not_reached_is_an_end_of_its_own() {
        let lagging = StageState::NotDeployed {
            lacking: 1,
            running: 3,
        };
        let mut blocker = sub(1, 0, REVIEW, &[]).status;
        blocker.state = IssueState::ClosedCompleted;
        blocker.title = "drop the column".into();
        let mut deployed = sub(2, 0, READY, &[1]);
        deployed.body_blockers =
            crate::body::dependencies("## Blockers\n- #1 (deployed)", "acme/app");
        let mut snap = Snapshot {
            // #3 needs #1 only done; #4 waits behind #2.
            issues: vec![deployed, sub(3, 0, READY, &[1]), sub(4, 0, READY, &[2])],
            ..Snapshot::default()
        };
        snap.others.insert(blocker.r.key(), blocker.clone());
        let key = (blocker.r.key(), Stage::Deployed);
        let look = |snap: &Snapshot| {
            let g = build(snap, &Policy::default(), &[]);
            assert!(!waits(&g, &IssueRef::new("acme/app", 3)));
            analyze(&g, &Plan::default())
        };

        snap.stages.insert(key.clone(), lagging.clone());
        let s = look(&snap);
        assert_eq!(s.len(), 1);
        assert_eq!((s[0].at.number, s[0].held), (1, 2));
        assert_eq!(s[0].title, "drop the column");
        assert_eq!(nums(&s[0]), [2, 4]);
        assert_eq!(s[0].end, End::Rollout(Stage::Deployed, lagging));
        assert!(s[0].end.flows());
        assert_eq!(
            s[0].end.describe(),
            "merged, waiting for the deployment: 1 of 3 running commits lack it"
        );

        let unknown = StageState::Unknown("printed no commit".into());
        snap.stages.insert(key.clone(), unknown.clone());
        let s = look(&snap);
        assert_eq!(s[0].end, End::Undetermined(Stage::Deployed, unknown));
        assert!(!s[0].end.flows());

        snap.stages.insert(key, StageState::Reached);
        let s = look(&snap);
        assert_eq!((s[0].at.number, &s[0].end), (2, &End::Queued(None)));
        assert_eq!(nums(&s[0]), [4]);
    }

    fn brief(number: u64, total: u64, closed: u64, parent: Option<u64>) -> IssueBrief {
        IssueBrief {
            r: IssueRef::new("acme/app", number),
            title: format!("e{number}"),
            state: IssueState::Open,
            labels: vec![],
            sub_issues: total,
            sub_issues_closed: closed,
            parent: parent.map(|p| IssueRef::new("acme/app", p)),
            body: String::new(),
            blockers: vec![],
        }
    }

    fn sub(number: u64, epic: u64, label: &str, blockers: &[u64]) -> Issue {
        Issue {
            status: IssueStatus {
                r: IssueRef::new("acme/app", number),
                title: String::new(),
                state: IssueState::Open,
                labels: vec![label.into()],
                created_at: jiff::Timestamp::now(),
                closed_at: None,
                merged_pr: None,
                merges: vec![],
            },
            parent: Some(IssueRef::new("acme/app", epic)),
            sub_issue_count: 0,
            sub_issues_completed: 0,
            native_blockers: blockers
                .iter()
                .map(|b| IssueRef::new("acme/app", *b))
                .collect(),
            body_blockers: vec![],
            lacks_design: false,
        }
    }

    #[test]
    fn an_epic_moves_while_a_sub_issue_below_it_does() {
        // Released, but its epic has no design to start from.
        let mut held = sub(81, 8, READY, &[]);
        held.lacks_design = true;
        let snap = Snapshot {
            issues: vec![
                sub(11, 1, NEEDS_INPUT, &[]),
                sub(21, 2, RUNNING, &[]),
                sub(41, 4, STATUS_BLOCKED, &[]),
                held,
            ],
            ..Snapshot::default()
        };
        let mut closed = brief(6, 1, 1, None);
        closed.state = IssueState::ClosedCompleted;
        let briefs = [
            brief(1, 3, 1, None),
            brief(2, 2, 0, Some(3)),
            brief(3, 1, 0, None),
            brief(4, 1, 0, None),
            brief(5, 2, 2, None),
            closed,
            brief(7, 0, 0, None),
            brief(8, 1, 0, None),
        ];
        let got: Vec<_> = epics(&snap, &briefs)
            .iter()
            .map(|e| (e.issue.number, e.progress.moving))
            .collect();
        assert_eq!(
            got,
            [
                (1, false),
                (2, true),
                (3, true),
                (4, false),
                (5, true),
                (8, false)
            ]
        );
    }

    #[test]
    fn an_unlabeled_epic_as_blocker_is_stuck_only_when_nothing_in_it_moves() {
        let mut snap = Snapshot {
            issues: vec![sub(21, 2, RUNNING, &[]), sub(9, 8, READY, &[2])],
            ..Snapshot::default()
        };
        let mut epic = sub(2, 0, "enhancement", &[]).status;
        epic.title = "e2".into();
        snap.others.insert(epic.r.key(), epic);
        let policy = Policy::default();
        let end = |snap: &Snapshot| {
            let es = epics(snap, &[brief(2, 3, 1, None)]);
            let s = analyze(&build(snap, &policy, &es), &Plan::default());
            assert_eq!(s.len(), 1);
            s[0].end.clone()
        };
        assert!(end(&snap).flows());
        assert_eq!(end(&snap).describe(), "epic, 1/3 sub-issues done");
        snap.issues[0].status.labels = vec![NEEDS_INPUT.into()];
        assert!(!end(&snap).flows());
    }
}
