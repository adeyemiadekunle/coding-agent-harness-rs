With MCP, Kestrel can use other services while it works: find a page in Notion, read an issue in Linear, or query a database. MCP (Model Context Protocol) is a standard that many services and tools support.

| A server can offer | What Kestrel does with it |
|---|---|
| Tools | The model finds the ones it needs and calls them, also from its scripts. Even a server with many tools takes up little of the model's memory |
| Skills | The model can load them, after you agree |
| Resources * | The model can list and read them, such as files or records |
| Prompts * | They become commands: `/mcp:<server>:<prompt>` |
| Images * | The model sees the images in a server's answers |
| Questions ** | A server can [ask you something](#when-a-server-asks-you) while it works |
| Changing tools ** | Kestrel uses new tools at once, and tells you and the model |

\* Needs version 0.9.1 or newer, and so does [signing in with your browser](#sign-in).\
\*\* Needs version 0.10.0 or newer.

The [demo on this site](../) runs in your browser and does not connect to MCP servers. [Install Kestrel](../docs/#install) to use them.

## Add a server

With version 0.10.0 or newer, one command adds a server and tries it:

```bash
kestrel mcp add notion --url https://mcp.notion.com/mcp
kestrel mcp add files -- npx -y @modelcontextprotocol/server-filesystem .
```

The first is on the web and has an address. The second is a program on your computer, which Kestrel starts. Both are now in your settings for all projects; `--local` writes to the project's instead. `kestrel mcp remove files` takes one out again.

You can also write it into `kestrel.toml` yourself. `kestrel doctor` shows where the files are. A server on the web:

```toml
[[mcp_servers]]
name = "notion"
url = "https://mcp.notion.com/mcp"
```

A server on your computer:

```toml
[[mcp_servers]]
name = "filesystem"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "."]
```

A few servers need more. `headers = { X-Key = "${MY_KEY}" }` sends headers to one on the web, with the value of a variable. `env = { LOG_LEVEL = "info" }` sets variables for one on your computer. It does not see your own variables that look like keys: name those it needs in `sandbox_passthrough_env`, above the first section of the file.

From version 0.11.0 on, Kestrel also uses the servers in a project's `.mcp.json`, which other agents read too, with values such as `${MY_KEY}` or `${PORT:-8080}`. If one has the same name in your settings, that one counts. Servers of the older type `sse` do not work.

Servers in a project's `kestrel.toml` or `.mcp.json` stay off until you allow them, also in your own projects, because a server is a program that can do anything you can. Read the file, then run this in the project, and again whenever you change these settings:

```bash
kestrel trust
```

Servers in your own settings file, which `kestrel doctor` shows, need no such step. Then check that it works:

```bash
kestrel mcp list
```

This shows whether each server is connected, how you are signed in, and what it offers.

### If a server is slow

Some servers on your computer can only do one thing at a time, so one slow call makes the others wait. With version 0.10.0 or newer, you can let Kestrel run more copies of such a server when it needs them:

```toml
[[mcp_servers]]
name = "search"
command = "search-mcp"
copies = 4
```

`timeout_secs = 120` gives up on a tool after two minutes. Without it, a server on your computer may take as long as it wants, and one on the web may be silent for 10 minutes.

Each copy has a memory of its own. Leave this out for a server that remembers something between calls, such as an open browser.

## Sign in

```bash
kestrel mcp login notion
```

Kestrel opens the service in your browser, where you choose what it may use. It renews the sign-in by itself. If a service has no such sign-in for Kestrel, as with GitHub, it asks for a key instead. Before version 0.9.1, Kestrel can only save a key.

| | |
|---|---|
| `kestrel mcp login notion --no-browser` | Only prints the link |
| `kestrel mcp login github --token` | Asks for a key |
| `kestrel mcp logout notion` | Removes the sign-in or key from your computer |

Sign-ins and keys are saved in the macOS Keychain, Windows Credential Manager or Linux Secret Service. If there is none, they go into an unencrypted file that only your user account can read. To take a key from an environment variable instead, add `api_key_env = "GITHUB_TOKEN"` to the server.

## Use it

Ask for what you want, and name the service:

```bash
kestrel run "Find the page about our release steps in Notion, and update RELEASING.md to match"
```

In the terminal app, type `/mcp:` to find the prompts of your servers.

## When a server asks you

A server can need something from you while one of its tools runs: which account to use, how many copies to make, or that you sign in on a page of its service. Kestrel shows you the question and the name of the server. You can always decline.

- What you answer goes to the server, not to the model. The model only sees what the tool answers.
- Kestrel shows the whole address of a page before you open it, and only opens it if you say so.
- Do not type passwords or keys into such a question. Kestrel warns you if a server seems to want one.
- The time you take does not count against `timeout_secs`.

This works in the terminal app, `kestrel repl`, `kestrel run` in a terminal, and in [your own programs](../api/#questions). From version 0.11.0 on, it also works in the chat of VS Code. Other editors can only show choices, so a server cannot ask you to type something there. In scripts nobody can answer, and the server is told so.

## What a server may do

The [mode](../docs/#what-kestrel-may-do) you choose also applies to servers:

| Mode | |
|---|---|
| `read-only` | Uses no tools or resources of servers |
| `workspace-write` | Uses them without asking (default) |
| `interactive` | Asks before each use |

So with the default mode, the model can also change things in a service, if you let it when you signed in. Use `interactive` for a service where that matters. Every call is logged in `.kestrel/audit.jsonl`.

A server gets what the model sends it, and its answers go to the company that runs your model. Only add servers that you trust.

## Use Kestrel from another app

Kestrel is also an MCP server itself. An app that can use MCP servers can then read and edit a project with Kestrel's tools, or hand it a whole task with `agent_prompt`. Many apps take settings like these:

```json
{
  "mcpServers": {
    "kestrel": {
      "command": "kestrel",
      "args": ["serve", "--mcp", "--workspace", "/path/to/project", "--mode", "read-only"]
    }
  }
}
```

With `read-only`, the app can look but not change anything. Without it, the app can edit files and run commands in the project.
