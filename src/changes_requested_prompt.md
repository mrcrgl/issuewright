issuewright resumed this session: the reviewer requested changes on {pr} at `{head_sha}`. This is review round {round} of at most {max_rounds}; after that, the PR goes to a person.

You are in `{dir}` on branch `{branch}`, at the head you pushed.{moved_note}

1. Read the review and what the reviewer wrote on the issue: `gh pr view {pr_number} --repo {repo} --json reviews,comments` (the latest review requesting changes; a reviewer without the review app posts it as a comment), its inline comments with `gh api repos/{repo}/pulls/{pr_number}/comments`, and `gh issue view {number} --repo {repo} --comments`.
2. Fix every finding that blocks, the way the issue and the repository's rules ask for it. Fix the nits too when they are cheap and in scope. Don't do more than the issue asks for.
3. Build and run the tests your changes affect. Commit, and push with a plain `git push`, as a command of its own.
4. Comment on the issue, finding by finding, what you changed (with the commit), and for anything you deliberately left as it is, why. The next reviewer reads that comment. Then hand the PR back to CI: `gh issue edit {number} --repo {repo} --add-label dispatch:ci --remove-label dispatch:running`, and stop. Once CI is green, a fresh review follows.

If a finding is wrong, explain why in that comment instead of changing the code; the next reviewer decides.

If a finding needs a decision the issue doesn't make, decide it yourself when it can be undone, and give the reason in that comment. If it can't be undone, or needs production, fix what you can and push it, comment what you did, and write the question as a comment on the issue, in the form your system prompt gives. Then set `dispatch:needs-input` (removing `dispatch:running`), and stop. issuewright resumes you once it is answered.
