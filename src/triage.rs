//! The issues nobody has decided on, for the Triage tab of `issuewright watch`:
//! which ones they are, their order, what each decision changes, and the list,
//! which a thread of its own loads from GitHub every few minutes.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::Result;
use jiff::Timestamp;

use crate::app::{AppTokens, ReviewApp};
use crate::config::Config;
use crate::github::{Gh, Reader};
use crate::model::*;

/// How often the list is loaded without being asked to.
const RELOAD: Duration = Duration::from_secs(300);

type Key = (String, u64);

/// An open issue nobody has released, parked or closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Undecided {
    pub r: IssueRef,
    pub title: String,
    /// As [`priority_of`] gives it.
    pub priority: u8,
    pub created_at: Timestamp,
}

/// Why there is nothing to decide about an issue, or `None` when there is.
pub fn settled(open: bool, labels: &[String], sub_issues: u64) -> Option<String> {
    let find = |want: &dyn Fn(&str) -> bool| labels.iter().find(|l| want(&l.to_lowercase()));
    if !open {
        Some("it is closed".into())
    } else if let Some(l) = find(&|l| l.starts_with("dispatch:") || l == STATUS_BLOCKED) {
        Some(format!("it has {l}"))
    } else if sub_issues > 0 || find(&|l| l == TYPE_EPIC).is_some() {
        Some("it is an epic".into())
    } else {
        None
    }
}

/// Sorts `items`: those that hold up the most ready issues first, then by
/// priority, then the newest.
pub fn sort(items: &mut [&Undecided], frees: &BTreeMap<Key, usize>) {
    items.sort_by_cached_key(|i| {
        let key = i.r.key();
        let held = frees.get(&key).copied().unwrap_or(0);
        (Reverse(held), i.priority, Reverse(i.created_at), key)
    });
}

/// What you can decide about an issue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Release,
    Park,
    /// As not planned.
    Close,
}

impl Decision {
    /// The label it adds.
    pub fn adds(self) -> Option<&'static str> {
        match self {
            Decision::Release => Some(READY),
            Decision::Park => Some(STATUS_BLOCKED),
            Decision::Close => None,
        }
    }

    /// Those of the issue's `labels` it removes, as spelled there. All others
    /// stay.
    pub fn removes(self, labels: &[String]) -> Vec<&str> {
        labels
            .iter()
            .map(String::as_str)
            .filter(|l| self != Decision::Close && l.eq_ignore_ascii_case(STATUS_TRIAGE))
            .collect()
    }
}

/// What the loading thread reports.
enum News {
    /// A load of this many repositories starts.
    Started(usize),
    Repo {
        name: String,
        /// When GitHub was asked: decisions made since aren't in `issues`.
        asked: Instant,
        issues: Result<Vec<Undecided>>,
    },
    /// The load is over; with the reason when it couldn't even start.
    Done(Result<()>),
}

/// The list as loaded so far.
pub struct List {
    /// By repository. One that can't be read keeps what it had.
    repos: BTreeMap<String, Vec<Undecided>>,
    /// Why a repository couldn't be read at the last try.
    errors: BTreeMap<String, String>,
    /// Decided on here, so gone even if a load that began before has them.
    decided: Vec<(IssueRef, Instant)>,
    /// Why the last load couldn't start.
    failed: Option<String>,
    pub loaded_at: Option<Timestamp>,
    /// Repositories read, of how many, while a load runs.
    pub loading: Option<(usize, usize)>,
    news: Receiver<News>,
    /// Asks the thread to load now. Dropping it ends the thread.
    wake: Sender<()>,
}

impl List {
    /// Starts loading the open issues of all configured repositories.
    pub fn start(cfg: &Config) -> Self {
        let (tx, news) = mpsc::channel();
        let (wake, woken) = mpsc::channel();
        let user = cfg.gh_user.clone();
        let repos: Vec<String> = cfg.repos.iter().map(|r| r.name.clone()).collect();
        let app = cfg.review_app.clone();
        std::thread::spawn(move || {
            // Read as the review app where it's installed, whose rate limit
            // isn't the one the sessions share; as the user otherwise.
            let app = app.and_then(|a| ReviewApp::load(&a).ok());
            let tokens = AppTokens::default();
            while load(user.as_deref(), &repos, &tx, app.as_ref(), &tokens).is_ok() {
                if woken.recv_timeout(RELOAD) == Err(RecvTimeoutError::Disconnected) {
                    return;
                }
            }
        });
        Self::new(news, wake)
    }

    fn new(news: Receiver<News>, wake: Sender<()>) -> Self {
        Self {
            repos: BTreeMap::new(),
            errors: BTreeMap::new(),
            decided: vec![],
            failed: None,
            loaded_at: None,
            loading: Some((0, 0)),
            news,
            wake,
        }
    }

    /// A list as it is after a load, for tests of what shows it.
    #[cfg(test)]
    pub fn loaded(issues: Vec<Undecided>, errors: &[(&str, &str)]) -> Self {
        let (wake, woken) = mpsc::channel();
        // Keeps `reload` working.
        std::mem::forget(woken);
        let errors = errors.iter().map(|(r, e)| (r.to_string(), e.to_string()));
        Self {
            repos: [("o/a".to_string(), issues)].into(),
            errors: errors.collect(),
            loaded_at: Some(Timestamp::now()),
            loading: None,
            ..Self::new(mpsc::channel().1, wake)
        }
    }

    /// Loads again now, unless a load runs already.
    pub fn reload(&mut self) {
        if self.loading.is_none() && self.wake.send(()).is_ok() {
            self.loading = Some((0, 0));
        }
    }

    /// Takes in what the thread reported since the last call.
    pub fn poll(&mut self) {
        while let Ok(news) = self.news.try_recv() {
            match news {
                News::Started(repos) => self.loading = Some((0, repos)),
                News::Repo {
                    name,
                    asked,
                    issues,
                } => {
                    if let Some((read, _)) = &mut self.loading {
                        *read += 1;
                    }
                    match issues {
                        Ok(issues) => {
                            self.decided.retain(|(r, at)| {
                                !r.repo.eq_ignore_ascii_case(&name) || *at >= asked
                            });
                            self.errors.remove(&name);
                            self.repos.insert(name, issues);
                        }
                        Err(e) => {
                            self.errors.insert(name, format!("{e:#}"));
                        }
                    }
                }
                News::Done(result) => {
                    self.loading = None;
                    match result {
                        Ok(()) => {
                            self.failed = None;
                            self.loaded_at = Some(Timestamp::now());
                        }
                        Err(e) => self.failed = Some(format!("{e:#}")),
                    }
                }
            }
        }
    }

    /// The undecided issues, in no particular order.
    pub fn issues(&self) -> Vec<&Undecided> {
        let gone: Vec<Key> = self.decided.iter().map(|(r, _)| r.key()).collect();
        self.repos
            .values()
            .flatten()
            .filter(|i| gone.is_empty() || !gone.contains(&i.r.key()))
            .collect()
    }

    /// What went wrong at the last load.
    pub fn errors(&self) -> Vec<String> {
        let repos = self.errors.iter().map(|(r, e)| format!("{r}: {e}"));
        self.failed.iter().cloned().chain(repos).collect()
    }

    /// Drops an issue that was just decided on.
    pub fn decided(&mut self, r: IssueRef) {
        self.decided.push((r, Instant::now()));
    }
}

/// Reads every repository once. An error means nobody listens anymore.
fn load(
    user: Option<&str>,
    repos: &[String],
    news: &Sender<News>,
    app: Option<&ReviewApp>,
    tokens: &AppTokens,
) -> Result<(), mpsc::SendError<News>> {
    news.send(News::Started(repos.len()))?;
    let gh = match Gh::new(user) {
        Ok(gh) => gh,
        Err(e) => return news.send(News::Done(Err(e))),
    };
    let reader = tokens.reader(app, &gh);
    for name in repos {
        let asked = Instant::now();
        news.send(News::Repo {
            name: name.clone(),
            asked,
            issues: reader.gh_for_repo(name).undecided(name),
        })?;
    }
    news.send(News::Done(Ok(())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(ls: &[&str]) -> Vec<String> {
        ls.iter().map(|l| l.to_string()).collect()
    }

    fn issue(number: u64, priority: u8, day: u8) -> Undecided {
        Undecided {
            r: IssueRef::new("o/a", number),
            title: format!("t{number}"),
            priority,
            created_at: format!("2026-12-{day:02}T10:00:00Z").parse().unwrap(),
        }
    }

    #[test]
    fn lists_only_what_nobody_decided_on() {
        let why = |ls: &[&str]| settled(true, &labels(ls), 0);
        assert_eq!(why(&[]), None);
        assert_eq!(why(&["bug", "priority:P1", STATUS_TRIAGE]), None);
        for l in ALL_LABELS {
            assert_eq!(why(&["bug", l]), Some(format!("it has {l}")));
        }
        assert!(why(&["dispatch:something-new"]).is_some());
        assert!(why(&["Status:Blocked"]).is_some());
        assert!(why(&[TYPE_EPIC]).is_some());
        assert!(settled(true, &[], 1).is_some());
        assert!(settled(false, &[], 0).is_some());
    }

    #[test]
    fn orders_by_what_it_frees_then_priority_then_newest() {
        let all = [
            issue(1, 5, 9),
            issue(2, 1, 1),
            issue(3, 1, 2),
            issue(4, 0, 1),
            issue(5, 5, 1),
            issue(6, 4, 1),
        ];
        let frees = [(all[4].r.key(), 3), (all[5].r.key(), 1)].into();
        let mut items: Vec<&Undecided> = all.iter().collect();
        sort(&mut items, &frees);
        let order: Vec<u64> = items.iter().map(|i| i.r.number).collect();
        assert_eq!(order, [5, 6, 4, 3, 2, 1]);
    }

    #[test]
    fn a_decision_changes_only_its_own_labels() {
        let ls = labels(&["bug", "Status:Triage", "priority:P1"]);
        assert_eq!(Decision::Release.adds(), Some(READY));
        assert_eq!(Decision::Release.removes(&ls), ["Status:Triage"]);
        assert_eq!(Decision::Park.adds(), Some(STATUS_BLOCKED));
        assert_eq!(Decision::Park.removes(&ls), ["Status:Triage"]);
        assert_eq!(Decision::Close.adds(), None);
        assert!(Decision::Close.removes(&ls).is_empty());
        assert!(Decision::Release.removes(&labels(&["bug"])).is_empty());
    }

    #[test]
    fn one_unreadable_repository_leaves_the_others() {
        let (tx, news) = mpsc::channel();
        let (wake, woken) = mpsc::channel();
        let mut l = List::new(news, wake);
        let repo = |name: &str, asked, issues| {
            tx.send(News::Repo {
                name: name.into(),
                asked,
                issues,
            })
            .unwrap()
        };
        let numbers = |l: &List| -> Vec<u64> { l.issues().iter().map(|i| i.r.number).collect() };

        tx.send(News::Started(2)).unwrap();
        let before = Instant::now();
        repo("o/a", before, Ok(vec![issue(1, 5, 1), issue(2, 5, 1)]));
        l.poll();
        assert_eq!((l.loading, l.loaded_at), (Some((1, 2)), None));
        repo("o/b", before, Err(anyhow::anyhow!("HTTP 502")));
        tx.send(News::Done(Ok(()))).unwrap();
        l.poll();
        assert_eq!(numbers(&l), [1, 2]);
        assert_eq!(l.errors(), ["o/b: HTTP 502"]);
        assert!(l.loading.is_none() && l.loaded_at.is_some());

        // A load that began before a decision doesn't bring the issue back.
        l.decided(IssueRef::new("o/a", 1));
        assert_eq!(numbers(&l), [2]);
        repo("o/a", before, Ok(vec![issue(1, 5, 1), issue(2, 5, 1)]));
        l.poll();
        assert_eq!(numbers(&l), [2]);
        // A later one does: someone took the decision back.
        std::thread::sleep(Duration::from_millis(2));
        repo("o/a", Instant::now(), Ok(vec![issue(1, 5, 1)]));
        repo("o/b", Instant::now(), Ok(vec![]));
        l.poll();
        assert_eq!(numbers(&l), [1]);
        assert!(l.errors().is_empty());

        // Asking twice loads once.
        l.reload();
        l.reload();
        assert_eq!(woken.try_iter().count(), 1);
    }
}
