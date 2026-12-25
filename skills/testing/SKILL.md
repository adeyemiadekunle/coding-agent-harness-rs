---
name: testing
description: Add or improve automated tests for existing code, a new feature or a fixed bug
tags: [tests, unit, integration, coverage]
---
# Writing tests

1. **Follow the project.** Find existing tests and how they run (`package.json`, `Makefile`, CI files, the README). Use the same framework, folders, names and helpers. Do not add a new library for tests unless there is none.
2. **Run the existing tests first**, so that you know which already fail.
3. **List the behavior to check** before writing: the normal case, limits (empty, one, many, largest), invalid input, and what happens when something it depends on fails.
4. **Test what the code promises, not how it works.** Call the public function and check its result or effect. A test should survive a rewrite that keeps the behavior.
5. **Each test checks one thing** and has a name that says which. Compare with exact values you worked out yourself, not with what the code printed.
6. **Keep tests independent:** no shared files, fixed ports, real network, or current time. Use temporary folders. Replace only what is slow or outside the project.
7. **See each test fail.** Break the code for a moment (or run without the fix) and check that the test notices. Then put it back.
8. **Run the whole suite** at the end.
9. **For a web page or web app**, also use it with the `browser` tool, if you have it: do what a user would, and read the errors it reports.

If a test shows a bug in the code, do not write the test to match the bug. Fix it if that is part of the task, and report it otherwise.
