Kestrel can work inside your own programs: in a script, a service, an editor or a web page.

| You use | Install | It needs the `kestrel` program |
|---|---|---|
| [Node.js, TypeScript](#nodejs-and-typescript) | `npm install @kestrel-code/sdk` | Yes |
| [Python](#python) | `pip install kestrel-code-sdk` | Yes |
| [Rust](#rust) | `cargo add kestrel-sdk` | No |
| [Browsers](#browsers-webassembly) | `npm install @kestrel-code/wasm` | No |
| [Anything else](#any-other-language) | nothing | Yes |

## Node.js and TypeScript

<!-- include ../../sdks/node/README.md from "## Install" to "" -->

## Python

<!-- include ../../sdks/python/README.md from "## Install" to "" -->

## Rust

The crate has all of Kestrel in it, so you don't need the program.

```bash
cargo add kestrel-sdk serde_json anyhow
```

This gives the model a tool of your own. `mock://echo` is a stand-in that repeats everything it is sent, for trying this without a key. Use a name such as `anthropic/claude-sonnet-5-6` for a real model.

```rust
use kestrel_sdk::{HeadlessHarness, PermissionMode, ToolOutput};
use serde_json::json;

fn main() -> anyhow::Result<()> {
    let mut kestrel = HeadlessHarness::builder(&std::env::current_dir()?)
        .model("mock://echo")
        .permission_mode(PermissionMode::ReadOnly)
        .register_fn_tool(
            "ticket_lookup",
            "Look up a ticket by its number",
            json!({ "type": "object", "properties": { "id": { "type": "string" } } }),
            true, // changes nothing, so it runs without approval
            |args, _| ToolOutput::ok(format!("Ticket {} is open", args["id"])),
        )
        .build()?;

    let turn = kestrel.prompt("Is ticket 42 still open?")?;
    println!("{}", turn.reply);
    Ok(())
}
```

[docs.rs](https://docs.rs/kestrel-sdk) describes everything else.

## Browsers (WebAssembly)

This package is Kestrel's core: the model list, requests for each provider, tool calls, skills, and Code Mode, which runs the scripts that models write. You bring the tools and the connection to the model.

```bash
npm install @kestrel-code/wasm
```

```js
import init, { WasmHarness } from "@kestrel-code/wasm";

await init();
const kestrel = new WasmHarness();

// Models can only reach what this function gives them.
const files = { "notes.txt": "Buy milk" };
const callTool = (name, args) => files[JSON.parse(args).path] ?? "No such file";

const result = kestrel.execute_code(
  `return tools.read_file({ path: "notes.txt" }).toUpperCase();`,
  callTool,
);
console.log(JSON.parse(result));
```

The [demo on this site](../) is a whole coding agent made with it. [Its source](https://github.com/adeyemiadekunle/kestrel/tree/main/examples/wasm-vite) is a good place to start.

## Any other language

Start `kestrel serve` and connect to it:

| Command | For |
|---|---|
| `kestrel serve --stdio` | A program that starts Kestrel itself, and speaks JSON-RPC |
| `kestrel serve --http 127.0.0.1:7788` | Requests over HTTP. Each needs the token that Kestrel prints when it starts, or that you set in `KESTREL_HTTP_TOKEN` |
| `kestrel serve --mcp` | [Programs that use MCP servers](../mcp/#use-kestrel-from-another-app) |

For a single task, `kestrel run "…" --json-events` prints one line of JSON for each thing that happens.
