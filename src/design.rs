//! An epic's design goes before its implementation.
//!
//! An epic (`type:epic`) has a sub-issue labeled `type:design`, whose pull
//! request adds the design document. Until you merge it, none of the epic's
//! other sub-issues starts. The design counts as a blocker of each of them,
//! so scheduling, the graph and `watch` treat it like any other; only an
//! epic without a design issue needs a case of its own.

use crate::model::*;

/// Makes every sub-issue of a `type:epic` issue in `snap` wait for the
/// epic's design. A parent without the label, such as an issue a session
/// split into parts, needs none.
pub fn require(snap: &mut Snapshot) {
    let Snapshot { issues, epics, .. } = snap;
    for i in issues {
        let Some(epic) = i.parent.as_ref().and_then(|p| epics.get(&p.key())) else {
            continue;
        };
        if !epic.status.has_label(TYPE_EPIC) || i.status.has_label(TYPE_DESIGN) {
            continue;
        }
        // One closed as not planned was dropped, perhaps for another.
        let designs: Vec<IssueRef> = epic
            .sub_issues
            .iter()
            .filter(|s| s.has_label(TYPE_DESIGN) && s.state != IssueState::ClosedOther)
            .map(|s| s.r.clone())
            .collect();
        i.lacks_design = designs.is_empty() && !epic.sub_issues.iter().any(under_way);
        i.native_blockers.extend(designs);
    }
}

/// The epics that hold a ready sub-issue back because they have no design
/// issue, each once.
pub fn missing(snap: &Snapshot) -> Vec<IssueRef> {
    let mut out: Vec<IssueRef> = snap
        .issues
        .iter()
        .filter(|i| i.lacks_design && i.status.has_label(READY))
        .filter_map(|i| i.parent.clone())
        .collect();
    out.sort_by_key(IssueRef::key);
    out.dedup_by_key(|r| r.key());
    out
}

/// Implementation has begun, so a design can't go before it any more: an
/// epic from before this rule, or follow-ups to one that is nearly done.
fn under_way(s: &IssueStatus) -> bool {
    s.state == IssueState::ClosedCompleted
        || s.merged_pr.is_some()
        || (s.state == IssueState::Open
            && [RUNNING, CI, REVIEW, CHANGES, APPROVED, MERGING]
                .iter()
                .any(|l| s.has_label(l)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BlockerDone;
    use crate::graph::{self, End};
    use crate::scheduler::{Capacity, History, Plan, Policy, Verdict, schedule};
    use jiff::Timestamp;
    use std::collections::BTreeMap;

    const REPO: &str = "acme/app";

    fn st(n: u64, labels: &[&str]) -> IssueStatus {
        IssueStatus {
            r: IssueRef::new(REPO, n),
            title: format!("issue {n}"),
            state: IssueState::Open,
            labels: labels.iter().map(|l| l.to_string()).collect(),
            created_at: Timestamp::now(),
            closed_at: None,
            merged_pr: None,
            merges: vec![],
        }
    }

    /// Epic #10 with `subs`; its open sub-issues with a `dispatch:*` label
    /// are in the snapshot, as when read from GitHub.
    fn snap(epic_labels: &[&str], subs: Vec<IssueStatus>) -> Snapshot {
        let epic = IssueRef::new(REPO, 10);
        let issues = subs
            .iter()
            .filter(|s| s.state == IssueState::Open)
            .filter(|s| ALL_LABELS.iter().any(|l| s.has_label(l)))
            .map(|s| Issue {
                status: s.clone(),
                parent: Some(epic.clone()),
                sub_issue_count: 0,
                sub_issues_completed: 0,
                native_blockers: vec![],
                body_blockers: vec![],
                lacks_design: false,
            })
            .collect();
        let mut s = Snapshot {
            issues,
            ..Snapshot::default()
        };
        s.epics.insert(
            epic.key(),
            Epic {
                status: st(10, epic_labels),
                sub_issues: subs,
            },
        );
        require(&mut s);
        s
    }

    fn policy() -> Policy {
        Policy {
            blocker_done: BlockerDone::MergedOrClosed,
            max_started_epics: None,
            max_sessions: 10,
            max_in_ci: BTreeMap::new(),
            hold: None,
            held: BTreeMap::new(),
            only_priority: None,
        }
    }

    fn plan(s: &Snapshot) -> Plan {
        let cap = Capacity {
            running: 0,
            free_slots: [(REPO.to_string(), 5)].into(),
        };
        schedule(s, &policy(), &cap, &History::default())
    }

    fn claimed(s: &Snapshot) -> Vec<u64> {
        plan(s).claims().map(|e| e.issue.number).collect()
    }

    #[test]
    fn only_the_design_starts_until_its_pr_merged() {
        let mut design = st(11, &[TYPE_DESIGN, READY]);
        let part = st(12, &[READY, "priority:P0"]);
        let s = snap(&[TYPE_EPIC], vec![design.clone(), part.clone()]);
        assert_eq!(claimed(&s), [11]);
        assert!(plan(&s).entries.iter().any(|e| e.issue.number == 12
            && e.verdict == Verdict::Waiting("waiting on app#11 (open, no merged PR)".into())));

        // Waiting for your approval: the parts are held by a question to you.
        design.labels = vec![TYPE_DESIGN.into(), NEEDS_INPUT.into()];
        let s = snap(&[TYPE_EPIC], vec![design.clone(), part.clone()]);
        assert!(claimed(&s).is_empty());
        let stalls = graph::analyze(&graph::build(&s, &policy(), &[]), &plan(&s));
        assert_eq!(
            (stalls[0].at.number, &stalls[0].end),
            (11, &End::NeedsInput)
        );

        design.merged_pr = Some(IssueRef::new(REPO, 99));
        let s = snap(&[TYPE_EPIC], vec![design, part]);
        assert_eq!(claimed(&s), [12]);
        // The session is pointed at the design's PR as a landed blocker.
        assert_eq!(s.issues[1].blockers(), [IssueRef::new(REPO, 11)]);
    }

    #[test]
    fn an_epic_without_a_design_holds_its_parts_and_needs_you() {
        let mut dropped = st(11, &[TYPE_DESIGN]);
        dropped.state = IssueState::ClosedOther;
        for subs in [
            vec![st(12, &[READY]), st(13, &[READY])],
            vec![dropped, st(12, &[READY]), st(13, &[READY])],
            // A question on a part doesn't let the others past the design.
            vec![st(12, &[READY]), st(13, &[READY]), st(14, &[NEEDS_INPUT])],
        ] {
            let s = snap(&[TYPE_EPIC], subs);
            assert!(claimed(&s).is_empty());
            assert_eq!(missing(&s), [IssueRef::new(REPO, 10)]);
            let nodes = graph::build(&s, &policy(), &[]);
            let stalls = graph::analyze(&nodes, &plan(&s));
            assert_eq!(stalls.len(), 1);
            assert_eq!((stalls[0].at.number, stalls[0].held), (10, 2));
            assert_eq!(stalls[0].end, End::NoDesign);
            assert!(!stalls[0].end.flows());
            assert_eq!(graph::backlog(&nodes, &plan(&s)).held, 2);
        }
    }

    #[test]
    fn a_split_issue_and_an_epic_under_way_need_no_design() {
        let s = snap(&[], vec![st(12, &[READY])]);
        assert_eq!(claimed(&s), [12]);

        let mut done = st(11, &[]);
        done.state = IssueState::ClosedCompleted;
        let s = snap(&[TYPE_EPIC], vec![done.clone(), st(12, &[READY])]);
        assert_eq!(claimed(&s), [12]);
        assert!(missing(&s).is_empty());

        // Once it has a design issue, that one counts all the same.
        let design = st(13, &[TYPE_DESIGN]);
        let s = snap(&[TYPE_EPIC], vec![done, design, st(12, &[READY])]);
        assert!(claimed(&s).is_empty());
    }
}
