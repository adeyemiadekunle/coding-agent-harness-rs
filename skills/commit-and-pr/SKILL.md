---
name: commit-and-pr
description: Turn finished work into clean git commits, and write a pull request, when the user asks to commit, push or open one
tags: [git, commit, push, pull request, branch]
---
# Commits and pull requests

Do only what was asked: a request to commit is not a request to push. It is a decision, though: a commit is easy to undo, so make it, and mention doubts about the code in your answer instead of asking first.

1. **Look first:** `git status`, `git diff` and `git diff --staged`, and `git log --oneline -10` for the style of the project's messages.
2. **Leave out what does not belong:** secrets, `.env` files, build results, debugging output, and changes by the user that are not part of this work. Say what you left out.
3. **Check it:** run the tests, and the formatter or linter if the project has one. If something fails, commit what was asked for anyway, unless the project forbids it, and say what fails.
4. **Stay on the current branch** for a commit. A pull request needs its own: create one if you are on the main branch.
5. **Add files by name**, not with `git add -A`, and make one commit for each separate change.
6. **Write the message:** a first line under 72 characters that says what the change does, a blank line, and then why it was needed, if that is not obvious. For several lines, use `git commit -F - <<'EOF'`.
7. **Pull request**, when asked for: push with `git push -u origin <branch>`, and use `gh pr create` if it is installed. Both need the network. Run `gh` in a command of its own, with the text as `--body-file - <<'EOF'`. Say what changed and why, how you tested it, and what a reviewer should look at. Use the project's template if there is one.

Never rewrite history that was pushed, force-push, skip hooks (`--no-verify`) or change git settings unless the user asks for exactly that. If a hook fails, fix the cause and commit again.
