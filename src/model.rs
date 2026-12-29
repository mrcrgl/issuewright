//! A snapshot of the issues issuewright looks at. Built from GitHub by `github.rs`,
//! consumed by the pure scheduler in `scheduler.rs`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

pub const READY: &str = "dispatch:ready";
pub const RUNNING: &str = "dispatch:running";
pub const NEEDS_INPUT: &str = "dispatch:needs-input";
pub const REVIEW: &str = "dispatch:review";
/// PR open and pushed; issuewright waits for its checks, no session runs.
pub const CI: &str = "dispatch:ci";
/// Set by a reviewer session that issuewright started: the PR may be merged.
pub const APPROVED: &str = "dispatch:approved";
/// Set by issuewright once it handed the approved PR to GitHub's auto-merge.
pub const MERGING: &str = "dispatch:merging";
/// Set by a reviewer session that found defects the PR's author can fix
/// without a decision from you: issuewright resumes the session that wrote it.
pub const CHANGES: &str = "dispatch:changes-requested";
pub const ALL_LABELS: [&str; 8] = [
    READY,
    RUNNING,
    NEEDS_INPUT,
    CI,
    REVIEW,
    CHANGES,
    APPROVED,
    MERGING,
];

pub const STATUS_BLOCKED: &str = "status:blocked";
/// What some repositories put on issues nobody has decided on.
pub const STATUS_TRIAGE: &str = "status:triage";
/// Marks an epic even before (or without) native sub-issues.
pub const TYPE_EPIC: &str = "type:epic";
/// Marks the sub-issue whose PR is the epic's design. You merge that PR
/// yourself; the epic's other sub-issues wait for it.
pub const TYPE_DESIGN: &str = "type:design";
/// Set by issuewright on every open issue with sub-issues, to find epics by
/// label.
pub const EPIC: &str = "epic";
pub const STATUS_IN_PROGRESS: &str = "status:in-progress";
pub const STATUS_REVIEW: &str = "status:review";

/// An issue (or pull request) by repository and number.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct IssueRef {
    /// `owner/name`, as GitHub spells it.
    pub repo: String,
    pub number: u64,
}

impl IssueRef {
    pub fn new(repo: impl Into<String>, number: u64) -> Self {
        Self {
            repo: repo.into(),
            number,
        }
    }

    /// Case-insensitive key; GitHub repository names are case-insensitive.
    pub fn key(&self) -> (String, u64) {
        (self.repo.to_lowercase(), self.number)
    }

    pub fn short(&self) -> String {
        let name = self.repo.rsplit('/').next().unwrap_or(&self.repo);
        format!("{name}#{}", self.number)
    }
}

impl fmt::Display for IssueRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}#{}", self.repo, self.number)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IssueState {
    Open,
    ClosedCompleted,
    /// Closed as not planned or duplicate.
    ClosedOther,
}

/// What every issue in the snapshot carries, whether it is a candidate, a
/// blocker, an epic or a sibling sub-issue.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IssueStatus {
    pub r: IssueRef,
    pub title: String,
    pub state: IssueState,
    pub labels: Vec<String>,
    pub created_at: Timestamp,
    pub closed_at: Option<Timestamp>,
    /// A merged pull request that closes this issue and targets its
    /// repository's default branch.
    pub merged_pr: Option<IssueRef>,
    /// Every such pull request, with its merge commit.
    #[serde(default)]
    pub merges: Vec<Merge>,
}

/// A merged pull request and the commit it left on the default branch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Merge {
    pub pr: IssueRef,
    /// `None` when GitHub names none.
    pub commit: Option<Commit>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub oid: String,
    pub committed_at: Timestamp,
}

/// What a blocker has to reach beyond being done: the marker after its
/// reference, `(released)` or `(deployed)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// A published release of its repository contains it.
    Released,
    /// Every commit its repository's `deployed_command` reports contains it.
    Deployed,
}

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Stage::Released => "released",
            Stage::Deployed => "deployed",
        }
    }
}

/// Whether a done blocker reached a [`Stage`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageState {
    Reached,
    /// No published release contains it.
    NotReleased,
    /// `lacking` of the `running` commits don't contain it.
    NotDeployed {
        lacking: usize,
        running: usize,
    },
    /// Can't be determined, with the reason. Counts as not reached.
    Unknown(String),
}

impl StageState {
    pub fn describe(&self, stage: Stage) -> String {
        match self {
            StageState::Reached => stage.name().into(),
            StageState::NotReleased => "merged, waiting for a release".into(),
            StageState::NotDeployed { lacking, running } => format!(
                "merged, waiting for the deployment: {lacking} of {running} running commits lack it"
            ),
            StageState::Unknown(why) => {
                format!("can't tell whether it is {}: {why}", stage.name())
            }
        }
    }
}

/// A blocker as an issue declares it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dependency {
    pub r: IssueRef,
    /// What it has to reach, besides being done.
    pub stages: BTreeSet<Stage>,
}

impl From<IssueRef> for Dependency {
    fn from(r: IssueRef) -> Self {
        Self {
            r,
            stages: BTreeSet::new(),
        }
    }
}

/// Each blocker once, in order, with the stages of all its mentions.
pub fn merge_dependencies(all: impl IntoIterator<Item = Dependency>) -> Vec<Dependency> {
    let mut out: Vec<Dependency> = Vec::new();
    for d in all {
        match out.iter_mut().find(|o| o.r.key() == d.r.key()) {
            Some(o) => o.stages.extend(d.stages),
            None => out.push(d),
        }
    }
    out
}

impl IssueStatus {
    pub fn has_label(&self, l: &str) -> bool {
        self.labels.iter().any(|x| x.eq_ignore_ascii_case(l))
    }

    /// `priority:P0`..`priority:P4`, or the legacy `P0`..`P4`. Lower is more
    /// urgent; issues without a priority sort after P4.
    pub fn priority(&self) -> u8 {
        priority_of(&self.labels)
    }
}

pub fn priority_of(labels: &[String]) -> u8 {
    labels
        .iter()
        .filter_map(|l| {
            let l = l.strip_prefix("priority:").unwrap_or(l);
            let d = l.strip_prefix('P').or_else(|| l.strip_prefix('p'))?;
            match d.parse::<u8>() {
                Ok(n) if n <= 4 => Some(n),
                _ => None,
            }
        })
        .min()
        .unwrap_or(5)
}

/// An issue carrying one of the `dispatch:*` labels.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Issue {
    pub status: IssueStatus,
    pub parent: Option<IssueRef>,
    /// Number of sub-issues; more than zero makes this an epic.
    pub sub_issue_count: u64,
    /// How many of them are closed.
    #[serde(default)]
    pub sub_issues_completed: u64,
    /// GitHub's native "blocked by" relations.
    pub native_blockers: Vec<IssueRef>,
    /// References under the `Dependencies / Blockers` heading of the body.
    pub body_blockers: Vec<Dependency>,
    /// Its epic needs a design first and has no `type:design` sub-issue
    /// (see `design::require`).
    #[serde(default)]
    pub lacks_design: bool,
}

impl Issue {
    pub fn r(&self) -> &IssueRef {
        &self.status.r
    }

    /// Native and body blockers, without duplicates. Neither the issue itself
    /// nor its parent counts: a parent closes only after its sub-issues, so a
    /// sub-issue waiting on it would wait forever. Bodies mention the parent
    /// for context ("None beyond #575's landed slices").
    pub fn dependencies(&self) -> Vec<Dependency> {
        let parent = self.parent.as_ref().map(IssueRef::key);
        let native = self.native_blockers.iter().cloned().map(Dependency::from);
        merge_dependencies(
            native
                .chain(self.body_blockers.iter().cloned())
                .filter(|d| d.r.key() != self.r().key() && Some(d.r.key()) != parent),
        )
    }

    /// The issues of [`Self::dependencies`].
    pub fn blockers(&self) -> Vec<IssueRef> {
        self.dependencies().into_iter().map(|d| d.r).collect()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Epic {
    pub status: IssueStatus,
    /// In the epic's own order.
    pub sub_issues: Vec<IssueStatus>,
}

/// An open pull request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequest {
    pub r: IssueRef,
    pub head_ref: String,
    pub head_sha: String,
    pub draft: bool,
}

/// An open pull request that carries `dispatch:review` or
/// `dispatch:approved` itself.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LabeledPr {
    /// The PR's number, title and labels, as for an issue.
    pub status: IssueStatus,
    pub pr: PullRequest,
    /// The open issues of its repository it closes (`Closes #N`).
    pub closes: Vec<IssueRef>,
    /// From a branch of its own repository into the default branch, the
    /// only PRs issuewright reviews and merges.
    pub own_into_default: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Snapshot {
    /// Open issues with a `dispatch:*` label in the watched repositories.
    pub issues: Vec<Issue>,
    /// Parents of those issues, keyed by `IssueRef::key`.
    pub epics: BTreeMap<(String, u64), Epic>,
    /// Status of every other issue the scheduler needs (blockers).
    pub others: BTreeMap<(String, u64), IssueStatus>,
    /// Blockers that couldn't be resolved, with the reason.
    pub unresolved: BTreeMap<(String, u64), String>,
    /// How far the done blockers with a marker are, looked up by
    /// `rollout::Rollouts`.
    #[serde(default)]
    pub stages: BTreeMap<((String, u64), Stage), StageState>,
    /// Open pull requests labeled `dispatch:review` or `dispatch:approved`.
    #[serde(default)]
    pub prs: Vec<LabeledPr>,
}

impl Snapshot {
    /// The labels' holder a session is keyed on: a `dispatch:*` issue, or a
    /// labeled pull request reviewed on its own.
    pub fn labeled(&self, r: &IssueRef) -> Option<&IssueStatus> {
        let k = r.key();
        self.issues
            .iter()
            .map(|i| &i.status)
            .chain(self.prs.iter().map(|p| &p.status))
            .find(|s| s.r.key() == k)
    }

    /// Looks an issue's status up wherever the snapshot has it.
    pub fn status(&self, r: &IssueRef) -> Option<&IssueStatus> {
        let k = r.key();
        if let Some(s) = self.others.get(&k) {
            return Some(s);
        }
        if let Some(i) = self.issues.iter().find(|i| i.r().key() == k) {
            return Some(&i.status);
        }
        if let Some(e) = self.epics.get(&k) {
            return Some(&e.status);
        }
        self.epics
            .values()
            .flat_map(|e| e.sub_issues.iter())
            .find(|s| s.r.key() == k)
    }
}
