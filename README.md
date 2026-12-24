# Kestrel (`kestrel`)

A fast, zero-bloat coding agent harness written from scratch in Rust that supports **all types of LLM models** with **one way of working** (a few core tools, the rest loaded on demand), **`SKILL.md` Skills**, **TypeScript-tolerant Code Mode** (`tool_search` + `code_execute` + persistent `state` + atomic rollback), **Durable Cross-Session Memory**, **Dynamic & Parallel Subagents**, **User Declarative Custom Tools**, **Isolated Git Worktrees**, **Lazy On-Demand LSP Intelligence**, **Lifecycle Hooks & Audit Trail**, **Managed Background Tasks**, **MCP Client & Server**, **Role-Based Multi-Model Routing & Failover**, **Secret-Scrubbing OS Sandboxing**, **Full-Screen TUI + Headless Daemon + Rust SDK (`kestrel-sdk`) + WebAssembly (`kestrel-wasm`)**, and **Speed/Eval Benchmarking (`kestrel bench` & `kestrel eval`)**.

- **Cold Engine Init**: `308 µs` (`--release`)
- **Peak RSS Footprint**: `20.28 MiB` (benchmark suite) / `13.00 MiB` (`eval`)
- **Code Mode Efficiency**: **97.4% fewer input tokens** and **13.70x projected speedup** compared with single tool calls in the scripted benchmark, whose tasks suit scripts (real tasks vary)
- **Tests**: 240+ offline workspace unit, integration, security, CLI & doc-tests passing with zero external network dependencies

---

## Quick Install

```bash
# 1. One-line SHA-256 verified installer (macOS ARM64/Intel & Linux x86_64)
curl -fsSL https://raw.githubusercontent.com/adeyemiadekunle/kestrel/main/scripts/install.sh | sh

# 2. Homebrew (macOS & Linux — prebuilt binaries on v0.6.0+ tags, or --HEAD from main)
brew install adeyemiadekunle/kestrel/kestrel
# Or build from main prior to a tagged release:
brew install --HEAD adeyemiadekunle/kestrel/kestrel

# 3. Cargo (all platforms, from source; the `kestrel` crate on crates.io is a different project)
cargo install --git https://github.com/adeyemiadekunle/kestrel kestrel-code

# 4. WebAssembly (browsers & Edge runtimes), from a checkout
./scripts/build-wasm-npm.sh

# 5. Official Node.js / TypeScript & Python SDKs (not on npm / PyPI yet)
npm install ./sdks/node   # from a checkout
pip install "git+https://github.com/adeyemiadekunle/kestrel#subdirectory=sdks/python"
```

Prebuilt release archives (`aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`, and `kestrel-wasm`) plus `SHA256SUMS.txt` are published automatically on every `v*.*.*` tag via [`.github/workflows/release.yml`](.github/workflows/release.yml).

---

## Architecture Design

### System Overview (Layered Architecture)

```text
+---------------------------------------------------------------------------------------------------+
|                                       INTERFACES LAYER                                            |
|  Interactive TUI / REPL (`kestrel`) | Headless CLI (`run`, `exec-code`, `bench`, `eval`, `demo`)  |
|  Daemon (`kestrel serve --stdio | --mcp | --http 127.0.0.1:7788`)  |  Rust SDK (`kestrel-sdk`)     |
+---------------------------------------------------------------------------------------------------+
                                                 |
                                                 v
+---------------------------------------------------------------------------------------------------+
|                                 AGENT CORE & MULTI-MODEL ROUTER                                   |
|  AgentHarness (Step Loop, Parallel Read-Only Tools, Retry/Loop-Breaker, EventSink)                |
|  ModelRouter  (Planner Tier -> Executor Tier -> Fast Tier [Compaction/Explore] + Failover Chain)  |
|  Session & Context (JSON Persistence, Compaction) | Durable MemoryStore | CheckpointManager       |
+---------------------------------------------------------------------------------------------------+
         |                                                                     |
         v (LLM Turns)                                                         v (Tool / Code Exec)
+---------------------------------------------------+   +-------------------------------------------+
|      UNIVERSAL LLM NORMALIZATION & WIRE LAYER     |   |      CODE MODE & TOOL EXECUTION LAYER     |
|                                                   |   |                                           |
|  ModelSpec & ModelCapabilities Inference          |   |  Few core tools, the rest on demand       |
|  normalize.rs (MergeFirstUser, Strict Turns,      |   |  ToolCatalog (Okapi BM25 + Regex Search)  |
|    Temp/Thinking/Vision Adaptation)               |   |                                           |
|  react_xml.rs (<think>, <tool_call>, <code_mode>) |   |  CodeModeVm (TS-tolerant Lexer/AST/Eval,  |
|                                                   |   |    Destructuring, Spread, /regex/,        |
|  Provider Adapters:                               |   |    parallel(), persistent `state`,        |
|   - OpenAI Chat & Compatible (DeepSeek/Groq/vLLM) |   |    Fuel/Timeout Guards, Atomic Savepoint) |
|   - OpenAI Responses (/v1/responses)              |   |                                           |
|   - Anthropic Messages (Thinking + Signatures)    |   |  Built-in Tools + User Custom Tools:      |
|   - Google Gemini (Schema Sanitizer + Signatures) |   |   fs/patch, list/glob/grep, bash, plan,   |
|   - Ollama Native (NDJSON)                        |   |   dynamic/parallel subagents, memory_*,   |
|   - Command (`cmd://`) & Offline Mock (`mock://`) |   |   repo_map, diagnostics, [[custom_tools]] |
|                                                   |   |  McpClient Bridge (stdio / HTTP MCP)      |
|  Hybrid Transport (TcpStream http + curl https)   |   |  WorkspacePolicy + SandboxMode            |
+---------------------------------------------------+   +-------------------------------------------+
```

### Component Flow (`flowchart TD`)

```mermaid
flowchart TD
    User["User / IDE / CI / MCP Client"] --> Interface["CLI / REPL / Daemon (stdio, MCP, HTTP+SSE)"]
    Interface --> Harness["AgentHarness + ModelRouter"]
    Harness --> Planner["Optional Planner Tier (Architect Plan)"]
    Planner --> Executor["Executor Tier (with Failover Chain)"]
    Executor --> Norm["normalize.rs + ModelCapabilities"]
    Norm --> Wire["6 Provider Adapters + Auto XML/CodeMode Fallback"]
    Wire --> Harness

    Harness --> CodeTools["Core tools + tool_search (BM25) + code_execute (CodeModeVm)"]
    CodeTools --> Savepoint["CheckpointManager Savepoint (atomic / dry_run)"]
    CodeTools --> Catalog["ToolCatalog (Built-in + Deferred MCP Tools)"]
    Catalog --> Intel["repo_map + diagnostics"]
    Catalog --> Coding["fs_tools + search_tools + bash + subagent"]
    Catalog --> McpBridge["McpClient (stdio / HTTP JSON-RPC)"]
    Coding --> Sandbox["WorkspacePolicy + SandboxMode (EnvScrub / sandbox-exec / bwrap)"]
```

### Single-Turn Code Mode Execution Sequence (`sequenceDiagram`)

```mermaid
sequenceDiagram
    participant U as User / Caller
    participant H as AgentHarness
    participant P as Planner LLM (Optional)
    participant E as Executor LLM
    participant VM as CodeModeVm + Savepoint
    participant T as ToolCatalog / MCP / Sandbox

    U->>H: run_prompt(task)
    opt Planner configured
        H->>P: Generate concise 3-5 step plan
        P-->>H: Architect plan
    end
    H->>E: CompletionRequest (schemas of the core and loaded tools)
    E-->>H: code_execute(ts_script, atomic=true)
    H->>VM: begin_savepoint() + execute(ts_script)
    VM->>T: tools.repo_map() / search_tools() / parallel([...]) / tools.edit_file() / tools.diagnostics()
    T-->>VM: Intermediate outputs (stay inside VM memory)
    alt Script succeeds
        VM->>VM: commit_savepoint() + persist Session.vm_state
        VM-->>H: Compact return value + logs
    else Script fails or assert() triggers
        VM->>VM: rollback_savepoint() (files & vm_state restored)
        VM-->>H: Error + rollback summary for self-correction
    end
    H->>E: ToolResult (compact summary)
    E-->>H: Final verified response
    H-->>U: Reply + TokenUsage
```

### Repository Module Map

| Path | Responsibility |
| :--- | :--- |
| [src/main.rs](src/main.rs) | CLI entrypoint dispatching `tui`, `repl`, `run`, `auth`, `models`, `memory`, `tools`, `doctor`, `demo`, `sessions`, `bench`, `exec-code`, `serve`, and `eval` |
| [src/agent.rs](src/agent.rs) | Core `AgentHarness` loop, `HarnessEvent` stream, durable memory recall injection, parallel read-only tools, loop-breaker, retries, and dynamic/parallel subagent spawner |
| [src/memory.rs](src/memory.rs) | Atomic cross-session `MemoryStore` (`<workspace>/.kestrel/memory.json` + global config, with legacy `.harness` fallback) with BM25 + importance recall |
| [src/router.rs](src/router.rs) | `ModelRouter` (`Planner` / `Executor` / `Fast`) and automatic failover across fallback models |
| [src/codemode/](src/codemode/mod.rs) | Tool guide for the model, `ToolCatalog` Okapi BM25/Regex search, `CodeExecuteTool`, and TypeScript-tolerant `CodeModeVm` |
| [src/intel/](src/intel/mod.rs) | Multi-language reference-ranked `repo_map` and compiler `diagnostics` primitive |
| [src/mcp/mod.rs](src/mcp/mod.rs) | `McpClient` (`stdio` and `HTTP`) bridging external MCP servers into `ToolCatalog` |
| [src/mcp/skills.rs](src/mcp/skills.rs) | Skills of MCP servers, checked against their listed digests |
| [skills/](skills) | The skills that come with Kestrel |
| [src/server.rs](src/server.rs) | `kestrel serve` implementations (`serve_mcp_stdio`, `serve_jsonrpc_stdio`, `handle_http_daemon_request` / `serve_http`) |
| [src/sandbox.rs](src/sandbox.rs) | Secret env scrubbing + OS kernel sandboxing (`sandbox-exec` / `bwrap`) with nested-sandbox detection |
| [src/policy.rs](src/policy.rs) | Workspace path confinement and `read-only` / `workspace-write` / `interactive` permission enforcement |
| [src/checkpoint.rs](src/checkpoint.rs) | Turn checkpoints (`/diff`, `/undo`) and nested transactional savepoints (`atomic`, `dry_run`) |
| [src/llm/](src/llm/mod.rs) | Canonical message types, capability inference, request normalization, XML/CodeMode extractor, transport, and 6 provider adapters |
| [src/tools/](src/tools/mod.rs) | `Tool` trait, `ToolRegistry`, built-in coding/memory/dynamic-subagent tools, and declarative user `[[custom_tools]]` (`custom_tools.rs`) |
| [src/bench.rs](src/bench.rs) & [src/eval.rs](src/eval.rs) | Paradigm & Rust micro-benchmark profiler (`kestrel bench`) and executable coding eval matrix (`kestrel eval`) |
| [tests/](tests/mcp_router_server_eval.rs) | Offline test suites: `universal_models`, `agent_harness_e2e`, `codemode_and_bench`, and `mcp_router_server_eval` |

---

## Universal LLM Model Support

Pass any model via `--model <spec>` or `KESTREL_MODEL` (with automatic fallback to legacy `HARNESS_MODEL`). Kestrel infers wire protocol and behavioral constraints automatically:

| Model Spec Example | Wire Protocol | Auth Env Var(s) | Automatic Behavioral Adaptations |
| :--- | :--- | :--- | :--- |
| `gemini/gemini-4-neon` | Google Gemini | `GEMINI_API_KEY` / `GOOGLE_API_KEY` | 1M context, `thoughtSignature`, JSON schema sanitizer, auto `thinkingBudget`/`thinkingLevel`, SSE |
| `openai/gpt-6.2-sol` | OpenAI (Responses API for GPT-6, Chat for others) | `OPENAI_API_KEY` | `developer` system role, `max_completion_tokens`, `reasoning_effort`, self-healing params |
| `openai-responses/gpt-6.3-astra` | OpenAI Responses | `OPENAI_API_KEY` | `/v1/responses`, `reasoning.effort` + summaries, `function_call_output` |
| `anthropic/claude-sonnet-5-6` | Anthropic Messages | `ANTHROPIC_API_KEY` | Ephemeral `cache_control` (system + last tool), `thinking` (adaptive on Claude 4.6+), strict alternation |
| `grok/grok-4.7` | Grok (xAI) | `XAI_API_KEY` / `GROK_API_KEY` | `api.x.ai/v1`, OpenAI Chat streaming & tools |
| `nvidia/nemotron-3.5-super-vl-120b-a12b` | NVIDIA NIM | `NVIDIA_API_KEY` / `NGC_API_KEY` | `integrate.api.nvidia.com/v1`, preserves `<org>/<model>` IDs |
| `meta/muse-spark-1.3` | Meta Model API | `META_API_KEY` / `MODEL_API_KEY` | `api.meta.ai/v1`, 1M context, OpenAI Chat streaming & tools |
| `deepseek/deepseek-flash` | DeepSeek | `DEEPSEEK_API_KEY` | `reasoning_content` round-tripping, auto XML fallback if needed |
| `ollama/qwen4:35b-a3b` | Ollama Local | *(none; `OLLAMA_HOST`)* | NDJSON streaming, object `arguments`, auto XML fallback |
| `compatible/<model>` *(or custom alias)* | OpenAI-Compatible | `LLM_API_KEY` / `API_KEY` | Any user-added endpoint via `kestrel models add` or `[profiles.*]` |
| `cmd://<command>` | Local Subprocess | *(none)* | Stdin/stdout execution using XML/CodeMode tool extraction |
| `mock://demo` / `mock://eval-solver` | Offline Mock | *(none)* | Built-in offline coding demo & 6-task eval solver |

### Connecting an API key

Run `kestrel` and pick a provider, or add a key yourself:

```bash
kestrel auth login anthropic                                # hidden prompt, or pipe the key in
kestrel auth login compatible --base-url https://my.host/v1 # a key for one particular server
kestrel auth list                                           # where each key comes from, never the key
kestrel auth logout anthropic
```

- Keys are checked with the provider, then saved in the macOS Keychain, Windows Credential Manager or, on Linux, the Secret Service keyring (needs `secret-tool`). If there is none, or `KESTREL_CREDENTIAL_STORE=file` is set, they go into an unencrypted `credentials.json` that only your user account can read.
- In a session, `/login [provider]` does the same, and the TUI asks when you choose a model that has no key.
- A provider's environment variable is used before a saved key. A saved key is only sent to the endpoint it was saved for.
- `--api-key`, `KESTREL_API_KEY` and `KESTREL_BASE_URL` apply to the main model, and to planner, fast and fallback models from the same provider. Other providers use their own keys.
- Key values in `.env` files, and keys Kestrel itself uses, are hidden from the model in tool output. This prevents accidents; it does not stop a command that encodes a key before printing it.

---

## How to Use It

### 1. Build, Inspect, and Run the Offline Demo

```bash
# Build optimized release binary (target/release/kestrel)
cargo build --release

# Run all workspace unit, integration, security & doc-tests offline
cargo test --offline --workspace

# Check environment keys, config paths, and workspace status
cargo run --offline -- doctor

# List curated & custom models, filter by provider, or add your own custom model
cargo run --offline -- models
cargo run --offline -- models --provider gemini
cargo run --offline -- models add my-qwen --spec compatible/qwen4-35b-a3b --base-url http://127.0.0.1:8080/v1
cargo run --offline -- models remove my-qwen

# Query live coding-suitable /models directly from configured providers (pass --all to include TTS/image/embed/etc.)
cargo run --offline -- models --live
cargo run --offline -- models --live gemini
cargo run --offline -- models --live nvidia --all

# Run the self-contained offline Code Mode repair demo
cargo run --offline -- demo
```

### 2. Interactive Coding Agent TUI & REPL

```bash
# Start full-screen ratatui TUI (default on interactive TTY; press F2 / Ctrl+P for Model Picker)
cargo run -- --model gemini/gemini-4-neon

# Or launch the classic line-based REPL explicitly
cargo run -- repl --model ollama/qwen4:35b-a3b
```

**REPL Slash Commands**:

| Command | Description |
| :--- | :--- |
| `/help` | Show available slash commands |
| `/model <spec>` | Hot-swap active LLM mid-session while keeping conversation history |
| `/models` | List built-in supported model families |
| `/mode <mode>` | Switch permission mode (`read-only`, `workspace-write`, `interactive`) |
| `/tool-mode <mode>` | Override wire tool strategy (`auto`, `native`, `xml`, `none`) |
| `/bench` | Run the speed & token-efficiency benchmark suite inside the REPL |
| `/plan` | Display current structured `task_plan` steps |
| `/diff` | Show file changes recorded in the last turn |
| `/undo` | Revert all file edits/creations from the last turn |
| `/compact` | Compact older conversation turns into a structured summary |
| `/tokens` | Show token usage, context size, window and compaction point |
| `/save` / `/sessions` | Save current session or list saved sessions in `.kestrel/sessions/` |
| `/clear` / `/quit` | Clear history or exit REPL |

**While the model works**, you can send it messages, line up the next one, stop it or change the model:

| Action | Full-screen TUI | REPL (macOS and Linux) | What happens |
| :--- | :--- | :--- | :--- |
| Steer | Type, then `Enter` | Type, then `Enter` | The model sees your message at its next step |
| Queue | Type, then `Tab` | `/queue <text>` | Sent when the turn ends |
| Stop | `Esc` | `Ctrl+C` or `/stop` | Ends the turn, its commands and its subagents. The conversation and finished edits stay, and `/undo` reverts the edits |
| Change model | `F2` or `/model <spec>` | `/model <spec>` | Switches when the turn ends, before queued messages are sent |

After a stop, messages that were not sent are not sent later: the TUI puts them back in the input box, and the REPL prints them. Background tasks started with `task_start` keep running.

### 3. Headless CLI Automation (`kestrel run`)

```bash
# Execute a task headlessly and save the session
cargo run -- --model openai/gpt-6.2-sol --mode workspace-write \
  run "Refactor src/lib.rs to return Result and verify with cargo test"

# Emit structured JSONL events for CI/CD pipelines and attach an image
cargo run -- --model anthropic/claude-sonnet-5-6 \
  run --image ui_bug.png --json-events "Fix the layout alignment issue"

# Resume a saved session
cargo run -- --resume sess-1700000000-12345
```

### 4. How the Model Works: One Way for Every Model

There are no execution modes to choose from. Every model starts with the same few tools: `read_file`, `write_file`, `edit_file`, `glob_files`, `grep_search`, `bash`, `code_execute` and `tool_search`.

- **More tools on demand**: all others, such as subagents, background tasks, worktrees, language servers, your custom tools and MCP tools, are listed by name. The model loads them with `tool_search`, which keeps requests small.
- **Scripts for bulk work**: `code_execute` runs a script that calls tools for many items or filters large results. Code is changed with `edit_file`.
- **Skills**: the model sees the names and descriptions of all skills and loads one with `skill_load` when a task matches. Eight come with Kestrel; add your own, or get more from plugins and MCP servers ([details](#8b-skills-skillmd-unified-plugins--custom-commands)). That also gives it the skill's folder and files, and loads the tools the skill asks for. Skills written for Claude Code work too.

#### Running scripts yourself (`kestrel exec-code`)

Run TypeScript-tolerant Code Mode scripts directly against your workspace with automatic atomic rollback (`atomic: true`) or diff preview (`--dry-run`):

```bash
# Preview changes without modifying disk (--dry-run)
cargo run --offline -- exec-code --dry-run '
  let files = tools.glob_files({ pattern: "**/*.rs" }).lines();
  return { rust_files: files.length, map: tools.repo_map({ max_tokens: 300 }) };
'

# Execute a script file
cargo run --offline -- exec-code @scripts/migrate.ts
```

Inside `code_execute`, scripts have access to:
- `tools.<name>(args)` and `call(name, args)` returning `{ ok, is_error, content }`, with string methods `.lines()`, `.split()`, `.trim()`, `.includes()`, `.match()` and `.replace()` auto-forwarded to `.content`. A failed call does not throw; it is listed in the result. `read_file` gives the exact text, without line numbers.
- `parallel([{ tool, args }, ...])` for concurrent read-only tool execution.
- `search_tools(query, limit?)` for BM25/Regex discovery over deferred tools.
- `state` persistent object across turns in the session.
- `assert(cond, msg?)` which triggers transactional savepoint rollback on failure.

#### Tests with real models

Four longer tasks, three runs each: moving 12 modules to a new API, finding and fixing planted bugs, building a command-line tool from a specification, and summarizing 40 orders that have to be looked up one by one. Each run is checked for the work itself (38 checks for the four tasks) and for house rules in the prompt, such as a folder that must not change.

| Model | Work | House rules | Steps | Minutes | Input tokens |
|---|---|---|---|---|---|
| Gemini Helium | 114/114 | 36/36 | 140 | 14 | 1.53M |
| Nemotron 3.5 Super (NVIDIA) | 112/114 | 35/36 | 217 | 42 | 2.02M |

Small models that run on your own computer work too, but are less reliable at tasks of this size.

### 5. Multi-Model Role Routing & Failover

Route high-level planning to a reasoning model, execution to a coding model, compaction/exploration to a fast model, and configure automatic failover:

```bash
cargo run -- \
  --planner-model openai/gpt-6.3-astra \
  --model anthropic/claude-sonnet-5-6 \
  --fast-model gemini/gemini-3.5-flash-lite \
  --fallback-model openai/gpt-6.2-sol \
  --fallback-model ollama/qwen4:35b-a3b \
  run "Migrate the database pool to async and verify all tests"
```

### 6. Connecting External MCP Servers & Running Headless Daemons (`kestrel serve`)

Add external MCP servers in `kestrel.toml` (see [kestrel.example.toml](kestrel.example.toml)):

```toml
[[mcp_servers]]
name = "filesystem"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "."]
```

For a server on the web, give its address, and its key if it needs one:

```toml
[[mcp_servers]]
name = "github"
url = "https://api.githubcopilot.com/mcp/"
# The key comes from `kestrel mcp login github`, or from a variable:
# api_key_env = "GITHUB_TOKEN"
# For servers that want the key in another header:
# headers = { X-Api-Key = "${ACME_KEY}" }
```

```bash
kestrel mcp login github    # auto-detects OAuth 2.1 browser sign-in or static API key
kestrel mcp list            # shows each server, auth source, and tools/skills/resources/prompts
kestrel mcp logout github
```

Saved keys and OAuth 2.1 sessions go where `kestrel auth login` puts them (the macOS Keychain, Windows Credential Manager or Linux Secret Service). Each is sent only to the address it was saved for, never unencrypted to another computer, and is hidden from the model. OAuth 2.1 supports RFC 9728 / RFC 8414 / OIDC discovery, PKCE (`S256`), Dynamic Client Registration (RFC 7591), optional `[mcp_servers.oauth]` settings (`client_id`, `client_secret_env`, `scopes`, `redirect_port`), `--oauth` / `--token` / `--no-browser` overrides, and automatic silent token refresh.

MCP resources are exposed on demand via `mcp_list_resources` and `mcp_read_resource` (with image and embedded resource support), and MCP prompts appear as `/mcp:<server>:<prompt> [args]` slash commands in the TUI (`F3` palette), REPL, JSON-RPC/HTTP daemon, and SDKs.

Programs that use the Rust SDK connect to the same servers. `.mcp_server(...)` adds one, `.connect_mcp(false)` connects to none, and `mcp_problems()` says what did not work.

Expose `kestrel` itself as a daemon:

```bash
# 1. MCP 2024-11-05 stdio server (exposes code_execute, tool_search, repo_map, diagnostics, agent_prompt)
cargo run --offline -- serve --mcp --workspace /path/to/repo

# 2. Bidirectional JSON-RPC 2.0 control plane over stdio
cargo run --offline -- serve --stdio

# 3. Local HTTP + SSE daemon
cargo run --offline -- serve --http 127.0.0.1:7788
```

Every request except `/health` needs a bearer token. The daemon prints a new one at startup, or uses `KESTREL_HTTP_TOKEN` if you set it. Requests from web pages on other origins are refused.

```bash
export KESTREL_HTTP_TOKEN="$(openssl rand -hex 32)"   # set it before starting the daemon
AUTH="Authorization: Bearer $KESTREL_HTTP_TOKEN"

curl -s http://127.0.0.1:7788/health
curl -s -H "$AUTH" http://127.0.0.1:7788/v1/codemode -d '{"code":"return tools.repo_map({ max_tokens: 400 });"}'
curl -N -H "$AUTH" -H "Accept: text/event-stream" http://127.0.0.1:7788/v1/prompt -d '{"prompt":"Check diagnostics"}'
```

#### Trusting a workspace

A repository's own `kestrel.toml` can define hooks, tools, MCP servers and other commands. They stay off, and are listed as a warning, until you have reviewed the file and run this in the workspace:

```bash
kestrel trust
```

Trust is tied to the file's contents, so any later edit turns those settings off again.

### 7. Durable Cross-Session Memory, Dynamic Subagents & Custom Tools

#### Durable Cross-Session Memory (`kestrel memory`)
Memories are atomically persisted to `<workspace>/.kestrel/memory.json` (project scope) and `~/.config/kestrel/memory.json` (global scope, automatically falling back to legacy `.harness` / `coding-agent-harness` stores), indexed with BM25 + importance, and relevant ones are added to your messages automatically:

```bash
# Save, search, list, and delete durable memories from the CLI
cargo run --offline -- memory save "Always run cargo test --offline before opening a PR" --key pr_rule --tag rust --importance 5
cargo run --offline -- memory search "cargo test"
cargo run --offline -- memory list
cargo run --offline -- memory delete pr_rule
```

Agents can also manage memory autonomously via built-in `memory_save`, `memory_search`, and `memory_delete` tools.

#### Dynamic & Parallel Subagents
Spawn specialized subagents dynamically at runtime with custom `role`, `system_prompt`, `allowed_tools`, `model`, `max_steps`, or reusable `[[subagents]]` presets from `kestrel.toml`, or fan out concurrently with `subagents_parallel`:

```ts
// Inside code_execute
const audit = tools.subagent({
  role: "Security Auditor",
  system_prompt: "Check auth handlers strictly for injection and bypasses.",
  mode: "explore",
  allowed_tools: ["read_file", "grep_search"],
  prompt: "Audit src/auth/"
});

const reports = tools.subagents_parallel({
  tasks: [
    { role: "API Reviewer", mode: "explore", prompt: "Review public API surface" },
    { role: "Perf Reviewer", mode: "explore", prompt: "Identify hot allocations" }
  ]
});
```

`explore` subagents only read. `worker` subagents can edit; give each `isolation: "worktree"` to run several at once. A worktree starts with your uncommitted work, including new files that are not ignored. With `auto_merge: true` the changes come back as commits, or as uncommitted changes if you had uncommitted work. Each step is shown while it runs, and tokens count towards the session.

#### Adding User Custom Tools (`kestrel tools`)
Extend the built-in toolset with sandboxed shell commands (`{{arg}}` single-quote escaped + `KESTREL_TOOL_ARGS_JSON` / `KESTREL_ARG_*`, plus legacy `HARNESS_*` compatibility) or HTTP(S) webhooks — merged automatically into `ToolCatalog`:

```bash
# List all built-in + custom tools
cargo run --offline -- tools

# Register a shell tool or HTTP webhook tool in kestrel.toml
cargo run --offline -- tools add deploy_preview \
  --description "Deploy a preview branch" \
  --command "./scripts/deploy.sh {{branch}}" --local

cargo run --offline -- tools add jira_lookup \
  --description "Fetch Jira issue JSON" \
  --http-url "https://jira.example.com/rest/api/3/issue/{{key}}" \
  --http-method GET --read-only

cargo run --offline -- tools remove deploy_preview --local
```

### 8. Embedding via Headless SDK (`kestrel-sdk`) & WebAssembly (`kestrel-wasm`)

#### Rust Headless SDK (`crates/kestrel-sdk`)
```rust
use kestrel_sdk::{KestrelClient, PermissionMode, ToolOutput};
use serde_json::json;

let mut sdk = KestrelClient::builder(".")
    .model("gemini/gemini-4-neon")
    .permission_mode(PermissionMode::WorkspaceWrite)
    .register_fn_tool(
        "ticket_lookup",
        "Fetch internal ticket status",
        json!({"type": "object", "properties": {"id": {"type": "string"}}}),
        true,
        |args, _| ToolOutput::ok(format!("ticket {} = open", args["id"])),
    )
    .build()?;

let turn = sdk.prompt("Inspect Cargo.toml and summarize the workspace")?;
println!("{} (cost=${:.4})", turn.reply, turn.estimated_cost_usd);
```

#### WebAssembly for Web (`crates/kestrel-wasm`)
```bash
# Compile portable core & WebAssembly bindings for browser/Edge runtimes
cargo build --target wasm32-unknown-unknown --release -p kestrel-wasm

# Or build a JS/TS ESM web bundle with wasm-pack (demo in crates/kestrel-wasm/web/index.html)
wasm-pack build crates/kestrel-wasm --target web --out-dir web/pkg
```

#### Official Node.js / TypeScript / JavaScript SDK (`sdks/node`, `@kestrel-code/sdk`)
Zero runtime dependencies (`Node.js >= 18`, ESM + CommonJS + strict TypeScript definitions) with streaming events and bidirectional JS/TS host tool callbacks callable directly from the LLM and Code Mode:

```ts
import { KestrelClient } from "@kestrel-code/sdk";

const client = await KestrelClient.connect({ workspace: ".", model: "gemini/gemini-4-neon" });
await client.registerTool(
  { name: "ticket_lookup", description: "Lookup ticket status", parameters: { type: "object", properties: { id: { type: "string" } } } },
  async ({ id }) => ({ content: `TICKET-${id}: open` })
);
for await (const ev of client.streamPrompt("/review src/lib.rs")) {
  console.log(ev);
}
await client.close();
```

While a prompt runs, `client.steer("...")` gives the model a message and `client.stop()` ends the turn. `client.prompt("...", { queue: true })` and `client.switchModel("...", { queue: true })` wait for the turn to end. Python has the same methods, called from another thread or with `AsyncKestrelClient`. Over JSON-RPC they are `session.steer`, `session.stop` and the `queue` parameter. The HTTP daemon handles one request at a time, so it has none of these.

#### Official Python SDK (`sdks/python`, `kestrel-code-sdk`)
Zero mandatory runtime dependencies (Python `3.9+` stdlib, sync `KestrelClient` + async `AsyncKestrelClient` + `KestrelHttpClient`, `py.typed`) with `@client.tool` bidirectional callbacks:

```python
from kestrel_sdk import KestrelClient

with KestrelClient(workspace=".", model="gemini/gemini-4-neon") as client:
    @client.tool(description="Lookup ticket status")
    def ticket_lookup(args: dict) -> str:
        return f"TICKET-{args['id']}: open"

    for ev in client.stream_prompt("/fix failing tests"):
        print(ev)
```

### 8b. Skills (`SKILL.md`), Unified Plugins & Custom `/commands`

**Built-in skills**, ready in every project:

| Skill | For |
|---|---|
| `debugging` | Finding the cause of a bug, and proving that it is fixed |
| `code-review` | Reviewing a change or pull request without editing it |
| `testing` | Writing tests that fit the project |
| `large-changes` | Renames, migrations and refactors across many files |
| `security-review` | Injection, missing permission checks, leaked secrets |
| `commit-and-pr` | Clean commits and pull requests, when you ask for them |
| `skill-creator` | Writing a skill of your own |
| `kestrel-setup` | Settings, models, MCP servers, plugins, tools and hooks |

**Adding tools and skills:**

| From | Tools | Skills |
|---|---|---|
| You | `kestrel tools add` or `[[custom_tools]]` | `kestrel skill new <name>`, with `--global` for all projects |
| A plugin | `[[custom_tools]]` in `kestrel-plugin.toml` | Its `skills/` folder |
| An MCP server | All its tools, as `<server>__<tool>` | All its skills, as `<server>:<skill>` |

- **Where skills are found**, first match wins: `.kestrel/skills/`, `.agents/skills/` and `.claude/skills/` in the project, plugins, the same folders of the user (`kestrel skill new --global` prints Kestrel's), and then the built-in ones. A skill of yours with the name of a built-in one replaces it.
- **Loading**: the model sees names and descriptions with your first message, and loads the rest when needed. `globs` and `triggers` in a skill load it by themselves, and `/<skill>` starts one yourself.
- **Skills of MCP servers** follow the [MCP Skills extension](https://modelcontextprotocol.io/seps/2640-skills-extension). Somebody else wrote them, so Kestrel asks before the first use in a session, or `kestrel skill trust <server>:<skill>` shows one and allows it until it changes. They never replace another skill, cannot give themselves tools, and are refused if they are not what the server listed.
- **Commands**: `kestrel skill list` shows every skill and where it comes from, `show` prints one, and `disable` and `enable` turn one off and on. In `kestrel.toml`, use `disabled_skills = ["testing"]`, or `builtin_skills = false` for none of the built-in ones.
- **Unified Plugins & Tiered SHA-256 Trust (`kestrel plugin list|search|install|remove|enable|disable|trust|new`)**: `kestrel-plugin.toml` bundles `skills/`, `commands/`, `[[custom_tools]]`, `[[hooks]]`, `[[subagents]]`, `[[mcp_servers]]`, and `[[lsp_servers]]` with `<plugin>:<name>` namespacing. Executable capabilities require explicit SHA-256 manifest trust (`trusted-plugins.json`, auto-invalidated on tamper). Supports local dirs, Git URLs (`@ref` + `#subdir` pinned in `plugins-lock.json`), and static JSON/TOML catalogs.
- **Custom `/commands` & TUI `F3` Palette**: Discover Markdown slash commands from `.kestrel/commands/`, plugins, and `~/.config/kestrel/commands/` (`$ARGUMENTS` / `$1..$N` expansion), plus 4 overridable built-in starters (`/review`, `/fix`, `/test`, `/refactor`) and the searchable `F3` / `Ctrl+K` TUI Skills & Commands Palette.

### 9. Production Capabilities: Git Worktrees, Lazy LSP, Lifecycle Hooks & Background Tasks

- **Isolated Git Worktrees & Parallel Write Workers**: Manage ephemeral branches under `.kestrel/worktrees/<id>` with `kestrel worktree list|create|diff|merge|remove`, or spawn concurrent write workers via `subagents_parallel({ tasks: [{ role: "API", mode: "worker", isolation: "worktree", auto_merge: true, prompt: "..." }] })` (conflict-free auto-merge; preserves branch & conflict diff on conflict).
- **Lazy On-Demand LSP Intelligence**: Zero-cold-start stdio JSON-RPC `LspManager` auto-detects `rust-analyzer`, `typescript-language-server`, `pyright-langserver`, `gopls`, and `clangd` (plus `[[lsp_servers]]` overrides) and exposes read-only deferred tools `lsp_definition`, `lsp_references`, `lsp_hover`, `lsp_symbols`, and `lsp_diagnostics` with graceful fallback.
- **Lifecycle Hooks, TUI Approval Modal & Audit Trail**: Configure `[[hooks]]` (`PreToolUse`, `PostToolUse`, `PrePrompt`, `TurnFinished`, `SessionStart`) with JSON stdin, exit-`2` blocking, and optional stdout `updatedInput`/`additionalContext` rewriting; interactive TUI confirmation modal (`[y]` Allow once / `[a]` Always allow / `[n]` Deny); and structured `.kestrel/audit.jsonl`.
- **Managed Background Tasks**: Run concurrent sandboxed background shells via `task_start`, `task_status`, `task_output`, `task_list`, and `task_stop` with ring-buffered + `.kestrel/tasks/<id>.log` capture, TUI `bg:N` header badge, and automatic `SIGTERM`→`SIGKILL` process-group cleanup on exit.

### 10. Benchmarking (`kestrel bench`) & Multi-Model Evaluation (`kestrel eval`)

```bash
# Compare scripts with single tool calls (6 workload rows) + 7 Rust engine micro-benchmarks
cargo run --offline --release -- bench --assert-budgets

# Run 6-task default eval suite or 4-task multi-file real-repo suite (with hidden post-run grading tests)
cargo run --offline --release -- eval --models mock://eval-solver --assert-pass
cargo run --offline --release -- eval --suite real-repo --models mock://eval-solver --report-md leaderboard.md --assert-pass

# Harder Python, TypeScript and Go tasks for real models; languages that are not installed are skipped
kestrel eval --suite polyglot --models gemini/gemini-4-neon
```

Observed `--release` benchmark & eval highlights:
- **Cold Init**: `308 µs` | **Peak RSS**: `20.28 MiB`
- **Scripts vs single tool calls** (scripted replies, no real model): `97.4%` input token reduction | `13.70x` projected E2E speedup
- **6-Task Executable Eval**: `6/6 (100.0%)` Pass@1 with scripted replies
- **Micro-Benchmarks**: `codemode_vm_parse_and_exec` (`24 µs` p50), `tool_search_bm25_1000_tools` (`25 µs` p50), `sse_stream_parser_1000_ev` (`129 µs` p50), `repo_map_index_50_files` (`506 µs` p50), `ts_codemode_vm_typed_script` (`77 µs` p50).

### 11. Configuration & Project Instructions

Config files load in priority order (with automatic backward-compatible fallback to legacy `harness.toml`, `~/.config/coding-agent-harness/`, `.harness/`, and `HARNESS_*` environment variables):
1. Built-in defaults
2. `~/.config/coding-agent-harness/harness.toml` (legacy) -> `~/.config/kestrel/kestrel.toml`
3. `./harness.toml` (legacy) -> `./kestrel.toml`
4. `--config <PATH>`
5. Environment variables (`KESTREL_MODEL`, `KESTREL_BASE_URL`, `KESTREL_API_KEY`, fallback `HARNESS_*`, provider keys: auto-loaded from `.env` if not already exported) and CLI flags

**Long tasks.** A turn can take 50 steps (`max_steps` or `--max-steps`). The model is told when 5 are left, and at the limit it reports what is done and what is left, so you can send another message to continue.

**Checked edits.** Before finishing, Kestrel checks edited Rust, TypeScript, Go and Python code with the compiler or a syntax check, and sends errors back to the model. A successful test, build or lint run by the model counts too. Set `verify_command` to run something else, such as your tests, or `verify = false` to turn this off.

**Avoiding dead ends.** Shell commands report which project files they changed, and those changes are checked like other edits. After four identical calls with the same result, Kestrel does not run the call again until something changes. After three failed commands in a row, it tells the model to try another way.

**Web access.** With `web = true` in your own config, the model can read public web pages with `web_fetch`, and search with `web_search` if `BRAVE_SEARCH_API_KEY` is set. This is off by default, because web pages can contain instructions aimed at the model. A workspace cannot turn it on until you trust it.

Long conversations are compacted automatically: old tool output is shortened, then older messages are summarized by the fast model. Your own messages stay word for word (only very long ones are shortened), and the files in use are loaded again. This starts at 200,000 tokens, or at 80% of the model's window if that is less. Change it with `compact_at_tokens` or `--compact-at`, up to that 80%. If Kestrel has a model's window wrong, set `context_window` in a profile; `kestrel models <spec>` shows both values.

Workspace rule files (`AGENTS.md`, `KESTREL.md`, `CLAUDE.md`, `.kestrel/instructions.md`, `.harness/instructions.md`) are automatically discovered and injected into the system prompt. See [kestrel.example.toml](kestrel.example.toml) and [CHANGELOG.md](CHANGELOG.md).
