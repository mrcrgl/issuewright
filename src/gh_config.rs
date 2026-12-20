//! A session's GitHub token, as a gh config directory (`GH_CONFIG_DIR`)
//! that holds only `hosts.yml`.
//!
//! The token isn't in the session's environment: an environment can't
//! change while the session runs, and the review app's installation tokens
//! expire after an hour, which a long review outlives. gh reads `hosts.yml`
//! at every call, so issuewright replaces the token in it before it
//! expires ([`REFRESH_AFTER`]). The directory is outside the slot, where a
//! reset never clears it, and the session's sandbox can read it but not
//! write it; the other slots' directories it can't read at all.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};

use crate::config::{Config, RepoConfig};

/// How old a token may get before issuewright writes a fresh one. An
/// installation token lasts an hour; this leaves two polls' worth of room
/// even with a slow poll.
pub const REFRESH_AFTER: Duration = Duration::from_secs(30 * 60);

const HOSTS: &str = "hosts.yml";

/// The gh config directory of `repo`'s slot `index`.
pub fn dir(cfg: &Config, repo: &RepoConfig, index: usize) -> PathBuf {
    cfg.state_dir()
        .join("gh")
        .join(format!("{}-{index}", repo.short()))
}

/// The gh config directories of every slot of every repository.
pub fn all_dirs(cfg: &Config) -> Vec<PathBuf> {
    cfg.repos
        .iter()
        .flat_map(|r| (1..=r.slots).map(move |i| dir(cfg, r, i)))
        .collect()
}

/// Writes `token` to `dir`'s `hosts.yml`, replacing the file in one step,
/// so gh never reads half a file.
pub fn write_token(dir: &Path, token: &str) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(HOSTS);
    let tmp = dir.join(format!(".{HOSTS}.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut f = opts
        .open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    f.write_all(hosts_yml(token).as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))
}

/// The token in `dir`'s `hosts.yml`, if there is one.
pub fn read_token(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(HOSTS)).ok()?;
    parse_token(&text)
}

/// Whether `dir` lacks a token or holds one older than `max_age`.
pub fn is_stale(dir: &Path, max_age: Duration, now: SystemTime) -> bool {
    std::fs::metadata(dir.join(HOSTS))
        .and_then(|m| m.modified())
        .map_or(true, |t| {
            now.duration_since(t).unwrap_or_default() >= max_age
        })
}

fn hosts_yml(token: &str) -> String {
    format!("github.com:\n    oauth_token: {token}\n    git_protocol: https\n")
}

fn parse_token(text: &str) -> Option<String> {
    text.lines()
        .find_map(|l| l.trim().strip_prefix("oauth_token:"))
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("issuewright-gh-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn a_written_token_reads_back_and_replaces_the_previous() {
        let d = tmp("rw");
        assert_eq!(read_token(&d), None);
        write_token(&d, "ghs_first").unwrap();
        assert_eq!(read_token(&d).as_deref(), Some("ghs_first"));
        write_token(&d, "ghs_second").unwrap();
        assert_eq!(read_token(&d).as_deref(), Some("ghs_second"));
        // Only hosts.yml is left behind.
        let names: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["hosts.yml"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(d.join(HOSTS))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_missing_or_old_token_is_stale() {
        let d = tmp("stale");
        assert!(is_stale(&d, REFRESH_AFTER, SystemTime::now()));
        write_token(&d, "ghs_x").unwrap();
        // Measure from the file's own time: a clock read before the write
        // can be earlier than the mtime the filesystem gives it.
        let written = std::fs::metadata(d.join(HOSTS))
            .unwrap()
            .modified()
            .unwrap();
        assert!(!is_stale(&d, REFRESH_AFTER, written));
        assert!(!is_stale(&d, REFRESH_AFTER, SystemTime::now()));
        assert!(is_stale(&d, REFRESH_AFTER, written + REFRESH_AFTER));
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn parses_gh_hosts_files() {
        assert_eq!(
            parse_token(&hosts_yml("ghs_abc")).as_deref(),
            Some("ghs_abc")
        );
        assert_eq!(parse_token("github.com:\n    oauth_token:\n"), None);
        assert_eq!(parse_token(""), None);
    }
}
