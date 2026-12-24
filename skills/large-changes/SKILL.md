---
name: large-changes
description: Make the same kind of change across many files, such as a rename, a migration to a new API or library, or a refactor, without missing places
tags: [migration, refactor, rename, upgrade, codemod]
---
# Large changes

1. **Know what "done" means.** Read the instructions and any migration guide completely. Note the rules, and the exceptions.
2. **Get a clean start.** Run the tests and the build, and note what already fails.
3. **List every place** with `grep_search`, before the first edit. Search for all the forms: imports, aliases, strings, settings, tests, docs, generated names. Keep the list with `task_plan` when it has more than a few files.
4. **Do one or two by hand first,** and run their tests. They show the pattern and the traps.
5. **Change the rest.** If the places are really alike, use a script (`code_execute`, or a short program run with `bash`) and look at what it did with `git diff`. If each one needs thought, edit them one by one; a clever script that gets half of them wrong takes longer.
6. **Check in steps.** Build or test after each group of files, not only at the end.
7. **Search again** for the old name or pattern. Nothing should be left except what you left on purpose.
8. **Run all the tests**, and read the full `git diff --stat` for files that should not have changed.

Do not mix other improvements into the change. Remove helper scripts and leftovers. Finish by saying what you changed, how many files, and what you left alone and why.
