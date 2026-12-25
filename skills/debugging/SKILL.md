---
name: debugging
description: Find the cause of a bug whose reason is not obvious, such as a crash, a wrong result, or a test that fails only sometimes, and fix it if the user wants that
tags: [bug, crash, error, flaky, regression]
---
# Debugging

1. **Reproduce it.** Find the smallest command that shows the problem, and run it. Read the whole error, starting with the first one: later errors are often caused by it. For a problem in a web page, use the `browser` tool if you have it: it also shows console errors and failed requests. If you cannot reproduce it, say so, and look for what differs (input, version, environment, order of tests).
2. **Find where it goes wrong.** Follow the wrong value back from where it shows to where it is first wrong. Read the code on that path instead of guessing. When it used to work, `git log -p -- <file>` or `git bisect run <command>` finds the change that broke it.
3. **State the cause in one sentence** that explains everything you saw. If some of it does not fit, you do not have the cause yet. Test the idea with one small experiment (a print, an assertion, a changed input) before changing the code. If the user only asked why, stop here: answer, and offer the fix.
4. **Fix the cause, not the symptom.** Do not hide it with a retry, a wider `catch`, a longer timeout, or a check for this one input. Do not change a test to match wrong behavior.
5. **Look for the same mistake elsewhere** with `grep_search`. Fix it where it is clearly the same bug, and mention the rest.
6. **Prove it.** Add a test that fails without the fix, run it, and then run the tests around it. Remove any prints you added.

**When it fails only sometimes**, run it many times in a loop to learn how often. Usual causes: tests that share files, ports or global state; code that assumes an order; time zones and dates; missing waits. Run it as many times after the fix.

**When two fixes have failed**, stop changing code. Undo them, write down what you know for certain, and go back to step 2.

Finish by saying what the cause was, what you changed, and how you checked it.
