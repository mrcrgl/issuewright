---
name: issuewright
description: How to hand work to issuewright, which implements GitHub issues labeled dispatch:ready in sandboxed Claude Code sessions, and how to write, label and link those issues so it schedules them right. Use whenever you plan, triage or investigate work in a repository issuewright watches and are about to create, split, release or relabel an issue; when deciding which part of a task to do yourself and which to delegate; when you see dispatch:* labels (dispatch:ready, dispatch:needs-input, dispatch:review, ...); or when an issue or PR seems stuck. Triggers: "issuewright", "dispatch:ready", "release this issue", "let the agents do it", "file issues for this", "write a ticket", "split this into issues", "epic", "blocked by", "needs-input".
---

# Handing work to issuewright

issuewright watches GitHub repositories for issues labeled `dispatch:ready`. For each one it starts a fresh Claude Code session in a worktree, which implements the issue, opens one PR, waits for CI, gets an automated review and, where the repository allows it, merges. Most of the coding is done this way.

You are the supervisor. You can do what those sessions can't: reach production, use ssh, look at live systems and decide. Your job is to turn your investigation into issues a session can finish **without you**, release them, and keep for yourself only what needs your access or a person's decision.

## 1. Delegate or do it yourself

An issuewright session:
- **knows only GitHub.** It reads the issue body and all its comments, the parent epic, and the PRs that resolved its blockers. Nothing from your conversation, your notes or your shell reaches it unless you write it into the issue.
- **runs in a sandbox.** It can't reach production, internal hosts or ssh. It can't read `~/.ssh`, `~/.kube`, cloud credentials or other secrets. Its network reaches only GitHub, the package registries and the domains configured for that repository.
- **can't merge.** Only issuewright merges, after its own reviewer approves. Where `auto_merge` is off, a person merges.
- **opens exactly one PR,** which closes exactly one issue.
- **asks only about what can't be undone.** A public API, core service, data model or deletion the issue leaves open, or a step that needs production, sends the issue back with `dispatch:needs-input` and a comment. Whatever can be undone (a split, the order, internal structure) it decides itself and says why on the issue.
- **waits for blockers it finds.** A dependency the issue doesn't declare but that is an open issue already: the session pushes its work, records that issue as a blocker, comments why and sets `dispatch:ready` again. If the work has no issue yet, such as a capability a core service lacks, the session creates it first; when it needs a decision from you, that new issue carries the `dispatch:needs-input`. issuewright resumes it on the same branch once the blocker is done; nothing to do for you, unless the blocker is one you keep for yourself.

| Delegate to issuewright | Keep for yourself |
|---|---|
| Code, tests, migrations, docs, generated code, CI fixes | Anything on a live system: ssh, kubectl, cloud consoles, databases, deploys, rollbacks |
| Work you can state with checkable acceptance criteria | Investigation whose outcome is still open |
| Follow-ups in other repositories (SDK, CLI, console) | Decisions: product, API shape when several are viable, breaking changes, cost |
| Refactors and upgrades with a clear end state | Secrets, credentials, access grants, anything that needs a person to approve |
| | Verifying on a live system after a merge or deploy |

Mixed task (for example: fix the bug, then roll it out and check it in production):
1. Investigate yourself. Write the findings into the issue.
2. Release the code part as an issue with `dispatch:ready`.
3. Do the production part yourself, after that issue's PR merged and was deployed. Either keep it on a separate issue **without** a `dispatch:*` label, blocked by the first, or list it in the code issue as "Production steps (supervisor, after merge)". Sessions are told not to do them.

## 2. Write an issue a session can finish alone

Every fact the session needs has to be in the issue or in what it links. A good issue has:

```markdown
## Context / Problem
What is wrong or missing, and why it matters. Your findings: log lines, the
failing request, the measurements, the code paths you traced (file:line),
what you ruled out. Paste the evidence; the session can't reach where you
found it.

## Goal
The end state, in one or two sentences.

## Acceptance criteria
- [ ] Each one checkable from code, tests or CI, by someone who wasn't there.
- [ ] Named tests that must exist or pass.
- [ ] Docs, API reference and changelog updates, if the repository keeps them.

## Out of scope
What not to touch, and the follow-ups that get issues of their own.

## Notes
Constraints, the approach you prefer and why, pitfalls, related PRs.

## Dependencies / Blockers
None.
```

Rules:
- **One PR's worth.** A session that finds an issue too big splits it itself, without asking, knowing only what GitHub shows. Split it up front if the cut matters to you: about one reviewer sitting, one coherent change.
- **Decide before releasing.** An open question about a public API, a core service, the data model or deleting something becomes a `dispatch:needs-input`; any other the session decides itself. If you can't decide yet, or care about the outcome, don't release it before it is settled.
- **Checkable criteria.** "Works well" can't be reviewed. "`GET /v1/x?page_token=…` returns at most 50 entries, test `paging_stops_at_limit`" can. The reviewer session checks the PR against these criteria and nothing else.
- **No production steps for the session.** Write them for yourself (see §1).
- **Public repositories:** don't name private repositories, internal hostnames, IP addresses or customers. GitHub keeps every edit, so a mistake can't be taken back.

## 3. Link it: blockers and epics

issuewright orders work by dependencies, and only by the ones it can see.

**Blockers.** An issue is runnable only once each of its blockers is done: closed as completed, or a PR that *closes* the blocker (`Closes #N`) has merged. Declare them in either way:
- the `Dependencies / Blockers` section in the body. This works with any tool, the Tickets MCP included. Rules:
  - Every issue reference in that section counts, even one you meant as background.
  - References elsewhere in the body don't count.
  - A section whose first line is "None" (or "n/a", "No blockers") declares no blockers, and references after that line are context only.
  - The heading may be `## Dependencies / Blockers`, `## Dependencies`, `## Blockers` or `## Blocked by`, at any heading level.
  - Write `#123` for the same repository and `owner/repo#123` or the full URL for another one.
  - When merged isn't enough, put a marker directly after the reference: `- #123 (released)` waits until a published GitHub Release contains the blocker's merge commit, `- owner/repo#123 (deployed)` until everything that runs contains it. Other text in parentheses has no effect.
- a native GitHub "blocked by" link, which needs `gh` or the GitHub UI:
  `gh api -X POST repos/<owner>/<repo>/issues/<n>/dependencies/blocked_by -F issue_id=$(gh api repos/<o>/<r>/issues/<blocker> --jq .id)`

Declare a dependency only when an issue builds on the other's result: its code, API or behaviour. Touching the same files is **not** a dependency. Issues without a dependency run in parallel, and the later one rebases.

**Released or deployed.** Use a marker for work a session can do only after a rollout, such as dropping a column the version in production still reads, or using an API whose server isn't out yet. Label the issue `dispatch:ready` right away instead of parking it with "needs a release with #123"; it starts by itself.
- `(deployed)` needs a `deployed_command` on the blocker's repository in issuewright's configuration, which prints the commits that run now. Without one, or when it fails, the issue waits and `issuewright status` says why.
- The blocker must have been closed by a merged PR in its own repository; otherwise there is no commit to look for.
- The markers prove only which code was released or runs, not that a feature works, or that migrations, configuration and manual steps were applied. A check that needs a person on a live system stays yours.

Blockers name **issues, never PRs**. issuewright judges a blocker by its state as an issue and by the PRs that close it. It doesn't reliably see a PR listed as a blocker as done, even after the PR merged, and a stacked or superseded PR never is. To wait for a PR, name the issue that PR closes.

A blocker you keep for yourself (no `dispatch:*` label) is started by no one. Close it when you are done, or its dependents wait forever. `issuewright status` lists it as "open without a dispatch:* label".

**Epics.** An epic is an issue with sub-issues, or labeled `type:epic`. It is never implemented itself; only its sub-issues are scheduled.
- Sub-issues count only when linked as **GitHub sub-issues**, not when the epic merely lists them. Link them in order with `gh api -X POST repos/<o>/<r>/issues/<epic>/sub_issues -F sub_issue_id=<id>` or in the GitHub UI. The Tickets MCP can't link them; if you only have that, say in the epic which issues are its parts, and ask the user to link them.
- **The design comes first.** A `type:epic` issue needs a sub-issue labeled `type:design`. Its session writes the design document (rough public API, flows as Mermaid diagrams, what the epic needs from other services and whether that exists). A person approves it by merging its PR; no agent merges it. Until then none of the epic's other sub-issues starts, even with `dispatch:ready`, so you can release them together. Don't add the design as a blocker yourself.
- In the design issue, write what you know about the services the epic touches and which capabilities may be missing. A missing one becomes an epic or issue that goes first, not a special case in a shared service.
- The order of the sub-issues is the order they are worked in.
- A sub-issue never names its own epic as a blocker.
- Write the epic's acceptance criteria as checkboxes. Once all its sub-issues are closed, an epic-check session ticks off what was met, closes the epic, or creates follow-ups.
- A criterion that can only be checked live is yours to check (see §1). The epic check can't, and will add a blocker or hand it back to you.

## 4. Labels

| Label | Who sets it |
|---|---|
| `dispatch:ready` | **you**, when the issue is complete. This is the release |
| `dispatch:running`, `dispatch:ci`, `dispatch:review`, `dispatch:changes-requested`, `dispatch:approved`, `dispatch:merging` | issuewright and its sessions. Don't set them, except to redrive (§5) |
| `dispatch:needs-input` | a session, when it needs you; the latest comment says why |
| `priority:P0` … `priority:P4` | you. Order within a group. A ready `P0` jumps the queue: it claims the next free slot before CI fixes and reviews |
| `type:epic` | you, on epics |
| `type:design` | you, on the epic's design sub-issue |
| `epic` | issuewright, on every open issue with sub-issues, to find them by label |
| `status:blocked` | you, to hold back a ready issue without removing `dispatch:ready` |

- An issue carries **one** `dispatch:*` label at a time. Swap it; don't add a second one.
- **The Tickets MCP's `issue_update` replaces the whole label set.** Read the issue's labels first, and send all of them back with your change. Otherwise you silently drop `priority:*`, `type:*` and the other labels.
- Keep the repository's own labels (`type:*`, `area:*`, `size:*`, `status:*`) as its conventions ask; issuewright ignores them, apart from those listed above.
- Release only issues in repositories issuewright watches. Elsewhere `dispatch:ready` does nothing.

## 5. Supervising: answering and redriving

| You see | Do |
|---|---|
| `dispatch:needs-input` with a question | Answer it in a comment (the letter of an option is enough; A is the recommended one), then swap to `dispatch:ready`. The next session resumes that conversation and reads your answer |
| `dispatch:needs-input` on a `type:design` issue with green CI | Leave the merge to the person who approves designs. For changes, comment and swap to `dispatch:ready` |
| `dispatch:needs-input` after a failed or missing review | Swap to `dispatch:review` for a fresh review of the open PR |
| `dispatch:needs-input` because of a tooling failure (sandbox, token, CI infrastructure), now fixed | Comment that it was fixed, and swap back to the label it had before |
| `dispatch:needs-input` with "Production steps" | Run them yourself, comment the result, and swap to `dispatch:ready` if code work is left; otherwise close the issue |
| An issue waits and you don't know why | `issuewright status` (or `status --tree`) on the host that runs issuewright prints why each issue waits |
| Work landed outside issuewright | Close the issue as completed, so its dependents start |

Always leave the reason in a comment. The next session, and the next supervisor, know only what GitHub shows.

## Checklist before `dispatch:ready`

- [ ] Context has your evidence; nothing it needs is only in your head or behind your access.
- [ ] Goal and checkable acceptance criteria; no open decisions.
- [ ] One PR's worth, or split into sub-issues linked to an epic.
- [ ] Epic: labeled `type:epic`, with a `type:design` sub-issue.
- [ ] No production steps for the session; yours are noted for you.
- [ ] `Dependencies / Blockers` section: real blockers as issues, with `(released)` or `(deployed)` where merged isn't enough, or "None."
- [ ] Labels: priority set, other labels kept, one `dispatch:*` label.
- [ ] Public repository: no private names, hosts or customers.
