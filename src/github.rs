//! GitHub through the `gh` CLI: the issue snapshot (GraphQL), labels and
//! comments.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use jiff::Timestamp;
use serde_json::{Value, json};

use crate::body::dependencies;
use crate::config::MergeMethod;
use crate::model::*;
use crate::triage::{self, Decision, Undecided};

/// How an approved PR was merged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Merged {
    /// Auto-merge is on: GitHub merges once the required checks pass.
    Auto,
    /// The PR could merge already and is merged.
    Now,
}

#[derive(Clone)]
pub struct Gh {
    token: String,
    /// The `gh` command: the program, then any arguments before gh's own.
    /// Tests run a stub script as `sh <script>`.
    bin: Vec<String>,
}

/// Who reads a repository owner's data. The daemon reads as the review app's
/// installation on the owner, whose rate limit isn't the user's; anything
/// else reads as the user.
pub trait Reader {
    /// The client that reads repositories of `owner`.
    fn gh_for(&self, owner: &str) -> Gh;

    /// The client that reads `repo` (`owner/name`).
    fn gh_for_repo(&self, repo: &str) -> Gh {
        self.gh_for(repo.split_once('/').map_or(repo, |(o, _)| o))
    }
}

impl Reader for Gh {
    fn gh_for(&self, _owner: &str) -> Gh {
        self.clone()
    }
}

/// `refs` grouped by their repository's owner, lowercased.
fn by_owner<'a>(refs: impl IntoIterator<Item = &'a IssueRef>) -> BTreeMap<String, Vec<IssueRef>> {
    let mut out: BTreeMap<String, Vec<IssueRef>> = BTreeMap::new();
    for r in refs {
        let owner = r.repo.split_once('/').map_or(r.repo.as_str(), |(o, _)| o);
        out.entry(owner.to_lowercase()).or_default().push(r.clone());
    }
    out
}

/// The briefs of `issues`, each read by its owner's client.
pub fn issue_briefs(
    reader: &dyn Reader,
    issues: &[IssueRef],
) -> Result<BTreeMap<(String, u64), IssueBrief>> {
    let mut out = BTreeMap::new();
    for (owner, refs) in by_owner(issues) {
        out.extend(reader.gh_for(&owner).issue_briefs(&refs)?);
    }
    Ok(out)
}

impl Gh {
    /// Uses the token of `user`, or of the active `gh` account.
    pub fn new(user: Option<&str>) -> Result<Self> {
        let mut cmd = Command::new("gh");
        cmd.args(["auth", "token"]);
        if let Some(u) = user {
            cmd.args(["-u", u]);
        }
        let out = cmd.output().context("running gh auth token")?;
        if !out.status.success() {
            bail!(
                "gh auth token failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let token = String::from_utf8(out.stdout)?.trim().to_string();
        if token.is_empty() {
            bail!("gh auth token printed nothing");
        }
        Ok(Self::with_token(token))
    }

    /// Uses `token` as given, e.g. a session's own `GH_TOKEN`.
    pub fn with_token(token: String) -> Self {
        Self {
            token,
            bin: vec!["gh".into()],
        }
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// The same client with another token, e.g. an app installation's.
    pub fn with_other_token(&self, token: String) -> Self {
        Self {
            token,
            bin: self.bin.clone(),
        }
    }

    fn gh(&self) -> Command {
        let mut c = Command::new(&self.bin[0]);
        c.args(&self.bin[1..])
            .env("GH_TOKEN", &self.token)
            .env("GH_PROMPT_DISABLED", "1")
            .env("NO_COLOR", "1");
        c
    }

    fn run(&self, mut cmd: Command, stdin: Option<&str>) -> Result<(bool, String, String)> {
        cmd.stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = cmd.spawn().context("spawning gh")?;
        if let Some(input) = stdin {
            child.stdin.take().unwrap().write_all(input.as_bytes())?;
        }
        let out = child.wait_with_output()?;
        Ok((
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ))
    }

    /// Runs a GraphQL query. Returns `data` and the `errors` array; partial
    /// results (some aliases unresolved) are not an error.
    pub fn graphql(&self, query: &str, variables: Value) -> Result<(Value, Vec<Value>)> {
        let body = json!({ "query": query, "variables": variables }).to_string();
        let mut cmd = self.gh();
        cmd.args(["api", "graphql", "--input", "-"]);
        let (_, stdout, stderr) = self.run(cmd, Some(&body))?;
        let v: Value = serde_json::from_str(&stdout)
            .map_err(|e| anyhow!("gh api graphql: {e}; stderr: {}", stderr.trim()))?;
        let errors = v
            .get("errors")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        match v.get("data") {
            Some(d) if !d.is_null() => Ok((d.clone(), errors)),
            _ => bail!("gh api graphql returned no data: {}", Value::Array(errors)),
        }
    }

    /// Adds and removes labels on an issue or a pull request.
    pub fn edit_labels(&self, r: &IssueRef, add: &[&str], remove: &[&str]) -> Result<()> {
        if !add.is_empty() {
            let mut cmd = self.gh();
            cmd.args([
                "api",
                "-X",
                "POST",
                &format!("repos/{}/issues/{}/labels", r.repo, r.number),
                "--input",
                "-",
            ]);
            let input = json!({ "labels": add }).to_string();
            let (ok, _, err) = self.run(cmd, Some(&input))?;
            if !ok {
                bail!("adding {} to {r}: {}", add.join(", "), err.trim());
            }
        }
        for l in remove {
            self.remove_label(r, l)?;
        }
        Ok(())
    }

    /// Comments on an issue or a pull request.
    pub fn comment(&self, r: &IssueRef, body: &str) -> Result<()> {
        let mut cmd = self.gh();
        cmd.args([
            "api",
            "-X",
            "POST",
            &format!("repos/{}/issues/{}/comments", r.repo, r.number),
            "--input",
            "-",
        ]);
        let input = json!({ "body": body }).to_string();
        let (ok, _, err) = self.run(cmd, Some(&input))?;
        if !ok {
            bail!("commenting on {r}: {}", err.trim());
        }
        Ok(())
    }

    /// The latest comment on an issue or pull request that waits at
    /// `dispatch:needs-input`: the question, or why it was handed back.
    pub fn pending_comment(&self, r: &IssueRef) -> Result<Comment> {
        let (owner, name) = r.repo.split_once('/').context("repo is not owner/name")?;
        let query = r#"query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    issueOrPullRequest(number: $number) {
      ... on Issue { state labels(first: 50) { nodes { name } } comments(last: 1) { nodes { ...said } } }
      ... on PullRequest { state labels(first: 50) { nodes { name } } comments(last: 1) { nodes { ...said } } }
    }
  }
}
fragment said on IssueComment { COMMENT }"#
            .replace("COMMENT", COMMENT_FIELDS);
        let vars = json!({ "owner": owner, "name": name, "number": r.number });
        let (data, errors) = self.graphql(&query, vars)?;
        let v = &data["repository"]["issueOrPullRequest"];
        if v.is_null() {
            bail!("{r}: not found; errors: {errors:?}");
        }
        parse_pending_comment(v).with_context(|| r.to_string())
    }

    /// Answers the comment `to` and releases the issue: comments `body`, then
    /// swaps `dispatch:needs-input` for `dispatch:ready`. Refuses when the
    /// issue moved on since `to` was read.
    pub fn answer(&self, r: &IssueRef, to: &str, body: &str) -> Result<()> {
        if self.pending_comment(r)?.id != to {
            bail!("{r} has a newer comment, so nothing was sent; open it again to read it");
        }
        self.comment(r, body)?;
        // The answer first: a session claimed on the label reads it.
        self.edit_labels(r, &[READY], &[NEEDS_INPUT])
            .with_context(|| {
                format!("the answer is on {r}, but swapping {NEEDS_INPUT} for {READY} failed; do that on GitHub")
            })
    }

    /// The open pull request in the issue's own repository that closes the
    /// issue and targets the default branch, if there is one.
    pub fn open_pr(&self, issue: &IssueRef) -> Result<Option<PullRequest>> {
        let (owner, name) = issue
            .repo
            .split_once('/')
            .context("repo is not owner/name")?;
        let query = r#"query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    issue(number: $number) {
      closedByPullRequestsReferences(first: 10, includeClosedPrs: false) {
        nodes { number state isDraft headRefName headRefOid baseRefName
                repository { nameWithOwner } baseRepository { defaultBranchRef { name } } }
      }
    }
  }
}"#;
        let vars = json!({ "owner": owner, "name": name, "number": issue.number });
        let (data, errors) = self.graphql(query, vars)?;
        let issue_node = data
            .get("repository")
            .and_then(|r| r.get("issue"))
            .filter(|i| !i.is_null())
            .with_context(|| format!("{issue}: not found; errors: {errors:?}"))?;
        Ok(parse_open_pr(issue_node, &issue.repo))
    }

    /// What `issuewright watch` shows of an issue or pull request: its text,
    /// labels, latest comment, sub-issues and open PR, in one query.
    pub fn issue_details(&self, r: &IssueRef) -> Result<IssueDetails> {
        let (owner, name) = r.repo.split_once('/').context("repo is not owner/name")?;
        let query = r#"query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    issueOrPullRequest(number: $number) {
      __typename
      ... on Issue {
        title body state stateReason createdAt author { login }
        labels(first: 50) { nodes { name } }
        comments(last: 30) { totalCount nodes { ...said } }
        subIssuesSummary { total completed }
        subIssues(first: 50) { nodes { number title state repository { nameWithOwner } labels(first: 20) { nodes { name } } } }
        closedByPullRequestsReferences(first: 10, includeClosedPrs: false) { nodes { ...pr } }
      }
      ... on PullRequest {
        title body createdAt author { login }
        labels(first: 50) { nodes { name } }
        comments(last: 30) { totalCount nodes { ...said } }
        ...pr
      }
    }
  }
}
fragment said on IssueComment { id body createdAt author { login } }
fragment pr on PullRequest {
  number state isDraft headRefOid baseRefName reviewDecision mergeable
  repository { nameWithOwner } baseRepository { defaultBranchRef { name } }
  commits(last: 1) { nodes { commit { statusCheckRollup { state } } } }
}"#;
        let vars = json!({ "owner": owner, "name": name, "number": r.number });
        let (data, errors) = self.graphql(query, vars)?;
        let v = &data["repository"]["issueOrPullRequest"];
        if v.is_null() {
            bail!("{r}: not found; errors: {errors:?}");
        }
        parse_details(r, v).with_context(|| r.to_string())
    }

    /// Closes an issue as `completed` or `not_planned`.
    pub fn close_issue(&self, r: &IssueRef, reason: &str) -> Result<()> {
        let mut cmd = self.gh();
        cmd.args([
            "api",
            "-X",
            "PATCH",
            &format!("repos/{}/issues/{}", r.repo, r.number),
            "--input",
            "-",
        ]);
        let input = json!({ "state": "closed", "state_reason": reason }).to_string();
        let (ok, _, err) = self.run(cmd, Some(&input))?;
        if !ok {
            bail!("closing {r}: {}", err.trim());
        }
        Ok(())
    }

    /// Removes `label` from an issue or a pull request.
    pub fn remove_label(&self, r: &IssueRef, label: &str) -> Result<()> {
        let mut cmd = self.gh();
        cmd.args([
            "api",
            "-X",
            "DELETE",
            &format!("repos/{}/issues/{}/labels/{label}", r.repo, r.number),
        ]);
        let (ok, _, err) = self.run(cmd, None)?;
        if !ok && !err.contains("HTTP 404") {
            bail!("removing {label} from {r}: {}", err.trim());
        }
        Ok(())
    }

    /// State, labels and sub-issue counts of the given issues, in one query
    /// per 50. Issues that can't be read are missing from the result.
    pub fn issue_briefs(&self, issues: &[IssueRef]) -> Result<BTreeMap<(String, u64), IssueBrief>> {
        let mut out = BTreeMap::new();
        for chunk in issues.chunks(50) {
            let mut q = String::from("query {\n");
            for (i, r) in chunk.iter().enumerate() {
                let (owner, name) = r.repo.split_once('/').unwrap_or(("", &r.repo));
                q.push_str(&format!(
                    "  s{i}: repository(owner: {owner:?}, name: {name:?}) {{ issue(number: {n}) {{ {BRIEF_FIELDS} }} }}\n",
                    n = r.number
                ));
            }
            q.push('}');
            let (data, _) = self.graphql(&q, json!({}))?;
            for (i, r) in chunk.iter().enumerate() {
                if let Some(b) = data
                    .get(format!("s{i}"))
                    .and_then(|v| v.get("issue"))
                    .and_then(|v| parse_brief(r, v))
                {
                    out.insert(r.key(), b);
                }
            }
        }
        Ok(out)
    }

    /// Whether a pull request can merge into its base (`MERGEABLE`,
    /// `CONFLICTING`, or `UNKNOWN` while GitHub still computes it), and
    /// whether its auto-merge is on.
    pub fn mergeable(&self, pr: &IssueRef) -> Result<(String, bool)> {
        let (owner, name) = pr.repo.split_once('/').context("repo is not owner/name")?;
        let query = r#"query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) { mergeable autoMergeRequest { enabledAt } }
  }
}"#;
        let vars = json!({ "owner": owner, "name": name, "number": pr.number });
        let (data, errors) = self.graphql(query, vars)?;
        let p = &data["repository"]["pullRequest"];
        let state = str_at(p, &["mergeable"])
            .with_context(|| format!("{pr}: not found; errors: {errors:?}"))?;
        Ok((state.to_string(), !p["autoMergeRequest"].is_null()))
    }

    /// Turns auto-merge off on a pull request.
    pub fn disable_auto_merge(&self, pr: &IssueRef) -> Result<()> {
        let mut cmd = self.gh();
        cmd.args([
            "pr",
            "merge",
            &pr.number.to_string(),
            "--repo",
            &pr.repo,
            "--disable-auto",
        ]);
        let (ok, _, err) = self.run(cmd, None)?;
        if !ok {
            bail!("turning auto-merge off on {pr}: {}", err.trim());
        }
        Ok(())
    }

    /// The check rollup of a pull request's head commit.
    pub fn checks(&self, pr: &IssueRef) -> Result<Checks> {
        let (owner, name) = pr.repo.split_once('/').context("repo is not owner/name")?;
        let query = r#"query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      commits(last: 1) { nodes { commit { oid statusCheckRollup { state
        contexts(first: 100) { nodes {
          __typename
          ... on CheckRun { id name status conclusion detailsUrl }
          ... on StatusContext { id context state targetUrl }
        } }
      } } } }
    }
  }
}"#;
        let vars = json!({ "owner": owner, "name": name, "number": pr.number });
        let (data, errors) = self.graphql(query, vars)?;
        let commit = &data["repository"]["pullRequest"]["commits"]["nodes"][0]["commit"];
        parse_checks(commit).with_context(|| format!("{pr}: no head commit; errors: {errors:?}"))
    }

    /// Whether an issue or pull request is open, and its labels. `None` when
    /// it doesn't exist.
    pub fn state_and_labels(&self, r: &IssueRef) -> Result<Option<(bool, Vec<String>)>> {
        let (owner, name) = r.repo.split_once('/').unwrap_or(("", &r.repo));
        let fields = "state labels(first: 50) { nodes { name } }";
        let q = format!(
            "query {{ repository(owner: {owner:?}, name: {name:?}) {{ issueOrPullRequest(number: {n}) {{ \
             ... on Issue {{ {fields} }} ... on PullRequest {{ {fields} }} }} }} }}",
            n = r.number
        );
        let (data, _) = self.graphql(&q, json!({}))?;
        let v = &data["repository"]["issueOrPullRequest"];
        let Some(state) = v["state"].as_str() else {
            return Ok(None);
        };
        let labels = nodes(v, "labels")
            .iter()
            .filter_map(|l| l["name"].as_str().map(String::from))
            .collect();
        Ok(Some((state == "OPEN", labels)))
    }

    /// GET a REST path as JSON. `Ok(None)` on 404.
    fn rest(&self, path: &str) -> Result<Option<Value>> {
        let mut cmd = self.gh();
        cmd.args(["api", path]);
        let (ok, out, err) = self.run(cmd, None)?;
        if ok {
            return Ok(Some(serde_json::from_str(&out)?));
        }
        if err.contains("HTTP 404") || out.contains("\"status\":\"404\"") {
            return Ok(None);
        }
        bail!("gh api {path}: {}", err.trim())
    }

    /// The published releases of `repo`, neither drafts nor pre-releases,
    /// newest first: those among its 100 newest, and its latest.
    pub fn releases(&self, repo: &str) -> Result<Vec<Release>> {
        let (owner, name) = repo.split_once('/').context("repo is not owner/name")?;
        let query = r#"query($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    releases(first: 100, orderBy: { field: CREATED_AT, direction: DESC }) { nodes { ...R } }
    latestRelease { ...R }
  }
}
fragment R on Release { tagName isDraft isPrerelease tagCommit { oid committedDate } }"#;
        let vars = json!({ "owner": owner, "name": name });
        let (data, errors) = self.graphql(query, vars)?;
        let r = data
            .get("repository")
            .filter(|r| !r.is_null())
            .with_context(|| format!("{repo}: not found; errors: {errors:?}"))?;
        Ok(parse_releases(r))
    }

    /// Whether commit `head` of `repo` contains `base`: is it or descends
    /// from it. `None` when GitHub doesn't know one of them there.
    pub fn contains(&self, repo: &str, base: &str, head: &str) -> Result<Option<bool>> {
        let v = self.rest(&format!("repos/{repo}/compare/{base}...{head}?per_page=1"))?;
        Ok(v.map(|v| matches!(v["status"].as_str(), Some("ahead" | "identical"))))
    }

    /// What decides whether `gh pr merge --auto` waits for anything in `repo`.
    pub fn merge_gates(&self, repo: &str) -> Result<MergeGates> {
        let r = self
            .rest(&format!("repos/{repo}"))?
            .with_context(|| format!("{repo} not found"))?;
        let branch = r["default_branch"]
            .as_str()
            .context("no default_branch")?
            .to_string();
        let protection = self.rest(&format!("repos/{repo}/branches/{branch}/protection"))?;
        let rules = self.rest(&format!("repos/{repo}/rules/branches/{branch}"))?;
        let repo_methods = [
            ("allow_merge_commit", "merge"),
            ("allow_squash_merge", "squash"),
            ("allow_rebase_merge", "rebase"),
        ]
        .iter()
        .map(|(k, m)| r[*k].as_bool().map(|on| on.then(|| m.to_string())))
        .collect::<Option<Vec<_>>>()
        .map(|v| v.into_iter().flatten().collect());
        Ok(MergeGates {
            allow_auto_merge: r["allow_auto_merge"].as_bool(),
            repo_methods,
            ..gates_of(branch, protection.as_ref(), rules.as_ref())
        })
    }

    /// The login this token acts as.
    pub fn login(&self) -> Result<String> {
        let v = self.rest("user")?.context("GET /user found no user")?;
        Ok(v["login"]
            .as_str()
            .context("GET /user returned no login")?
            .to_string())
    }

    /// The PR's reviews, oldest first, for [`latest_verdict_approves`] and
    /// [`latest_marker_approves`].
    pub fn reviews(&self, pr: &IssueRef) -> Result<Vec<Value>> {
        let mut cmd = self.gh();
        cmd.args([
            "api",
            "--paginate",
            &format!("repos/{}/pulls/{}/reviews", pr.repo, pr.number),
            "--jq",
            ".[] | {login: .user.login, state, commit_id, body}",
        ]);
        let (ok, out, err) = self.run(cmd, None)?;
        if !ok {
            bail!("reading the reviews of {pr}: {}", err.trim());
        }
        Ok(out
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?)
    }

    /// Head commits of the merged PRs from `branch` in `repo`.
    pub fn merged_pr_heads(&self, repo: &str, branch: &str) -> Result<Vec<String>> {
        let mut cmd = self.gh();
        cmd.args([
            "pr",
            "list",
            "--repo",
            repo,
            "--head",
            branch,
            "--state",
            "merged",
            "--limit",
            "100",
            "--json",
            "headRefOid",
            "--jq",
            ".[].headRefOid",
        ]);
        let (ok, out, err) = self.run(cmd, None)?;
        if !ok {
            bail!("listing merged PRs from {branch} in {repo}: {}", err.trim());
        }
        Ok(out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect())
    }

    /// Merges the PR at `head_sha`, refused when the branch moved since the
    /// review. Hands it to GitHub's auto-merge, which merges once the branch
    /// protection rules pass. GitHub won't enable auto-merge on a PR that can
    /// merge already ("clean status"); that one is merged at once.
    pub fn merge_pr(&self, pr: &IssueRef, method: MergeMethod, head_sha: &str) -> Result<Merged> {
        let merge = |auto: bool| -> Result<(bool, String)> {
            let mut cmd = self.gh();
            cmd.args(["pr", "merge", &pr.number.to_string(), "--repo", &pr.repo]);
            if auto {
                cmd.arg("--auto");
            }
            cmd.args([method.flag(), "--match-head-commit", head_sha]);
            let (ok, _, err) = self.run(cmd, None)?;
            Ok((ok, err.trim().to_string()))
        };
        match merge(true)? {
            (true, _) => Ok(Merged::Auto),
            (false, err) if err.contains("clean status") => match merge(false)? {
                (true, _) => Ok(Merged::Now),
                (false, err) => bail!("merging {pr}: {err}"),
            },
            (false, err) => bail!("merging {pr}: {err}"),
        }
    }

    /// Creates or updates the `dispatch:*` and `type:design` labels in a repository.
    pub fn ensure_labels(&self, repo: &str) -> Result<()> {
        let defs = [
            (READY, "0e8a16", "Released for a dispatched session"),
            (RUNNING, "fbca04", "A dispatched session is working on it"),
            (
                NEEDS_INPUT,
                "d93f0b",
                "Waiting for a human; see the latest comment",
            ),
            (
                CI,
                "c5def5",
                "PR open; issuewright waits for its checks, then reviews or resumes the session",
            ),
            (
                REVIEW,
                "1d76db",
                "PR open; the dispatched session is finished",
            ),
            (
                CHANGES,
                "e99695",
                "The reviewer requested changes; issuewright resumes the PR's author to make them",
            ),
            (
                TYPE_DESIGN,
                "bfd4f2",
                "The epic's design; you merge its PR, then the other sub-issues start",
            ),
            (APPROVED, "0e8a16", "The reviewer session approved the PR"),
            (
                MERGING,
                "5319e7",
                "issuewright enabled auto-merge on the approved PR",
            ),
        ];
        for (name, color, desc) in defs {
            let mut cmd = self.gh();
            cmd.args([
                "label",
                "create",
                name,
                "--repo",
                repo,
                "--color",
                color,
                "--description",
                desc,
                "--force",
            ]);
            let (ok, _, err) = self.run(cmd, None)?;
            if !ok {
                bail!("creating label {name} in {repo}: {}", err.trim());
            }
        }
        self.create_label(repo, EPIC, "5319e7", "Has sub-issues; set by issuewright")
    }

    /// The open issues of `repos` that have sub-issues, whatever their
    /// labels. Reads every open issue.
    pub fn open_epics(&self, repos: &[String]) -> Result<Vec<IssueRef>> {
        let mut out = Vec::new();
        for repo in repos {
            out.extend(
                self.open_issues(repo, "number subIssuesSummary { total }")?
                    .iter()
                    .filter(|n| n["subIssuesSummary"]["total"].as_u64() > Some(0))
                    .filter_map(|n| n["number"].as_u64())
                    .map(|n| IssueRef::new(repo, n)),
            );
        }
        Ok(out)
    }

    /// The open issues of `repo` nobody has decided on. Reads every open
    /// issue, without bodies and comments.
    pub fn undecided(&self, repo: &str) -> Result<Vec<Undecided>> {
        let fields = "number title state createdAt labels(first: 100) { nodes { name } } subIssuesSummary { total }";
        let issues = self.open_issues(repo, fields)?;
        let parsed: Vec<Option<Undecided>> = issues
            .iter()
            .map(|v| parse_undecided(repo, v))
            .collect::<Result<_>>()?;
        Ok(parsed.into_iter().flatten().collect())
    }

    /// `fields` of every open issue of `repo`, 100 per query.
    fn open_issues(&self, repo: &str, fields: &str) -> Result<Vec<Value>> {
        let query = format!(
            r#"query($owner: String!, $name: String!, $after: String) {{
  repository(owner: $owner, name: $name) {{
    issues(first: 100, after: $after, states: OPEN) {{
      pageInfo {{ hasNextPage endCursor }}
      nodes {{ {fields} }}
    }}
  }}
}}"#
        );
        let (owner, name) = repo.split_once('/').context("repo is not owner/name")?;
        let mut out = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let vars = json!({ "owner": owner, "name": name, "after": after });
            let (data, errors) = self.graphql(&query, vars)?;
            let issues = data
                .get("repository")
                .and_then(|r| r.get("issues"))
                .with_context(|| {
                    let why = errors.iter().filter_map(|e| e["message"].as_str());
                    let why = why.collect::<Vec<_>>().join("; ");
                    format!("no issues of {repo} in response: {why}")
                })?;
            out.extend(issues["nodes"].as_array().into_iter().flatten().cloned());
            let page = &issues["pageInfo"];
            if page["hasNextPage"].as_bool() != Some(true) {
                return Ok(out);
            }
            after = page["endCursor"].as_str().map(String::from);
        }
    }

    /// Everything the Triage tab shows of an issue.
    pub fn issue_detail(&self, r: &IssueRef) -> Result<Detail> {
        let (owner, name) = r.repo.split_once('/').context("repo is not owner/name")?;
        let query = format!(
            r#"query($owner: String!, $name: String!, $number: Int!) {{
  repository(owner: $owner, name: $name) {{
    issue(number: $number) {{ {BRIEF_FIELDS} createdAt author {{ login }}
      comments(last: 5) {{ totalCount nodes {{ {COMMENT_FIELDS} }} }} }}
  }}
}}"#
        );
        let vars = json!({ "owner": owner, "name": name, "number": r.number });
        let (data, errors) = self.graphql(&query, vars)?;
        let v = &data["repository"]["issue"];
        let brief =
            parse_brief(r, v).with_context(|| format!("{r}: not found; errors: {errors:?}"))?;

        // The parent isn't a blocker, even if the body names it as one.
        let parent = brief.parent.as_ref().map(IssueRef::key);
        let blockers: Vec<IssueRef> = brief
            .blockers
            .iter()
            .map(|d| d.r.clone())
            .filter(|b| Some(b.key()) != parent)
            .collect();
        let linked: Vec<IssueRef> = blockers.iter().chain(&brief.parent).cloned().collect();
        let mut snap = Snapshot::default();
        // Errors are of single blockers, which then count as unresolved.
        look_up_statuses(self, &linked, &mut snap)?;
        let link = |r: &IssueRef| Linked {
            r: r.clone(),
            status: snap.others.get(&r.key()).cloned().ok_or_else(|| {
                let why = snap.unresolved.get(&r.key()).cloned();
                why.unwrap_or_else(|| "not found".into())
            }),
        };
        Ok(Detail {
            author: author_of(v),
            created_at: time_at(v, "createdAt")?.context("issue without createdAt")?,
            parent: brief.parent.as_ref().map(link),
            blockers: blockers.iter().map(link).collect(),
            comment_count: v["comments"]["totalCount"].as_u64().unwrap_or(0),
            comments: nodes(v, "comments")
                .iter()
                .map(parse_comment)
                .collect::<Result<_>>()?,
            title: brief.title,
            body: brief.body,
            labels: brief.labels,
        })
    }

    /// Releases, parks or closes an issue nobody has decided on. Reads it
    /// again first, and changes nothing if someone did meanwhile.
    pub fn decide(&self, r: &IssueRef, decision: Decision) -> Result<()> {
        let (owner, name) = r.repo.split_once('/').context("repo is not owner/name")?;
        let query = r#"query($owner: String!, $name: String!, $number: Int!, $parked: String!) {
  repository(owner: $owner, name: $name) {
    label(name: $parked) { name }
    issue(number: $number) { state labels(first: 100) { nodes { name } } subIssuesSummary { total } }
  }
}"#;
        let vars =
            json!({ "owner": owner, "name": name, "number": r.number, "parked": STATUS_BLOCKED });
        let (data, errors) = self.graphql(query, vars)?;
        let v = &data["repository"]["issue"];
        let (open, labels, sub_issues) =
            standing(v).with_context(|| format!("{r}: not readable; errors: {errors:?}"))?;
        if let Some(why) = triage::settled(open, &labels, sub_issues) {
            bail!("{r} changed in the meantime: {why}. Nothing was changed.");
        }
        let Some(add) = decision.adds() else {
            return self.close_as_not_planned(r);
        };
        if decision == Decision::Park && data["repository"]["label"].is_null() {
            self.create_label(&r.repo, STATUS_BLOCKED, "b60205", "Parked by hand")?;
        }
        self.edit_labels(r, &[add], &[])?;
        for l in decision.removes(&labels) {
            self.remove_label(r, l).with_context(|| {
                format!("{r} got {add}, but still has {l}; remove it on GitHub")
            })?;
        }
        Ok(())
    }

    fn close_as_not_planned(&self, r: &IssueRef) -> Result<()> {
        let mut cmd = self.gh();
        cmd.args([
            "api",
            "-X",
            "PATCH",
            &format!("repos/{}/issues/{}", r.repo, r.number),
            "--input",
            "-",
        ]);
        let input = json!({ "state": "closed", "state_reason": "not_planned" }).to_string();
        let (ok, _, err) = self.run(cmd, Some(&input))?;
        if !ok {
            bail!("closing {r}: {}", err.trim());
        }
        Ok(())
    }

    /// Creates a label, unless the repository has it: then it keeps its look.
    fn create_label(&self, repo: &str, name: &str, color: &str, description: &str) -> Result<()> {
        let mut cmd = self.gh();
        cmd.args([
            "label",
            "create",
            name,
            "--repo",
            repo,
            "--color",
            color,
            "--description",
            description,
        ]);
        let (ok, _, err) = self.run(cmd, None)?;
        if !ok && !err.contains("already exists") {
            bail!("creating label {name} in {repo}: {}", err.trim());
        }
        Ok(())
    }
}

/// Just enough to name an issue. Statuses of blockers and epics' sub-issues
/// are fetched separately, once each: nesting them in the issues query
/// repeats them for every issue and multiplies the query's rate-limit cost
/// (about 67 points per repository and poll; now about 2).
const REF_FIELDS: &str = "number repository { nameWithOwner }";

const STATUS_FIELDS: &str = r#"
  number title state stateReason createdAt closedAt
  repository { nameWithOwner }
  labels(first: 50) { nodes { name } }
  closedByPullRequestsReferences(first: 10, includeClosedPrs: true) {
    nodes { number merged baseRefName mergeCommit { oid committedDate } repository { nameWithOwner } baseRepository { defaultBranchRef { name } } }
  }
"#;

fn issues_query() -> String {
    format!(
        r#"query($owner: String!, $name: String!, $labels: [String!], $after: String) {{
  repository(owner: $owner, name: $name) {{
    issues(first: 25, after: $after, states: OPEN, labels: $labels) {{
      pageInfo {{ hasNextPage endCursor }}
      nodes {{
        {STATUS_FIELDS}
        body
        subIssuesSummary {{ total completed }}
        parent {{ {STATUS_FIELDS} }}
        blockedBy(first: 50) {{ nodes {{ {REF_FIELDS} }} }}
      }}
    }}
  }}
}}"#
    )
}

/// A comment on an issue or pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comment {
    pub id: String,
    pub author: String,
    pub body: String,
    pub created_at: Timestamp,
}

/// An issue or pull request as `issuewright watch` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueDetails {
    pub r: IssueRef,
    pub is_pr: bool,
    pub title: String,
    pub body: String,
    pub open: bool,
    /// `COMPLETED`, `NOT_PLANNED`, `DUPLICATE`, ... for an issue.
    pub state_reason: Option<String>,
    pub author: String,
    pub created_at: Option<Timestamp>,
    pub labels: Vec<String>,
    /// The latest comments, oldest first.
    pub comments: Vec<Comment>,
    /// All of them, also those not in `comments`.
    pub comment_count: u64,
    /// The first 50, in the epic's order.
    pub sub_issues: Vec<SubIssue>,
    pub sub_total: u64,
    pub sub_closed: u64,
    /// The open PR from its own repository into the default branch that
    /// closes it; for a pull request, itself while open.
    pub pr: Option<PrDetails>,
}

impl IssueDetails {
    pub fn has_label(&self, l: &str) -> bool {
        self.labels.iter().any(|x| x.eq_ignore_ascii_case(l))
    }

    pub fn last_comment(&self) -> Option<&Comment> {
        self.comments.last()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubIssue {
    pub r: IssueRef,
    pub title: String,
    pub open: bool,
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrDetails {
    pub r: IssueRef,
    pub draft: bool,
    pub head_sha: String,
    /// The head commit's check rollup: `SUCCESS`, `FAILURE`, `PENDING`, ...
    pub checks: Option<String>,
    /// `APPROVED`, `CHANGES_REQUESTED`, `REVIEW_REQUIRED`.
    pub review: Option<String>,
    /// `MERGEABLE`, `CONFLICTING`, `UNKNOWN`.
    pub mergeable: Option<String>,
}

fn label_names(v: &Value) -> Vec<String> {
    nodes(v, "labels")
        .iter()
        .filter_map(|l| l["name"].as_str().map(String::from))
        .collect()
}

/// Parses the fields of `COMMENT_FIELDS`.
fn parse_comment(c: &Value) -> Result<Comment> {
    Ok(Comment {
        id: str_at(c, &["id"]).context("comment without id")?.into(),
        author: author_of(c),
        body: str_at(c, &["body"]).unwrap_or_default().into(),
        created_at: time_at(c, "createdAt")?.context("comment without createdAt")?,
    })
}

/// A pull request node from the `pr` fragment, when it is open and goes from
/// `repo` into its default branch.
fn parse_pr_details(pr: &Value, repo: &str) -> Option<PrDetails> {
    let open = str_at(pr, &["state"]) == Some("OPEN");
    let pr_repo = str_at(pr, &["repository", "nameWithOwner"])?;
    let base = str_at(pr, &["baseRefName"])?;
    let default = str_at(pr, &["baseRepository", "defaultBranchRef", "name"])?;
    if !(open && pr_repo.eq_ignore_ascii_case(repo) && base == default) {
        return None;
    }
    let checks = nodes(pr, "commits")
        .first()
        .and_then(|c| str_at(c, &["commit", "statusCheckRollup", "state"]))
        .map(String::from);
    Some(PrDetails {
        r: IssueRef::new(pr_repo, pr["number"].as_u64()?),
        draft: pr["isDraft"].as_bool() == Some(true),
        head_sha: str_at(pr, &["headRefOid"]).unwrap_or_default().into(),
        checks,
        review: str_at(pr, &["reviewDecision"]).map(String::from),
        mergeable: str_at(pr, &["mergeable"]).map(String::from),
    })
}

pub fn parse_details(r: &IssueRef, v: &Value) -> Result<IssueDetails> {
    let is_pr = str_at(v, &["__typename"]) == Some("PullRequest");
    let pr = if is_pr {
        parse_pr_details(v, &r.repo)
    } else {
        nodes(v, "closedByPullRequestsReferences")
            .iter()
            .find_map(|p| parse_pr_details(p, &r.repo))
    };
    let sub_issues = nodes(v, "subIssues")
        .iter()
        .filter_map(|s| {
            Some(SubIssue {
                r: IssueRef::new(
                    str_at(s, &["repository", "nameWithOwner"])?,
                    s["number"].as_u64()?,
                ),
                title: str_at(s, &["title"]).unwrap_or_default().into(),
                open: str_at(s, &["state"]) == Some("OPEN"),
                labels: label_names(s),
            })
        })
        .collect();
    let comments = nodes(v, "comments")
        .iter()
        .map(parse_comment)
        .collect::<Result<Vec<_>>>()?;
    let comment_count = v["comments"]["totalCount"]
        .as_u64()
        .unwrap_or(comments.len() as u64);
    Ok(IssueDetails {
        r: r.clone(),
        is_pr,
        title: str_at(v, &["title"]).unwrap_or_default().into(),
        body: str_at(v, &["body"]).unwrap_or_default().into(),
        open: str_at(v, &["state"]).context("no state")? == "OPEN",
        state_reason: str_at(v, &["stateReason"]).map(String::from),
        author: str_at(v, &["author", "login"]).unwrap_or("ghost").into(),
        created_at: time_at(v, "createdAt")?,
        labels: label_names(v),
        comments,
        comment_count,
        sub_issues,
        sub_total: v["subIssuesSummary"]["total"].as_u64().unwrap_or(0),
        sub_closed: v["subIssuesSummary"]["completed"].as_u64().unwrap_or(0),
        pr,
    })
}

/// The latest comment of an issue or pull request node that waits for you.
fn parse_pending_comment(v: &Value) -> Result<Comment> {
    let waits = nodes(v, "labels").iter().any(|l| {
        l["name"]
            .as_str()
            .is_some_and(|n| n.eq_ignore_ascii_case(NEEDS_INPUT))
    });
    if str_at(v, &["state"]) != Some("OPEN") || !waits {
        bail!("no longer open at {NEEDS_INPUT}");
    }
    parse_comment(&nodes(v, "comments").pop().context("has no comment")?)
}

const COMMENT_FIELDS: &str = "id body createdAt author { login }";

/// Who wrote an issue or a comment; null once the account is deleted.
fn author_of(v: &Value) -> String {
    str_at(v, &["author", "login"]).unwrap_or("ghost").into()
}

/// An issue as the Triage tab shows it.
#[derive(Debug, Clone)]
pub struct Detail {
    pub title: String,
    pub body: String,
    pub author: String,
    pub created_at: Timestamp,
    pub labels: Vec<String>,
    pub parent: Option<Linked>,
    pub blockers: Vec<Linked>,
    /// The latest ones, oldest first.
    pub comments: Vec<Comment>,
    pub comment_count: u64,
}

/// An issue another one refers to, with its status or why it has none.
#[derive(Debug, Clone)]
pub struct Linked {
    pub r: IssueRef,
    pub status: Result<IssueStatus, String>,
}

/// Whether an issue is open, its labels and how many sub-issues it has.
/// `None` when any of it is missing: GitHub answers in part when it's
/// overloaded, and an issue without its labels would pass for undecided.
fn standing(v: &Value) -> Option<(bool, Vec<String>, u64)> {
    let labels = v["labels"]["nodes"]
        .as_array()?
        .iter()
        .map(|l| l["name"].as_str().map(String::from))
        .collect::<Option<_>>()?;
    let open = v["state"].as_str()? == "OPEN";
    Some((open, labels, v["subIssuesSummary"]["total"].as_u64()?))
}

/// An open issue of `repo`, unless it's decided on.
fn parse_undecided(repo: &str, v: &Value) -> Result<Option<Undecided>> {
    let (open, labels, sub_issues) = standing(v).context("GitHub answered only in part")?;
    if triage::settled(open, &labels, sub_issues).is_some() {
        return Ok(None);
    }
    Ok(Some(Undecided {
        r: IssueRef::new(repo, v["number"].as_u64().context("issue without number")?),
        title: str_at(v, &["title"]).unwrap_or_default().into(),
        priority: priority_of(&labels),
        created_at: time_at(v, "createdAt")?.context("issue without createdAt")?,
    }))
}

fn str_at<'a>(v: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut cur = v;
    for p in path {
        cur = cur.get(p)?;
    }
    cur.as_str()
}

fn time_at(v: &Value, key: &str) -> Result<Option<Timestamp>> {
    match v.get(key).and_then(Value::as_str) {
        None => Ok(None),
        Some(s) => Ok(Some(s.parse()?)),
    }
}

/// The commit under `key` (`oid committedDate`).
fn commit_at(v: &Value, key: &str) -> Option<Commit> {
    let c = v.get(key)?;
    Some(Commit {
        oid: str_at(c, &["oid"])?.to_string(),
        committed_at: time_at(c, "committedDate").ok()??,
    })
}

fn nodes(v: &Value, key: &str) -> Vec<Value> {
    v.get(key)
        .and_then(|x| x.get("nodes"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// What makes `gh pr merge --auto` wait in a repository. `None`: unknown,
/// for example because the token may not read the setting.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MergeGates {
    pub default_branch: String,
    pub allow_auto_merge: Option<bool>,
    /// Branch protection or a ruleset requires status checks.
    pub required_checks: bool,
    /// Approving reviews required, the higher of protection and rulesets.
    pub required_reviews: u64,
    /// The merge methods the repository's settings allow; `None` when they
    /// couldn't be read.
    pub repo_methods: Option<Vec<String>>,
    /// The merge methods every ruleset on the default branch allows; `None`
    /// when no ruleset restricts them.
    pub ruleset_methods: Option<Vec<String>>,
}

impl MergeGates {
    /// Whether GitHub accepts `method` for a PR into the default branch.
    /// Auto-merge with a method it doesn't accept is enabled anyway, but
    /// never merges.
    pub fn allows(&self, method: MergeMethod) -> bool {
        let n = method.name();
        [&self.repo_methods, &self.ruleset_methods]
            .into_iter()
            .flatten()
            .all(|ms| ms.iter().any(|m| m == n))
    }

    /// The methods both the settings and the rulesets allow, for messages.
    pub fn allowed_methods(&self) -> Vec<&'static str> {
        [MergeMethod::Merge, MergeMethod::Squash, MergeMethod::Rebase]
            .into_iter()
            .filter(|m| self.allows(*m))
            .map(MergeMethod::name)
            .collect()
    }

    /// Something to wait for before merging: checks or reviews.
    pub fn gated(&self) -> bool {
        self.required_checks || self.required_reviews > 0
    }
}

/// Reads classic branch protection and the rules that apply to the branch.
pub fn gates_of(
    default_branch: String,
    protection: Option<&Value>,
    rules: Option<&Value>,
) -> MergeGates {
    let mut g = MergeGates {
        default_branch,
        ..Default::default()
    };
    if let Some(p) = protection {
        let checks = &p["required_status_checks"];
        g.required_checks |= ["contexts", "checks"]
            .iter()
            .any(|k| checks[k].as_array().is_some_and(|a| !a.is_empty()));
        if let Some(n) =
            p["required_pull_request_reviews"]["required_approving_review_count"].as_u64()
        {
            g.required_reviews = g.required_reviews.max(n);
        }
    }
    for rule in rules.and_then(Value::as_array).into_iter().flatten() {
        let params = &rule["parameters"];
        match rule["type"].as_str() {
            Some("required_status_checks") => {
                g.required_checks |= params["required_status_checks"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty());
            }
            Some("pull_request") => {
                if let Some(n) = params["required_approving_review_count"].as_u64() {
                    g.required_reviews = g.required_reviews.max(n);
                }
                // Each ruleset narrows the methods further.
                if let Some(ms) = params["allowed_merge_methods"].as_array() {
                    let ms: Vec<String> = ms
                        .iter()
                        .filter_map(|m| m.as_str().map(String::from))
                        .collect();
                    g.ruleset_methods = Some(match g.ruleset_methods.take() {
                        Some(prev) => prev.into_iter().filter(|m| ms.contains(m)).collect(),
                        None => ms,
                    });
                }
            }
            _ => {}
        }
    }
    g
}

/// Whether `login`'s latest verdict (approve, request changes, dismissed;
/// plain comments don't count) approves `sha`. `reviews` is oldest first.
pub fn latest_verdict_approves(reviews: &[Value], login: &str, sha: &str) -> bool {
    reviews
        .iter()
        .rfind(|r| r["login"] == login && r["state"] != "COMMENTED" && r["state"] != "PENDING")
        .is_some_and(|r| r["state"] == "APPROVED" && r["commit_id"] == sha)
}

const MARKER: &str = "<!-- issuewright-review: ";

/// What a reviewer session without the review app decided, in its marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Approved,
    ChangesRequested,
}

/// The first line of a review comment that carries a verdict on `sha`, for
/// reviewers without the review app. GitHub doesn't show it.
pub fn review_marker(verdict: Verdict, sha: &str) -> String {
    let v = match verdict {
        Verdict::Approved => "approved",
        Verdict::ChangesRequested => "changes-requested",
    };
    format!("{MARKER}{v} {sha} -->")
}

/// Whether `login`'s latest verdict approves `sha`, where a verdict is a
/// review whose first line is a [`review_marker`], or a real change request.
/// Only the first line counts, so a review can quote a marker. `reviews` is
/// oldest first.
pub fn latest_marker_approves(reviews: &[Value], login: &str, sha: &str) -> bool {
    let first_line = |r: &Value| -> String {
        let body = r["body"].as_str().unwrap_or_default();
        body.lines().next().unwrap_or_default().trim().to_string()
    };
    reviews
        .iter()
        .rfind(|r| {
            r["login"] == login
                && r["state"] != "PENDING"
                && (r["state"] == "CHANGES_REQUESTED" || first_line(r).starts_with(MARKER))
        })
        .is_some_and(|r| {
            r["state"] != "CHANGES_REQUESTED"
                && r["commit_id"] == sha
                && first_line(r) == review_marker(Verdict::Approved, sha)
        })
}

/// Picks the open PR from the issue's repository that targets its default
/// branch out of `closedByPullRequestsReferences`.
pub fn parse_open_pr(issue_node: &Value, repo: &str) -> Option<PullRequest> {
    nodes(issue_node, "closedByPullRequestsReferences")
        .iter()
        .find_map(|pr| {
            let open = str_at(pr, &["state"]) == Some("OPEN");
            let pr_repo = str_at(pr, &["repository", "nameWithOwner"])?;
            let base = str_at(pr, &["baseRefName"])?;
            let default = str_at(pr, &["baseRepository", "defaultBranchRef", "name"])?;
            (open && pr_repo.eq_ignore_ascii_case(repo) && base == default).then(|| PullRequest {
                r: IssueRef::new(
                    pr_repo,
                    pr.get("number").and_then(Value::as_u64).unwrap_or(0),
                ),
                head_ref: str_at(pr, &["headRefName"]).unwrap_or_default().to_string(),
                head_sha: str_at(pr, &["headRefOid"]).unwrap_or_default().to_string(),
                draft: pr.get("isDraft").and_then(Value::as_bool) == Some(true),
            })
        })
}

/// The check rollup of a commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checks {
    pub head_sha: String,
    /// `SUCCESS`, `FAILURE`, `ERROR`, `PENDING` or `EXPECTED`; `None` while
    /// the commit has no checks at all.
    pub state: Option<String>,
    /// The failed checks, as `name: url`.
    pub failed: Vec<String>,
    /// The node IDs of the failed checks. A re-run gets new ones, so they tell
    /// a new failure from one already seen.
    pub failed_ids: BTreeSet<String>,
    /// Some check hasn't finished. The rollup can be red already.
    pub running: bool,
}

pub fn parse_checks(commit: &Value) -> Option<Checks> {
    let head_sha = str_at(commit, &["oid"])?.to_string();
    let rollup = &commit["statusCheckRollup"];
    let contexts = nodes(rollup, "contexts");
    let running = contexts.iter().any(|c| match str_at(c, &["__typename"]) {
        Some("CheckRun") => str_at(c, &["status"]).is_some_and(|s| s != "COMPLETED"),
        _ => matches!(str_at(c, &["state"]), Some("PENDING" | "EXPECTED")),
    });
    let (failed, failed_ids) = contexts
        .iter()
        .filter_map(|c| {
            let (name, bad, url) = match str_at(c, &["__typename"]) {
                Some("CheckRun") => (
                    str_at(c, &["name"])?,
                    matches!(
                        str_at(c, &["conclusion"]),
                        Some(
                            "FAILURE"
                                | "TIMED_OUT"
                                | "CANCELLED"
                                | "ACTION_REQUIRED"
                                | "STARTUP_FAILURE"
                        )
                    ),
                    str_at(c, &["detailsUrl"]),
                ),
                Some("StatusContext") => (
                    str_at(c, &["context"])?,
                    matches!(str_at(c, &["state"]), Some("FAILURE" | "ERROR")),
                    str_at(c, &["targetUrl"]),
                ),
                _ => return None,
            };
            bad.then(|| {
                let shown = format!("{name}: {}", url.unwrap_or("(no link)"));
                let id = str_at(c, &["id"]).map_or_else(|| shown.clone(), String::from);
                (shown, id)
            })
        })
        .unzip();
    Some(Checks {
        head_sha,
        state: str_at(rollup, &["state"]).map(String::from),
        failed,
        failed_ids,
        running,
    })
}

const BRIEF_FIELDS: &str = "title body state stateReason labels(first: 50) { nodes { name } } subIssuesSummary { total completed } parent { number repository { nameWithOwner } } blockedBy(first: 50) { nodes { number repository { nameWithOwner } } }";

/// A published release: its tag and the commit that points to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    pub commit: Commit,
}

fn parse_releases(repo: &Value) -> Vec<Release> {
    let mut out: Vec<Release> = Vec::new();
    let latest = repo.get("latestRelease").cloned();
    for r in nodes(repo, "releases").iter().chain(&latest) {
        let published =
            r["isDraft"].as_bool() == Some(false) && r["isPrerelease"].as_bool() == Some(false);
        if published
            && let Some(tag) = str_at(r, &["tagName"])
            && let Some(commit) = commit_at(r, "tagCommit")
            && !out.iter().any(|x| x.tag == tag)
        {
            out.push(Release {
                tag: tag.to_string(),
                commit,
            });
        }
    }
    out
}

/// What issuewright needs to know about an issue outside the snapshot: a
/// session's issue that left it, or an epic whose sub-issues may all be closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueBrief {
    pub r: IssueRef,
    pub title: String,
    pub state: IssueState,
    pub labels: Vec<String>,
    pub sub_issues: u64,
    pub sub_issues_closed: u64,
    pub parent: Option<IssueRef>,
    pub body: String,
    /// Its native blocked-by links, then the issues its `Dependencies /
    /// Blockers` section names, without duplicates.
    pub blockers: Vec<Dependency>,
}

impl IssueBrief {
    pub fn has_label(&self, l: &str) -> bool {
        self.labels.iter().any(|x| x.eq_ignore_ascii_case(l))
    }
    pub fn open_sub_issues(&self) -> u64 {
        self.sub_issues.saturating_sub(self.sub_issues_closed)
    }
}

fn parse_brief(r: &IssueRef, v: &Value) -> Option<IssueBrief> {
    let body = str_at(v, &["body"]).unwrap_or_default().to_string();
    let native = nodes(v, "blockedBy").into_iter().filter_map(|b| {
        let repo = str_at(&b, &["repository", "nameWithOwner"])?;
        Some(IssueRef::new(repo, b.get("number")?.as_u64()?).into())
    });
    let blockers = merge_dependencies(
        native
            .chain(dependencies(&body, &r.repo))
            .filter(|d| d.r.key() != r.key()),
    );
    Some(IssueBrief {
        r: r.clone(),
        title: str_at(v, &["title"]).unwrap_or_default().to_string(),
        state: parse_state(v)?,
        labels: nodes(v, "labels")
            .iter()
            .filter_map(|l| l["name"].as_str().map(String::from))
            .collect(),
        sub_issues: v["subIssuesSummary"]["total"].as_u64().unwrap_or(0),
        sub_issues_closed: v["subIssuesSummary"]["completed"].as_u64().unwrap_or(0),
        parent: str_at(v, &["parent", "repository", "nameWithOwner"])
            .zip(v["parent"]["number"].as_u64())
            .map(|(repo, n)| IssueRef::new(repo, n)),
        body,
        blockers,
    })
}

/// An issue's `state` and `stateReason`.
fn parse_state(v: &Value) -> Option<IssueState> {
    match (str_at(v, &["state"]), str_at(v, &["stateReason"])) {
        (Some("OPEN"), _) => Some(IssueState::Open),
        (Some("CLOSED"), Some("COMPLETED")) => Some(IssueState::ClosedCompleted),
        (Some("CLOSED"), _) => Some(IssueState::ClosedOther),
        _ => None,
    }
}

/// Parses the fields of `STATUS_FIELDS` on an issue.
pub fn parse_status(v: &Value) -> Result<IssueStatus> {
    let repo = str_at(v, &["repository", "nameWithOwner"]).context("issue without repository")?;
    let number = v
        .get("number")
        .and_then(Value::as_u64)
        .context("issue without number")?;
    let state = parse_state(v)
        .with_context(|| format!("{repo}#{number}: unknown state {:?}", str_at(v, &["state"])))?;
    let labels = nodes(v, "labels")
        .iter()
        .filter_map(|l| l.get("name").and_then(Value::as_str).map(String::from))
        .collect();
    let merges: Vec<Merge> = nodes(v, "closedByPullRequestsReferences")
        .iter()
        .filter_map(|pr| {
            let merged = pr.get("merged").and_then(Value::as_bool) == Some(true);
            let base = str_at(pr, &["baseRefName"])?;
            let default = str_at(pr, &["baseRepository", "defaultBranchRef", "name"])?;
            let pr_repo = str_at(pr, &["repository", "nameWithOwner"])?;
            (merged && base == default).then(|| Merge {
                pr: IssueRef::new(
                    pr_repo,
                    pr.get("number").and_then(Value::as_u64).unwrap_or(0),
                ),
                commit: commit_at(pr, "mergeCommit"),
            })
        })
        .collect();
    Ok(IssueStatus {
        r: IssueRef::new(repo, number),
        title: str_at(v, &["title"]).unwrap_or_default().to_string(),
        state,
        labels,
        created_at: time_at(v, "createdAt")?.context("issue without createdAt")?,
        closed_at: time_at(v, "closedAt")?,
        merged_pr: merges.first().map(|m| m.pr.clone()),
        merges,
    })
}

/// Parses one issue node of `issues_query` into the snapshot.
pub fn absorb_issue_node(snap: &mut Snapshot, v: &Value) -> Result<()> {
    let status = parse_status(v)?;
    let parent = match v.get("parent") {
        Some(p) if !p.is_null() => {
            let ps = parse_status(p)?;
            let r = ps.r.clone();
            // Sub-issues come later, from `fetch_sub_issues`.
            snap.epics.entry(r.key()).or_insert(Epic {
                status: ps,
                sub_issues: Vec::new(),
            });
            Some(r)
        }
        _ => None,
    };
    let mut native = Vec::new();
    for b in nodes(v, "blockedBy") {
        let repo =
            str_at(&b, &["repository", "nameWithOwner"]).context("blocker without repository")?;
        let number = b
            .get("number")
            .and_then(Value::as_u64)
            .context("blocker without number")?;
        native.push(IssueRef::new(repo, number));
    }
    let body = str_at(v, &["body"]).unwrap_or_default();
    let body_blockers = dependencies(body, &status.r.repo);
    let summary = |k: &str| v["subIssuesSummary"][k].as_u64().unwrap_or(0);
    snap.issues.push(Issue {
        status,
        parent,
        sub_issue_count: summary("total"),
        sub_issues_completed: summary("completed"),
        native_blockers: native,
        body_blockers,
        lacks_design: false,
    });
    Ok(())
}

/// Builds the snapshot for the given `owner/name` repositories.
pub fn fetch_snapshot(gh: &dyn Reader, repos: &[String]) -> Result<Snapshot> {
    fetch_snapshot_with(gh, repos, &ALL_LABELS)
}

fn fetch_snapshot_with(gh: &dyn Reader, repos: &[String], labels: &[&str]) -> Result<Snapshot> {
    let mut parts = Vec::new();
    for repo in repos {
        let reader = gh.gh_for_repo(repo);
        parts.push((
            fetch_issue_nodes(&reader, repo, labels)?,
            fetch_labeled_prs(&reader, repo)?,
        ));
    }
    assemble(gh, parts.iter().map(|(i, p)| (i.as_slice(), p.as_slice())))
}

/// The raw nodes of `repo`'s open issues with one of `labels`, every page.
fn fetch_issue_nodes(gh: &Gh, repo: &str, labels: &[&str]) -> Result<Vec<Value>> {
    let query = issues_query();
    let (owner, name) = repo.split_once('/').context("repo is not owner/name")?;
    let mut out = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let vars = json!({ "owner": owner, "name": name, "labels": labels, "after": after });
        let (data, errors) = gh.graphql(&query, vars)?;
        let issues = data
            .get("repository")
            .and_then(|r| r.get("issues"))
            .with_context(|| format!("{repo}: no issues in response; errors: {errors:?}"))?;
        out.extend(issues["nodes"].as_array().into_iter().flatten().cloned());
        let page = &issues["pageInfo"];
        if page["hasNextPage"].as_bool() != Some(true) {
            return Ok(out);
        }
        after = page["endCursor"].as_str().map(String::from);
    }
}

/// The snapshot of each repository's issue nodes and labeled PRs, with the
/// epics' sub-issues and the blockers' statuses, which are read afresh.
fn assemble<'a>(
    gh: &dyn Reader,
    parts: impl IntoIterator<Item = (&'a [Value], &'a [LabeledPr])>,
) -> Result<Snapshot> {
    let mut snap = Snapshot::default();
    for (issues, prs) in parts {
        for n in issues {
            absorb_issue_node(&mut snap, n).context("parsing an issue")?;
        }
        snap.prs.extend(prs.iter().cloned());
    }
    fetch_sub_issues(gh, &mut snap)?;
    resolve_blockers(gh, &mut snap)?;
    Ok(snap)
}

/// When to read every repository again, changed or not: the stamps miss a
/// change that moves no issue or PR of a watched repository, such as a
/// blocker closing elsewhere or a sub-issue being linked.
const FULL_POLL_EVERY: std::time::Duration = std::time::Duration::from_secs(600);

/// A stamp that changed this recently may not be the last change of its
/// second, or GitHub may not list every change yet: it isn't trusted, and
/// the repository is read again at the next poll.
const UNSETTLED_SECS: i64 = 60;

/// The poll's snapshot, reading again only the repositories that changed.
///
/// Reading every repository costs about two GraphQL points each per poll,
/// which with a few dozen repositories eats most of the hourly 5,000 that
/// every session of the same user shares. One query asks all of them when
/// their newest issue and PR last changed, for one point; only the
/// repositories whose answer differs are read again. Every
/// `FULL_POLL_EVERY`, all of them are.
#[derive(Default)]
pub struct SnapshotCache {
    repos: BTreeMap<String, CachedRepo>,
    /// The last snapshot, for the same repositories in the same order.
    last: Option<(Vec<String>, Snapshot)>,
    full_at: Option<std::time::Instant>,
}

struct CachedRepo {
    /// `None` while unsettled: read again next time.
    stamp: Option<String>,
    issues: Vec<Value>,
    prs: Vec<LabeledPr>,
}

impl SnapshotCache {
    pub fn fetch(&mut self, gh: &dyn Reader, repos: &[String]) -> Result<Snapshot> {
        let full = self.full_at.is_none_or(|t| t.elapsed() >= FULL_POLL_EVERY);
        let stamps = repo_stamps(gh, repos, Timestamp::now())?;
        let keys: Vec<String> = repos.iter().map(|r| r.to_lowercase()).collect();
        self.repos.retain(|k, _| keys.contains(k));
        let mut changed = false;
        for (repo, key) in repos.iter().zip(&keys) {
            let stamp = stamps.get(key).cloned().flatten();
            let known = self.repos.get(key).and_then(|c| c.stamp.as_ref());
            if !full && stamp.is_some() && known == stamp.as_ref() {
                continue;
            }
            changed = true;
            let reader = gh.gh_for_repo(repo);
            let issues = fetch_issue_nodes(&reader, repo, &ALL_LABELS)?;
            let prs = fetch_labeled_prs(&reader, repo)?;
            self.repos
                .insert(key.clone(), CachedRepo { stamp, issues, prs });
        }
        if !changed
            && let Some((ks, snap)) = &self.last
            && *ks == keys
        {
            return Ok(snap.clone());
        }
        let snap = assemble(
            gh,
            keys.iter()
                .filter_map(|k| self.repos.get(k))
                .map(|c| (c.issues.as_slice(), c.prs.as_slice())),
        )?;
        if full {
            self.full_at = Some(std::time::Instant::now());
        }
        self.last = Some((keys, snap.clone()));
        Ok(snap)
    }
}

/// Each repository's stamp, keyed by its lowercased name: its issue and PR
/// counts and when its newest of each last changed. `None` for one that
/// changed within `UNSETTLED_SECS` of `now`, or that couldn't be read.
fn repo_stamps(
    gh: &dyn Reader,
    repos: &[String],
    now: Timestamp,
) -> Result<BTreeMap<String, Option<String>>> {
    let newest = "(first: 1, orderBy: { field: UPDATED_AT, direction: DESC }) { totalCount nodes { updatedAt } }";
    let mut owners: BTreeMap<String, Vec<&String>> = BTreeMap::new();
    for repo in repos {
        let (owner, _) = repo.split_once('/').context("repo is not owner/name")?;
        owners.entry(owner.to_lowercase()).or_default().push(repo);
    }
    let mut out = BTreeMap::new();
    for (owner, repos) in owners {
        let mut q = String::from("query {\n");
        for (i, repo) in repos.iter().enumerate() {
            let (owner, name) = repo.split_once('/').context("repo is not owner/name")?;
            q.push_str(&format!(
                "  r{i}: repository(owner: {owner:?}, name: {name:?}) {{ issues{newest} pullRequests{newest} }}\n"
            ));
        }
        q.push('}');
        let (data, _) = gh.gh_for(&owner).graphql(&q, json!({}))?;
        for (i, repo) in repos.iter().enumerate() {
            out.insert(repo.to_lowercase(), stamp(&data[format!("r{i}")], now));
        }
    }
    Ok(out)
}

fn stamp(repo: &Value, now: Timestamp) -> Option<String> {
    let mut parts = Vec::new();
    for c in ["issues", "pullRequests"] {
        let conn = repo.get(c).filter(|v| !v.is_null())?;
        let at = conn["nodes"][0]["updatedAt"].as_str().unwrap_or("-");
        if let Ok(t) = at.parse::<Timestamp>()
            && now.duration_since(t).as_secs() < UNSETTLED_SECS
        {
            return None;
        }
        parts.push(format!("{} {at}", conn["totalCount"].as_u64()?));
    }
    Some(parts.join(" / "))
}

/// Open pull requests of `repo` labeled `dispatch:review` or
/// `dispatch:approved`. Agents outside issuewright label the PR instead of its
/// issue, and a PR that closes no issue is reviewed on its own.
fn fetch_labeled_prs(gh: &Gh, repo: &str) -> Result<Vec<LabeledPr>> {
    let (owner, name) = repo.split_once('/').context("repo is not owner/name")?;
    let query = r#"query($owner: String!, $name: String!, $labels: [String!]) {
  repository(owner: $owner, name: $name) {
    pullRequests(first: 50, states: OPEN, labels: $labels) {
      nodes {
        number title createdAt isDraft headRefName headRefOid baseRefName
        labels(first: 50) { nodes { name } }
        headRepository { nameWithOwner }
        baseRepository { defaultBranchRef { name } }
        closingIssuesReferences(first: 10) { nodes { number state repository { nameWithOwner } } }
      }
    }
  }
}"#;
    let vars = json!({ "owner": owner, "name": name, "labels": [REVIEW, APPROVED] });
    let (data, errors) = gh.graphql(query, vars)?;
    let node = data
        .get("repository")
        .filter(|r| !r.is_null())
        .with_context(|| format!("{repo}: not found; errors: {errors:?}"))?;
    nodes(node, "pullRequests")
        .iter()
        .map(|pr| parse_labeled_pr(pr, repo))
        .collect::<Result<_>>()
        .with_context(|| format!("parsing a pull request of {repo}"))
}

pub fn parse_labeled_pr(v: &Value, repo: &str) -> Result<LabeledPr> {
    let number = v
        .get("number")
        .and_then(Value::as_u64)
        .context("no number")?;
    let r = IssueRef::new(repo, number);
    let closes = nodes(v, "closingIssuesReferences")
        .iter()
        .filter(|i| str_at(i, &["state"]) == Some("OPEN"))
        .filter(|i| {
            str_at(i, &["repository", "nameWithOwner"])
                .is_some_and(|x| x.eq_ignore_ascii_case(repo))
        })
        .filter_map(|i| i.get("number").and_then(Value::as_u64))
        .map(|n| IssueRef::new(repo, n))
        .collect();
    let own = str_at(v, &["headRepository", "nameWithOwner"])
        .is_some_and(|x| x.eq_ignore_ascii_case(repo));
    let into_default = str_at(v, &["baseRefName"]).is_some()
        && str_at(v, &["baseRefName"])
            == str_at(v, &["baseRepository", "defaultBranchRef", "name"]);
    Ok(LabeledPr {
        status: IssueStatus {
            r: r.clone(),
            title: str_at(v, &["title"]).unwrap_or_default().to_string(),
            state: IssueState::Open,
            labels: nodes(v, "labels")
                .iter()
                .filter_map(|l| str_at(l, &["name"]).map(String::from))
                .collect(),
            created_at: time_at(v, "createdAt")?.context("no createdAt")?,
            closed_at: None,
            merged_pr: None,
            merges: vec![],
        },
        pr: PullRequest {
            r,
            head_ref: str_at(v, &["headRefName"]).unwrap_or_default().to_string(),
            head_sha: str_at(v, &["headRefOid"]).unwrap_or_default().to_string(),
            draft: v.get("isDraft").and_then(Value::as_bool) == Some(true),
        },
        closes,
        own_into_default: own && into_default,
    })
}

/// Fills in the sub-issues of every epic in the snapshot, a few epics per
/// query.
fn fetch_sub_issues(reader: &dyn Reader, snap: &mut Snapshot) -> Result<()> {
    let epics: Vec<IssueRef> = snap.epics.values().map(|e| e.status.r.clone()).collect();
    for (owner, epics) in by_owner(&epics) {
        let gh = reader.gh_for(&owner);
        for chunk in epics.chunks(5) {
            let mut q = String::from("query {\n");
            for (i, r) in chunk.iter().enumerate() {
                let (owner, name) = r.repo.split_once('/').unwrap_or(("", &r.repo));
                q.push_str(&format!(
                "  e{i}: repository(owner: {owner:?}, name: {name:?}) {{ issue(number: {n}) {{ subIssues(first: 100) {{ nodes {{ {STATUS_FIELDS} }} }} }} }}\n",
                n = r.number
            ));
            }
            q.push('}');
            let (data, errors) = gh.graphql(&q, json!({}))?;
            for (i, r) in chunk.iter().enumerate() {
                let Some(issue) = data
                    .get(format!("e{i}"))
                    .and_then(|v| v.get("issue"))
                    .filter(|v| !v.is_null())
                else {
                    bail!("epic {r}: sub-issues not readable; errors: {errors:?}");
                };
                let subs = nodes(issue, "subIssues")
                    .iter()
                    .map(parse_status)
                    .collect::<Result<Vec<_>>>()?;
                if let Some(e) = snap.epics.get_mut(&r.key()) {
                    e.sub_issues = subs;
                }
            }
        }
    }
    Ok(())
}

/// Looks up the status of every blocker (native or from the body) the
/// snapshot doesn't hold yet, once per blocker. A body reference may also
/// point at a pull request; it counts as done once merged.
fn resolve_blockers(gh: &dyn Reader, snap: &mut Snapshot) -> Result<()> {
    let mut wanted: BTreeMap<(String, u64), IssueRef> = BTreeMap::new();
    for i in &snap.issues {
        let body = i.body_blockers.iter().map(|d| &d.r);
        for b in i.native_blockers.iter().chain(body) {
            if snap.status(b).is_none() {
                wanted.insert(b.key(), b.clone());
            }
        }
    }
    let wanted: Vec<IssueRef> = wanted.into_values().collect();
    fetch_statuses(gh, &wanted, snap)
}

/// Adds the status of each of `wanted`, issues or pull requests, to
/// `snap.others`, or to `snap.unresolved` why it has none.
pub fn fetch_statuses(reader: &dyn Reader, wanted: &[IssueRef], snap: &mut Snapshot) -> Result<()> {
    let mut unexpected = Vec::new();
    for (owner, refs) in by_owner(wanted) {
        unexpected.extend(look_up_statuses(&reader.gh_for(&owner), &refs, snap)?);
    }
    if !unexpected.is_empty() {
        eprintln!("issuewright: blocker lookup errors: {unexpected:?}");
    }
    Ok(())
}

/// [`fetch_statuses`], returning the errors GitHub gave besides "not found"
/// instead of printing them.
fn look_up_statuses(gh: &Gh, wanted: &[IssueRef], snap: &mut Snapshot) -> Result<Vec<Value>> {
    let mut unexpected = Vec::new();
    for chunk in wanted.chunks(20) {
        let mut q = String::from("query {\n");
        for (i, r) in chunk.iter().enumerate() {
            let (owner, name) = r.repo.split_once('/').unwrap_or(("", &r.repo));
            q.push_str(&format!(
                "  b{i}: repository(owner: {owner:?}, name: {name:?}) {{ issueOrPullRequest(number: {n}) {{\n    __typename\n    ... on Issue {{ {STATUS_FIELDS} }}\n    ... on PullRequest {{ number title state merged createdAt closedAt baseRefName mergeCommit {{ oid committedDate }} repository {{ nameWithOwner }} baseRepository {{ defaultBranchRef {{ name }} }} }}\n  }} }}\n",
                n = r.number
            ));
        }
        q.push('}');
        let (data, errors) = gh.graphql(&q, json!({}))?;
        for (i, r) in chunk.iter().enumerate() {
            let alias = format!("b{i}");
            let repo_v = data.get(&alias);
            let node = repo_v.and_then(|v| v.get("issueOrPullRequest"));
            match (repo_v, node) {
                (None, _) | (Some(Value::Null), _) => {
                    snap.unresolved
                        .insert(r.key(), "repository not found or not readable".into());
                }
                (_, None) | (_, Some(Value::Null)) => {
                    snap.unresolved
                        .insert(r.key(), "no such issue or pull request".into());
                }
                (_, Some(n)) if n["__typename"] == "PullRequest" => {
                    snap.others.insert(r.key(), parse_pull_request(n)?);
                }
                (_, Some(n)) => {
                    snap.others.insert(r.key(), parse_status(n)?);
                }
            }
        }
        unexpected.extend(
            errors
                .into_iter()
                .filter(|e| e.get("type").and_then(Value::as_str) != Some("NOT_FOUND")),
        );
    }
    Ok(unexpected)
}

fn parse_pull_request(v: &Value) -> Result<IssueStatus> {
    let repo = str_at(v, &["repository", "nameWithOwner"]).context("PR without repository")?;
    let number = v["number"].as_u64().context("PR without number")?;
    let merged_into_default = v["merged"].as_bool() == Some(true)
        && str_at(v, &["baseRefName"])
            == str_at(v, &["baseRepository", "defaultBranchRef", "name"]);
    let state = match str_at(v, &["state"]) {
        Some("OPEN") => IssueState::Open,
        _ if merged_into_default => IssueState::ClosedCompleted,
        _ => IssueState::ClosedOther,
    };
    Ok(IssueStatus {
        r: IssueRef::new(repo, number),
        title: str_at(v, &["title"]).unwrap_or_default().to_string(),
        state,
        labels: vec![],
        created_at: time_at(v, "createdAt")?.context("PR without createdAt")?,
        closed_at: time_at(v, "closedAt")?,
        merged_pr: merged_into_default.then(|| IssueRef::new(repo, number)),
        merges: merged_into_default
            .then(|| Merge {
                pr: IssueRef::new(repo, number),
                commit: commit_at(v, "mergeCommit"),
            })
            .into_iter()
            .collect(),
    })
}

#[cfg(test)]
mod tests {

    #[test]
    fn details_of_an_issue_with_its_pr_and_sub_issues() {
        let v = json!({
            "__typename": "Issue", "title": "An epic", "body": "text", "state": "OPEN",
            "stateReason": null, "createdAt": "2026-12-01T10:00:00Z", "author": null,
            "labels": { "nodes": [{ "name": "dispatch:review" }] },
            "comments": { "totalCount": 40, "nodes": [
                { "id": "c8", "body": "first", "createdAt": "2026-12-01T11:00:00Z", "author": { "login": "me" } },
                { "id": "c9", "body": "hi", "createdAt": "2026-12-02T10:00:00Z", "author": { "login": "bot" } }
            ] },
            "subIssuesSummary": { "total": 3, "completed": 1 },
            "subIssues": { "nodes": [{ "number": 4, "title": "part", "state": "CLOSED", "repository": { "nameWithOwner": "o/a" }, "labels": { "nodes": [] } }] },
            "closedByPullRequestsReferences": { "nodes": [
                { "number": 7, "state": "OPEN", "isDraft": false, "headRefOid": "aaa", "baseRefName": "feature",
                  "repository": { "nameWithOwner": "o/a" }, "baseRepository": { "defaultBranchRef": { "name": "main" } } },
                { "number": 8, "state": "OPEN", "isDraft": true, "headRefOid": "bbb", "baseRefName": "main",
                  "reviewDecision": "REVIEW_REQUIRED", "mergeable": "CONFLICTING",
                  "repository": { "nameWithOwner": "o/a" }, "baseRepository": { "defaultBranchRef": { "name": "main" } },
                  "commits": { "nodes": [{ "commit": { "statusCheckRollup": { "state": "FAILURE" } } }] } }
            ] }
        });
        let d = parse_details(&IssueRef::new("o/a", 1), &v).unwrap();
        assert!(d.open && !d.is_pr && d.has_label(REVIEW));
        assert_eq!(d.author, "ghost");
        assert_eq!(d.last_comment().unwrap().id, "c9");
        assert_eq!((d.comments.len(), d.comment_count), (2, 40));
        assert_eq!((d.sub_total, d.sub_closed, d.sub_issues.len()), (3, 1, 1));
        assert!(!d.sub_issues[0].open);
        // Only the PR into the default branch counts.
        let pr = d.pr.unwrap();
        assert_eq!(pr.r.number, 8);
        assert!(pr.draft);
        assert_eq!(pr.checks.as_deref(), Some("FAILURE"));
        assert_eq!(pr.mergeable.as_deref(), Some("CONFLICTING"));
    }

    #[test]
    fn a_pull_request_is_its_own_pr_while_open() {
        let pr = |state: &str| {
            json!({
                "__typename": "PullRequest", "title": "t", "body": "", "state": state,
                "number": 5, "isDraft": false, "headRefOid": "ccc", "baseRefName": "main",
                "repository": { "nameWithOwner": "o/a" }, "baseRepository": { "defaultBranchRef": { "name": "main" } },
                "labels": { "nodes": [] }, "comments": { "nodes": [] }
            })
        };
        let d = parse_details(&IssueRef::new("o/a", 5), &pr("OPEN")).unwrap();
        assert!(d.is_pr && d.open);
        assert_eq!(d.pr.unwrap().head_sha, "ccc");
        let d = parse_details(&IssueRef::new("o/a", 5), &pr("MERGED")).unwrap();
        assert!(!d.open && d.pr.is_none());
    }
    use super::*;

    #[test]
    fn checks_list_the_failed_ones() {
        let commit = json!({
            "oid": "abc",
            "statusCheckRollup": { "state": "FAILURE", "contexts": { "nodes": [
                { "__typename": "CheckRun", "id": "c1", "name": "test", "status": "COMPLETED", "conclusion": "SUCCESS", "detailsUrl": "u1" },
                { "__typename": "CheckRun", "id": "c2", "name": "lint", "status": "COMPLETED", "conclusion": "FAILURE", "detailsUrl": "u2" },
                { "__typename": "CheckRun", "id": "c3", "name": "slow", "status": "COMPLETED", "conclusion": "TIMED_OUT", "detailsUrl": null },
                { "__typename": "StatusContext", "id": "s4", "context": "ext", "state": "ERROR", "targetUrl": "u4" },
                { "__typename": "CheckRun", "id": "c5", "name": "skip", "status": "COMPLETED", "conclusion": "SKIPPED", "detailsUrl": "u5" }
            ] } }
        });
        let c = parse_checks(&commit).unwrap();
        assert_eq!(c.head_sha, "abc");
        assert_eq!(c.state.as_deref(), Some("FAILURE"));
        assert_eq!(c.failed, ["lint: u2", "slow: (no link)", "ext: u4"]);
        assert!(c.failed_ids.iter().eq(["c2", "c3", "s4"]));
        assert!(!c.running);
        // One check failed while another one still runs.
        let mut busy = commit.clone();
        busy["statusCheckRollup"]["contexts"]["nodes"][0] = json!({
            "__typename": "CheckRun", "id": "c6", "name": "test", "status": "IN_PROGRESS",
            "conclusion": null, "detailsUrl": "u6"
        });
        let busy = parse_checks(&busy).unwrap();
        assert!(busy.running);
        assert_eq!(busy.failed_ids, c.failed_ids);
        let none = parse_checks(&json!({ "oid": "def", "statusCheckRollup": null })).unwrap();
        assert_eq!((none.state, none.failed.len()), (None, 0));
    }

    /// A fresh, empty test directory: one a failed earlier run left behind
    /// under the same PID would otherwise still hold its `calls`.
    fn fresh_dir(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("issuewright-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    /// Makes `script` the `gh` in `dir`. It runs as `sh <script>`, not
    /// executed: a child another test forks while the script is still open
    /// for writing inherits that descriptor, and executing the file then
    /// fails with ETXTBSY.
    fn stub(dir: &std::path::Path, script: &str) -> Gh {
        std::fs::create_dir_all(dir).unwrap();
        let bin = dir.join("gh");
        std::fs::write(&bin, script).unwrap();
        let mut gh = Gh::with_token("t".into());
        gh.bin = vec!["sh".into(), bin.display().to_string()];
        gh
    }

    /// A stub `gh` that logs its arguments and answers `pr merge` like
    /// GitHub: `--auto` on a clean PR fails, a moved head fails.
    ///
    /// The script is run as `sh <script>`, not executed: a child another
    /// test forks while the script is still open for writing inherits that
    /// descriptor, and executing the file then fails with ETXTBSY.
    fn stub_gh(dir: &std::path::Path, clean: bool) -> Gh {
        let script = format!(
            r#"#!/bin/sh
echo "$*" >> "{log}"
case " $* " in *" --auto "*) [ "{clean}" = true ] && {{ echo "GraphQL: Pull request Pull request is in clean status (enablePullRequestAutoMerge)" >&2; exit 1; }};; esac
case " $* " in *" --match-head-commit moved "*) echo "Head branch was modified" >&2; exit 1;; esac
exit 0
"#,
            log = dir.join("calls").display(),
        );
        stub(dir, &script)
    }

    /// A stub `gh` that logs its arguments and answers GraphQL with an issue
    /// at `label` whose latest comment is `c1`.
    fn stub_waiting(dir: &std::path::Path, label: &str) -> Gh {
        let issue = json!({ "data": { "repository": { "issueOrPullRequest": {
            "state": "OPEN",
            "labels": { "nodes": [{ "name": label }] },
            "comments": { "nodes": [{ "id": "c1", "body": "hi", "createdAt": "2026-12-01T10:00:00Z", "author": null }] },
        } } } });
        let script = format!(
            "#!/bin/sh\ncat > /dev/null\necho \"$*\" >> '{}'\ncase \"$*\" in *graphql*) echo '{issue}';; esac\n",
            dir.join("calls").display()
        );
        stub(dir, &script)
    }

    #[test]
    fn an_answer_is_posted_before_the_issue_is_released() {
        let root = fresh_dir("answer");
        let r = IssueRef::new("o/r", 7);

        let ok = root.join("ok");
        let gh = stub_waiting(&ok, NEEDS_INPUT);
        assert_eq!(gh.pending_comment(&r).unwrap().author, "ghost");
        std::fs::remove_file(ok.join("calls")).unwrap();
        gh.answer(&r, "c1", "**A:** yes").unwrap();
        assert_eq!(
            calls(&ok),
            [
                "api graphql --input -",
                "api -X POST repos/o/r/issues/7/comments --input -",
                "api -X POST repos/o/r/issues/7/labels --input -",
                "api -X DELETE repos/o/r/issues/7/labels/dispatch:needs-input",
            ]
        );

        // A newer comment, or an issue released meanwhile: nothing is sent.
        let newer = root.join("newer");
        assert!(
            stub_waiting(&newer, NEEDS_INPUT)
                .answer(&r, "c0", "x")
                .is_err()
        );
        let gone = root.join("gone");
        assert!(stub_waiting(&gone, READY).answer(&r, "c1", "x").is_err());
        for dir in [newer, gone] {
            assert_eq!(calls(&dir), ["api graphql --input -"]);
        }
        std::fs::remove_dir_all(&root).ok();
    }

    /// A stub `gh` that logs its arguments and what it's sent, and answers
    /// GraphQL with `first`, or with `then` once a cursor is sent.
    fn stub_graphql(dir: &std::path::Path, first: &Value, then: &Value) -> Gh {
        let script = format!(
            r#"#!/bin/sh
case "$*" in *"--input -"*) input=$(cat);; esac
case "$*" in
  *graphql*) case "$input" in *'"after":"c1"'*) cat '{dir}/then';; *) cat '{dir}/first';; esac;;
  *) echo "$* $input" >> '{dir}/calls';;
esac
"#,
            dir = dir.display()
        );
        let gh = stub(dir, &script);
        std::fs::write(dir.join("first"), first.to_string()).unwrap();
        std::fs::write(dir.join("then"), then.to_string()).unwrap();
        gh
    }

    #[test]
    fn a_decision_changes_only_an_undecided_issue() {
        let root = std::env::temp_dir().join(format!("issuewright-decide-{}", std::process::id()));
        let r = IssueRef::new("o/r", 7);
        // What `decision` sends for an issue in `state` with `labels`.
        let run = |name: &str, decision, state: &str, labels: &[&str], parked: Value| {
            let labels: Vec<Value> = labels.iter().map(|l| json!({ "name": l })).collect();
            let answer = json!({ "data": { "repository": {
                "label": parked,
                "issue": { "state": state, "labels": { "nodes": labels }, "subIssuesSummary": { "total": 0 } },
            } } });
            let dir = root.join(name);
            let result = stub_graphql(&dir, &answer, &Value::Null).decide(&r, decision);
            (result, calls(&dir))
        };
        let exists = || json!({ "name": STATUS_BLOCKED });

        let (ok, sent) = run(
            "release",
            Decision::Release,
            "OPEN",
            &["bug", "status:triage"],
            Value::Null,
        );
        ok.unwrap();
        assert_eq!(
            sent,
            [
                r#"api -X POST repos/o/r/issues/7/labels --input - {"labels":["dispatch:ready"]}"#,
                "api -X DELETE repos/o/r/issues/7/labels/status:triage ",
            ]
        );
        let add =
            r#"api -X POST repos/o/r/issues/7/labels --input - {"labels":["status:blocked"]}"#;
        let (ok, sent) = run("park", Decision::Park, "OPEN", &["bug"], exists());
        ok.unwrap();
        assert_eq!(sent, [add]);
        let (ok, sent) = run("park-new", Decision::Park, "OPEN", &[], Value::Null);
        ok.unwrap();
        assert!(sent[0].starts_with("label create status:blocked --repo o/r "));
        assert_eq!(sent[1..], [add]);
        let (ok, sent) = run("close", Decision::Close, "OPEN", &[STATUS_TRIAGE], exists());
        ok.unwrap();
        assert_eq!(
            sent,
            [
                r#"api -X PATCH repos/o/r/issues/7 --input - {"state":"closed","state_reason":"not_planned"}"#
            ]
        );

        for (name, state, label, why) in [
            ("closed", "CLOSED", "bug", "it is closed"),
            ("running", "OPEN", RUNNING, "it has dispatch:running"),
        ] {
            for decision in [Decision::Release, Decision::Park, Decision::Close] {
                let (result, sent) = run(name, decision, state, &[label], exists());
                let err = format!("{:#}", result.unwrap_err());
                assert!(err.contains(why), "{err}");
                assert!(sent.is_empty(), "{sent:?}");
            }
        }
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn undecided_issues_are_read_to_the_last_page() {
        let root = std::env::temp_dir().join(format!("issuewright-pages-{}", std::process::id()));
        let issue = |number: u64, label: &str| {
            json!({
                "number": number, "title": "t", "state": "OPEN", "createdAt": "2026-12-01T10:00:00Z",
                "labels": { "nodes": [{ "name": label }] }, "subIssuesSummary": { "total": 0 },
            })
        };
        let page = |more: bool, nodes: Vec<Value>| {
            json!({ "data": { "repository": { "issues": {
                "pageInfo": { "hasNextPage": more, "endCursor": "c1" }, "nodes": nodes,
            } } } })
        };
        let first = page(true, vec![issue(1, "priority:P1"), issue(2, READY)]);
        let then = page(false, vec![issue(3, "bug")]);
        let found = stub_graphql(&root, &first, &then).undecided("o/r").unwrap();
        let found: Vec<_> = found.iter().map(|i| (i.r.number, i.priority)).collect();
        assert_eq!(found, [(1, 1), (3, 5)]);

        // Without its labels, a released issue would pass for undecided.
        let mut partial = issue(4, READY);
        partial["labels"] = Value::Null;
        let gh = stub_graphql(&root, &page(false, vec![partial]), &Value::Null);
        assert!(gh.undecided("o/r").is_err());
        std::fs::remove_dir_all(&root).ok();
    }

    /// Reads only: `ISSUEWRIGHT_LIVE_REPO=owner/name cargo test live_triage -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_triage() {
        let repo = std::env::var("ISSUEWRIGHT_LIVE_REPO").expect("ISSUEWRIGHT_LIVE_REPO");
        let gh = Gh::new(None).unwrap();
        let found = gh.undecided(&repo).unwrap();
        println!("{} undecided", found.len());
        for i in found.iter().take(3) {
            let d = gh.issue_detail(&i.r).unwrap();
            println!(
                "{} P{} {:?} by {} labels={:?} parent={:?} blockers={:?} comments={}/{}",
                i.r,
                i.priority,
                d.title,
                d.author,
                d.labels,
                d.parent.map(|p| p.r),
                d.blockers,
                d.comments.len(),
                d.comment_count
            );
        }
    }

    fn calls(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    #[test]
    fn merge_falls_back_to_a_direct_merge_when_clean() {
        let root = fresh_dir("merge");
        let pr = IssueRef {
            repo: "o/r".into(),
            number: 7,
        };
        let m = MergeMethod::Squash;

        let pending = root.join("pending");
        let how = stub_gh(&pending, false).merge_pr(&pr, m, "abc").unwrap();
        assert_eq!(how, Merged::Auto);
        assert_eq!(
            calls(&pending),
            ["pr merge 7 --repo o/r --auto --squash --match-head-commit abc"]
        );

        let clean = root.join("clean");
        let how = stub_gh(&clean, true).merge_pr(&pr, m, "abc").unwrap();
        assert_eq!(how, Merged::Now);
        assert_eq!(
            calls(&clean),
            [
                "pr merge 7 --repo o/r --auto --squash --match-head-commit abc",
                "pr merge 7 --repo o/r --squash --match-head-commit abc",
            ]
        );

        let moved = root.join("moved");
        let err = stub_gh(&moved, true).merge_pr(&pr, m, "moved").unwrap_err();
        assert!(
            format!("{err:#}").contains("Head branch was modified"),
            "{err:#}"
        );
        // The direct merge keeps --match-head-commit, so GitHub refuses it.
        assert_eq!(
            calls(&moved).last().unwrap(),
            "pr merge 7 --repo o/r --squash --match-head-commit moved"
        );

        std::fs::remove_dir_all(&root).ok();
    }

    /// `ISSUEWRIGHT_LIVE_REPO=owner/name cargo test live_epics -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_epics() {
        let repo = std::env::var("ISSUEWRIGHT_LIVE_REPO").expect("ISSUEWRIGHT_LIVE_REPO");
        let gh = Gh::new(None).unwrap();
        let refs = gh.open_epics(&[repo]).unwrap();
        for b in gh.issue_briefs(&refs).unwrap().values() {
            println!(
                "{} {}/{} parent={:?} labels={:?}",
                b.r, b.sub_issues_closed, b.sub_issues, b.parent, b.labels
            );
        }
    }

    /// Live check of the queries against GitHub: `ISSUEWRIGHT_LIVE_REPO=owner/name
    /// ISSUEWRIGHT_LIVE_LABEL=some-label cargo test live -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_snapshot() {
        let repo = std::env::var("ISSUEWRIGHT_LIVE_REPO").unwrap();
        let label = std::env::var("ISSUEWRIGHT_LIVE_LABEL").unwrap();
        let gh = Gh::new(std::env::var("ISSUEWRIGHT_LIVE_GH_USER").ok().as_deref()).unwrap();
        let snap = fetch_snapshot_with(&gh, &[repo], &[label.as_str()]).unwrap();
        for i in &snap.issues {
            println!(
                "{} epic={:?} subs={} native={:?} body={:?} merged_pr={:?}",
                i.r(),
                i.parent.as_ref().map(|p| p.to_string()),
                i.sub_issue_count,
                i.native_blockers
                    .iter()
                    .map(|b| b.to_string())
                    .collect::<Vec<_>>(),
                i.body_blockers
                    .iter()
                    .map(|b| b.r.to_string())
                    .collect::<Vec<_>>(),
                i.status.merged_pr.as_ref().map(|p| p.to_string()),
            );
        }
        println!(
            "epics={} others={} unresolved={:?}",
            snap.epics.len(),
            snap.others.len(),
            snap.unresolved
        );
    }

    fn status_json(
        repo: &str,
        n: u64,
        state: &str,
        reason: Option<&str>,
        labels: &[&str],
    ) -> Value {
        json!({
            "number": n, "title": format!("t{n}"), "state": state, "stateReason": reason,
            "createdAt": "2026-11-01T10:00:00Z", "closedAt": null,
            "repository": { "nameWithOwner": repo },
            "labels": { "nodes": labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>() },
            "closedByPullRequestsReferences": { "nodes": [] }
        })
    }

    #[test]
    fn merged_pr_counts_only_into_default_branch() {
        let mut v = status_json("acme/app", 1, "OPEN", None, &[]);
        v["closedByPullRequestsReferences"]["nodes"] = json!([
            { "number": 5, "merged": true, "baseRefName": "feature", "repository": {"nameWithOwner": "acme/app"},
              "baseRepository": {"defaultBranchRef": {"name": "main"}} },
            { "number": 6, "merged": false, "baseRefName": "main", "repository": {"nameWithOwner": "acme/app"},
              "baseRepository": {"defaultBranchRef": {"name": "main"}} }
        ]);
        assert_eq!(parse_status(&v).unwrap().merged_pr, None);
        v["closedByPullRequestsReferences"]["nodes"][1]["merged"] = json!(true);
        assert_eq!(
            parse_status(&v).unwrap().merged_pr,
            Some(IssueRef::new("acme/app", 6))
        );
    }

    #[test]
    fn every_merged_pr_brings_its_commit() {
        let mut v = status_json("acme/app", 1, "CLOSED", Some("COMPLETED"), &[]);
        let pr = |n: u64, commit: Value| {
            json!({ "number": n, "merged": true, "baseRefName": "main", "mergeCommit": commit,
                    "repository": {"nameWithOwner": "acme/app"},
                    "baseRepository": {"defaultBranchRef": {"name": "main"}} })
        };
        v["closedByPullRequestsReferences"]["nodes"] = json!([
            pr(
                5,
                json!({"oid": "aa", "committedDate": "2026-11-02T10:00:00Z"})
            ),
            pr(6, Value::Null)
        ]);
        let s = parse_status(&v).unwrap();
        assert_eq!(s.merged_pr, Some(IssueRef::new("acme/app", 5)));
        assert_eq!(s.merges.len(), 2);
        assert_eq!(s.merges[0].commit.as_ref().unwrap().oid, "aa");
        assert_eq!(s.merges[1].commit, None);
    }

    #[test]
    fn drafts_and_pre_releases_are_no_releases() {
        let r = |tag: &str, draft: bool, pre: bool| {
            json!({ "tagName": tag, "isDraft": draft, "isPrerelease": pre,
                    "tagCommit": {"oid": tag, "committedDate": "2026-11-02T10:00:00Z"} })
        };
        let v = json!({
            "releases": { "nodes": [r("v3-rc", false, true), r("v3", true, false), r("v2", false, false)] },
            "latestRelease": r("v2", false, false),
        });
        let tags = |v| -> Vec<String> { parse_releases(v).into_iter().map(|r| r.tag).collect() };
        assert_eq!(tags(&v), ["v2"]);
        let v = json!({ "releases": { "nodes": [] }, "latestRelease": r("v1", false, false) });
        assert_eq!(tags(&v), ["v1"]);
        let v = json!({ "releases": { "nodes": [] }, "latestRelease": null });
        assert!(tags(&v).is_empty());
    }

    #[test]
    fn labeled_pr_closes_only_open_issues_of_its_repo() {
        let issue = |n: u64, repo: &str, state: &str| json!({"number": n, "state": state, "repository": {"nameWithOwner": repo}});
        let pr = |head_repo: &str, base: &str| {
            json!({"number": 7, "title": "t", "createdAt": "2026-11-17T10:00:00Z", "isDraft": false,
            "headRefName": "feat/7", "headRefOid": "sha7", "baseRefName": base,
            "labels": {"nodes": [{"name": "dispatch:review"}]},
            "headRepository": {"nameWithOwner": head_repo},
            "baseRepository": {"defaultBranchRef": {"name": "main"}},
            "closingIssuesReferences": {"nodes": [
                issue(1, "acme/mono", "OPEN"),
                issue(2, "acme/mono", "CLOSED"),
                issue(3, "acme/other", "OPEN"),
            ]}})
        };
        let p = parse_labeled_pr(&pr("acme/mono", "main"), "acme/mono").unwrap();
        assert_eq!(p.closes, [IssueRef::new("acme/mono", 1)]);
        assert_eq!(p.pr.r, IssueRef::new("acme/mono", 7));
        assert_eq!(p.pr.head_sha, "sha7");
        assert!(p.status.has_label(REVIEW));
        assert!(p.own_into_default);
        assert!(
            !parse_labeled_pr(&pr("fork/mono", "main"), "acme/mono")
                .unwrap()
                .own_into_default
        );
        assert!(
            !parse_labeled_pr(&pr("acme/mono", "release"), "acme/mono")
                .unwrap()
                .own_into_default
        );
    }

    #[test]
    fn open_pr_only_from_own_repo_into_default_branch() {
        let pr = |n: u64, repo: &str, state: &str, base: &str| {
            json!({"number": n, "state": state, "isDraft": false, "headRefName": format!("feat/{n}"),
                   "headRefOid": format!("sha{n}"), "baseRefName": base,
                   "repository": {"nameWithOwner": repo},
                   "baseRepository": {"defaultBranchRef": {"name": "main"}}})
        };
        let v = json!({"closedByPullRequestsReferences": {"nodes": [
            pr(1, "acme/mono", "MERGED", "main"),
            pr(2, "acme/other", "OPEN", "main"),
            pr(3, "acme/mono", "OPEN", "release"),
            pr(4, "acme/mono", "OPEN", "main"),
        ]}});
        let got = parse_open_pr(&v, "acme/mono").unwrap();
        assert_eq!(got.r, IssueRef::new("acme/mono", 4));
        assert_eq!(got.head_sha, "sha4");
        assert_eq!(got.head_ref, "feat/4");
        assert!(parse_open_pr(&json!({}), "acme/mono").is_none());
    }

    #[test]
    fn gates_from_protection_and_rulesets() {
        let none = gates_of("main".into(), None, Some(&json!([{"type": "deletion"}])));
        assert!(!none.gated());
        let classic = gates_of(
            "main".into(),
            Some(&json!({"required_status_checks": {"contexts": ["ci"]}})),
            None,
        );
        assert!(classic.required_checks && classic.gated());
        let ruleset = gates_of(
            "main".into(),
            None,
            Some(&json!([
                {"type": "pull_request", "parameters": {"required_approving_review_count": 1}},
                {"type": "required_status_checks", "parameters": {"required_status_checks": []}}
            ])),
        );
        assert_eq!(ruleset.required_reviews, 1);
        assert!(!ruleset.required_checks);
        assert!(
            ruleset.allows(MergeMethod::Squash),
            "no ruleset restricts methods"
        );
    }

    #[test]
    fn merge_methods_from_settings_and_rulesets() {
        let mut g = gates_of(
            "master".into(),
            None,
            Some(&json!([
                {"type": "pull_request", "parameters": {"allowed_merge_methods": ["merge", "squash"]}},
                {"type": "pull_request", "parameters": {"allowed_merge_methods": ["merge"]}}
            ])),
        );
        assert!(g.allows(MergeMethod::Merge));
        assert!(
            !g.allows(MergeMethod::Squash),
            "the second ruleset narrows it"
        );
        g.repo_methods = Some(vec!["squash".into(), "rebase".into()]);
        assert!(
            !g.allows(MergeMethod::Merge),
            "the settings turn merge commits off"
        );
        assert!(g.allowed_methods().is_empty());
    }

    #[test]
    fn only_the_latest_verdict_on_the_reviewed_commit_counts() {
        let r = |login: &str, state: &str, sha: &str| json!({"login": login, "state": state, "commit_id": sha});
        let bot = "rev[bot]";
        assert!(latest_verdict_approves(
            &[r(bot, "APPROVED", "a")],
            bot,
            "a"
        ));
        // Another commit, another reviewer, or a later change request.
        assert!(!latest_verdict_approves(
            &[r(bot, "APPROVED", "a")],
            bot,
            "b"
        ));
        assert!(!latest_verdict_approves(
            &[r("someone", "APPROVED", "a")],
            bot,
            "a"
        ));
        assert!(!latest_verdict_approves(
            &[r(bot, "APPROVED", "a"), r(bot, "CHANGES_REQUESTED", "a")],
            bot,
            "a"
        ));
        // A comment after the approval doesn't undo it.
        assert!(latest_verdict_approves(
            &[r(bot, "APPROVED", "a"), r(bot, "COMMENTED", "a")],
            bot,
            "a"
        ));
        assert!(!latest_verdict_approves(&[], bot, "a"));
    }

    #[test]
    fn a_marker_approves_only_its_commit_from_its_account() {
        let r = |login: &str, state: &str, sha: &str, body: &str| json!({"login": login, "state": state, "commit_id": sha, "body": body});
        let ok = review_marker(Verdict::Approved, "a");
        let no = review_marker(Verdict::ChangesRequested, "a");
        let approved = r("me", "COMMENTED", "a", &format!("{ok}\r\nLooks good"));
        let yes = |rs: &[Value], sha: &str| latest_marker_approves(rs, "me", sha);

        assert!(yes(std::slice::from_ref(&approved), "a"));
        // No review, no marker, or not on the first line.
        assert!(!yes(&[], "a"));
        assert!(!yes(&[r("me", "COMMENTED", "a", "Looks good")], "a"));
        let quoted = format!("The marker is\n{ok}");
        assert!(!yes(&[r("me", "COMMENTED", "a", &quoted)], "a"));
        // Another head commit, a marker naming another commit than the one
        // it was posted on, or another account.
        assert!(!yes(std::slice::from_ref(&approved), "b"));
        assert!(!yes(&[r("me", "COMMENTED", "b", &ok)], "b"));
        assert!(!yes(&[r("me", "COMMENTED", "b", &ok)], "a"));
        assert!(!yes(&[r("someone", "COMMENTED", "a", &ok)], "a"));
        // A later rejection wins, by marker or by a real change request.
        let rejected = r("me", "COMMENTED", "a", &no);
        assert!(!yes(&[approved.clone(), rejected.clone()], "a"));
        assert!(yes(&[rejected, approved.clone()], "a"));
        let real = r("me", "CHANGES_REQUESTED", "a", "No");
        assert!(!yes(&[approved.clone(), real], "a"));
        // A later plain comment, or someone else's rejection, doesn't.
        let plain = r("me", "COMMENTED", "a", "A nit");
        let theirs = r("someone", "COMMENTED", "a", &no);
        assert!(yes(&[approved, plain, theirs], "a"));
    }

    #[test]
    fn states() {
        let s = |st, r| {
            parse_status(&status_json("a/b", 1, st, r, &[]))
                .unwrap()
                .state
        };
        assert_eq!(s("OPEN", None), IssueState::Open);
        assert_eq!(s("CLOSED", Some("COMPLETED")), IssueState::ClosedCompleted);
        assert_eq!(s("CLOSED", Some("NOT_PLANNED")), IssueState::ClosedOther);
    }

    #[test]
    fn absorbs_parent_blockers_and_body() {
        let mut v = status_json("acme/web", 7, "OPEN", None, &[READY]);
        v["body"] = json!("### Dependencies / Blockers\n\n- acme/mono#3\n");
        v["subIssuesSummary"] = json!({"total": 3, "completed": 1});
        let parent = status_json("acme/mono", 1, "OPEN", None, &[]);
        v["parent"] = parent;
        v["blockedBy"] =
            json!({"nodes": [{"number": 2, "repository": {"nameWithOwner": "acme/mono"}}]});
        let mut snap = Snapshot::default();
        absorb_issue_node(&mut snap, &v).unwrap();
        let i = &snap.issues[0];
        assert_eq!(i.parent, Some(IssueRef::new("acme/mono", 1)));
        assert_eq!(i.native_blockers, [IssueRef::new("acme/mono", 2)]);
        assert_eq!(i.body_blockers, [IssueRef::new("acme/mono", 3).into()]);
        assert_eq!((i.sub_issue_count, i.sub_issues_completed), (3, 1));
        let b = parse_brief(
            i.r(),
            &json!({"title": "t", "state": "OPEN", "labels": {"nodes": [{"name": RUNNING}]},
                    "subIssuesSummary": {"total": 3, "completed": 1}}),
        )
        .unwrap();
        assert!(b.has_label(RUNNING));
        assert_eq!(b.open_sub_issues(), 2);
        // Sub-issues and blocker statuses are fetched in separate queries.
        assert!(
            snap.epics[&IssueRef::new("acme/mono", 1).key()]
                .sub_issues
                .is_empty()
        );
        assert!(snap.others.is_empty());
    }

    #[test]
    fn a_brief_names_native_and_body_blockers_once() {
        let r = IssueRef::new("acme/mono", 7);
        let b = parse_brief(
            &r,
            &json!({"title": "Epic", "state": "OPEN", "labels": {"nodes": []},
                    "subIssuesSummary": {"total": 2, "completed": 2},
                    "body": "### Dependencies / Blockers\n\n- #3\n- #2\n- #7\n",
                    "blockedBy": {"nodes": [{"number": 2, "repository": {"nameWithOwner": "acme/mono"}}]}}),
        )
        .unwrap();
        assert_eq!(
            b.blockers,
            [
                IssueRef::new("acme/mono", 2).into(),
                IssueRef::new("acme/mono", 3).into()
            ]
        );
        assert!(b.body.starts_with("### Dependencies"));
    }

    /// Live check of the poll's cost: `ISSUEWRIGHT_LIVE_REPOS=o/a,o/b cargo
    /// test live_poll_cache -- --ignored --nocapture`. Prints how many
    /// queries each of four polls in a row sent.
    #[test]
    #[ignore]
    fn live_poll_cache() {
        let repos: Vec<String> = std::env::var("ISSUEWRIGHT_LIVE_REPOS")
            .unwrap()
            .split(',')
            .map(String::from)
            .collect();
        let mut gh = Gh::new(std::env::var("ISSUEWRIGHT_LIVE_GH_USER").ok().as_deref()).unwrap();
        let dir = fresh_dir("live-poll-cache");
        std::fs::create_dir_all(&dir).unwrap();
        let wrapper = dir.join("gh");
        let log = dir.join("calls");
        let real = gh.bin.join(" ");
        std::fs::write(
            &wrapper,
            format!("echo x >> '{}'\nexec {real} \"$@\"\n", log.display()),
        )
        .unwrap();
        gh.bin = vec!["sh".into(), wrapper.display().to_string()];
        let mut cache = SnapshotCache::default();
        for poll in 1..=4 {
            let snap = cache.fetch(&gh, &repos).unwrap();
            let calls = std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .count();
            let _ = std::fs::remove_file(&log);
            println!("poll {poll}: {} issues, {calls} queries", snap.issues.len());
            std::thread::sleep(std::time::Duration::from_secs(20));
        }
    }

    /// Reads `o/*` and `p/*` with a client of their own each.
    struct TwoOwners {
        o: Gh,
        p: Gh,
    }

    impl Reader for TwoOwners {
        fn gh_for(&self, owner: &str) -> Gh {
            match owner {
                "o" => self.o.clone(),
                "p" => self.p.clone(),
                other => panic!("no client for {other}"),
            }
        }
    }

    #[test]
    fn each_owner_is_read_with_its_own_client() {
        let dir = fresh_dir("two-owners");
        let gh = stub(
            &dir,
            &format!(
                "#!/bin/sh\ncat > /dev/null\necho \"$GH_TOKEN\" >> '{}/calls'\necho '{{\"data\":{{}}}}'\n",
                dir.display()
            ),
        );
        let reader = TwoOwners {
            o: gh.with_other_token("token-o".into()),
            p: gh.with_other_token("token-p".into()),
        };
        let wanted = [
            IssueRef::new("o/a", 1),
            IssueRef::new("p/b", 2),
            IssueRef::new("O/c", 3),
        ];
        let mut snap = Snapshot::default();
        fetch_statuses(&reader, &wanted, &mut snap).unwrap();
        // One query per owner, whatever the case of its name.
        let mut calls = take_calls(&dir);
        calls.sort();
        assert_eq!(calls, ["token-o", "token-p"]);
        assert_eq!(snap.unresolved.len(), 3);
    }

    /// A stub `gh` for `SnapshotCache`: answers the stamps query from the
    /// file `stamps`, each repository's issues with one ready issue, and logs
    /// every query it is asked.
    fn stub_polls(dir: &std::path::Path) -> Gh {
        let script = format!(
            r#"#!/bin/sh
input=$(cat)
name=$(printf '%s' "$input" | grep -o '"name":"[a-z]*"' | cut -d'"' -f4)
case "$input" in
  *UPDATED_AT*) echo stamps >> '{dir}/calls'; cat '{dir}/stamps';;
  *"pullRequests(first: 50"*) echo "prs $name" >> '{dir}/calls'; echo '{{"data":{{"repository":{{"pullRequests":{{"nodes":[]}}}}}}}}';;
  *"issues(first: 25"*) echo "issues $name" >> '{dir}/calls'; cat "{dir}/issues-$name";;
  *) echo other >> '{dir}/calls'; echo '{{"data":{{}}}}';;
esac
"#,
            dir = dir.display()
        );
        let gh = stub(dir, &script);
        for name in ["a", "b"] {
            let mut node = status_json(&format!("o/{name}"), 1, "OPEN", None, &[READY]);
            node["body"] = json!("");
            node["subIssuesSummary"] = json!({ "total": 0, "completed": 0 });
            node["parent"] = Value::Null;
            node["blockedBy"] = json!({ "nodes": [] });
            let answer = json!({ "data": { "repository": { "issues": {
                "pageInfo": { "hasNextPage": false, "endCursor": null },
                "nodes": [node],
            } } } });
            std::fs::write(dir.join(format!("issues-{name}")), answer.to_string()).unwrap();
        }
        gh
    }

    fn stamps_json(a: &str, b: &str) -> String {
        let repo = |at: &str| {
            let newest = json!({ "totalCount": 3, "nodes": [{ "updatedAt": at }] });
            json!({ "issues": newest, "pullRequests": newest })
        };
        json!({ "data": { "r0": repo(a), "r1": repo(b) } }).to_string()
    }

    /// The queries since the last call, and forgets them.
    fn take_calls(dir: &std::path::Path) -> Vec<String> {
        let calls = std::fs::read_to_string(dir.join("calls")).unwrap_or_default();
        let _ = std::fs::remove_file(dir.join("calls"));
        calls.lines().map(String::from).collect()
    }

    #[test]
    fn a_poll_reads_again_only_the_repositories_that_changed() {
        let dir = fresh_dir("poll-cache");
        let gh = stub_polls(&dir);
        let repos = vec!["o/a".to_string(), "o/b".to_string()];
        let old = "2026-01-01T00:00:00Z";
        std::fs::write(dir.join("stamps"), stamps_json(old, old)).unwrap();
        let mut cache = SnapshotCache::default();

        // The first poll reads everything.
        let snap = cache.fetch(&gh, &repos).unwrap();
        assert_eq!(snap.issues.len(), 2);
        assert_eq!(
            take_calls(&dir),
            ["stamps", "issues a", "prs a", "issues b", "prs b"]
        );

        // Nothing changed: one query, and the same snapshot.
        let again = cache.fetch(&gh, &repos).unwrap();
        assert_eq!(take_calls(&dir), ["stamps"]);
        assert_eq!(again.issues.len(), 2);

        // b changed: only b is read again, a comes from the cache.
        std::fs::write(dir.join("stamps"), stamps_json(old, "2026-01-02T00:00:00Z")).unwrap();
        let snap = cache.fetch(&gh, &repos).unwrap();
        assert_eq!(take_calls(&dir), ["stamps", "issues b", "prs b"]);
        let mut found: Vec<String> = snap.issues.iter().map(|i| i.r().to_string()).collect();
        found.sort();
        assert_eq!(found, ["o/a#1", "o/b#1"]);

        // A repository no longer watched leaves the snapshot.
        let snap = cache.fetch(&gh, &repos[..1]).unwrap();
        assert_eq!(snap.issues.len(), 1);
    }

    #[test]
    fn a_change_of_the_last_minute_is_read_again_next_poll() {
        let dir = fresh_dir("poll-unsettled");
        let gh = stub_polls(&dir);
        let repos = vec!["o/a".to_string(), "o/b".to_string()];
        let old = "2026-01-01T00:00:00Z";
        let now = Timestamp::now().to_string();
        std::fs::write(dir.join("stamps"), stamps_json(old, &now)).unwrap();
        let mut cache = SnapshotCache::default();
        cache.fetch(&gh, &repos).unwrap();
        take_calls(&dir);
        cache.fetch(&gh, &repos).unwrap();
        assert_eq!(take_calls(&dir), ["stamps", "issues b", "prs b"]);
    }

    #[test]
    fn a_stamp_counts_and_dates_the_newest_issue_and_pr() {
        let now: Timestamp = "2026-06-01T12:00:00Z".parse().unwrap();
        let repo = json!({
            "issues": { "totalCount": 4, "nodes": [{ "updatedAt": "2026-06-01T11:00:00Z" }] },
            "pullRequests": { "totalCount": 0, "nodes": [] },
        });
        assert_eq!(
            stamp(&repo, now).as_deref(),
            Some("4 2026-06-01T11:00:00Z / 0 -")
        );
        let recent = json!({
            "issues": { "totalCount": 4, "nodes": [{ "updatedAt": "2026-06-01T11:59:30Z" }] },
            "pullRequests": { "totalCount": 0, "nodes": [] },
        });
        assert_eq!(stamp(&recent, now), None);
        assert_eq!(stamp(&Value::Null, now), None);
    }
}
