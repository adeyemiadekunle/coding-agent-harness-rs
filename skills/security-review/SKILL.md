---
name: security-review
description: Check code or a change for security problems such as injection, missing permission checks, leaked secrets and unsafe dependencies
tags: [security, vulnerability, audit, secrets]
---
# Security review

1. **Find where outside data comes in:** requests, files, environment, command line, messages, and other services. Note who can control each.
2. **Follow it to where it can do harm:**
   - **Commands and queries:** shell strings, SQL, templates or `eval` built from input. Use argument lists and parameters.
   - **Paths:** `..`, absolute paths and links that leave the intended folder
   - **Addresses:** requests to an address the user chooses, which can reach internal services
   - **Pages:** input shown as HTML without escaping
   - **Objects:** unsafe loading (`pickle`, YAML with types), sizes and loops without a limit
3. **Check who may do what.** Every action needs a check on the server, for this user and this item, not only that somebody is signed in. Try the id of another user.
4. **Look for secrets** in code, settings, logs, error messages and git history. Never print a secret you find: name the file and line only.
5. **Check the basics:** random values for tokens from a secure source, passwords with a slow hash, certificates verified, cookies protected, errors that give nothing away.
6. **Check dependencies** with the project's own tool, such as `npm audit`, `cargo audit` or `pip-audit`, if it is installed.

**Report** only what you could follow from the input to the harm. For each: how serious, `file:line`, how somebody would use it, and the fix. List separately what you suspect but could not confirm.

Work on this project only. Do not try anything against running or outside systems. Do not change code unless you were asked to.
