---
name: kestrel-setup
description: Set up or change Kestrel itself, such as its settings, models, keys, MCP servers, plugins, custom tools, hooks and commands
tags: [kestrel, config, mcp, plugin, tools, hooks]
---
# Setting up Kestrel

**Settings** are in `kestrel.toml`: the user's file (`kestrel doctor` shows where) for all projects, and one in the project folder. A project's file may start programs only after the user runs `kestrel trust`. Read a file before you change it, and keep what is in it. `kestrel <command> --help` lists the options. Changes apply when Kestrel starts again.

**API keys:** the user runs `kestrel auth login <provider>` in their own terminal. Never ask for a key in the conversation, and never write one to a file.

**Models:** `kestrel models` lists them. Set `default_model = "provider/model"`.

**An MCP server** gives tools, and skills if it has them:

```toml
[[mcp_servers]]
name = "docs"
command = "npx"
args = ["-y", "some-mcp-server"]
# or, for a server on the web: url = "https://example.com/mcp"
```

If a server on the web needs a sign-in, the user runs `kestrel mcp login docs` in their own terminal. It opens the browser if the server has OAuth, and asks for a key otherwise, or with `--token`. For a key in a variable, set `api_key_env = "DOCS_TOKEN"`. `kestrel mcp list` shows whether each server works.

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

Starting a new server, plugin or hook runs somebody's program. Tell the user what it will run, and let them decide.
