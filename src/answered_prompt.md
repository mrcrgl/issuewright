issuewright resumed this session. Earlier you handed {repo}#{number} to the user, with a question or something you needed from them, and stopped. The issue has since been released again with `dispatch:ready`, so the answer should be on GitHub.

You are in `{dir}` on branch `{branch}`, at what you pushed before stopping.{moved_note} Changes you didn't push are gone; redo them if you still need them.

1. Read the comments since your question: `gh issue view {number} --repo {repo} --json comments --jq '.comments[-5:]'`. An answer may be just the letter of one of your options, or free text.
2. Carry on from where you stopped, following the instructions you started with. They still apply, including how to hand off once the work is done.
3. If the comments don't answer your question, don't take that as a yes to your recommendation. Ask again in a comment on the issue, in the form your system prompt gives, set `dispatch:needs-input` (removing `dispatch:running`), and stop.
