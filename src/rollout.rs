//! How far done blockers are: whether a published release contains them, or
//! every commit that runs now (the `(released)` and `(deployed)` markers).
//!
//! The scheduler stays pure: [`Rollouts::resolve`] looks this up and puts it
//! into the snapshot. If in doubt, a blocker hasn't reached its stage.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::Result;
use jiff::SignedDuration;

use crate::github::{Gh, Reader, Release};
use crate::model::*;
use crate::scheduler::{Policy, blocker_done};

/// How long a `deployed_command` may take.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// How much older than a commit its descendants may claim to be: clocks
/// differ between the machines that made them.
const CLOCK_SKEW: SignedDuration = SignedDuration::from_hours(24);

/// What GitHub knows about releases and commits; tests bring their own.
pub trait Source {
    /// The published releases of `repo`, newest first.
    fn releases(&self, repo: &str) -> Result<Vec<Release>>;
    /// Whether `head` contains `base`. `None`: one of them is unknown there.
    fn contains(&self, repo: &str, base: &str, head: &str) -> Result<Option<bool>>;
}

impl Source for Gh {
    fn releases(&self, repo: &str) -> Result<Vec<Release>> {
        Gh::releases(self, repo)
    }
    fn contains(&self, repo: &str, base: &str, head: &str) -> Result<Option<bool>> {
        Gh::contains(self, repo, base, head)
    }
}

/// Each repository read by its owner's client, e.g. the review app's.
impl Source for crate::app::AppReader<'_> {
    fn releases(&self, repo: &str) -> Result<Vec<Release>> {
        self.gh_for_repo(repo).releases(repo)
    }
    fn contains(&self, repo: &str, base: &str, head: &str) -> Result<Option<bool>> {
        self.gh_for_repo(repo).contains(repo, base, head)
    }
}

/// The `deployed_command`s, keyed by the lowercase `owner/name`.
pub type Commands = BTreeMap<String, String>;

#[derive(Debug, Default)]
pub struct Rollouts {
    /// `(repo, base, head)`: whether `head` contains `base`. Never changes,
    /// so it outlives the poll.
    contains: BTreeMap<(String, String, String), bool>,
    /// This poll's releases and running commits per repository, or why they
    /// can't be told.
    releases: BTreeMap<String, Result<Vec<Release>, String>>,
    running: BTreeMap<String, Result<Vec<String>, String>>,
}

/// The markers of the issues that could start now: `dispatch:ready` and not
/// parked.
pub fn wanted(snap: &Snapshot) -> Vec<Dependency> {
    let waiting = snap.issues.iter().filter(|i| {
        i.status.state == IssueState::Open
            && i.status.has_label(READY)
            && !i.status.has_label(STATUS_BLOCKED)
    });
    waiting.flat_map(Issue::dependencies).collect()
}

impl Rollouts {
    /// Forgets what the last poll saw of releases and running commits.
    pub fn begin_poll(&mut self) {
        self.releases.clear();
        self.running.clear();
    }

    /// Looks up the stages of those of `deps` that are done, into
    /// `snap.stages`. Releases are read and commands run at most once per
    /// repository and poll, and only when one of them needs it.
    pub fn resolve(
        &mut self,
        src: &dyn Source,
        commands: &Commands,
        policy: &Policy,
        deps: &[Dependency],
        snap: &mut Snapshot,
    ) {
        let mut todo: BTreeMap<_, Result<Vec<Commit>, String>> = BTreeMap::new();
        for d in deps {
            if d.stages.is_empty() || snap.unresolved.contains_key(&d.r.key()) {
                continue;
            }
            let Some(s) = snap.status(&d.r).filter(|s| blocker_done(s, policy)) else {
                continue;
            };
            for &stage in &d.stages {
                todo.entry((d.r.key(), stage))
                    .or_insert_with(|| merge_commits(s));
            }
        }
        let deployed: BTreeSet<&String> = todo
            .iter()
            .filter(|((_, stage), commits)| *stage == Stage::Deployed && commits.is_ok())
            .map(|(((repo, _), _), _)| repo)
            .collect();
        self.run_commands(commands, &deployed);
        for ((key, stage), commits) in todo {
            let repo = &key.0;
            let state = commits.and_then(|c| match stage {
                Stage::Released => self.released(src, repo, &c),
                Stage::Deployed => self.deployed(src, repo, &c),
            });
            snap.stages
                .insert((key, stage), state.unwrap_or_else(StageState::Unknown));
        }
    }

    /// Runs the commands of `repos` that haven't run this poll, side by side,
    /// so that several slow ones together take no longer than one.
    fn run_commands(&mut self, commands: &Commands, repos: &BTreeSet<&String>) {
        let due: Vec<&String> = repos
            .iter()
            .copied()
            .filter(|r| !self.running.contains_key(*r))
            .collect();
        let results: Vec<_> = std::thread::scope(|scope| {
            let runs: Vec<_> = due
                .iter()
                .map(|repo| {
                    let cmd = commands.get(*repo);
                    scope.spawn(move || match cmd {
                        None => Err(format!("no deployed_command is configured for {repo}")),
                        Some(c) => run(c, COMMAND_TIMEOUT)
                            .and_then(|out| parse_commits(&out))
                            .map_err(|e| format!("deployed_command of {repo} {e}")),
                    })
                })
                .collect();
            runs.into_iter()
                .map(|r| {
                    r.join()
                        .unwrap_or_else(|_| Err("deployed_command panicked".into()))
                })
                .collect()
        });
        self.running.extend(due.into_iter().cloned().zip(results));
    }

    fn released(
        &mut self,
        src: &dyn Source,
        repo: &str,
        commits: &[Commit],
    ) -> Result<StageState, String> {
        let releases = self
            .releases
            .entry(repo.to_string())
            .or_insert_with(|| {
                src.releases(repo)
                    .map_err(|e| format!("reading the releases of {repo} failed: {e:#}"))
            })
            .clone()?;
        // A release older than the commits can't contain them. Skipping those
        // saves a comparison with every release the repository ever had.
        let newest = commits.iter().map(|c| c.committed_at).max();
        let mut doubt = None;
        for r in releases
            .iter()
            .filter(|r| newest.is_none_or(|t| r.commit.committed_at + CLOCK_SKEW >= t))
        {
            match self.contains_all(src, repo, commits, &r.commit.oid) {
                Ok(true) => return Ok(StageState::Reached),
                Ok(false) => {}
                Err(e) => doubt = Some(e),
            }
        }
        doubt.map_or(Ok(StageState::NotReleased), Err)
    }

    fn deployed(
        &mut self,
        src: &dyn Source,
        repo: &str,
        commits: &[Commit],
    ) -> Result<StageState, String> {
        let running = self
            .running
            .get(repo)
            .cloned()
            .unwrap_or_else(|| Err("not looked up".into()))?;
        let mut lacking = 0;
        for head in &running {
            if !self.contains_all(src, repo, commits, head)? {
                lacking += 1;
            }
        }
        Ok(match lacking {
            0 => StageState::Reached,
            _ => StageState::NotDeployed {
                lacking,
                running: running.len(),
            },
        })
    }

    fn contains_all(
        &mut self,
        src: &dyn Source,
        repo: &str,
        commits: &[Commit],
        head: &str,
    ) -> Result<bool, String> {
        for c in commits {
            let key = (repo.to_string(), c.oid.clone(), head.to_string());
            let known = match self.contains.get(&key) {
                Some(&known) => known,
                None => {
                    let found = src
                        .contains(repo, &c.oid, head)
                        .map_err(|e| format!("comparing commits in {repo} failed: {e:#}"))?;
                    let Some(found) = found else {
                        return Err(format!(
                            "GitHub can't compare {:.7} with {head:.7} in {repo}: one of them is unknown there",
                            c.oid
                        ));
                    };
                    self.contains.insert(key, found);
                    found
                }
            };
            if !known {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// The commits that put `s` on its repository's default branch.
fn merge_commits(s: &IssueStatus) -> Result<Vec<Commit>, String> {
    if s.merges.is_empty() {
        return Err("closed without a merged PR, so there is no commit to look for".into());
    }
    s.merges
        .iter()
        .map(|m| {
            if !m.pr.repo.eq_ignore_ascii_case(&s.r.repo) {
                return Err(format!("its PR {} is in another repository", m.pr));
            }
            m.commit
                .clone()
                .ok_or_else(|| format!("GitHub names no merge commit for PR {}", m.pr))
        })
        .collect()
}

/// One full commit SHA per line; blank lines and duplicates don't count.
fn parse_commits(out: &str) -> Result<Vec<String>, String> {
    let mut commits = BTreeSet::new();
    for line in out.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line.len() != 40 || !line.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!(
                "printed {:?}, which is not a full commit SHA",
                clip(line)
            ));
        }
        commits.insert(line.to_lowercase());
    }
    if commits.is_empty() {
        return Err("printed no commit".into());
    }
    Ok(commits.into_iter().collect())
}

fn clip(s: &str) -> String {
    s.chars().take(80).collect()
}

/// Runs a shell command and returns what it printed. After `timeout` it is
/// killed, with everything it started.
fn run(cmd: &str, timeout: Duration) -> Result<String, String> {
    let deadline = Instant::now() + timeout;
    let mut child = Command::new("sh")
        .args(["-c", cmd])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("didn't start: {e}"))?;
    let stdout = read_all(child.stdout.take());
    let stderr = read_all(child.stderr.take());
    let left = || deadline.saturating_duration_since(Instant::now());
    let finished = (|| {
        let out = stdout.recv_timeout(left()).ok()?;
        let err = stderr.recv_timeout(left()).ok()?;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Some((status, out, err)),
                Ok(None) if !left().is_zero() => std::thread::sleep(Duration::from_millis(10)),
                _ => return None,
            }
        }
    })();
    let Some((status, out, err)) = finished else {
        // The group's ID is the shell's process ID (`process_group(0)`).
        let _ = Command::new("sh")
            .args(["-c", &format!("kill -9 -{}", child.id())])
            .stderr(Stdio::null())
            .status();
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("timed out after {} s", timeout.as_secs()));
    };
    if !status.success() {
        let why = err.lines().rev().find(|l| !l.trim().is_empty());
        let why = why.map(|l| format!(": {}", clip(l.trim())));
        return Err(format!("failed ({status}){}", why.unwrap_or_default()));
    }
    Ok(out)
}

/// Reads a pipe to its end on a thread of its own.
fn read_all(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = pipe {
            let _ = p.read_to_end(&mut buf);
        }
        let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
    });
    rx
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use anyhow::bail;
    use jiff::Timestamp;

    use super::*;

    const APP: &str = "acme/app";

    fn day(d: u32) -> Timestamp {
        format!("2026-11-{d:02}T12:00:00Z").parse().unwrap()
    }

    /// A 40-digit SHA for commit `n`.
    fn sha(n: u32) -> String {
        format!("{n:040}")
    }

    fn commit(n: u32) -> Commit {
        Commit {
            oid: sha(n),
            committed_at: day(n),
        }
    }

    /// A linear history: a commit contains those with lower numbers. 99 is
    /// unknown.
    #[derive(Default)]
    struct Fake {
        releases: RefCell<Vec<Release>>,
        fails: Cell<bool>,
        release_calls: Cell<usize>,
        compares: Cell<usize>,
    }

    impl Fake {
        fn released(commits: &[u32]) -> Self {
            let f = Self::default();
            f.release(commits);
            f
        }
        fn release(&self, commits: &[u32]) {
            *self.releases.borrow_mut() = commits
                .iter()
                .map(|n| Release {
                    tag: format!("v{n}"),
                    commit: commit(*n),
                })
                .collect();
        }
    }

    impl Source for Fake {
        fn releases(&self, _: &str) -> Result<Vec<Release>> {
            self.release_calls.set(self.release_calls.get() + 1);
            if self.fails.get() {
                bail!("HTTP 502");
            }
            Ok(self.releases.borrow().clone())
        }
        fn contains(&self, _: &str, base: &str, head: &str) -> Result<Option<bool>> {
            self.compares.set(self.compares.get() + 1);
            if self.fails.get() {
                bail!("HTTP 502");
            }
            Ok((base != sha(99) && head != sha(99)).then(|| base <= head))
        }
    }

    /// Blocker #1, closed by PRs merged as `merges`.
    fn blocker(merges: &[u32]) -> IssueStatus {
        let merges: Vec<Merge> = merges
            .iter()
            .map(|n| Merge {
                pr: IssueRef::new(APP, 100 + u64::from(*n)),
                commit: Some(commit(*n)),
            })
            .collect();
        IssueStatus {
            r: IssueRef::new(APP, 1),
            title: "b".into(),
            state: IssueState::ClosedCompleted,
            labels: vec![],
            created_at: day(1),
            closed_at: None,
            merged_pr: merges.first().map(|m| m.pr.clone()),
            merges,
        }
    }

    fn look_up(
        r: &mut Rollouts,
        src: &Fake,
        cmd: Option<&str>,
        b: IssueStatus,
        stage: Stage,
    ) -> Option<StageState> {
        let mut snap = Snapshot::default();
        let dep = Dependency {
            r: b.r.clone(),
            stages: [stage].into(),
        };
        let key = b.r.key();
        snap.others.insert(key.clone(), b);
        let commands = cmd.map(|c| (APP.to_string(), c.to_string()));
        r.begin_poll();
        r.resolve(
            src,
            &commands.into_iter().collect(),
            &Policy::default(),
            &[dep],
            &mut snap,
        );
        snap.stages.remove(&(key, stage))
    }

    fn released(src: &Fake, merges: &[u32]) -> StageState {
        let b = blocker(merges);
        look_up(&mut Rollouts::default(), src, None, b, Stage::Released).unwrap()
    }

    fn deployed(cmd: &str) -> StageState {
        let (mut r, src) = (Rollouts::default(), Fake::default());
        look_up(&mut r, &src, Some(cmd), blocker(&[5]), Stage::Deployed).unwrap()
    }

    fn print(commits: &[u32]) -> String {
        let lines: Vec<String> = commits.iter().map(|n| sha(*n)).collect();
        format!("printf '%s\\n' {}", lines.join(" "))
    }

    #[track_caller]
    fn doubtful(s: StageState, why: &str) {
        match s {
            StageState::Unknown(w) => assert!(w.contains(why), "{w}"),
            s => panic!("{s:?}, not in doubt because: {why}"),
        }
    }

    #[test]
    fn released_once_a_release_contains_every_merge_commit() {
        assert_eq!(released(&Fake::default(), &[5]), StageState::NotReleased);
        assert_eq!(
            released(&Fake::released(&[4, 3]), &[5]),
            StageState::NotReleased
        );
        assert_eq!(released(&Fake::released(&[5]), &[5]), StageState::Reached);
        assert_eq!(
            released(&Fake::released(&[6, 4]), &[3, 5]),
            StageState::Reached
        );
        assert_eq!(
            released(&Fake::released(&[6]), &[3, 7]),
            StageState::NotReleased
        );
        // A release that can't be compared doesn't hide one that can.
        let mut unknown = commit(7);
        unknown.oid = sha(99);
        let src = Fake::released(&[6]);
        src.releases.borrow_mut().insert(
            0,
            Release {
                tag: "odd".into(),
                commit: unknown,
            },
        );
        assert_eq!(released(&src, &[5]), StageState::Reached);
        doubtful(released(&src, &[7]), "unknown there");
        src.fails.set(true);
        doubtful(released(&src, &[5]), "HTTP 502");
    }

    #[test]
    fn deployed_once_every_running_commit_contains_it() {
        assert_eq!(deployed(&print(&[5])), StageState::Reached);
        assert_eq!(deployed(&print(&[5, 7, 6])), StageState::Reached);
        // Blank lines and duplicates don't count.
        let lagging = format!("echo; {}; echo '  '", print(&[4, 6, 4, 7]));
        assert_eq!(
            deployed(&lagging),
            StageState::NotDeployed {
                lacking: 1,
                running: 3
            }
        );
    }

    #[test]
    fn a_rollback_takes_the_deployment_back() {
        let (mut r, src) = (Rollouts::default(), Fake::default());
        let mut at = |running: &[u32]| {
            let cmd = print(running);
            look_up(&mut r, &src, Some(&cmd), blocker(&[5]), Stage::Deployed).unwrap()
        };
        assert_eq!(at(&[6]), StageState::Reached);
        assert_eq!(
            at(&[4]),
            StageState::NotDeployed {
                lacking: 1,
                running: 1
            }
        );
        assert_eq!(at(&[6]), StageState::Reached);
        assert_eq!(src.compares.get(), 2, "each pair is compared once");
    }

    #[test]
    fn in_doubt_it_is_not_deployed() {
        let (mut r, src) = (Rollouts::default(), Fake::default());
        let none = look_up(&mut r, &src, None, blocker(&[5]), Stage::Deployed);
        doubtful(none.unwrap(), "no deployed_command is configured");
        let fails = format!("{}; echo no route >&2; exit 3", print(&[6]));
        doubtful(deployed(&fails), "no route");
        doubtful(deployed("true"), "printed no commit");
        doubtful(deployed(&format!("{}; echo v1.2", print(&[6]))), "v1.2");
        doubtful(deployed(&print(&[6, 99])), "unknown there");
        // GitHub down, or a blocker without a usable commit.
        src.fails.set(true);
        let cmd = print(&[6]);
        let s = look_up(&mut r, &src, Some(&cmd), blocker(&[5]), Stage::Deployed);
        doubtful(s.unwrap(), "HTTP 502");
        doubtful(released(&Fake::released(&[6]), &[]), "without a merged PR");
        let mut b = blocker(&[5]);
        b.merges[0].pr.repo = "acme/other".into();
        let s = look_up(&mut r, &Fake::released(&[6]), None, b, Stage::Released);
        doubtful(s.unwrap(), "in another repository");
        let mut b = blocker(&[5]);
        b.merges[0].commit = None;
        let s = look_up(&mut r, &Fake::released(&[6]), None, b, Stage::Released);
        doubtful(s.unwrap(), "no merge commit");
    }

    #[test]
    fn a_slow_command_is_killed_with_its_children() {
        let t = Instant::now();
        let short = Duration::from_millis(300);
        for cmd in [
            "sleep 20",
            "sleep 20 | cat",
            "sleep 20 & echo x",
            "exec >&- 2>&-; sleep 20",
        ] {
            let e = run(cmd, short).unwrap_err();
            assert!(e.contains("timed out"), "{cmd}: {e}");
        }
        assert!(t.elapsed() < Duration::from_secs(10));
        assert_eq!(run("echo hi", COMMAND_TIMEOUT).unwrap(), "hi\n");
    }

    #[test]
    fn looks_up_only_done_blockers_of_ready_issues_once_per_poll() {
        let count =
            std::env::temp_dir().join(format!("issuewright-rollout-{}", std::process::id()));
        let _ = std::fs::remove_file(&count);
        let cmd = format!("echo run >> '{}'; {}", count.display(), print(&[6]));
        let commands: Commands = [(APP.to_string(), cmd)].into();
        let runs = || std::fs::read_to_string(&count).map_or(0, |s| s.lines().count());
        let src = Fake::released(&[6]);
        let mut r = Rollouts::default();

        let mut open = blocker(&[]);
        open.state = IssueState::Open;
        let dependent = |n: u64, label: &str| {
            let mut status = blocker(&[]);
            status.r = IssueRef::new(APP, n);
            status.state = IssueState::Open;
            status.labels = vec![label.into()];
            Issue {
                status,
                parent: None,
                sub_issue_count: 0,
                sub_issues_completed: 0,
                native_blockers: vec![],
                body_blockers: crate::body::dependencies(
                    "## Blockers\n- #1 (deployed)\n- #1 (released)",
                    APP,
                ),
                lacks_design: false,
            }
        };
        let mut poll = |b: IssueStatus, label: &str| {
            let mut snap = Snapshot {
                issues: vec![dependent(2, label), dependent(3, label)],
                ..Snapshot::default()
            };
            snap.others.insert(b.r.key(), b);
            r.begin_poll();
            for _ in 0..2 {
                let deps = wanted(&snap);
                r.resolve(&src, &commands, &Policy::default(), &deps, &mut snap);
            }
            snap.stages.len()
        };
        assert_eq!(poll(open, READY), 0);
        assert_eq!(poll(blocker(&[5]), RUNNING), 0);
        assert_eq!((runs(), src.release_calls.get()), (0, 0));
        assert_eq!(poll(blocker(&[5]), READY), 2);
        assert_eq!((runs(), src.release_calls.get()), (1, 1));
        let compares = src.compares.get();
        assert_eq!(poll(blocker(&[5]), READY), 2);
        assert_eq!((runs(), src.release_calls.get()), (2, 2));
        assert_eq!(src.compares.get(), compares);
        let _ = std::fs::remove_file(&count);
    }
}
