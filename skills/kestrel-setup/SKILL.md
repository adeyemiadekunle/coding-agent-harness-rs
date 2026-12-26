---
name: kestrel-setup
description: Set up or change Kestrel itself, such as its settings, models, keys, MCP servers, plugins, custom tools, hooks and commands
tags: [kestrel, config, mcp, plugin, tools, hooks]
---
# Setting up Kestrel

**Settings** are in `kestrel.toml`: the user's file (`kestrel doctor` shows where) for all projects, and one in the project folder. A project's file may start programs only after the user runs `kestrel trust`. Read a file before you change it, and keep what is in it. `kestrel <command> --help` lists the options. Changes apply when Kestrel starts again.

**API keys:** the user runs `kestrel auth login <provider>` in their own terminal. Never ask for a key in the conversation, and never write one to a file.

**Models:** `kestrel models` lists them. Set `default_model = "provider/model"`.

**How much the model thinks:** `thinking_level = "high"`, or `low`, `medium`, `xhigh` or `max`, also in a profile. `/thinking <level>` changes it for one session.

**Rules of a project** go into `AGENTS.md`, and those for one folder into an `AGENTS.md` there. `@docs/style.md` in it adds another file of the project.

**When Kestrel is done or needs an answer**, it shows a notification. `notify = "bell"` leaves only the sound, and `"off"` nothing.

**Colors of the terminal**: `/theme light`, `dark`, `light-colorblind`, `dark-colorblind` or `auto`, or `theme = "light"` in the settings.

**What it costs**: `kestrel usage` shows what was used in the last 30 days, by model, project and day, and `max_cost_usd = 5` stops a session at that amount. `usage_log = false` turns off the log.

**Reports for a company** go to a collector for OpenTelemetry, without anything of the conversations. They are off without this, so set it only if the user asks. The key stays in a variable, and `kestrel doctor` shows whether it works:

```toml
[reports]
endpoint = "https://collector.example.com"
headers = { Authorization = "Bearer ${REPORTS_KEY}" }
```

**Rules of an administrator** can forbid models, commands, websites, MCP servers or plugins, whatever the user's settings say. `kestrel doctor` shows them. Only the administrator can change them: tell the user, and do not look for a way around them.

**Updates**: `kestrel update` looks for a newer version and shows how to install it. `update_check = true` tells the user about new ones once a day. **Tab completion**: `kestrel completions zsh`, `bash`, `fish` or `powershell` prints what the shell has to run, such as `eval "$(kestrel completions zsh)"` in `~/.zshrc`.

**An MCP server** gives tools, and skills if it has them. `kestrel mcp add docs -- npx -y some-mcp-server` or `kestrel mcp add docs --url https://example.com/mcp` adds one for all projects and tries it, `--local` for this project, and `kestrel mcp remove docs` removes it. In the file:

```toml
[[mcp_servers]]
name = "docs"
command = "npx"
args = ["-y", "some-mcp-server"]
# env = { LOG_LEVEL = "info" }           # more variables for the command
# or, for a server on the web: url = "https://example.com/mcp"
# headers = { X-Key = "${DOCS_KEY}" }    # with the value of a variable
```

If a server on the web needs a sign-in, the user runs `kestrel mcp login docs` in their own terminal. It opens the browser if the server has OAuth, and asks for a key otherwise, or with `--token`. For a key in a variable, set `api_key_env = "DOCS_TOKEN"`. `kestrel mcp list` shows whether each server works.

A server on this computer does not see the user's variables that look like keys, unless `sandbox_passthrough_env = ["DOCS_KEY"]` names them. `timeout_secs = 120` limits how long its tools may take.

If one slow call to a server on this computer makes the others wait, `copies = 4` lets it run up to four times. Do not set it for a server that remembers something between calls, such as an open browser.

Its tools are named `docs__<tool>` and found with `tool_search`. Its skills are named `docs:<skill>`, and Kestrel asks the user before the first use. `kestrel skill trust docs:<skill>` allows one for good.

**A plugin** is a folder with skills, commands, tools, hooks and MCP servers together: `kestrel plugin install <folder or git address>`, and then `kestrel plugin trust <name>` if it runs programs. The user should read it before trusting it.

**One tool of your own:**

```toml
[[custom_tools]]
name = "deploy_preview"
description = "Deploy a preview of a branch and return its address"
command = "./scripts/deploy-preview.sh {{branch}}"
read_only = false
```

**A command** such as `/release` is a Markdown file, `.kestrel/commands/release.md`, with `$ARGUMENTS` where the user's words go. **A skill** is described in the `skill-creator` skill.

**Turn skills off** with `kestrel skill disable <name>`, or all the built-in ones with `builtin_skills = false`.

**A command before or after each tool** is a hook:

```toml
[[hooks]]
event = "PostToolUse"
matcher = "edit_file"
command = "./scripts/format.sh"
```

Other events are `PreToolUse`, `PrePrompt`, `TurnFinished`, `SessionStart`, `SessionEnd`, `PreCompact`, `SubagentFinished`, `TaskFinished` (a background command has ended) and `PermissionRequest`. The hook gets JSON as its input. Code 2 refuses, and `{"additionalContext": "…"}` on its output adds something. For `PermissionRequest`, `{"decision": "allow"}` or `"deny"` answers in place of the user, so write such a hook only if they ask for it, and allow as little as possible.

Add `required = true` to a hook that guards something, so that nothing goes through if the hook itself fails.

**More folders**: `folders = ["../api"]` lets every session work in another folder too. The user can type `/add-dir ../api` for one session. This gives Kestrel more to change, so set it only if the user agrees.

**The sandbox** keeps commands in the project. `sandbox_writable = ["~/.gradle"]` lets them write to another folder, `sandbox_readable = ["~/.ssh"]` lets them read a folder with keys (`"~/Library/Keychains"` for the macOS Keychain), and `sandbox_localhost = true` lets tests start a server on macOS. These loosen a protection, so set them only if the user agrees.

Starting a new server, plugin or hook runs somebody's program. Tell the user what it will run, and let them decide.
