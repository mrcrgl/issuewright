//! The slot pool: persistent git worktrees per repository that keep their
//! `target/` across issues, so builds stay warm.
//!
//! Layout under `<home>/slots/<repo-short>/`:
//! - `.base/`  a `--no-checkout` clone that owns the worktrees
//! - `<i>/`    slot `i`, a worktree; its `target/` survives resets
//! - `tmp-<i>/` the slot's `TMPDIR`

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::config::{Config, RepoConfig};

pub struct Slot {
    pub dir: PathBuf,
    pub tmp: PathBuf,
    pub base: PathBuf,
    /// The session's `GH_CONFIG_DIR`, which holds its token.
    pub gh_config: PathBuf,
}

impl Slot {
    pub fn new(cfg: &Config, repo: &RepoConfig, index: usize) -> Self {
        let root = cfg.slots_dir().join(repo.short());
        Self {
            dir: root.join(index.to_string()),
            tmp: root.join(format!("tmp-{index}")),
            base: root.join(".base"),
            gh_config: crate::gh_config::dir(cfg, repo, index),
        }
    }

    pub fn target_dir(&self) -> PathBuf {
        self.dir.join("target")
    }

    /// The base clone's git directory; the worktree writes objects and refs
    /// there, so the sandbox must allow it.
    pub fn git_common_dir(&self) -> PathBuf {
        self.base.join(".git")
    }
}

fn git(dir: &Path, token: &str, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GH_TOKEN", token)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    if !out.status.success() {
        bail!(
            "git {} in {}: {}",
            args.join(" "),
            dir.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// How often a write of the shared `.git/config` is retried while another
/// git process holds `config.lock`, waiting 100 ms, then twice as long each
/// time (about six seconds in all). Sessions in the repository's other slots
/// run git against the same config, and git holds the lock for
/// milliseconds, so a claim that writes it at that moment would fail.
const CONFIG_LOCK_RETRIES: u32 = 6;

/// [`git`] for a command that writes the shared `.git/config`: retried while
/// the config is locked, clearing the locks that are known to be stale
/// before each retry.
fn git_writing_config(slot: &Slot, dir: &Path, token: &str, args: &[&str]) -> Result<String> {
    let mut wait = std::time::Duration::from_millis(100);
    let mut attempt = 0;
    loop {
        match git(dir, token, args) {
            Err(e) if attempt < CONFIG_LOCK_RETRIES && config_locked(&e) => {
                std::thread::sleep(wait);
                wait *= 2;
                attempt += 1;
                clear_stale_locks(slot)?;
            }
            res => return res,
        }
    }
}

/// Whether git failed because another process held `.git/config`'s lock.
fn config_locked(e: &anyhow::Error) -> bool {
    format!("{e:#}").contains("could not lock config file")
}

/// Creates the base clone and the slot's worktree when missing.
/// Clones the base and adds the slot's worktree if missing, and sets the
/// base's config. With `signing`, the public key of issuewright's signing
/// agent, commits in the slot are signed through the agent; without, they
/// are unsigned, whatever the user's own git config says.
pub fn ensure(slot: &Slot, repo: &RepoConfig, token: &str, signing: Option<&str>) -> Result<()> {
    if !slot.base.join(".git").exists() {
        let parent = slot.base.parent().unwrap();
        std::fs::create_dir_all(parent)?;
        let url = repo.clone_url();
        git(parent, token, &["clone", "--no-checkout", &url, ".base"])?;
    }
    let base = &slot.base;
    clear_stale_locks(slot)?;
    match signing {
        Some(public_key) => {
            for (k, v) in crate::signing::git_config(public_key) {
                set_config(slot, base, token, k, &v)?;
            }
        }
        None => set_config(slot, base, token, "commit.gpgsign", "false")?,
    }
    // `git push` without arguments pushes the current branch to its namesake.
    set_config(slot, base, token, "push.default", "current")?;
    if !slot.dir.join(".git").exists() {
        git(base, token, &["fetch", "--prune", "origin"])?;
        let dir = slot.dir.to_string_lossy().into_owned();
        git(base, token, &["worktree", "prune"])?;
        git(
            base,
            token,
            &[
                "worktree",
                "add",
                "--detach",
                &dir,
                &format!("origin/{}", default_branch(base, token)?),
            ],
        )?;
    }
    std::fs::create_dir_all(&slot.tmp)?;
    Ok(())
}

pub fn default_branch(base: &Path, token: &str) -> Result<String> {
    let head = match git(
        base,
        token,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    ) {
        Ok(h) => h,
        Err(_) => {
            git(base, token, &["remote", "set-head", "origin", "--auto"])?;
            git(
                base,
                token,
                &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
            )?
        }
    };
    Ok(head.trim_start_matches("origin/").to_string())
}

/// What a reset left the slot on.
pub struct Reset {
    pub branch: String,
    /// The branch already existed on the remote (an issue released again);
    /// the slot continues from it instead of the default branch.
    pub continued: bool,
    pub default_branch: String,
    /// Git operations ended in other idle slots to free `branch`, such as
    /// "slot 2: rebase".
    pub ended_elsewhere: Vec<String>,
}

/// Puts the slot on a clean `branch`, keeping `target/`.
pub fn reset(slot: &Slot, branch: &str, token: &str) -> Result<Reset> {
    let dir = &slot.dir;
    // `switch -C` and `set_upstream` write the shared `.git/config`.
    clear_stale_locks(slot)?;
    // `switch` refuses to leave an unfinished rebase or merge.
    end_unfinished(dir, token)?;
    git(dir, token, &["fetch", "--prune", "origin"])?;
    let default = default_branch(&slot.base, token)?;
    let remote_branch = format!("origin/{branch}");
    let continued = git(
        dir,
        token,
        &["rev-parse", "--verify", "--quiet", &remote_branch],
    )
    .is_ok();
    let start = if continued {
        remote_branch
    } else {
        format!("origin/{default}")
    };
    git(dir, token, &["reset", "--hard"])?;
    git(dir, token, &["clean", "-fdx", "-e", "target/"])?;
    let ended_elsewhere = release_branch(slot, branch, token)?;
    // `--no-track`: `set_upstream` below sets the tracking, and writes the
    // shared config only when it changes.
    git_writing_config(
        slot,
        dir,
        token,
        &[
            "switch",
            "--discard-changes",
            "--no-track",
            "-C",
            branch,
            &start,
        ],
    )?;
    // Track the same-named remote branch, even before it exists. `switch -C`
    // from the default branch would track `origin/<default>`, and a session
    // can't fix that itself: the sandbox never lets it write `.git/config`, so
    // `git push -u` fails. With this, a plain `git push` works.
    set_upstream(slot, branch, token)?;
    git(dir, token, &["reset", "--hard"])?;
    git(dir, token, &["clean", "-fdx", "-e", "target/"])?;
    // Clear the slot's temp directory too.
    empty_dir(&slot.tmp)?;
    Ok(Reset {
        branch: branch.to_string(),
        continued,
        default_branch: default,
        ended_elsewhere,
    })
}

/// Whether the slot itself works, whatever branch is wanted: does what
/// [`reset`] does to it, but leaves it detached on the default branch.
pub fn check(slot: &Slot, token: &str) -> Result<()> {
    let dir = &slot.dir;
    clear_stale_locks(slot)?;
    git(dir, token, &["fetch", "--prune", "origin"])?;
    let start = format!("origin/{}", default_branch(&slot.base, token)?);
    git(dir, token, &["reset", "--hard"])?;
    git(dir, token, &["clean", "-fdx", "-e", "target/"])?;
    git(
        dir,
        token,
        &["switch", "--discard-changes", "--detach", &start],
    )?;
    empty_dir(&slot.tmp)
}

/// Leaves `dir` existing and empty. A session needs its temp directory: it
/// is `TMPDIR`, and the sandbox puts its sockets there, so without it no
/// command runs.
fn empty_dir(dir: &Path) -> Result<()> {
    clear_dir(dir)?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))
}

/// Removes `dir`, whatever a session left in it. Go's module cache is
/// read-only, so its directories are made writable first. What still can't
/// go, such as a socket directory a container's user owns, moves into
/// `.trash/` beside it, so the slot starts empty anyway; issuewright retries
/// removing it at every reset.
fn clear_dir(dir: &Path) -> Result<()> {
    let trash = dir
        .parent()
        .context("temp directory without a parent")?
        .join(".trash");
    if let Ok(entries) = std::fs::read_dir(&trash) {
        for e in entries.flatten() {
            remove_stubborn(&e.path()).ok();
        }
    }
    if !dir.exists() || remove_stubborn(dir).is_ok() {
        return Ok(());
    }
    std::fs::create_dir_all(&trash)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let name = dir.file_name().context("temp directory without a name")?;
    let to = trash.join(format!("{}-{stamp}", name.to_string_lossy()));
    std::fs::rename(dir, &to).with_context(|| {
        format!(
            "clearing {}: neither removable nor movable to {}",
            dir.display(),
            to.display()
        )
    })
}

/// `remove_dir_all`, retried after making every directory under `p`
/// writable.
fn remove_stubborn(p: &Path) -> std::io::Result<()> {
    if std::fs::remove_dir_all(p).is_ok() {
        return Ok(());
    }
    make_writable(p);
    std::fs::remove_dir_all(p)
}

fn make_writable(p: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = std::fs::symlink_metadata(p) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    let mut perm = meta.permissions();
    perm.set_mode(perm.mode() | 0o700);
    std::fs::set_permissions(p, perm).ok();
    if let Ok(entries) = std::fs::read_dir(p) {
        for e in entries.flatten() {
            make_writable(&e.path());
        }
    }
}

/// Detaches every other worktree of the base clone that has `branch` checked
/// out, or is in the middle of rebasing it. Git checks a branch out in one
/// worktree at a time, and an idle slot keeps the branch of its last session:
/// an issue claimed again, or its review, in another slot would otherwise fail
/// with "already used by worktree". The caller makes sure no running session
/// holds `branch`. Returns the operations it ended to do so.
fn release_branch(slot: &Slot, branch: &str, token: &str) -> Result<Vec<String>> {
    let own = slot.dir.canonicalize().unwrap_or_else(|_| slot.dir.clone());
    let list = git(&slot.base, token, &["worktree", "list", "--porcelain"])?;
    let wanted = format!("refs/heads/{branch}");
    let mut ended = Vec::new();
    for entry in list.split("\n\n") {
        let Some(p) = entry.lines().find_map(|l| l.strip_prefix("worktree ")) else {
            continue;
        };
        let p = PathBuf::from(p);
        // The directory of a worktree git still lists may be gone.
        if !p.is_dir() || p.canonicalize().unwrap_or_else(|_| p.clone()) == own {
            continue;
        }
        let checked_out = entry
            .lines()
            .any(|l| l.strip_prefix("branch ") == Some(wanted.as_str()));
        // Git lists a worktree in the middle of a rebase as detached.
        if !checked_out && rebased_branch(&p, token)?.as_deref() != Some(wanted.as_str()) {
            continue;
        }
        let ops = end_unfinished(&p, token)?;
        if !ops.is_empty() {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            ended.push(format!("slot {name}: {}", ops.join(", ")));
        }
        git(&p, token, &["switch", "--detach"])?;
    }
    Ok(ended)
}

/// Where git keeps `name` for the worktree `dir`: a worktree's own state is
/// in the base clone's `worktrees/<i>/`, not under `<dir>/.git`.
fn git_path(dir: &Path, token: &str, name: &str) -> Result<PathBuf> {
    // `join` keeps an absolute answer as it is.
    Ok(dir.join(git(dir, token, &["rev-parse", "--git-path", name])?))
}

/// The full ref of the branch an unfinished rebase in `dir` works on.
fn rebased_branch(dir: &Path, token: &str) -> Result<Option<String>> {
    for state in ["rebase-merge/head-name", "rebase-apply/head-name"] {
        if let Ok(name) = std::fs::read_to_string(git_path(dir, token, state)?) {
            return Ok(Some(name.trim().to_string()));
        }
    }
    Ok(None)
}

/// Operations a session can leave unfinished: what to call it, the state that
/// shows it, and the git command that ends it. `git am` shares its directory
/// with the apply backend of `git rebase`, so it comes before it. `sequencer`
/// remains of a series of picks or reverts whose current one was committed.
const UNFINISHED: [(&str, &str, &str); 7] = [
    ("rebase", "rebase-merge", "rebase"),
    ("am", "rebase-apply/applying", "am"),
    ("rebase", "rebase-apply", "rebase"),
    ("merge", "MERGE_HEAD", "merge"),
    ("cherry-pick", "CHERRY_PICK_HEAD", "cherry-pick"),
    ("revert", "REVERT_HEAD", "revert"),
    ("cherry-pick or revert series", "sequencer", "cherry-pick"),
];

/// Ends the git operations a previous session left unfinished in the worktree
/// `dir`, and returns their names. They would make `git switch` fail. What was
/// uncommitted in them is lost, as in any reset.
pub fn end_unfinished(dir: &Path, token: &str) -> Result<Vec<&'static str>> {
    let mut ended = Vec::new();
    for (name, state, command) in UNFINISHED {
        let path = git_path(dir, token, state)?;
        if !path.exists() {
            continue;
        }
        ended.push(name);
        if git(dir, token, &[command, "--abort"]).is_ok() && !path.exists() {
            continue;
        }
        // The state is damaged, or a file is in the way of the old commit:
        // forget the operation and stay on the current commit.
        let _ = git(dir, token, &[command, "--quit"]);
        let root = git_path(dir, token, state.split('/').next().unwrap_or(state))?;
        let removed = if root.is_dir() {
            std::fs::remove_dir_all(&root)
        } else if root.exists() {
            std::fs::remove_file(&root)
        } else {
            Ok(())
        };
        removed.with_context(|| format!("removing {}", root.display()))?;
        git(dir, token, &["reset", "--hard"])?;
    }
    Ok(ended)
}

/// The commit `origin/<branch>` points at, after a fetch; `None` when the
/// remote has no such branch.
pub fn remote_tip(slot: &Slot, branch: &str, token: &str) -> Result<Option<String>> {
    git(&slot.base, token, &["fetch", "--prune", "origin"])?;
    Ok(git(
        &slot.base,
        token,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/remotes/origin/{branch}"),
        ],
    )
    .ok())
}

/// The branch to work on: `base`, unless its remote tip is the head of an
/// already merged PR. Continuing such a branch would build on the code as it
/// was before a squash merge, and its push would be rejected; the work goes on
/// from the default branch on `<base>-2` (`-3`, ...) instead. `lookup(b)`
/// returns the merged PR heads of `b` and its remote tip.
pub fn unmerged_branch(
    base: &str,
    mut lookup: impl FnMut(&str) -> Result<(Vec<String>, Option<String>)>,
) -> Result<String> {
    for n in 1..=20 {
        let b = if n == 1 {
            base.to_string()
        } else {
            format!("{base}-{n}")
        };
        let (merged, tip) = lookup(&b)?;
        match tip {
            Some(t) if merged.contains(&t) => continue,
            _ => return Ok(b),
        }
    }
    bail!("{base}: twenty merged branches of that name; delete some")
}

/// Points `branch` at `origin/<branch>` for push and pull.
fn set_upstream(slot: &Slot, branch: &str, token: &str) -> Result<()> {
    let dir = &slot.dir;
    set_config(
        slot,
        dir,
        token,
        &format!("branch.{branch}.remote"),
        "origin",
    )?;
    set_config(
        slot,
        dir,
        token,
        &format!("branch.{branch}.merge"),
        &format!("refs/heads/{branch}"),
    )
}

/// Sets a git config value unless it already has it, so a claim writes the
/// shared `.git/config` only when something changes.
fn set_config(slot: &Slot, dir: &Path, token: &str, key: &str, value: &str) -> Result<()> {
    if git(dir, token, &["config", "--get", key]).is_ok_and(|v| v == value) {
        return Ok(());
    }
    git_writing_config(slot, dir, token, &["config", key, value])?;
    Ok(())
}

/// How old a lock in the shared git directory must be before issuewright takes it
/// for one a killed git process left behind. Git holds its locks for
/// milliseconds; a fetch holds the ref locks for seconds.
const STALE_LOCK: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Removes the git lock files that would make the slot's next git command
/// fail with "File exists", and returns them relative to the base clone's
/// git directory:
/// - the empty, read-only `config.lock` a session's sandbox leaves when the
///   session tries to write `.git/config` (not git's own: that one is
///   writable and gone once git exits);
/// - any lock in the slot's own worktree directory (`worktrees/<i>/`), such as
///   the `HEAD.lock` of a git command killed with its session. Only this slot
///   uses that directory, and issuewright prepares a slot only while it has no
///   session;
/// - locks elsewhere in the shared directory (`HEAD`, `logs/`, `refs/`,
///   `packed-refs`, `config`) older than [`STALE_LOCK`], since other slots'
///   sessions may hold a fresh one.
pub fn clear_stale_locks(slot: &Slot) -> Result<Vec<PathBuf>> {
    let common = slot.git_common_dir();
    let mut found = Vec::new();
    let config = common.join("config.lock");
    if let Ok(m) = std::fs::metadata(&config)
        && m.is_file()
        && m.len() == 0
        && m.permissions().readonly()
    {
        found.push(config);
    }
    if let Some(own) = worktree_git_dir(slot) {
        locks_in(&own, false, &mut found);
        locks_in(&own.join("logs"), false, &mut found);
    }
    let mut shared = Vec::new();
    locks_in(&common, false, &mut shared);
    locks_in(&common.join("logs"), false, &mut shared);
    locks_in(&common.join("refs"), true, &mut shared);
    let now = std::time::SystemTime::now();
    found.extend(shared.into_iter().filter(|p| {
        p.file_name().is_some_and(|n| n != "gc.pid.lock")
            && std::fs::metadata(p)
                .and_then(|m| m.modified())
                .is_ok_and(|t| now.duration_since(t).unwrap_or_default() > STALE_LOCK)
    }));
    found.sort();
    found.dedup();
    let mut removed = Vec::new();
    for p in found {
        match std::fs::remove_file(&p) {
            Ok(()) => removed.push(p.strip_prefix(&common).unwrap_or(&p).to_path_buf()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", p.display())),
        }
    }
    Ok(removed)
}

/// The slot's own directory in the base clone's git directory, from the
/// worktree's `.git` file (`gitdir: <path>`).
fn worktree_git_dir(slot: &Slot) -> Option<PathBuf> {
    let link = std::fs::read_to_string(slot.dir.join(".git")).ok()?;
    let dir = PathBuf::from(link.strip_prefix("gitdir:")?.trim());
    Some(if dir.is_absolute() {
        dir
    } else {
        slot.dir.join(dir)
    })
}

/// Collects the `*.lock` files in `dir`, descending when `deep`.
fn locks_in(dir: &Path, deep: bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let Ok(t) = e.file_type() else { continue };
        let p = e.path();
        if t.is_dir() {
            if deep {
                locks_in(&p, true, out);
            }
        } else if t.is_file() && p.extension().is_some_and(|x| x == "lock") {
            out.push(p);
        }
    }
}

/// Size of a directory in bytes (`du`), zero when missing.
pub fn dir_size(p: &Path) -> Result<u64> {
    if !p.exists() {
        return Ok(0);
    }
    let out = Command::new("du").arg("-sb").arg(p).output()?;
    let s = String::from_utf8_lossy(&out.stdout);
    Ok(s.split_whitespace()
        .next()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0))
}

/// Removes the slot's `target/` when it exceeds the configured size. Returns
/// the size removed, if any.
pub fn enforce_disk_cap(slot: &Slot, repo: &RepoConfig) -> Result<Option<u64>> {
    let Some(max_gb) = repo.target_dir_max_gb else {
        return Ok(None);
    };
    let target = slot.target_dir();
    let size = dir_size(&target)?;
    if size > max_gb * 1024 * 1024 * 1024 {
        std::fs::remove_dir_all(&target)
            .with_context(|| format!("removing {}", target.display()))?;
        return Ok(Some(size));
    }
    Ok(None)
}

/// `feat`, `fix`, `docs` or `chore`, from the issue's `type:*` label.
pub fn branch_kind(labels: &[String]) -> &'static str {
    let has = |l: &str| labels.iter().any(|x| x.eq_ignore_ascii_case(l));
    if has("type:bug") {
        "fix"
    } else if has("type:docs") {
        "docs"
    } else if has("type:chore") || has("type:spike") {
        "chore"
    } else {
        "feat"
    }
}

/// A short branch-safe slug of the title, without a leading `[Task]`-style tag.
pub fn slug(title: &str) -> String {
    let t = title.trim();
    let t = if t.starts_with('[') {
        t.split_once(']').map(|x| x.1).unwrap_or(t)
    } else {
        t
    };
    let mut out = String::new();
    for word in t
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        if out.len() + word.len() + 1 > 40 {
            break;
        }
        if !out.is_empty() {
            out.push('-');
        }
        out.push_str(&word.to_ascii_lowercase());
    }
    if out.is_empty() { "issue".into() } else { out }
}

pub fn branch_name(template: &str, number: u64, title: &str, labels: &[String]) -> String {
    template
        .replace("{kind}", branch_kind(labels))
        .replace("{number}", &number.to_string())
        .replace("{slug}", &slug(title))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, args: &[&str]) -> String {
        git(dir, "", args).unwrap()
    }

    /// A temporary directory with a bare `remote.git`, whose `main` has one
    /// empty commit, and a config with it as the only repository.
    fn fixture(name: &str) -> (PathBuf, Config) {
        let root = std::env::temp_dir().join(format!("issuewright-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();
        sh(&src, &["init", "-q", "-b", "main"]);
        sh(
            &src,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        let remote = root.join("remote.git");
        sh(
            &root,
            &[
                "clone",
                "-q",
                "--bare",
                src.to_str().unwrap(),
                remote.to_str().unwrap(),
            ],
        );

        let cfg: Config = toml::from_str(&format!(
            "home = {:?}\n[[repo]]\nname = \"acme/app\"\nclone_url = {:?}\n",
            root.join("home").to_str().unwrap(),
            remote.to_str().unwrap()
        ))
        .unwrap();
        (root, cfg)
    }

    /// A slot on a fresh branch pushes with a plain `git push`, without `-u`,
    /// and never to the default branch.
    #[test]
    fn plain_push_creates_the_remote_branch() {
        let (root, cfg) = fixture("slot");
        let remote = root.join("remote.git");
        let repo = &cfg.repos[0];
        let slot = Slot::new(&cfg, repo, 1);
        ensure(&slot, repo, "", None).unwrap();
        let r = reset(&slot, "feat/1-x", "").unwrap();
        assert!(!r.continued);
        sh(
            &slot.dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "work",
            ],
        );
        sh(&slot.dir, &["push", "-q"]);
        let heads = sh(
            &remote,
            &["for-each-ref", "--format=%(refname)", "refs/heads"],
        );
        assert_eq!(
            heads.lines().collect::<Vec<_>>(),
            ["refs/heads/feat/1-x", "refs/heads/main"]
        );
        assert_eq!(sh(&remote, &["rev-list", "--count", "main"]), "1");

        // Another slot's git holds the config lock for a moment: the claim
        // waits for it instead of failing.
        let held = slot.git_common_dir().join("config.lock");
        std::fs::write(&held, "[core]\n").unwrap();
        let release = {
            let held = held.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(300));
                std::fs::remove_file(held).unwrap();
            })
        };
        let r = reset(&slot, "feat/2-y", "").unwrap();
        release.join().unwrap();
        assert!(!r.continued);
        assert_eq!(
            sh(&slot.dir, &["config", "branch.feat/2-y.merge"]),
            "refs/heads/feat/2-y"
        );

        // A sandbox placeholder lock doesn't block the next claim.
        let lock = slot.git_common_dir().join("config.lock");
        std::fs::write(&lock, "").unwrap();
        let mut perm = std::fs::metadata(&lock).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&lock, perm).unwrap();

        // Released again: the slot continues from the pushed branch.
        let r = reset(&slot, "feat/1-x", "").unwrap();
        assert!(r.continued);
        assert_eq!(sh(&slot.dir, &["rev-list", "--count", "HEAD"]), "2");
        assert!(!lock.exists());
        ensure(&slot, repo, "", None).unwrap();

        // Claimed again in another slot while slot 1 still has the branch.
        let other = Slot::new(&cfg, repo, 2);
        ensure(&other, repo, "", None).unwrap();
        let r = reset(&other, "feat/1-x", "").unwrap();
        assert!(r.continued);
        assert_eq!(sh(&other.dir, &["branch", "--show-current"]), "feat/1-x");
        assert_eq!(sh(&slot.dir, &["branch", "--show-current"]), "");
        // And back: slot 1 takes it again from the now idle slot 2.
        reset(&slot, "feat/1-x", "").unwrap();
        assert_eq!(sh(&slot.dir, &["branch", "--show-current"]), "feat/1-x");

        // A check tells a branch git refuses from a slot that doesn't work.
        assert!(reset(&slot, "feat/1-x/below", "").is_err());
        check(&slot, "").unwrap();
        assert_eq!(sh(&slot.dir, &["branch", "--show-current"]), "");
        let git_dir = worktree_git_dir(&slot).unwrap();
        std::fs::write(git_dir.join("HEAD"), "broken").unwrap();
        assert!(check(&slot, "").is_err());
        check(&other, "").unwrap();
        std::fs::remove_dir_all(&root).ok();
    }

    /// Commits `text` as the content of `file`.
    fn commit(dir: &Path, file: &str, text: &str) {
        std::fs::write(dir.join(file), text).unwrap();
        sh(dir, &["add", file]);
        sh(dir, &["commit", "-q", "-m", text]);
    }

    /// A fixture with slot 1 on `feat/1-x`, which has two commits to `f`.
    fn slot_with_work(name: &str) -> (PathBuf, Config, Slot) {
        let (root, cfg) = fixture(name);
        let repo = &cfg.repos[0];
        let slot = Slot::new(&cfg, repo, 1);
        ensure(&slot, repo, "", None).unwrap();
        sh(&slot.base, &["config", "user.name", "t"]);
        sh(&slot.base, &["config", "user.email", "t@t"]);
        reset(&slot, "feat/1-x", "").unwrap();
        commit(&slot.dir, "f", "one");
        commit(&slot.dir, "f", "two");
        (root, cfg, slot)
    }

    /// Stops a rebase at an `edit` pick, which leaves the tree clean.
    fn stop_mid_rebase(dir: &Path) {
        let editor = "sequence.editor=sed -i.bak s/^pick/edit/";
        sh(dir, &["-c", editor, "rebase", "-q", "-i", "HEAD~2"]);
        assert_eq!(sh(dir, &["status", "--porcelain"]), "");
        assert!(git_path(dir, "", "rebase-merge").unwrap().exists());
        assert!(git(dir, "", &["switch", "--detach"]).is_err());
    }

    fn assert_reset_onto(slot: &Slot, branch: &str) {
        let r = reset(slot, branch, "").unwrap();
        assert!(!r.continued);
        assert_eq!(sh(&slot.dir, &["branch", "--show-current"]), branch);
        assert_eq!(sh(&slot.dir, &["status", "--porcelain"]), "");
        assert_eq!(
            sh(&slot.dir, &["rev-parse", "HEAD"]),
            sh(&slot.dir, &["rev-parse", "origin/main"])
        );
        assert!(end_unfinished(&slot.dir, "").unwrap().is_empty());
    }

    #[test]
    fn a_slot_left_mid_rebase_is_reset() {
        let (root, _cfg, slot) = slot_with_work("rebase");
        stop_mid_rebase(&slot.dir);
        assert_reset_onto(&slot, "feat/2-y");
        // The abort put the interrupted branch back as it was.
        assert_eq!(
            sh(&slot.dir, &["log", "-1", "--format=%s", "feat/1-x"]),
            "two"
        );

        // State git can't abort is removed.
        let state = git_path(&slot.dir, "", "rebase-merge").unwrap();
        std::fs::create_dir(&state).unwrap();
        assert_eq!(end_unfinished(&slot.dir, "").unwrap(), ["rebase"]);
        assert!(!state.exists());
        std::fs::remove_dir_all(&root).ok();
    }

    /// Every operation that stops at a conflict is recognized and ended.
    #[test]
    fn a_slot_left_mid_conflict_is_reset() {
        let (root, _cfg, slot) = slot_with_work("conflict");
        let dir = &slot.dir;
        let patch = root.join("p.patch");
        std::fs::write(&patch, sh(dir, &["format-patch", "-1", "--stdout"]) + "\n").unwrap();
        for (i, (args, name)) in [
            (vec!["merge", "feat/1-x"], "merge"),
            (vec!["rebase", "--apply", "feat/1-x"], "rebase"),
            (vec!["am", patch.to_str().unwrap()], "am"),
            (vec!["cherry-pick", "feat/1-x"], "cherry-pick"),
            (vec!["revert", "HEAD~1"], "revert"),
        ]
        .into_iter()
        .enumerate()
        {
            // Twice: ended by name, then as part of a reset.
            sh(dir, &["switch", "-q", "-C", "other", "origin/main"]);
            commit(dir, "f", "three");
            commit(dir, "f", "four");
            assert!(git(dir, "", &args).is_err(), "{name} did not stop");
            assert_eq!(end_unfinished(dir, "").unwrap(), [name]);
            assert_eq!(sh(dir, &["branch", "--show-current"]), "other");
            assert!(git(dir, "", &args).is_err(), "{name} did not stop");
            assert_reset_onto(&slot, &format!("feat/2-{i}"));
        }
        std::fs::remove_dir_all(&root).ok();
    }

    /// The branch an idle slot was rebasing can be claimed in another slot.
    #[test]
    fn a_branch_left_mid_rebase_moves_to_another_slot() {
        let (root, cfg, slot) = slot_with_work("rebase-elsewhere");
        sh(&slot.dir, &["push", "-q"]);
        stop_mid_rebase(&slot.dir);
        let other = Slot::new(&cfg, &cfg.repos[0], 2);
        ensure(&other, &cfg.repos[0], "", None).unwrap();
        let r = reset(&other, "feat/1-x", "").unwrap();
        assert!(r.continued);
        assert_eq!(r.ended_elsewhere, ["slot 1: rebase"]);
        assert_eq!(sh(&other.dir, &["branch", "--show-current"]), "feat/1-x");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn the_temp_directory_is_left_empty_but_there() {
        let root = std::env::temp_dir().join(format!("issuewright-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let tmp = root.join("tmp-1");
        std::fs::create_dir_all(tmp.join("left/behind")).unwrap();
        std::fs::write(tmp.join("file"), "x").unwrap();
        empty_dir(&tmp).unwrap();
        assert!(tmp.is_dir());
        assert_eq!(std::fs::read_dir(&tmp).unwrap().count(), 0);
        // A slot used for the first time has none yet.
        std::fs::remove_dir_all(&tmp).unwrap();
        empty_dir(&tmp).unwrap();
        assert!(tmp.is_dir());
        std::fs::remove_dir_all(&root).ok();
    }

    /// Locks a killed git command left behind don't block the slot: its own
    /// worktree's go at once, shared ones once they are old.
    #[test]
    fn stale_locks_are_removed() {
        let root = std::env::temp_dir().join(format!("issuewright-locks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let slot = Slot {
            dir: root.join("1"),
            tmp: root.join("tmp-1"),
            base: root.join(".base"),
            gh_config: root.join("gh-1"),
        };
        let common = slot.git_common_dir();
        let own = common.join("worktrees/1");
        for d in [
            &slot.dir,
            &own.join("logs"),
            &common.join("refs/heads/feat"),
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(
            slot.dir.join(".git"),
            format!("gitdir: {}\n", own.display()),
        )
        .unwrap();
        let touch = |p: &Path, age_secs: u64| {
            std::fs::write(p, "").unwrap();
            let t = std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs);
            std::fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(t)
                .unwrap();
        };
        touch(&own.join("HEAD.lock"), 0);
        touch(&own.join("logs/HEAD.lock"), 0);
        touch(&common.join("HEAD.lock"), 3600);
        touch(&common.join("refs/heads/feat/x.lock"), 3600);
        touch(&common.join("refs/heads/fresh.lock"), 0);
        touch(&common.join("gc.pid.lock"), 3600);
        touch(&common.join("worktrees/2.lock"), 3600);

        let removed = clear_stale_locks(&slot).unwrap();
        let names: Vec<_> = removed.iter().map(|p| p.to_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "HEAD.lock",
                "refs/heads/feat/x.lock",
                "worktrees/1/HEAD.lock",
                "worktrees/1/logs/HEAD.lock"
            ]
        );
        assert!(common.join("refs/heads/fresh.lock").exists());
        assert!(common.join("gc.pid.lock").exists());
        assert!(clear_stale_locks(&slot).unwrap().is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn merged_branches_are_not_continued() {
        let remote = |b: &str| -> Result<(Vec<String>, Option<String>)> {
            Ok(match b {
                // Squash-merged as PR head, then nothing pushed since.
                "feat/1-x" => (vec!["a".into()], Some("a".into())),
                // Merged once, then new commits pushed: continue it.
                "feat/2-y" => (vec!["b".into()], Some("c".into())),
                // Merged and the branch deleted: start it anew.
                "feat/3-z" => (vec!["d".into()], None),
                _ => (vec![], None),
            })
        };
        assert_eq!(unmerged_branch("feat/1-x", remote).unwrap(), "feat/1-x-2");
        assert_eq!(unmerged_branch("feat/2-y", remote).unwrap(), "feat/2-y");
        assert_eq!(unmerged_branch("feat/3-z", remote).unwrap(), "feat/3-z");
        assert_eq!(unmerged_branch("feat/4-new", remote).unwrap(), "feat/4-new");
        assert!(unmerged_branch("feat/x", |_| Ok((vec!["a".into()], Some("a".into())))).is_err());
    }

    #[test]
    fn branch_names() {
        let labels = vec!["type:bug".to_string()];
        assert_eq!(
            branch_name(
                "{kind}/{number}-{slug}",
                42,
                "[Bug] Login fails with `é` in the name!",
                &labels
            ),
            "fix/42-login-fails-with-in-the-name"
        );
        assert_eq!(
            slug("[Task] issuewright: long-running dispatcher that starts one fresh session"),
            "issuewright-long-running-dispatcher-that"
        );
        assert_eq!(slug("!!!"), "issue");
    }

    #[test]
    fn clear_dir_removes_read_only_trees() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("issuewright-clear-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let tmp = root.join("tmp-1");
        let module = tmp.join("gopath/pkg/mod/x@v1");
        std::fs::create_dir_all(&module).unwrap();
        std::fs::write(module.join("a.go"), "package x").unwrap();
        for d in [&module, &module.parent().unwrap().to_path_buf()] {
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        assert!(std::fs::remove_dir_all(&tmp).is_err());
        clear_dir(&tmp).unwrap();
        assert!(!tmp.exists());
        assert!(!root.join(".trash").exists());
        clear_dir(&tmp).unwrap();
        std::fs::remove_dir_all(&root).ok();
    }
}
