//! Slots set aside because preparing them failed: which slot to use instead,
//! and when to check a broken one again.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::config::RepoConfig;
use crate::state::SlotLock;

/// The longest wait between two checks of a slot.
const MAX_WAIT_MINUTES: i64 = 10;

/// A slot that couldn't be prepared. No session gets it until a check
/// succeeds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnhealthySlot {
    pub repo: String,
    pub slot: usize,
    /// The last failure, on one line.
    pub error: String,
    pub since: DateTime<Utc>,
    /// When it last failed.
    pub failed_at: DateTime<Utc>,
    pub failures: u32,
}

impl UnhealthySlot {
    fn is(&self, repo: &str, slot: usize) -> bool {
        self.repo.eq_ignore_ascii_case(repo) && self.slot == slot
    }

    /// When the slot is checked again: 1, 2, 4, 8, then every 10 minutes
    /// after a failure.
    pub fn next_check(&self) -> DateTime<Utc> {
        let minutes = 1i64 << self.failures.saturating_sub(1).min(10);
        self.failed_at + Duration::minutes(minutes.min(MAX_WAIT_MINUTES))
    }
}

/// Why no session could start: every slot of the repository is taken or set
/// aside. The slots' own failures are logged where they happen, so this is a
/// reason to wait, not an error of the issue.
#[derive(Debug, PartialEq, Eq)]
pub struct NoFreeSlot {
    pub repo: String,
    pub unhealthy: usize,
}

impl std::fmt::Display for NoFreeSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no free slot in {}", self.repo)?;
        if self.unhealthy > 0 {
            write!(f, " ({} set aside as unhealthy)", self.unhealthy)?;
        }
        Ok(())
    }
}

impl std::error::Error for NoFreeSlot {}

pub fn find<'a>(all: &'a [UnhealthySlot], repo: &str, slot: usize) -> Option<&'a UnhealthySlot> {
    all.iter().find(|u| u.is(repo, slot))
}

/// Records that preparing or checking a slot failed.
pub fn record_failure(
    all: &mut Vec<UnhealthySlot>,
    repo: &str,
    slot: usize,
    error: &str,
    now: DateTime<Utc>,
) {
    let error = error
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    match all.iter_mut().find(|u| u.is(repo, slot)) {
        Some(u) => {
            u.error = error;
            u.failed_at = now;
            u.failures += 1;
        }
        None => all.push(UnhealthySlot {
            repo: repo.to_string(),
            slot,
            error,
            since: now,
            failed_at: now,
            failures: 1,
        }),
    }
}

/// Makes a slot usable again.
pub fn recover(all: &mut Vec<UnhealthySlot>, repo: &str, slot: usize) {
    all.retain(|u| !u.is(repo, slot));
}

fn locked(locks: &[SlotLock], repo: &str, slot: usize) -> bool {
    locks
        .iter()
        .any(|l| l.repo.eq_ignore_ascii_case(repo) && l.slot == slot)
}

/// The slots of `repo` that are set aside and hold no session.
pub fn set_aside<'a>(
    repo: &RepoConfig,
    locks: &[SlotLock],
    unhealthy: &'a [UnhealthySlot],
) -> Vec<&'a UnhealthySlot> {
    (1..=repo.slots)
        .filter(|i| !locked(locks, &repo.name, *i))
        .filter_map(|i| find(unhealthy, &repo.name, i))
        .collect()
}

/// The slot for the next session: `preferred` if it is free and healthy,
/// else the lowest slot that is.
pub fn choose(
    repo: &RepoConfig,
    locks: &[SlotLock],
    unhealthy: &[UnhealthySlot],
    preferred: Option<usize>,
) -> Result<usize, NoFreeSlot> {
    let usable = |i: &usize| {
        (1..=repo.slots).contains(i)
            && !locked(locks, &repo.name, *i)
            && find(unhealthy, &repo.name, *i).is_none()
    };
    preferred
        .into_iter()
        .chain(1..=repo.slots)
        .find(usable)
        .ok_or_else(|| NoFreeSlot {
            repo: repo.short().to_string(),
            unhealthy: set_aside(repo, locks, unhealthy).len(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(slots: usize) -> RepoConfig {
        let cfg: crate::config::Config = toml::from_str(&format!(
            "home = \"/x\"\n[[repo]]\nname = \"acme/app\"\nslots = {slots}\n"
        ))
        .unwrap();
        cfg.repos[0].clone()
    }

    fn lock(slot: usize) -> SlotLock {
        serde_json::from_value(serde_json::json!({
            "repo": "acme/app",
            "slot": slot,
            "issue": crate::model::IssueRef::new("acme/app", 7),
            "mode": "interactive",
            "branch": "feat/7-x",
            "name": "app#7",
            "tmux_window": null,
            "pid": null,
            "started_at": "2026-12-01T10:00:00Z",
        }))
        .unwrap()
    }

    fn at(min: i64) -> DateTime<Utc> {
        "2026-12-01T10:00:00Z".parse::<DateTime<Utc>>().unwrap() + Duration::minutes(min)
    }

    #[test]
    fn the_lowest_healthy_slot_goes_first() {
        let r = repo(3);
        assert_eq!(choose(&r, &[], &[], None), Ok(1));
        assert_eq!(choose(&r, &[lock(1)], &[], None), Ok(2));
        assert_eq!(choose(&r, &[], &[], Some(3)), Ok(3));
        assert_eq!(choose(&r, &[lock(3)], &[], Some(3)), Ok(1));
        // The slot of an old conversation may no longer be configured.
        assert_eq!(choose(&r, &[], &[], Some(4)), Ok(1));
    }

    #[test]
    fn an_unhealthy_slot_is_skipped_until_it_recovers() {
        let r = repo(2);
        let mut bad = Vec::new();
        record_failure(&mut bad, "Acme/App", 1, "fatal: x\n  hint: y\n", at(0));
        assert_eq!(bad[0].error, "fatal: x; hint: y");
        assert_eq!(choose(&r, &[], &bad, None), Ok(2));
        assert_eq!(choose(&r, &[], &bad, Some(1)), Ok(2));
        // Not even a due check makes it usable; only a successful one does.
        assert_eq!(
            choose(&r, &[lock(2)], &bad, None),
            Err(NoFreeSlot {
                repo: "app".into(),
                unhealthy: 1
            })
        );
        assert_eq!(set_aside(&r, &[], &bad).len(), 1);
        assert!(set_aside(&r, &[lock(1)], &bad).is_empty());
        recover(&mut bad, "acme/app", 1);
        assert_eq!(choose(&r, &[], &bad, None), Ok(1));
    }

    #[test]
    fn checks_back_off_to_ten_minutes() {
        let mut bad = Vec::new();
        let mut waits = Vec::new();
        for n in 0..6 {
            record_failure(&mut bad, "acme/app", 1, "x", at(n * 60));
            waits.push((bad[0].next_check() - bad[0].failed_at).num_minutes());
        }
        assert_eq!(waits, [1, 2, 4, 8, 10, 10]);
        assert_eq!((bad.len(), bad[0].since), (1, at(0)));
    }
}
