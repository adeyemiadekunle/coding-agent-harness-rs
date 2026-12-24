---
name: code-review
description: Review a change, branch or pull request for bugs, risks and missing tests, and report what matters without editing the code
tags: [review, diff, pull request, quality]
---
# Code review

1. **Get the change.** `git status` and `git diff HEAD` show uncommitted work. For a branch, find its base and use `git diff <base>...HEAD`. Include new files that git does not track yet.
2. **Learn what it is for** from the request, the commit messages and the tests.
3. **Read around the change, not only the diff.** For every function whose behavior, arguments or result changed, find its callers with `grep_search` and check that they still work.
4. **Look for, in this order:**
   - Wrong results: limits off by one, empty or missing values, wrong conditions, errors that are ignored
   - Lost or damaged data, and changes that cannot be undone
   - Security: input used in commands, queries or paths; missing permission checks; secrets in code or logs
   - Two things at once: shared state, order, locks, files left open
   - Broken promises: public functions, file formats, settings and database columns that others use
   - Missing tests for the new behavior and its failures
5. **Check each finding.** Name an input or situation that makes it go wrong, and follow the code to make sure. Run a small test if you can. Leave out what you cannot support.

**Report**, most serious first. For each finding: `file:line`, what goes wrong and when, and a short suggestion. Say which ones must be fixed before merging. Leave out matters of taste and anything a formatter or linter handles.

If you find nothing serious, say so plainly, and say what you did not check. Do not edit files unless you were asked to.
