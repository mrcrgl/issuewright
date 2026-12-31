# How issuewright works

Three views of the same process: the life of one issue, what one poll does, and how the scheduler picks the next issue. The [README](../README.md) has the details behind each step.

## The life of an issue

Rounded boxes are steps, diamonds are decisions, and the label after each step is what the issue carries next. Dashed boxes are optional: the fallback auto-close (`close_done_after_secs`) and review and merge (`auto_merge`).

```mermaid
flowchart TD
    A(["You label the issue dispatch:ready"]) --> B{"Scheduler: runnable?<br/>(see Scheduling)"}
    B -- "no: waits, reason in issuewright status" --> B
    B -- "yes, slot free" --> C["issuewright claims it<br/>dispatch:running<br/>resets a slot, opens a tmux window"]
    C --> D["Session reads issue, epic, blockers"]
    D --> E{"Is the issue<br/>really an epic?"}
    E -- "yes" --> E1["Sets type:epic, links the sub-issues,<br/>asks you to release them"] --> NI
    E -- "no" --> SP{"Too big<br/>for one PR?"}
    SP -- "yes" --> SP2["Splits it, comments why:<br/>creates the parts as sub-issues<br/>same labels + dispatch:ready<br/>removes dispatch:running"]
    SP2 --> SP3["issuewright closes the session at once;<br/>the issue is now an epic"]
    SP3 --> A2(["Each part runs this flow<br/>from dispatch:ready"])
    SP -- "no" --> F{"Undeclared dependency,<br/>production step, or open decision<br/>that can't be undone?"}
    F -- "dependency" --> F1["Records its issue as a blocker,<br/>creating it if there is none<br/>dispatch:ready"] --> B
    F -- "step or decision" --> NI
    F -- "no" --> G["Implements, builds and tests what changed"]
    G --> H["git push (plain, upstream preset)<br/>PR with Closes #N"]
    H --> H1["Comments the PR link<br/>dispatch:ci"]
    H1 --> K["Stop hook after the turn<br/>sees the issue left dispatch:running<br/>and closes the window; slot freed"]
    K -. "hook couldn't decide:<br/>you close it, or<br/>close_done_after_secs elapsed" .-> K
    K --> I{"issuewright polls the PR's checks:<br/>CI green?"}
    I -- "still running" --> I
    I -- "red on a failure already handled" --> IW{"Unchanged for 15 minutes,<br/>no check running?"}
    IW -- "no" --> I
    IW -- "yes" --> NI
    I -- "red on a new failure,<br/>and a slot is free" --> I1["issuewright resumes the same conversation<br/>(another slot: transcript copied)<br/>with the failed checks; dispatch:running"]
    I1 --> I2{"Own failure,<br/>under 3 rounds?"}
    I2 -- "yes" --> I3["Reads failed logs, fixes, pushes"] --> H1
    I2 -- "no" --> NI
    I4 -- "no, and it is<br/>an epic's design" --> DS["dispatch:needs-input<br/>you merge the design PR to approve it"]
    DS -- "merged: the epic's other<br/>sub-issues can start" --> W
    DS -. "you want changes: comment,<br/>dispatch:ready" .-> A
    I -- "green, or no checks<br/>after 3 minutes" --> I4{"PR conflicts with<br/>the default branch?"}
    I4 -- "GitHub still computing it" --> I4
    I4 -- "yes, and a slot is free" --> I5["issuewright resumes the session that wrote it<br/>to rebase; dispatch:running"]
    I5 --> H1
    I4 -- "no, any other PR" --> M["issuewright comments,<br/>dispatch:review"]

    NI["dispatch:needs-input<br/>comment says why"] --> NI2(["You answer in the issue<br/>and set dispatch:ready,<br/>or pick an option in watch"]) --> A

    M --> N{"auto_merge on the repo<br/>and review app installed<br/>(or review_without_app)?"}
    N -- "no" --> O(["You review and merge the PR"])
    N -. "yes" .-> R0

    subgraph RM ["Review and merge (auto_merge)"]
        R0{"PR conflicts with the<br/>default branch by now?"} -- "no" --> R
        R["issuewright starts a reviewer session<br/>on the PR's head commit,<br/>acting as the review app<br/>(or as you: review_without_app)"] --> S{"Verdict"}
        S -- "approving review<br/>+ dispatch:approved" --> S1{"App's latest review (without the app:<br/>the sessions' latest marker)<br/>approves that commit?"}
        S1 -- "no" --> NI3
        S1 -- "yes" --> T["issuewright: gh pr merge --auto<br/>--match-head-commit, own token<br/>dispatch:merging<br/>(already green: merged at once)"]
        S -- "review requesting changes<br/>the author can fix" --> C1["dispatch:changes-requested<br/>findings on the PR and issue"]
        C1 --> C2{"Under 3 rounds, and<br/>a session to resume?"}
        C2 -- "yes, a slot is free" --> C3["issuewright resumes the session that wrote it<br/>with the review; dispatch:running"]
        C3 --> H1
        C2 -- "no" --> NI3
        S -- "review requesting changes<br/>that need a person" --> NI3["dispatch:needs-input<br/>findings on the issue"]
        S -- "fine, but other issues<br/>must land first" --> S2["Review comment, blocked-by links<br/>to those issues, dispatch:ready"]
        S -- "none, session ended" --> NI3
        T --> U{"Merge accepted?"}
        U -- "no: branch moved,<br/>auto-merge off, conflict" --> NI3
        U -- "yes" --> V["GitHub merges once<br/>required checks pass"]
        V -- "PR conflicts with<br/>the default branch" --> V1["issuewright turns auto-merge off,<br/>resumes the session that wrote it<br/>to rebase; dispatch:running"]
        V1 --> V2["Session rebases, resolves,<br/>force-pushes with lease<br/>dispatch:ci: CI, then a fresh review"]
    end

    R0 -- "yes: no review yet" --> I5
    S2 -- "waits on its blockers; then a session<br/>rebases the open PR, re-checks it" --> B
    O --> W(["PR merged, issue closed by Closes #N"])
    V --> W
    W --> X["Any window still open for the issue<br/>is closed at the next poll"]
    W --> EP{"Part of an epic, and<br/>all its sub-issues closed?"}
    EP -- "no" --> EP0(["Done"])
    EP -- "yes" --> EC["issuewright starts an epic check<br/>dispatch:running on the epic"]

    subgraph EPC ["Epic check (check_epics)"]
        EC --> EC1{"All acceptance<br/>criteria met?"}
        EC1 -- "yes" --> EC2(["Ticks them, comments evidence,<br/>closes the epic"])
        EC1 -- "no" --> EC3{"Follow-ups without a decision<br/>that can't be undone?"}
        EC3 -- "yes" --> EC4(["Creates them as dispatch:ready<br/>sub-issues; they run this flow"])
        EC3 -- "no" --> EC5(["dispatch:needs-input<br/>open criteria on the epic"])
    end
```

## One poll

At start, issuewright warns about each `auto_merge` repository without the review app (unless `review_without_app` is on, which warns if the default branch requires approvals), with "Allow auto-merge" off, or without a rule requiring checks or reviews. Then, every `poll_interval_secs`, in this order. CI fixes and reviews claim slots before new issues: finishing work beats starting it.

```mermaid
flowchart TD
    P0(["Poll"]) --> P0a["Check slots set aside as unhealthy,<br/>if due: 1, 2, 4, 8, then every 10 min;<br/>one that works is used again"]
    P0a --> P1["Snapshot: open issues with a dispatch:* label,<br/>their epics' sub-issues, blocker statuses;<br/>read again only from repositories that changed,<br/>all of them every 10 min;<br/>releases and deployed_command, if a<br/>ready issue waits for them"]
    P1 --> P2["Close finished windows<br/>issue closed or split: at once<br/>end label reached: after close_done_after_secs"]
    P2 --> P3["Free slots of ended sessions"]
    P3 --> P3a{"Ended while<br/>dispatch:running?"}
    P3a -- "yes" --> P3b["dispatch:needs-input + comment"]
    P3a -- "no" --> P4
    P3b --> P4
    P4["Merge PRs that live reviewer sessions approved"] --> P4a["Check CI of dispatch:ci PRs<br/>green: dispatch:review<br/>(an epic's design: dispatch:needs-input)<br/>green but conflicting: resume the session to rebase<br/>new failure: resume the session that pushed"]
    P4a --> P4b["Check dispatch:merging PRs<br/>conflicting: auto-merge off,<br/>resume the session to rebase"]
    P4b --> P4c["Sessions whose question waited question_timeout_secs:<br/>told to move it to GitHub and stop"]
    P4c --> P5["Start reviews (auto_merge repos<br/>with the review app installed<br/>or review_without_app)<br/>for dispatch:review issues with no session<br/>conflicting: resume the session to rebase instead"]
    P5 --> P5a["Start epic checks for epics<br/>whose sub-issues are all closed"]
    P5a --> P6["Schedule dispatch:ready issues"]
    P6 --> P7["Comment once on unresolvable blockers<br/>and on type:epic issues without sub-issues<br/>or without a design"]
    P7 --> P7e["Read the open epics' progress,<br/>label them epic"]
    P7e --> P7a["Claim free slots in scheduled order"]
    P7a --> P8["Write status.json for issuewright status"]
    P8 --> P0
```

## Scheduling

Which `dispatch:ready` issue gets the next free slot.

```mermaid
flowchart TD
    C0(["Open issue with dispatch:ready"]) --> C1{"status:blocked?"}
    C1 -- "yes" --> SK(["Skipped"])
    C1 -- "no" --> C2{"Epic?<br/>has sub-issues, or type:epic"}
    C2 -- "yes" --> SK
    C2 -- "no" --> C3{"Another dispatch:* label too?"}
    C3 -- "yes" --> SK
    C3 -- "no" --> C4{"Every blocker done?<br/>native blocked-by, and the<br/>Dependencies / Blockers section;<br/>released or deployed, if marked so"}
    C4 -- "no, or unresolvable" --> WT(["Waits"])
    C4 -- "yes" --> CD{"Sub-issue of a type:epic:<br/>its type:design sub-issue done?"}
    CD -- "no, or it has none" --> WT
    CD -- "yes, or not needed" --> C5{"Its epic started?"}
    C5 -- "yes" --> G1["Group 1, first:<br/>epic priority, epic start,<br/>issues waiting on it, sub-issue order,<br/>priority, age"]
    C5 -- "no" --> C6{"max_started_epics reached?"}
    C6 -- "yes, and it has an epic" --> WT
    C6 -- "no, or no epic" --> G2["Group 2:<br/>priority P0..P4 (none = last),<br/>issues waiting on it, age;<br/>an epic's sub-issues by issues<br/>waiting on them, then the epic's order"]
    G1 --> C7{"Free slot in its repo<br/>and under max_sessions?"}
    G2 --> C7
    C7 -- "no" --> WT
    C7 -- "yes" --> CL(["Claimed"])
```

A design is needed only under a `type:epic` parent, and not for the design issue itself or an epic without one whose implementation has already begun.

A blocker is done when it is closed as completed or, with `blocker_done = "merged_or_closed"`, when a PR that closes it has merged into its default branch. One marked `(released)` or `(deployed)` in the section must then also be contained in a published release, or in every commit the repository's `deployed_command` reports.
