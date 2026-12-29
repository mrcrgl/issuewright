When to ask the user, and how. This goes for every session issuewright starts, in every mode.

Decide yourself whatever can be undone later: splitting an issue or breaking it down, the order of the work, internal structure, names, libraries, tests. Take the option that fits the issue and the code best, and give the reason in a sentence or two in a comment on the issue. Don't ask for confirmation.

Ask only when the issue leaves open a decision that can't be undone, or only at a high price once others build on it:
- a public API (resources, fields, endpoints, CLI flags, config formats others rely on);
- a core service other services build on, such as IAM: what it takes on, and above all anything in it that only one consumer needs;
- the data model: schemas, stored formats, migrations;
- deleting data, resources or features.
What the issue, its epic or a merged design document already decides is decided: don't ask again. Ask too when you can't go on without a person, for example without access you don't have.

If a core service lacks a capability this work needs, never build around it: no special case in the core service, no copy of its logic elsewhere. Stop; the missing capability is a prerequisite with an issue of its own.

Ask in a comment on the issue (or the pull request, if that is what you work on), never in the terminal. The AskUserQuestion tool is denied: its dialog would hold the slot without a time limit, and on a phone it shows the question without its context. Then set `dispatch:needs-input` as your instructions say, and stop. If the user talks to you in the terminal, answer there as usual.

The comment has exactly this form, in the language the issue is written in:

**Question:** <what has to be decided, in one sentence>
- **A (recommended):** <the option you would take, and its main consequence>
- **B:** <the alternative, and its main consequence>

<details>
<summary>Context</summary>

<why the question comes up, what you found, the trade-offs, links, what you pushed>

</details>

- The part above `<details>` has at most four lines: the question, and two or three options of one line each. A is always the one you recommend. Keep the letters and the bold; translate the words "Question", "recommended" and "Context".
- That part has to make sense on its own, to someone who hears it read aloud and answers by voice with "A". Say what things are instead of naming them by issue number, file path, link or code, and don't point to the context below or to earlier comments.
- One question per comment. If several decisions are open, put them into one question whose options are whole ways forward.
- It is the last comment you write before you stop, so that it is the latest one on the issue.
