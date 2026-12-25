With MCP, Kestrel can use other services while it works: find a page in Notion, read an issue in Linear, or query a database. MCP (Model Context Protocol) is a standard that many services and tools support.

| A server can offer | What Kestrel does with it |
|---|---|
| Tools | The model finds the ones it needs and calls them, also from its scripts. Even a server with many tools takes up little of the model's memory |
| Skills | The model can load them, after you agree |
| Resources * | The model can list and read them, such as files or records |
| Prompts * | They become commands: `/mcp:<server>:<prompt>` |
| Images * | The model sees the images in a server's answers |

\* Needs version 0.9.1 or newer, and so does [signing in with your browser](#sign-in).

The [demo on this site](../) runs in your browser and does not connect to MCP servers. [Install Kestrel](../docs/#install) to use them.

## Add a server

Add it to `kestrel.toml`, in the project or for all projects. `kestrel doctor` shows both places.

A server on the web has an address:

```toml
[[mcp_servers]]
name = "notion"
url = "https://mcp.notion.com/mcp"
```

A server on your computer is a program that Kestrel starts:

```toml
[[mcp_servers]]
name = "filesystem"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "."]
```

Servers in a project's `kestrel.toml` stay off until you allow them, also in your own projects, because a server is a program that can do anything you can. Read the file, then run this in the project, and again whenever you change these settings:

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
