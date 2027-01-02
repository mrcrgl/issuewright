# issuewright

issuewright watches GitHub repositories for issues labeled `dispatch:ready`. For each one it starts a fresh Claude Code session in a warm worktree, in the order the issues' dependencies and epics allow.

[docs/flow.md](docs/flow.md) shows the whole process and its decisions as diagrams.

[skills/issuewright](skills/issuewright/SKILL.md) is a Claude Code skill for the agents that write and release the issues: what to hand to issuewright and what to keep, and how to write, link and label an issue so a session can finish it alone. Install it with `ln -s "$PWD/skills/issuewright" ~/.claude/skills/issuewright`.

One session per issue keeps the context small. Every request in a long-lived session resends everything that session has seen, so work on many issues in one session gets expensive. With issuewright, the issue tracker is the only state shared between sessions.

## What this is, and isn't

issuewright is the tool I run my own repositories with, shared as is. It fits one setup: Linux, tmux, GitHub, the `gh` CLI and Claude Code. Its labels, prompts and merge rules follow how I work.

- It isn't a product, and there is no support. Issues and pull requests are welcome, but I may not get to them, and I may decline changes that make it more general than I need.
- It depends on Claude Code's hooks, settings and transcript layout. A Claude Code release can break it before issuewright catches up.
- Sessions run in Claude Code's sandbox with the permissions in [Guardrails](#guardrails). The sandbox limits what a session can write and reach; it doesn't make a session's work trustworthy. A session can still push wrong code to its branch, and with `auto_merge` an approved PR merges without a human. `auto_merge` is off unless you turn it on per repository; read [Review and merge](#review-and-merge) first.
- You're responsible for using Claude Code within the terms of your plan.

## Requirements

- Linux, with `git`, `gh` (logged in), `tmux` and `claude` (logged in to claude.ai, for Remote Control) on `PATH`
- `bubblewrap` and `socat` for Claude Code's sandbox: `sudo apt-get install bubblewrap socat`
- To install: `cargo install issuewright` (Rust 1.89 or newer), or a static binary for x86_64 or aarch64 from the [releases](https://github.com/mrcrgl/issuewright/releases)

Tested with Claude Code 2.1.325, gh 2.x and tmux 3.5a.

## Quick start

```sh
mkdir -p ~/.config/issuewright
cp config.example.toml ~/.config/issuewright/config.toml   # list your repositories
issuewright run --dry-run                                  # the queue, with reasons; changes nothing
issuewright run                                            # interactive mode, in tmux session "agents"
issuewright status                                         # slots, sessions, queue, last poll
issuewright status --tree                                  # the queue as trees of blockers
issuewright watch                                          # live screen: the work and its slots, what needs you, issues to triage
```

`issuewright run` creates the `dispatch:*` labels in every configured repository. To release an issue, label it `dispatch:ready`.

## Labels

| Label | Set by | Meaning |
|---|---|---|
| `dispatch:ready` | you | Released for a session |
| `dispatch:running` | issuewright, when it claims the issue or starts an epic check | A session is working on it |
| `dispatch:needs-input` | the session, or issuewright when a session ends without an end label | Waiting for you; the latest comment says why |
| `dispatch:ci` | the session | PR pushed; the session exited and issuewright waits for the PR's checks |
| `dispatch:review` | issuewright, once CI is green | PR open with green checks and no conflict with the default branch, ready for review |
| `dispatch:changes-requested` | the reviewer session (`auto_merge`) | The reviewer requested changes the PR's author can make; issuewright resumes the session that wrote the PR |
| `dispatch:approved` | the reviewer session (`auto_merge`) | The reviewer approved the PR |
| `dispatch:merging` | issuewright (`auto_merge`) | issuewright enabled auto-merge on the approved PR, which waits for its checks; if the PR conflicts, issuewright resumes its session to rebase |

Two labels of yours tell issuewright what an issue is: `type:epic` marks an epic, `type:design` the sub-issue that designs it (see [Designing an epic](#designing-an-epic)).

When issuewright claims an issue, it swaps `dispatch:ready` for `dispatch:running` and comments with the slot, branch and session name. To release an issue again after `dispatch:needs-input`, answer in the issue and set `dispatch:ready`. The next session reads the comments; if the branch was already pushed, it continues from that branch.

issuewright also labels every open issue with sub-issues `epic` in the configured repositories, so you can find epics by label. It finds new ones within ten minutes, or at the next poll once a sub-issue carries a `dispatch:*` label. The label is only a marker. `type:epic` is yours: it keeps an issue from being implemented even before its sub-issues are linked.

## Scheduling

Every `poll_interval_secs`, issuewright reads all open issues with a `dispatch:*` label in the configured repositories and orders them in five steps:

Reading a repository costs about two of the 5,000 GraphQL points an hour that GitHub allows a user, shared with every session and tool on the same account. So each poll first asks all repositories in one query (one point) when their newest issue and pull request last changed, and reads again only those that changed since the last poll, or within the last minute. Every 10 minutes it reads all of them, which catches what moves nothing in a watched repository, such as a blocker closing elsewhere. Between full reads, a poll costs one point, plus about two for each repository that changed.

1. **Candidates.** Open `dispatch:ready` issues. Issues labeled `status:blocked` are skipped, and so are epics (issues with sub-issues, or labeled `type:epic`); only an epic's sub-issues are scheduled. Sub-issues count only when linked as GitHub sub-issues, not when the epic merely lists them. For a released `type:epic` issue without sub-issues, issuewright comments once with how to fix it.
2. **Dependencies.** An issue is runnable only when every blocker is done. Blockers come from GitHub's native "blocked by" relations (cross-repository included) and from issue references under a `Dependencies / Blockers` heading in the issue body. References elsewhere in the body don't count, but every reference in that section does, including ones mentioned only as background. The exception is a section that opens with "None" (or "n/a", "No blockers", "Keine"): it declares no blockers, and the references after it are context. A blocker is done when it is closed as completed, or (with `blocker_done = "merged_or_closed"`, the default) when a PR that *closes* it has merged into its default branch. A PR that only mentions it (`Part of #…`) doesn't count. A blocker that can't be resolved, such as an unreadable repository or a missing issue, keeps the dependent waiting, and issuewright comments on the dependent once. A reference marked `(released)` or `(deployed)` waits for more than the merge, see [Waiting for a release or a deployment](#waiting-for-a-release-or-a-deployment).
   The epic's design is a blocker too: see [Designing an epic](#designing-an-epic).
3. **Started epics first.** An epic counts as started once one of its sub-issues is closed, has a merged PR, carries `dispatch:running`/`review`/`needs-input`, or `status:in-progress`/`status:review`. Runnable sub-issues of started epics go before everything else. Started epics are ordered by the epic's priority, then by start time: the earliest close among its sub-issues or issuewright's first claim; GitHub doesn't say when a person started one, so the epic's creation time stands in. With `max_started_epics = N`, no sub-issue of an unstarted epic starts while N started epics still have open sub-issues.
4. **Order inside a group.** The epic's sub-issue order, then priority (`priority:P0`…`P4`, or the legacy `P0`…`P4`), then age. One thing goes before the sub-issue order and age, though not before priority: how many ready issues wait on an issue, directly or through others. The issue that frees the most work comes first, so a blocker with a long chain behind it starts before an unrelated issue of the same priority. The queue shows the count as `unlocks N`.
5. **Capacity.** Slots are filled from the top, within `max_sessions` overall and each repository's `slots`. A repository with no free slot doesn't hold back issues of other repositories. With `max_in_ci = N` on a repository, it claims no new issue while N of its issues wait for CI (`dispatch:ci`). A session finishes faster than CI does, so without a limit open PRs pile up behind the runners, conflict with each other as they merge, and run CI again after each rebase. CI fixes, rebases and reviews still start, since they move PRs out of that queue. Two more things hold issues back here: an issue whose session failed to start waits before its next attempt (see [When issuewright itself fails](#when-issuewright-itself-fails)), and no new session of any kind starts while resources are short. A ready `priority:P0` issue goes first: each poll claims it before CI fixes, rebases and reviews take the free slots, and neither `max_in_ci` nor a hold for load keeps it back. Its blockers, `max_sessions`, the repository's slots and a hold for disk space still do; a running session is never stopped for it.

Sub-issues of one epic with no declared dependency between them may run in parallel. Declare a dependency when one builds on the other's result, not merely because both touch the same files. A sub-issue never waits on its own parent, even if its dependencies section names it: the parent closes only after its sub-issues.

`issuewright run --dry-run` and `issuewright status` print every issue with the reason it is waiting, for example `waiting on app#12 (open, no merged PR)`, `epic app#40 not started, max_started_epics (1) reached`, `no free slot in app` or `6 PRs wait for CI, max_in_ci (6) reached`.

### Waiting for a release or a deployment

Some work needs more than a merged blocker: dropping a database column has to wait until no running version reads it. A marker right after the reference in the `Dependencies / Blockers` section says so, in any capitalization:

```markdown
## Dependencies / Blockers

- #123 (released)
- example/backend#456 (deployed)
```

Label the issue `dispatch:ready` right away; it starts by itself once that is true. The marker works after a full URL too, and applies even if the same issue is also a native "blocked by" link. Any other text in parentheses means nothing to issuewright.

The blocker first has to be done as usual. Then issuewright takes the merge commits of the PRs that closed it on the default branch, and checks that they are contained in (an ancestor of, or equal to):

- **`(released)`**: the tag of a published GitHub Release of the blocker's repository, neither a draft nor a pre-release. issuewright looks at the 100 newest releases and the latest one.
- **`(deployed)`**: every commit the `deployed_command` of the blocker's repository prints. After a rollback, the blocker holds back issues that haven't started yet again; running sessions are left alone.

`deployed_command` is a shell command on the `[[repo]]` that prints the full SHA of each commit that runs now, one per line. Blank lines and duplicates don't matter. For services that export their commit as a Prometheus metric with a `git_sha` label:

```toml
[[repo]]
name = "example/backend"
deployed_command = '''
curl -fsS -G http://prometheus.example.com/api/v1/query --data-urlencode 'query=count by (git_sha) (build_info)' | jq -er '.data.result[].metric.git_sha'
'''
```

A process that isn't scraped is missing from that output, so a careful command also checks that every expected process is there, and fails if not. In a pipe, only the last command's exit code counts.

issuewright runs the command itself, with its own environment and outside any sandbox, at most once per poll, and only while a `dispatch:ready` issue (or an epic due for its check) waits on a merged `(deployed)` blocker of that repository. It gets 30 seconds; the commands of several repositories run side by side.

If in doubt, a blocker counts as not deployed: no command, a failure, a timeout, no output, a line that isn't a full SHA, or a commit GitHub doesn't know. The same goes for a blocker closed without a merged PR, or by a PR in another repository: there is no commit to look for. `issuewright status` gives the reason and lists it as stuck, and **Needs you** shows it. Plain waiting for a release or a deployment isn't listed there; `watch` shows it at the end of **Work**, as `to release` or `to deploy`.

What the markers don't prove: that the feature works, or that migrations, configuration changes and manual steps were applied. They only say which code was released or runs.

### Watching issuewright

`issuewright watch` is a screen to keep open beside the daemon. It reads what the daemon writes (`status.json`, the slot locks, the log) and the slots' transcripts, and asks tmux which windows are alive. It calls GitHub in the background: every few minutes to load the issues nobody has decided on, and when you open an issue with `Enter`. It changes something there only when you act on an issue (see [Acting in `watch`](#acting-in-watch)) or decide in Triage (see [Triage in `watch`](#triage-in-watch)). It shows:

- the tabs (`Live`, `Stats`, and `Triage` with the number of undecided issues), the last poll, slots in use and sessions asking you;
- the ready work by what it waits on: **qualified** (nothing in its way, it starts as slots free up), **behind work in flight** (it waits only on blockers that move on their own), and their sum, the work that gets done **without you**. Then what's **held** by stuck chains, the issues that **need you** (`dispatch:needs-input`), the ones **parked** with `status:blocked`, and those **in flight** (running, in CI, in review, merging);
- today's numbers from the log: sessions started, PRs handed to CI, CI failures, approvals, closed issues, and handbacks to you. Next to them is a sparkline of busy slots over the last day, one character per half hour;
- **1 Work:** every issue that holds a slot, is in flight or waits for a slot, one line each: an icon for where it stands (below), the slot its session holds, the issue, for how long, and its title. The bottom border names the icons in use and counts them, and the title shows how many slots are taken. A red `!` marks a slot set aside because preparing it failed, with its last error. The free slots share one line, above the issues waiting for one. Ready issues behind a blocker aren't listed; the line with the ready work counts them. It fits half a screen: a title that is too long ends in `…`;
- **2 Needs you:** everything that won't move until you act, with what to do, the items that free the most ready issues first, then the oldest. `reply`: a session asks you in its window, with when issuewright will move its question to GitHub. `answer`: an issue at `dispatch:needs-input`, with how long since it went to you. `review`: a green PR in a repository without `auto_merge`. `unblock`: the end of a stuck chain of blockers (see below). `close`: an epic whose sub-issues are all closed, when issuewright doesn't check it (`check_epics = false`, or its repository isn't configured). `frees N` counts the ready issues waiting on it;
- **3 Epics:** the open issues with sub-issues, each with its progress (`3/12 sub-issues done`) and how many sub-issues are in flight or ready. An epic is red only when it, or something in it, is listed under **Needs you**; the line names what. Epics aren't listed under **Work**, except while a session checks one;
- **Events:** the last lines of issuewright's log, in local time;
- **4 Stats**, a tab of its own: the two tables of [`issuewright stats`](#throughput-and-efficiency) for every day, what got done and how long it took, what it cost and what was left, with bars of sessions started, approvals and CI failures per day;
- **5 Triage**, a tab of its own: the open issues nobody has decided on, to [release, park or close them](#triage-in-watch).

The icons of **Work**, in the list's order:

| Icon | The issue |
|---|---|
| `?` | Its session asks you and waits for your answer. |
| `✗` | Its session ended: the window is gone. |
| `»` | Merging: handed to GitHub's auto-merge. |
| `✓` | Approved. |
| `↺` | The review requested changes. |
| `◆` | Waits for your review, in a repository without `auto_merge`. |
| `◇` | In review; with a slot, a reviewer session is on it. |
| `◐` | In CI. |
| `◎` | An epic being checked. |
| `●` | A session implements it. |
| `·` | Its session is done, and its window about to close. |
| `○` | Ready, waiting for pickup: it starts at the next free slot. |
| `◔` | Merged, but ready issues wait until it is [released or deployed](#waiting-for-a-release-or-a-deployment). |

Within a phase, the oldest comes first. The time is how long ago the session started or asked you; without a running session, how long ago issuewright's log last said something about the issue, so what sits still stands out.

`issuewright status --tree` prints the chains of blockers as trees. Each tree starts at the issue a chain ends at and lists the issues waiting on it, directly or through others. `+#12` names an issue's other open blockers, and "also held by" names other ends it waits on. The trees whose end won't move until you act come first; these ends are the `unblock` items of **Needs you**:

| End | Meaning |
|---|---|
| open without a `dispatch:*` label | Nothing will start it: label it `dispatch:ready`, or drop the dependency. |
| closed as not planned | It never counts as done. Remove the dependency. |
| can't be looked up | Wrong reference, or a repository the token can't read. |
| can't tell whether it is released or deployed | The reason follows, such as a failing `deployed_command` or a blocker closed without a merged PR. Fix it, or remove the marker. |
| `dispatch:needs-input` | Waits for your answer. |
| `status:blocked`, or ready but skipped | Parked, or excluded by the scheduler (another `dispatch:*` label). |
| epic | None of its open sub-issues is released or in flight: release or answer them. While one is, the epic moves on its own. |
| deadlock | Ready issues that wait on each other, directly or through others. Remove one of the dependencies. |

Below them are the trees whose end moves on its own: a session or GitHub works on it, it's ready and starts at the next free slot, or it's merged and waits for a release or the deployment. Then come the ready issues that nothing holds back. Plain `issuewright status` lists the stuck ends only.

Keys:

| Key | What it does |
|---|---|
| `Tab`, `Shift+Tab`, `1`–`3` | Pick a pane. |
| `4`, `5` | The Stats and the Triage tab; `Esc`, `Tab` or `1`–`3` go back. |
| `↑`/`↓`, `j`/`k`, `PgUp`/`PgDn`, `g`/`G` | Move the selection over the pane's issues. |
| `Enter` | Open the selected issue: its state, why it waits, its text, and what you can do about it (below). In Triage, open the issue to decide on it. |
| `o` | Open the issue or PR on GitHub. |
| `r` | Reload now (it reloads every 2 seconds anyway). In Triage, load the list from GitHub again. |
| `q` | Quit. |

#### Acting in `watch`

`Enter` on any issue opens an overlay with:

- a header: open or closed, its `dispatch:*`, `status:*` and `type:*` labels, its open PR (draft, CI green, red or running, review required or approved, conflicts), the progress of its sub-issues, and who opened it when;
- **Why it waits:** what **Work** and **Needs you** know about it: its phase and slot, what it asks of you, the chain of blockers it is the end of and what that holds back, and the ends it waits on itself. For an epic, everything in it that waits on you;
- the latest comment: at `dispatch:needs-input`, the question or what it needs;
- its description, the earlier comments, oldest first (the latest 30 are loaded; `o` shows the rest on GitHub), and for an epic its sub-issues.

Below are buttons for what moves it on, as far as they apply:

| Button | What it does |
|---|---|
| `A`, `B`, `C` | Answer the question with this option (in [the usual form](#questions)): comment it, and swap `dispatch:needs-input` for `dispatch:ready`. If someone commented or released the issue since the overlay opened, nothing is sent. |
| write a comment | On any open issue or PR: open a box to comment, or to answer in your own words (below). At `dispatch:needs-input` it comes first, after the options. |
| release | Label an open issue without a `dispatch:*` label `dispatch:ready`, in a repository issuewright watches. At `dispatch:needs-input` without a question in the form, swap it for `dispatch:ready`, once you answered on GitHub. |
| review again | At `dispatch:needs-input` with an open PR, such as after a failed merge: swap it for `dispatch:review`. |
| unpark | Remove `status:blocked`. |
| merge | At `dispatch:review` in a repository without `auto_merge`: merge its PR with the repository's `merge_method`, at exactly the head commit shown. Through GitHub's auto-merge while required checks are pending. |
| close the epic | Close an epic whose sub-issues are all closed, as completed. |
| close as not planned | Close an issue without a `dispatch:*` label. |
| `→` | Open an issue this one waits on, or for an epic one in it that waits on you, over this one. `Esc` comes back. |

The actions are numbered `1`–`9`.

**write a comment** opens a box in place of the buttons. Type your comment there. `Enter` starts a new line, `Ctrl-U` clears the box, and `Esc` closes it but keeps the text for when you open it again. `Tab` moves to the ways to send it:

| Send | What it does |
|---|---|
| comment | Only comments. The labels stay as they are. |
| comment + block | Comments, then adds `status:blocked`, so issuewright leaves the issue alone until you unpark it. Not shown when the issue is already blocked. |
| comment + release | At `dispatch:needs-input`: comments, then swaps it for `dispatch:ready`, so the session starts again with your comment as the answer. As with an option, nothing is sent if someone commented since the overlay opened. On an issue without a `dispatch:*` label, in a repository issuewright watches: comments, then labels it `dispatch:ready`. Issues only, not PRs, and not epics. |

Pick one with its digit or `←`/`→`, and send it with `Enter`. `Shift-Tab` goes back to the text. An empty comment isn't sent. While the box is open, every key goes into it, including `o` and `q`.

| Key | What it does |
|---|---|
| a letter, a digit, or `←`/`→` | Pick a button. Nothing is picked at first. |
| `Enter` | Do what the picked button says. A failure is shown in red, and you can try again. |
| `↑`/`↓`, `PgUp`/`PgDn` | Scroll the text. |
| `o` | Open the issue on GitHub. |
| `Esc` | Close, back to the overlay below or the panes. |

Everything is done with the account issuewright uses (`gh_user`). Once something is done, the overlays close and the lists follow at issuewright's next poll.

#### Triage in `watch`

issuewright starts only issues labeled `dispatch:ready`, so an issue nobody released is easily forgotten. The **Triage** tab (`5`) lists them: the open issues of all configured repositories without a `dispatch:*` label and without `status:blocked`, except epics (issues with sub-issues or `type:epic`). Those that hold up the most ready issues come first (`frees N`), then those with the highest priority (`priority:P0` to `P4`, then none), then the newest. Each line shows the issue, its priority, its age and its title.

The list loads when `watch` starts and then every 5 minutes; the line under the tabs says when it was last loaded. A repository that can't be read is named there in red, and keeps the issues it had.

`Enter` opens an issue with its text, labels, epic, blockers and latest comments:

| Key | What it does |
|---|---|
| `R` | Release: add `dispatch:ready`, remove `status:triage`. |
| `P` | Park: add `status:blocked`, remove `status:triage`. Creates `status:blocked` if the repository lacks it. |
| `C` | Close as not planned, after `Y`. |
| `S` | Skip: change nothing. |
| `←`/`→`, then `Enter` | Pick one of these buttons and press it. |
| `↑`/`↓`, `PgUp`/`PgDn` | Scroll. |
| `o` | Open the issue on GitHub. |
| `Esc` | Back to the list. |

After a decision or a skip, the next issue in the list opens. All other labels stay. Decisions are made with the account issuewright uses (`gh_user`). Before each one, `watch` reads the issue again: if it was closed, got a `dispatch:*` label, was parked or became an epic in the meantime, nothing is changed and the overlay says why. The text is shown as written, including HTML comments that GitHub hides, because a session reads those too.

### Throughput and efficiency

`issuewright stats [--days 14] [--no-tokens]` prints two tables with one row per day, and a summary. They're counted from issuewright's log, the slots' transcripts and the backlog issuewright records at each poll:

| Column | Counts |
|---|---|
| started, reviews | implementing and reviewer sessions started |
| to CI, CI red, rebase | PRs handed to CI, CI failures issuewright resumed a session for, conflicts it resumed one to rebase |
| closed | issues closed while their session ran, by a merge or by hand |
| approved, changes | review verdicts |
| to you | issues handed back with `dispatch:needs-input` |
| errors | things issuewright tried that failed (claims, CI checks, merges) |
| lead p50 | median from an issue's first claim to its approval |
| CI p50 | median from handing a PR to CI to its result, queue included |
| read, output, out/approved | model tokens of the slots' sessions: everything read (input and cache), the output, and output per approval |
| qualified … in flight | the backlog at the day's last poll, as in `issuewright watch`. issuewright keeps it in `backlog.json` in its state directory, one sample an hour for 90 days; days before it recorded any show `–` |

The summary adds p90s, the share of PRs with a red CI round, the share of implementing sessions (fresh or resumed) that ended with you, and output tokens per approval. Each model turn counts once, even when issuewright copied its transcript to resume it in another slot. Reading all transcripts takes a few seconds; `--no-tokens` skips it. Neither the command nor the tab calls GitHub, so the time from approval to merge isn't included.

## Designing an epic

None of the sub-issues of a `type:epic` issue starts before you approved the epic's design (`require_design`, on by default). This is how it goes:

1. The epic gets a sub-issue labeled `type:design`, released with `dispatch:ready`. issuewright creates the label. The other sub-issues can be `dispatch:ready` already; they wait on the design like on any blocker.
2. A session writes the design document and opens a PR with nothing else in it. The document has the rough public API (resources, fields, endpoints, a proto draft), the flows as Mermaid diagrams, and what the epic needs from other services: for each capability whether it exists, and if not, the epic that has to deliver it first or the different way taken on purpose. What the session is told is in [`src/design_prompt.md`](src/design_prompt.md), which is added to the prompt, a custom `prompt_template` included.
3. Once CI is green, issuewright sets `dispatch:needs-input` on the design issue. It never reviews or merges this PR itself, not even with `auto_merge`.
4. **You merge the PR. That is the approval,** and the other sub-issues start; their sessions are told to follow the design. To have it changed, comment on the design issue and set `dispatch:ready`.

If sub-issues are ready but the epic has no `type:design` sub-issue, they wait, issuewright comments once on the epic, and `issuewright watch` lists the epic under what needs you. If the design was approved elsewhere, link a `type:design` issue closed as completed; one closed as not planned doesn't count.

No design is asked for:
- under a parent without `type:epic`, such as an issue that a session split into parts;
- in an epic without a `type:design` sub-issue where implementation has begun: another sub-issue is running, in review, merged or closed as completed. That covers epics from before this rule, and follow-ups.

## Splitting and closing epics

**Splitting.** A session that finds its issue too big for one PR doesn't start it. It decides on parts (each with a goal, acceptance criteria and its dependencies on earlier parts), creates them as sub-issues of the issue, in order, and comments why it split it this way. It doesn't ask you first, because a split can be undone (see [Questions](#questions)). Each part gets the issue's labels (priority, type, area, ...) except `dispatch:*`, `type:epic`, `epic` and `type:design`, plus `dispatch:ready`. The session then removes `dispatch:running` from the issue. issuewright sees an issue with open sub-issues and no `dispatch:running`, closes the session's window at once, and from the next poll on schedules the parts like any epic's sub-issues. The original issue is now their parent and is never claimed itself.

**Closing an epic.** When all sub-issues of an epic are closed, issuewright starts an epic-check session `<repo>#<number>-epic` (with `check_epics`, on by default). It covers epics that issuewright scheduled sub-issues of, and epics carrying a `dispatch:*` label. The session runs on the current default branch and can't commit or push. It checks each acceptance criterion of the epic against the merged code, PRs and sub-issues, and ticks the met checkboxes in the epic's body.
- All met: it comments the evidence and closes the epic.
- Some open: it creates follow-up issues as new `dispatch:ready` sub-issues, comments why, and releases the epic, which gets scheduled again. It asks you instead (`dispatch:needs-input`) when a criterion takes a decision that can't be undone, when an earlier follow-up for the same criterion didn't meet it, or when you declined such a follow-up before. Answer and set `dispatch:ready` on the epic to check it again.
- Open only until other work ships (a criterion that can only be checked live once another issue has landed): it adds that issue to the epic's blockers, comments which criterion waits on it, and releases the epic.

An epic isn't checked while it's `status:blocked`, or while one of its blockers is open: its native blocked-by links and its `Dependencies / Blockers` section count, as for any issue. When a check leaves the epic open, issuewright remembers what it saw (`epic_checks.json` in its state directory): the body, the labels it doesn't set itself, the sub-issues, and the blockers with whether each is done. It doesn't check the epic again until one of them changes, or you set `dispatch:ready` on it. The plan's notes say why an epic waits, for example `skipped: epic check of app#40 unchanged since 2026-11-27 08:00 UTC`.

The check's prompt is [`src/epic_check_prompt.md`](src/epic_check_prompt.md), or `epic_check_prompt_template`.

## Sessions

### Interactive mode

issuewright works in the tmux session `agents`. Window 0 follows issuewright's log. Each claimed issue gets a window named `<repo>#<number>`, running

```
claude --remote-control=<repo>#<number> --name <repo>#<number> --settings <generated> -- "<prompt>"
```

in the slot. Remote Control is on from the start, so the session appears under that name in the Claude app and at claude.ai/code. You can follow it and write to it from your phone. A `Notification` hook also runs `notify_command`.

The slot is freed when the `claude` process exits. An interactive `claude` doesn't exit on its own, so every session gets a `Stop` hook (`issuewright stop-hook`) that runs after each of its turns. It looks up the session's issue (or the PR a reviewer reviews) on GitHub, and once the session's part is over, it closes the session's window:

- implementing and epic-check sessions: the issue left `dispatch:running` (it went to `dispatch:ci` with the PR up, to `dispatch:needs-input`, back to `dispatch:ready` to wait for a blocker it recorded, or was split), or was closed;
- reviewer sessions: the verdict is set (`dispatch:approved`, `dispatch:changes-requested` or `dispatch:needs-input`), or the subject left `dispatch:review` or was closed.

The next poll frees the slot. The conversation stays resumable with `claude --resume` in the slot's directory. If the hook can't decide (GitHub unreachable, for example), the window stays open and the rules below still close it: `issuewright status` lists such a session as "done, waiting to be closed", and with `close_done_after_secs`, issuewright closes the window itself that long after the issue reached `dispatch:ci` or `dispatch:review` (or closed). A session whose issue is closed (its PR merged with `Closes #N`, or closed by hand), or was split into sub-issues, has nothing left to do: issuewright closes its window at the next poll, without a grace period and whether `close_done_after_secs` is set or not. If a session ends while its issue is still `dispatch:running`, issuewright sets `dispatch:needs-input` and comments.

### Questions

A session decides itself what can be undone (splitting an issue, the order of the work, internal structure) and gives its reason in a comment. It asks you only about what can't: the public API, core services, the data model, deleting things, or a step it can't do without you. When a core service lacks a capability the work needs, the session doesn't build around it: it creates an issue for the capability, records it as a blocker, and leaves its own issue waiting. If that capability changes a public API, a core service or the data model, the new issue goes to `dispatch:needs-input` with the question, not to `dispatch:ready`.

Questions are comments on the issue, in both modes, never dialogs in the terminal: issuewright denies every session the `AskUserQuestion` tool, whatever the config says. Its dialog blocks in the middle of a turn, where `question_timeout_secs` (below) can't see it, so an unanswered one would hold the slot without a limit. Every question has the same form, short enough to be read aloud and answered with a letter:

```markdown
**Question:** Should access rules support conditions in general, or only for network interfaces?
- **A (recommended):** In general; every service can use them, and this work waits until they exist.
- **B:** Only for network interfaces; faster, but the access service then knows about one consumer.

<details>
<summary>Context</summary>

What the session found, the trade-offs, links.

</details>
```

The first option is always the recommended one, and the words are in the issue's language. The session then pushes its work, sets `dispatch:needs-input` and exits, which frees the slot. The rules and the form are in [`src/questions.md`](src/questions.md), which issuewright appends to the system prompt of every session, also with templates of your own.

Answer in a comment and set `dispatch:ready`, or do both [in `issuewright watch`](#acting-in-watch). The next claim resumes that conversation instead of starting a fresh one: in its old slot if that one is free and healthy, otherwise in another one with the transcript copied. It starts on the branch it pushed, with a message to read the answer and carry on ([`src/answered_prompt.md`](src/answered_prompt.md)). The claim comment says so. After 7 days, or without the transcript, a fresh session starts as usual. For reviewer and epic-check sessions, a later release starts them afresh.

### Sessions that wait in the terminal

A session that still ends its turn with a question in the terminal, for example because you were talking to it, holds its slot until you answer. A turn that ends while the session still has work means it's waiting for you: its `Stop` hook marks the slot as waiting, and a `UserPromptSubmit` hook (`issuewright prompt-hook`) clears the mark when anyone answers, in the terminal or the Claude app. A turn that ends while one of the session's background shells or agents still runs is not a wait: the hook reads the session's transcript, sets no mark (and clears an old one), and Claude Code starts the next turn when the task reports back. Input the hook doesn't see, such as a `!` shell command typed into the session, restarts the wait too: issuewright reads the newest input in the session's transcript, which tool results and background tasks reporting back are not. `issuewright watch` shows such a session as "asks you".

That covers every question left in the terminal, since a session can only ask there by ending its turn. When nobody answers within `question_timeout_secs` (default 900; 0 waits forever), issuewright types a message into the session: commit and push the work worth keeping, write the question as a comment on the issue in the form above, set `dispatch:needs-input`, and stop. The Stop hook then closes the window, and the slot is free for other work. From there it goes on like any other question.

### Waiting for CI without a slot

A session doesn't wait for CI. Once it has pushed and opened the PR, it sets `dispatch:ci` and exits, so its slot goes to other work while the checks run. issuewright starts every session with a known `--session-id` and remembers the last implementing session of each issue (`state/ci.json`). At every poll it reads the check rollup of each `dispatch:ci` issue's PR head commit:

- **Running:** nothing happens until the next poll.
- **Green:** issuewright asks GitHub whether the PR conflicts with the default branch. If not, it comments and swaps `dispatch:ci` for `dispatch:review`, and the review starts as usual. If it does, a review would be wasted, since the rebased commit needs another one: once the repository has a free slot, issuewright resumes the session that wrote the PR to rebase it first ([`src/rebase_prompt.md`](src/rebase_prompt.md)), and CI runs again. While GitHub is still computing the answer, issuewright waits for the next poll. A PR that reports no checks at all for 3 minutes counts as green: the repository has no CI.
- **Red:** once the repository has a free slot, issuewright resumes the same conversation (`claude --resume <id>`) on the PR's branch, with the failed checks and their links as its first message, and sets `dispatch:running`. It prefers the session's old slot; if that one is busy or unhealthy, it copies the transcript into a free slot's project directory and tells the session about the new directory. The session fixes the failure, pushes, and sets `dispatch:ci` again. After three red rounds, or for a failure it didn't cause, it asks you instead (see [Questions](#questions)).
- **Red, already handled:** issuewright resumes a session once per failure, that is, per head commit and set of failed checks. A session that re-ran a flaky job hands the PR back on the same commit, which stays red until the re-run registers; issuewright then waits for the result. A re-run that fails again, another failed check or a new commit resumes the session again. When the handled failure stays for 15 minutes with no check running, issuewright sets `dispatch:needs-input` and comments why.

CI fixes go before reviews and new claims. If there is no session to resume (it started before issuewright recorded session ids, or its transcript is gone), or no open PR closes the issue, issuewright sets `dispatch:needs-input` and comments why.

The first session in a new slot stops at Claude Code's "trust this folder" prompt. Trust is stored per path and slots are persistent, so you answer it once per slot.

### Unattended mode

`--mode unattended` (headless `claude -p` with a budget and an explicit tool allowlist) is not implemented yet.

## Review and merge

With `auto_merge = true` on a repository and a [review app](#the-review-app) installed on it (or [`review_without_app`](#reviews-without-the-app)), a `dispatch:review` issue doesn't wait for you:

1. Once the issue's own session is gone (it exited, or was closed by you or by `close_done_after_secs`) and a slot is free, issuewright looks up the open PR in the same repository that closes the issue (`Closes #N`) and targets the default branch. It starts a **reviewer session** `<repo>#<number>-review` on the PR's branch, pinned to the PR's current head commit. Right before that, it checks again whether the PR conflicts with the default branch, which may have moved since CI turned green. If it does, no reviewer starts, and issuewright resumes the session that wrote the PR to rebase it (without one, or for a PR that closes no issue, it sets `dispatch:needs-input` and comments). Reviews go before new claims.
2. The reviewer is a fresh session with its own prompt ([`src/review_prompt.md`](src/review_prompt.md), or `review_prompt_template`) and `review_model`/`review_effort`. It acts as the review app, reads the issue, epic and diff, and runs the affected tests. It can't commit or push. It then gives one verdict, as a PR review and a label:
   - an approving review plus `dispatch:approved`: issuewright checks that the app's latest review approves exactly the reviewed commit, then runs `gh pr merge --auto --<merge_method> --match-head-commit <sha>` **with its own token**, swaps the labels for `dispatch:merging` and comments. GitHub merges once the branch protection rules pass (at once if there are none), and the merge closes the issue. GitHub refuses auto-merge on a PR that can merge already (its checks passed before the verdict, the usual case); issuewright then merges it directly, still with `--match-head-commit`, removes `dispatch:approved` and `dispatch:review` without setting `dispatch:merging`, and says so in the comment.
   - a review requesting changes plus `dispatch:changes-requested` (with `dispatch:review` removed), and a comment on what has to change, when the PR's author can fix every finding without a decision from you. Once the repository has a free slot, issuewright resumes the session that wrote the PR, as it does when CI fails, with a brief to address the review ([`src/changes_requested_prompt.md`](src/changes_requested_prompt.md)), and sets `dispatch:running`. The session fixes the findings (or explains on the issue why one is wrong), pushes and sets `dispatch:ci`; CI and a fresh review follow. After three such rounds without approval, or without a session to resume, issuewright sets `dispatch:needs-input` instead and comments. The count starts over once the issue went to you.
   - a review requesting changes plus `dispatch:needs-input` (with `dispatch:review` removed), and a comment on what has to change, when a finding needs production, a decision that can't be undone and the issue leaves open, or a person for another reason. Answer it like any other `needs-input`. Setting `dispatch:ready` lets a session fix it on the same branch, and that session's `dispatch:review` triggers a fresh review.
   - a review comment, blocked-by links to the issues that must land first, and `dispatch:ready` (with `dispatch:review` removed). The reviewer uses this when the PR is fine but must not merge before other work does, such as a PR it builds on, or behaviour it documents that isn't live yet. The issue then waits like any other ready issue with blockers, and `issuewright status --tree` shows it in its blockers' trees. Once they are done, a session continues the open PR: it rebases onto the default branch, re-checks the PR against what landed, pushes and sets `dispatch:ci`, and CI and a fresh review follow. Nobody has to step in. A dependency that has no issue of its own still goes to `dispatch:needs-input`.
3. While an issue is `dispatch:merging`, issuewright checks at every poll whether its PR still merges. GitHub never merges a PR that conflicts with the default branch, so the issue would wait forever. issuewright turns the PR's auto-merge off, so the rebased commit can't merge on the old approval before anyone reviewed it, and resumes the session that wrote the PR with a rebase brief ([`src/rebase_prompt.md`](src/rebase_prompt.md)), as it does when CI fails (see [Waiting for CI without a slot](#waiting-for-ci-without-a-slot)). The session rebases onto the default branch, resolves the conflicts keeping both sides' work, pushes with `--force-with-lease`, and sets `dispatch:ci`. After CI, the rebased PR gets a fresh review. If the conflict needs a decision the issue doesn't make, the session sets `dispatch:needs-input` instead. Without a session to resume, issuewright sets `dispatch:needs-input` and comments.
4. A reviewer that ends without a verdict, and a merge that fails (the branch moved since the review, auto-merge isn't allowed in the repository, conflicts), become `dispatch:needs-input` with a comment. Nothing is merged. To review again, replace `dispatch:needs-input` with `dispatch:review`.

Safeguards:
- Sessions still can't merge (`gh pr merge` stays denied), and the session token never needs merge rights. Only issuewright merges, and only for a reviewer session it started itself, and only with the app's approving review of the reviewed commit. A `dispatch:approved` set by anyone else is removed when the review starts, and a label without the app's approval merges nothing. [Without the app](#reviews-without-the-app), a marker in a review comment takes the approval's place, which is weaker.
- The merge is pinned to the reviewed commit, so a push after the review makes it fail instead of merging unreviewed code.
- `--auto` leaves the last word to GitHub: required checks and reviews in the branch protection still apply. Enable "Allow auto-merge" in the repository settings. Without required checks, an approved PR merges immediately.
- `merge_method` (default `squash`) must be a method the repository's settings and every ruleset on the default branch allow. GitHub enables auto-merge with any method, but never merges with one a ruleset forbids. issuewright warns about a mismatch at start, and instead of enabling such an auto-merge it sets `dispatch:needs-input` with a comment.
- A `dispatch:review` issue without an open PR that closes it (`Closes #N`) and targets the default branch goes to `dispatch:needs-input` with a comment, because nothing would ever be reviewed or merged for it. This happens after partial PRs (`Part of #N`), which sessions must not open: one PR per issue, or a split into sub-issues. A draft PR waits; issuewright comments once.
- `dispatch:review` on a pull request that closes an issue is moved, at the next poll and in every watched repository, to the open issues it closes, with a comment on the PR: the issue's review covers it.
- A pull request that closes no issue, such as a partial `Part of #N` PR, is reviewed on its own when it carries `dispatch:review` itself. The reviewer ([`src/pr_review_prompt.md`](src/pr_review_prompt.md), or `pr_review_prompt_template`) reads the PR and the issues it refers to, and sets its verdict label on the PR. Approval, merge and `dispatch:needs-input` work as for an issue, with labels and comments on the PR; the issues it is part of stay open. Only PRs from a branch of the repository into its default branch are reviewed; others go to `dispatch:needs-input`. A draft waits.

A reviewer session takes a slot like any other session. It exits once it has set its verdict.

At start, issuewright prints a warning for each `auto_merge` repository where this can't work as intended: no `[review_app]` configured or the app not installed there (reviews are disabled, unless `review_without_app` is on), the default branch requiring approvals while the app has only read access to Contents (its approval doesn't count) or while `review_without_app` is on (it gives no approval), "Allow auto-merge" off (every merge fails), or no branch protection or ruleset on the default branch that requires status checks or reviews (an approved PR merges at once, without waiting for CI). Reviews start only in repositories the app was installed on when issuewright started, and in those with `review_without_app`.

### The review app

GitHub doesn't count an approval from the PR's author, and sessions open PRs under your account. So reviewers act as a GitHub App, whose approval counts toward required reviews. Without `[review_app]`, reviews are disabled, except in repositories that [review without it](#reviews-without-the-app).

issuewright also reads GitHub as the app: the poll, CI and merge checks, epics, releases and `watch`'s Triage list. Each installation of the app (your account, each organization) has a GraphQL rate limit of its own, at least 5,000 points an hour, while your account's is shared with every session and tool you run. Where the app isn't installed, issuewright reads as you; if a token can't be had, it logs why and reads as you for ten minutes. Everything it writes (labels, comments, merges) and the branch protection check stay yours. Install the app on all watched repositories to keep its reads off your rate limit.

The quick way:

```
issuewright setup-app                # in your personal account
issuewright setup-app --org acme     # or in an organization
```

It opens GitHub's "new app" page with the name (`<login or org>-issuewright`, or `--name`), the permissions below and a disabled webhook filled in. Click **Create GitHub App**. GitHub hands the app's id and private key back to issuewright, which saves the key next to the config (mode 600) and adds `[review_app]` to the config. Then it opens the install page, where you pick the repositories with `auto_merge`. It never replaces an existing `[review_app]`.

It needs a browser that reaches `127.0.0.1` on this machine. On a remote machine, forward the port it prints (`ssh -L <port>:127.0.0.1:<port> <host>`, with a fixed `--port` if you like). If the redirect at the end still doesn't arrive, paste the URL the browser shows into the terminal.

Or by hand:

1. Create a GitHub App (your org's Settings → Developer settings → GitHub Apps → New). Name it, for example, `<org>-issuewright-reviewer`. Disable the webhook. Repository permissions:
   - Pull requests: read and write (to approve or request changes)
   - Contents: read and write. GitHub counts an approval toward required reviews only from a reviewer with write access, and for an app that is this permission. With read-only, its approval shows on the PR but the PR stays blocked. The reviewer can't use the write access to merge unreviewed code: its sessions can't `git push` or `git commit`, and issuewright merges only the exact commit the app approved.
   - Issues: read and write (labels and comments)
   - Checks, Commit statuses, Actions: read-only (CI results and logs)
   - Metadata: read-only (required)
2. Generate a private key and store it outside the slots, for example in `~/.config/issuewright/reviewer.pem` with mode 600. Sessions can't read it: issuewright adds the file to every session's deny list.
3. Install the app on the repositories with `auto_merge`.
4. Configure it:

```toml
[review_app]
app_id = 123456
private_key = "~/.config/issuewright/reviewer.pem"
# or: private_key_command = "pass show github/issuewright-reviewer"
```

issuewright signs a short-lived JWT with the key and gives each reviewer session an installation token limited to that one repository. The token is valid for an hour, so a review that takes longer loses its GitHub access. issuewright itself keeps merging with its own token.

### Reviews without the app

If you don't want to create a GitHub App, and the repository's default branch doesn't require approving reviews, turn on the app-less mode for it:

```toml
[[repo]]
name = "example/web"
auto_merge = true
review_without_app = true
```

The flow is the one above, with one difference: the reviewer session acts with the sessions' own token, and GitHub accepts neither an approval nor a change request from a PR's author. So the reviewer posts its verdict as a review comment whose first line is a marker, invisible on GitHub, that names the reviewed commit:

```
<!-- issuewright-review: approved <sha> -->
```

(`changes-requested` when it rejects the PR.) After `dispatch:approved`, issuewright merges only if the latest marker from the sessions' own account approves exactly the commit it had reviewed, and was posted on that commit. Markers from other accounts don't count. Without a matching marker it merges nothing and sets `dispatch:needs-input`.

**This is weaker than the app.** issuewright can't prove that the verdict came from the reviewer session it started: every session holds the same token, so any of them could post the marker, the one that wrote the PR included. Those sessions can already push code under that token, so what you lose is a reliable quality gate, not a security boundary. Use the app wherever that matters.

**Use the app where approvals are required.** The marker is not an approval to GitHub. If the default branch requires approving reviews, issuewright warns at start, and a PR its reviewer approved stays `dispatch:merging` until enough people approve it.

`review_without_app` wins over a configured `[review_app]` in that repository. A `review_prompt_template` or `pr_review_prompt_template` of your own has to use the variables `{approve}` and `{request_changes}` (the commands that give the verdict) and should use `{review_as}` (whom the reviewer acts as), as the built-in ones do; issuewright warns at start if it doesn't.

## Slots

Each repository has `slots` persistent git worktrees under `<home>/slots/<repo>/<i>`, created from one `--no-checkout` clone (`.base`). On each claim, issuewright resets the slot:

- remove git lock files left behind: any in the slot's own `.git/worktrees/<i>/` (a git command killed with its session leaves `HEAD.lock` there), those in the shared `.git` older than 10 minutes, and the read-only `config.lock` a session's sandbox leaves. Each one would fail the next git command with "File exists".
- end a rebase, merge, cherry-pick, revert or `git am` a session left unfinished in the slot, which would fail the switch to the next branch. What was uncommitted in it is lost.
- `git fetch`
- detach any other idle slot that still has the branch checked out (git allows a branch in one worktree at a time), so an issue claimed again, or its review, can land in a different slot. A slot whose session is still running keeps it, and the claim waits.
- `git switch -C <branch> origin/<default branch>` (or `origin/<branch>` if the branch was already pushed). A branch whose remote tip is the head of an already merged PR isn't continued: after a squash merge it would build on old code and its push would be rejected. The work then starts from the default branch on `<branch>-2` (`-3`, ...).
- set the branch's upstream to `origin/<branch>` (with `push.default = current`), because sessions can't: the sandbox never lets them write `.git/config`, so `git push -u` fails. A plain `git push` works.
- `git reset --hard`
- `git clean -fdx -e target/`

`target/` survives the reset, so builds stay warm. `CARGO_TARGET_DIR` points at the slot's `target/`, `TMPDIR` at `<home>/slots/<repo>/tmp-<i>`, and `CARGO_HOME` is shared. With `target_dir_max_gb`, a slot's `target/` is removed before its next claim once it grows past that size. Branches are named by `branch_template`, by default `{kind}/{number}-{slug}`, where `{kind}` is `fix` for `type:bug`, `docs` for `type:docs`, `chore` for `type:chore`/`type:spike`, and `feat` otherwise.

**Signed commits.** The signing key usually lives under `~/.ssh`, which sessions can't read. Point `session.signing_key` at a private SSH key without a passphrase, registered on GitHub as a signing key:

```toml
[session]
signing_key = "~/.ssh/id_ed25519_signing"
```

issuewright then runs an `ssh-agent` of its own that holds only that key, at `<home>/signing/agent.sock`. The agent starts and stops with issuewright, at the same path each time, so sessions that outlive a restart sign again once the next issuewright is up. Sessions get the agent as `SSH_AUTH_SOCK` and the key's public half inline (`user.signingkey = "key::ssh-ed25519 …"`, `gpg.format = ssh`, `commit.gpgsign = true`). git signs through the agent and never opens a file under `~/.ssh`. The settings go into the slot's git config, for `session rebase` too, and into the session's environment (`GIT_CONFIG_COUNT`, …). The environment wins over your own git config, `includeIf` sections included, in every repository the session touches, clones it makes itself as well. Each commit then shows as verified on GitHub, and PRs merge into branches that require signed commits with any merge method. `sign_commits = false` on a repository leaves its commits unsigned. On Linux the sandbox must reach the agent's socket, which needs `allowAllUnixSockets` (see [Changing the permissions](#changing-the-permissions)).

Whoever can reach the agent can have it sign anything with that key, so use a key that signs only, and nothing else: a session that pushes as you can already author commits as you.

Without `signing_key`, the sessions' commits are unsigned, and the environment sets `commit.gpgsign = false`, so that a commit in a clone the session made itself doesn't fail on a signing key the sandbox hides.

## Guardrails

Sessions must not reach production. Scrubbing the environment alone doesn't achieve that: `HOME` stays, so `kubectl` would still find `~/.kube/config` and `ssh` would still find `~/.ssh`. issuewright therefore layers:

1. **Sandbox.** Bash runs in Claude Code's sandbox (`failIfUnavailable`, no unsandboxed escape hatch):
   - Credential paths can't be read: `~/.ssh`, `~/.kube`, `~/.aws`, gh's `hosts.yml`, cargo/npm credentials, and so on, plus `session.deny_read`.
   - The home directory is read-only, except the slot, its temp dir, the base clone's `.git` and `CARGO_HOME`. `CARGO_HOME/bin` and the directory of issuewright's own binary stay read-only even so: what is in them runs outside the sandbox, as issuewright's hooks do.
   - Network access goes only through a proxy that allows `allowed_domains`: GitHub and the package registries by default. Plain `ssh` and connections to internal hosts fail.
2. **Read rules.** `Read(...)` deny rules block the same paths for Claude's file tools.
3. **Deny rules.** Built in: `gh pr merge`, `gh workflow run`, `gh run rerun`, `gh api …dispatches…`/`…merge…`, and pushes to `main`/`master`, because a merge or a workflow dispatch can deploy. Add your own, such as `kubectl`, `helm` or `ansible-playbook`, with `session.deny` and per repository with `deny`. `AskUserQuestion` is always denied, also with `builtin_deny = false` or raw settings of your own (see [Questions](#questions)).

   Allow rules let a session's routine steps through without a prompt, and in `auto` mode without the classifier, which otherwise refuses some of them now and then: reading CI (`gh pr checks`, `gh run view`, `gh api repos/…/actions/…`), viewing, creating and commenting on PRs and issues, `gh issue edit`, and `git push --force-with-lease`. The deny rules still win over them. `session.builtin_allow = false` drops them. A rule matches only a command on its own: one with a heredoc, `cd`, `&&`, `;` or a pipe still goes to the classifier. So the system prompt of implementing sessions tells them to create issues, in their own repository or another one (a follow-up, or the console or SDK change an API change calls for), as `gh issue create --repo <owner/name> … --body-file <file>` alone. Earlier sessions wrote the body in a heredoc, and the classifier refused about one in eight of those calls, most often a ticket in another repository, as information leakage.
4. **issuewright's session commands.** A few steps a session needs, the sandbox or the deny rules keep it from doing. issuewright offers them as `issuewright session …`, which runs outside the sandbox and does one fixed thing to the session's own slot:
   - `session rebase` (then `continue` or `abort`): rebases the branch onto the default branch. Inside the sandbox a rebase fails halfway once the default branch changed a file the sandbox always protects, such as `.claude/skills/`.
   - `session reset`: discards uncommitted changes, for a worktree a failed git command left half changed.
   - `session rerun-ci <run>`: re-runs the failed jobs of a finished `pull_request` or `push` run of the session's own branch, at most up to its third attempt. A re-run of a deploy, or of anything on the default branch, stays impossible.

   issuewright lists `<issuewright> session *` in the sandbox's `excludedCommands` and the allow rules, and tells implementing sessions about it in their system prompt. Reviewers don't get it. The session writes the command line and its environment, so neither is trusted: each session gets a key (`ISSUEWRIGHT_SESSION_KEY`), and the command looks the key up in records issuewright writes to `~/.local/state/issuewright/sessions` (home from passwd, not `$HOME`), which every session's sandbox denies reading. git then runs in the slot that record names, with a fixed environment and with hooks off.
5. **Environment.** Only `session.env_passthrough` (`PATH`, `HOME`, `TERM`, …) plus what issuewright sets: `GH_CONFIG_DIR`, a directory of the slot's own that holds the session's GitHub token (its `hosts.yml`, which issuewright replaces every 30 minutes, since the review app's tokens expire after an hour; the sandbox can read it but not write it, and can't read any other slot's), `CARGO_HOME`, `CARGO_TARGET_DIR`, `TMPDIR`, `CLAUDE_CODE_SUBAGENT_MODEL` (default `sonnet`) and the git settings for [signed commits](#slots) (`GIT_CONFIG_COUNT`, …), then `[env]` and the repository's `env`. No SSH agent unless `ssh_agent = true`; with `signing_key`, `SSH_AUTH_SOCK` is issuewright's signing agent.

The GitHub token is the remaining risk: it can do whatever its account can. Give sessions a fine-grained token limited to the watched repositories (contents, issues and pull requests read-write; Actions and commit statuses read-only, so sessions can read CI results and logs; no administration) with `session.gh_token_command`.

`issuewright show-session <owner/name>` prints the settings and environment a session in that repository gets (`--review` for a reviewer session).

### Changing the permissions

Except for the denied `AskUserQuestion`, nothing above is fixed in the binary; everything can be changed in the config. Sessions also read your own `~/.claude/settings.json`, because `HOME` is kept, so your usual allow rules and default mode apply. issuewright's `--settings` file goes on top of them, and Claude Code merges permission lists across files.

| To... | Set |
|---|---|
| allow more without prompts | `session.allow` / per repo `allow`, e.g. `["Bash(cargo *)", "Bash(npm run *)"]` |
| pick the permission mode | `session.permission_mode` / per repo `permission_mode` (`auto`, `acceptEdits`, ...) |
| add deny rules, credential paths, domains | `session.deny`, `deny_read`, `allowed_domains` (and per repo `deny`, `allowed_domains`) |
| drop a built-in list | `session.builtin_deny = false`, `builtin_deny_read = false`, `builtin_allowed_domains = false`, `builtin_allow = false` |
| turn the sandbox off | `session.disable_sandbox = true` |
| change anything else | `session.settings` / per repo `settings`: raw Claude Code settings as a TOML table, or `settings_file` (JSON) |

The raw settings are deep-merged over what issuewright generates, in this order: `session.settings`, `session.settings_file`, the repo's `settings`, the repo's `settings_file`. Tables merge key by key; anything else, lists included, replaces. For example:

```toml
[session.settings.sandbox]
allowUnsandboxedCommands = true        # let Claude retry a failing command outside the sandbox, with a prompt

[[repo]]
name = "acme/app"
[repo.settings.sandbox.network]
allowedDomains = ["*.example.org", "github.com"]   # replaces the generated list for this repo
```

Check the result with `issuewright show-session <owner/name>` before relying on it.

## The prompt

The built-in prompt is [`src/prompt.md`](src/prompt.md). Replace it with `prompt_template`, which takes the variables `{repo}`, `{number}`, `{title}`, `{mode}`, `{branch}`, `{branch_note}`, `{epic}` and `{blockers}`. It tells the session to:

- read the issue, the epic and the blockers' PRs;
- if the issue is really an epic, not implement it but label it `type:epic`, link its parts as sub-issues, with a `type:design` issue if there is none, and ask you to release them;
- if the issue is too big for one PR, split it, creating the parts as `dispatch:ready` sub-issues (see [Splitting and closing epics](#splitting-and-closing-epics));
- follow the repository's own rules;
- build and test only what the change affects;
- push with a plain `git push`, open a PR with `Closes #N`, comment, set `dispatch:ci` and exit without waiting for CI; when issuewright resumes it with failed checks, fix them (up to three rounds) and set `dispatch:ci` again;
- if it finds an undeclared dependency that is an open issue already, push its work so far, record that issue as a blocker (GitHub's blocked-by link), comment why, and set `dispatch:ready` again: issuewright starts nothing for the issue until the blocker is done, and the next session continues on the branch;
- if it needs another issue's change released or deployed first, add that issue with its marker to its own issue's `Dependencies / Blockers` section, comment why, and set `dispatch:ready` again (see [Waiting for a release or a deployment](#waiting-for-a-release-or-a-deployment)), but only for work a session can do afterwards;
- if the dependency has no issue yet, create one and wait for it in the same way;
- if a decision can't be undone and the issue leaves it open, or a step needs production, comment on the issue and set `dispatch:needs-input` (see [Questions](#questions)).

## State and recovery

State lives in `<home>/state`:

- one lock file per busy slot;
- `history.json`, recording when issuewright first claimed a sub-issue of each epic;
- the one-time comments already posted;
- `status.json` with the last plan;
- `unhealthy_slots.json`: the slots set aside because preparing them failed, with the error;
- `ci.json`: the last implementing session of each issue, to resume it when CI fails, when issuewright first saw each `dispatch:ci` PR's head commit, and the CI failure it last resumed each session for.

A slot's temp directory (`tmp-<i>`) is emptied before each session. Read-only directories, such as Go's module cache, are made writable first. Files issuewright can't remove at all, such as a socket directory a container's user owns, move to `slots/<repo>/.trash/`, and issuewright retries at every reset; remove what stays there as root.

### When issuewright itself fails

issuewright logs every error, and some come back poll after poll: a slot it can't clear, a full disk, a broken token. When an error of the same kind (numbers and commit hashes don't count, so the same failure for different issues is one kind) shows up in `alarm_after_polls` consecutive polls (3 by default), issuewright raises an alarm. It logs `alarm: failing for 3 min (12 like it): …`, runs `alarm_command` (by default a 15-second tmux message), and shows the alarm in red in `issuewright watch` and `issuewright status`. When the error stops, it logs `alarm cleared` and runs `alarm_command` again. `{message}` in the command is the text with quotes removed, and `ISSUEWRIGHT_ALARM` holds it as is, so a command can send it on, for example to your phone.

An issue whose session fails to start, or whose CI or merge check fails, isn't retried every poll. The first retry is the next poll, because most such failures are gone by then, then after 2, 4, 8 and at most 30 minutes. Meanwhile it shows as "failed N times, next try at HH:MM", and the slot goes to the next issue.

A slot that can't be prepared, such as one with a damaged worktree, is set aside, and the same attempt goes on in the repository's next free slot. issuewright tells such a slot from a branch git refuses by preparing the slot once more on the default branch: if that works, the slot stays in use and the failure counts for the issue. It checks a slot it set aside again after 1, 2, 4, 8 and then every 10 minutes, logs one line per failed check, and uses the slot again once a check succeeds. Until then `issuewright status` and `issuewright watch` show the slot as unhealthy with its last error, and it raises an alarm like any error that lasts. While all slots of a repository are taken or set aside, its issues wait with "no free slot".

New sessions (claims, reviews, CI fixes, rebases, epic checks; for load, all but `priority:P0` claims) wait while the disk of `home`, or of a path in `disk_paths`, has less than `min_free_disk_gb` free (10 by default), or while the five-minute load average is above `max_load` (off by default). Running sessions go on. issuewright logs when the hold starts and ends, the plan shows it as the wait reason, and a hold that lasts raises an alarm too.

issuewright reloads its config file before each poll when the file changed, and logs the settings that changed (`config reloaded: max_sessions, repo owner/name: auto_merge`). Changes apply from that poll on; sessions already running keep the settings they started with. A file that doesn't load, or one that removes a repository while a session of it holds a slot, keeps the previous config and logs why. `home`, `tmux_session` and `gh_user` change only on restart.

Only one issuewright runs per home. At start, issuewright frees locks whose window is gone and sets `dispatch:needs-input` on `dispatch:running` issues that have no live session. SIGTERM/SIGINT stops new claims; tmux windows stay open.

## Development

```sh
cargo test                     # scheduler, parsing, settings
ISSUEWRIGHT_LIVE_REPO=owner/name ISSUEWRIGHT_LIVE_LABEL=some-label \
  cargo test live -- --ignored --nocapture   # the GraphQL queries against GitHub
```

CI ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)) runs on every pull request and on pushes to `main`, and a PR merges only when it passes:

- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test`
- `cargo test` on the minimum supported Rust version, 1.89 (`rust-version` in `Cargo.toml`)
- `cargo package`, which builds the crate as crates.io gets it, and `cargo doc` without warnings
- `cargo deny check`: advisories, licenses, duplicate and unknown-source dependencies ([`deny.toml`](deny.toml))

Run the first three before pushing. Dependabot proposes dependency and Actions updates weekly.

### Releasing

1. Bump `version` in `Cargo.toml`, run `cargo build` to update `Cargo.lock`, and merge that through a PR.
2. Tag the merge commit on `main` and push the tag: `git tag v0.2.0 && git push origin v0.2.0`.

The tag starts [`.github/workflows/release.yml`](.github/workflows/release.yml). It checks that the tag matches the version and is on `main`, runs the CI gates on the tagged commit, builds static Linux binaries (x86_64, aarch64), publishes the crate to crates.io, and creates a GitHub Release with the binaries, their SHA-256 checksums and generated notes. crates.io trusts the workflow through [Trusted Publishing](https://crates.io/docs/trusted-publishing), so no token is stored in the repository. A PR that changes the workflow or the manifest runs it as a dry run, up to the binaries.

The scheduler (`src/scheduler.rs`) is a pure function from a snapshot of issues to an ordered plan, and is unit-tested without GitHub.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.
