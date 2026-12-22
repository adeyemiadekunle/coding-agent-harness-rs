# Universal Rust Coding Agent Harness (`coding-agent-harness`)

A fast, zero-bloat coding agent harness written from scratch in Rust that supports **all types of LLM models**, **TypeScript-tolerant Code Mode** (`tool_search` + `code_execute` + persistent `state` + atomic rollback), **Durable Cross-Session Memory**, **Dynamic & Parallel Subagents**, **User Declarative Custom Tools**, **MCP Client & Server**, **Role-Based Multi-Model Routing & Failover**, **Codebase Intelligence (`repo_map` + `diagnostics`)**, **Secret-Scrubbing OS Sandboxing**, **Full-Screen TUI + Headless Daemon + Rust SDK + WebAssembly (`wasm32`)**, and **Speed/Eval Benchmarking (`harness bench` & `harness eval`)**.

- **Cold Harness Init**: `237 µs` (`--release`)
- **Peak RSS Footprint**: `16.95 MiB` (benchmark suite) / `6.38 MiB` (`eval`)
- **Code Mode Efficiency**: **98.6% input token reduction** and **15.70x projected E2E speedup** vs. Classic JSON tool-calling
- **Tests**: 77/77 offline workspace unit, integration, security, CLI & doc-tests passing with zero external network dependencies

---

## Architecture Design

### System Overview (Layered Architecture)

```text
+---------------------------------------------------------------------------------------------------+
|                                       INTERFACES LAYER                                            |
|  Interactive REPL (`harness`)  |  Headless CLI (`run`, `exec-code`, `bench`, `eval`, `demo`)      |
|  Daemon (`harness serve --stdio | --mcp | --http 127.0.0.1:7788`)  |  Embeddable Rust SDK          |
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
|  ModelSpec & ModelCapabilities Inference          |   |  ExecutionMode: Code | Hybrid | Classic   |
|  normalize.rs (MergeFirstUser, Strict Turns,      |   |  ToolCatalog (Okapi BM25 + Regex Search)  |
|    Temp/Thinking/Vision Adaptation)               |   |                                           |
|  react_xml.rs (<think>, <tool_call>, <code_mode>) |   |  CodeModeVm (TS-tolerant Lexer/AST/Eval,  |
|                                                   |   |    Destructuring, Spread, /regex/,        |
|  Provider Adapters:                               |   |    parallel(), persistent `state`,        |
|   - OpenAI Chat & Compatible (DeepSeek/Groq/vLLM) |   |    Fuel/Timeout Guards, Atomic Savepoint) |
|   - OpenAI Responses (/v1/responses)              |   |                                           |
|   - Anthropic Messages (Thinking + Signatures)    |   |  16 Built-in Tools + User Custom Tools:   |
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

    Harness -->|"ExecutionMode::Code"| CodeTools["tool_search (BM25) + code_execute (CodeModeVm)"]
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
    H->>E: CompletionRequest (only tool_search + code_execute schemas)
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
| [src/main.rs](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/main.rs) | CLI entrypoint dispatching `tui`, `repl`, `run`, `models`, `memory`, `tools`, `doctor`, `demo`, `sessions`, `bench`, `exec-code`, `serve`, and `eval` |
| [src/agent.rs](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/agent.rs) | Core `AgentHarness` loop, `HarnessEvent` stream, durable memory recall injection, parallel read-only tools, loop-breaker, retries, and dynamic/parallel subagent spawner |
| [src/memory.rs](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/memory.rs) | Atomic cross-session `MemoryStore` (`<workspace>/.harness/memory.json` + global config) with BM25 + importance recall |
| [src/router.rs](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/router.rs) | `ModelRouter` (`Planner` / `Executor` / `Fast`) and automatic failover across fallback models |
| [src/codemode/](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/codemode/mod.rs) | `ExecutionMode`, `ToolCatalog` Okapi BM25/Regex search, `CodeExecuteTool`, and TypeScript-tolerant `CodeModeVm` |
| [src/intel/](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/intel/mod.rs) | Multi-language reference-ranked `repo_map` and compiler `diagnostics` primitive |
| [src/mcp/mod.rs](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/mcp/mod.rs) | `McpClient` (`stdio` and `HTTP`) bridging external MCP servers into `ToolCatalog` |
| [src/server.rs](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/server.rs) | `harness serve` implementations (`serve_mcp_stdio`, `serve_jsonrpc_stdio`, `handle_http_daemon_request` / `serve_http`) |
| [src/sandbox.rs](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/sandbox.rs) | Secret env scrubbing + OS kernel sandboxing (`sandbox-exec` / `bwrap`) with nested-sandbox detection |
| [src/policy.rs](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/policy.rs) | Workspace path confinement and `read-only` / `workspace-write` / `interactive` / `yolo` permission enforcement |
| [src/checkpoint.rs](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/checkpoint.rs) | Turn checkpoints (`/diff`, `/undo`) and nested transactional savepoints (`atomic`, `dry_run`) |
| [src/llm/](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/llm/mod.rs) | Canonical message types, capability inference, request normalization, XML/CodeMode extractor, transport, and 6 provider adapters |
| [src/tools/](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/tools/mod.rs) | `Tool` trait, `ToolRegistry`, built-in coding/memory/dynamic-subagent tools, and declarative user `[[custom_tools]]` (`custom_tools.rs`) |
| [src/bench.rs](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/bench.rs) & [src/eval.rs](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/eval.rs) | Paradigm & Rust micro-benchmark profiler (`harness bench`) and executable coding eval matrix (`harness eval`) |
| [tests/](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/tests/mcp_router_server_eval.rs) | Offline test suites: `universal_models`, `agent_harness_e2e`, `codemode_and_bench`, and `mcp_router_server_eval` |

---

## Universal LLM Model Support

Pass any model via `--model <spec>` or `HARNESS_MODEL`. The harness infers wire protocol and behavioral constraints automatically:

| Model Spec Example | Wire Protocol | Auth Env Var(s) | Automatic Behavioral Adaptations |
| :--- | :--- | :--- | :--- |
| `gemini/gemini-3.5-flash` | Google Gemini | `GEMINI_API_KEY` / `GOOGLE_API_KEY` | 1M context, `thoughtSignature`, JSON schema sanitizer, auto `thinkingBudget`/`thinkingLevel`, SSE |
| `openai/gpt-5` / `openai/o3` | OpenAI Chat | `OPENAI_API_KEY` | `developer` system role, `max_completion_tokens`, `reasoning_effort`, self-healing params |
| `openai-responses/gpt-5-codex` | OpenAI Responses | `OPENAI_API_KEY` | `/v1/responses`, `reasoning.effort` + summaries, `function_call_output` |
| `anthropic/claude-sonnet-4-6` | Anthropic Messages | `ANTHROPIC_API_KEY` | Ephemeral `cache_control` (system + last tool), extended `thinking`, strict alternation |
| `grok/grok-4` | Grok (xAI) | `XAI_API_KEY` / `GROK_API_KEY` | `api.x.ai/v1`, OpenAI Chat streaming & tools |
| `nvidia/qwen/qwen4-35b-a3b` | NVIDIA NIM | `NVIDIA_API_KEY` / `NGC_API_KEY` | `integrate.api.nvidia.com/v1`, preserves `<org>/<model>` IDs |
| `meta/Llama-4-Maverick-17B-128E-Instruct-FP8` | Meta Llama API | `META_API_KEY` / `LLAMA_API_KEY` | `api.llama.com/compat/v1`, 1M context multimodal & coding |
| `deepseek/deepseek-reasoner` | DeepSeek | `DEEPSEEK_API_KEY` | `reasoning_content` round-tripping, auto XML fallback if needed |
| `ollama/qwen2.5-coder:32b` | Ollama Local | *(none; `OLLAMA_HOST`)* | NDJSON streaming, object `arguments`, auto XML fallback |
| `compatible/<model>` *(or custom alias)* | OpenAI-Compatible | `OPENAI_API_KEY` / `LLM_API_KEY` | Any user-added endpoint via `harness models add` or `[profiles.*]` |
| `cmd://<command>` | Local Subprocess | *(none)* | Stdin/stdout execution using XML/CodeMode tool extraction |
| `mock://demo` / `mock://eval-solver` | Offline Mock | *(none)* | Built-in offline coding demo & 6-task eval solver |

---

## How to Use It

### 1. Build, Inspect, and Run the Offline Demo

```bash
# Build optimized release binary (target/release/harness)
cargo build --release

# Run all 77 workspace unit, integration & doc-tests offline
cargo test --offline --workspace

# Check environment keys, config paths, and workspace status
cargo run --offline -- doctor

# List curated & custom models, filter by provider, or add your own custom model
cargo run --offline -- models
cargo run --offline -- models --provider gemini
cargo run --offline -- models add my-qwen --spec compatible/qwen3-coder-32b --base-url http://127.0.0.1:8080/v1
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
cargo run -- --model gemini/gemini-3.5-flash

# Or launch the classic line-based REPL explicitly
cargo run -- repl --model ollama/qwen2.5-coder:32b --execution-mode classic
```

**REPL Slash Commands**:

| Command | Description |
| :--- | :--- |
| `/help` | Show available slash commands |
| `/model <spec>` | Hot-swap active LLM mid-session while keeping conversation history |
| `/models` | List built-in supported model families |
| `/mode <mode>` | Switch permission mode (`read-only`, `workspace-write`, `interactive`, `yolo`) |
| `/codemode <mode>` | Switch execution paradigm (`code`, `hybrid`, `classic`) |
| `/tool-mode <mode>` | Override wire tool strategy (`auto`, `native`, `xml`, `none`) |
| `/bench` | Run the speed & token-efficiency benchmark suite inside the REPL |
| `/plan` | Display current structured `task_plan` steps |
| `/diff` | Show file changes recorded in the last turn |
| `/undo` | Revert all file edits/creations from the last turn |
| `/compact` | Compact older conversation turns into a structured summary |
| `/tokens` | Show token usage and context window estimate |
| `/save` / `/sessions` | Save current session or list saved sessions in `.harness/sessions/` |
| `/clear` / `/quit` | Clear history or exit REPL |

### 3. Headless CLI Automation (`harness run`)

```bash
# Execute a task headlessly and save the session
cargo run -- --model openai/gpt-4o --mode workspace-write \
  run "Refactor src/lib.rs to return Result and verify with cargo test"

# Emit structured JSONL events for CI/CD pipelines and attach an image
cargo run -- --model anthropic/claude-sonnet-4-20250514 \
  run --image ui_bug.png --json-events "Fix the layout alignment issue"

# Resume a saved session
cargo run -- --resume sess-1700000000-12345
```

### 4. Direct Code Mode Scripting (`harness exec-code`)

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
- `tools.<name>(args)` and `call(name, args)` returning `{ ok, is_error, content }` (with string methods `.lines()`, `.split()`, `.trim()`, `.includes()`, `.match()`, `.replace()` auto-forwarded to `.content`).
- `parallel([{ tool, args }, ...])` for concurrent read-only tool execution.
- `search_tools(query, limit?)` for BM25/Regex discovery over deferred tools.
- `state` persistent object across turns in the session.
- `assert(cond, msg?)` which triggers transactional savepoint rollback on failure.

### 5. Multi-Model Role Routing & Failover

Route high-level planning to a reasoning model, execution to a coding model, compaction/exploration to a fast model, and configure automatic failover:

```bash
cargo run -- \
  --planner-model openai/o3 \
  --model anthropic/claude-sonnet-4-20250514 \
  --fast-model gemini/gemini-2.5-flash \
  --fallback-model openai/gpt-4o \
  --fallback-model ollama/qwen2.5-coder:32b \
  run "Migrate the database pool to async and verify all tests"
```

### 6. Connecting External MCP Servers & Running Headless Daemons (`harness serve`)

Add external MCP servers in `harness.toml` (see [harness.example.toml](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/harness.example.toml)):

```toml
[[mcp_servers]]
name = "filesystem"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "."]
```

Expose `coding-agent-harness` itself as a daemon:

```bash
# 1. MCP 2024-11-05 stdio server (exposes code_execute, tool_search, repo_map, diagnostics, agent_prompt)
cargo run --offline -- serve --mcp --workspace /path/to/repo

# 2. Bidirectional JSON-RPC 2.0 control plane over stdio
cargo run --offline -- serve --stdio

# 3. Local HTTP + SSE daemon
cargo run --offline -- serve --http 127.0.0.1:7788
```

Example HTTP requests against `harness serve --http 127.0.0.1:7788`:

```bash
curl -s http://127.0.0.1:7788/health
curl -s http://127.0.0.1:7788/v1/codemode -d '{"code":"return tools.repo_map({ max_tokens: 400 });"}'
curl -N -H "Accept: text/event-stream" http://127.0.0.1:7788/v1/prompt -d '{"prompt":"Check diagnostics"}'
```

### 7. Durable Cross-Session Memory, Dynamic Subagents & Custom Tools

#### Durable Cross-Session Memory (`harness memory`)
Memories are atomically persisted to `<workspace>/.harness/memory.json` (project scope) and `~/.config/coding-agent-harness/memory.json` (global scope), indexed with BM25 + importance, and automatically recalled into each new session's system prompt:

```bash
# Save, search, list, and delete durable memories from the CLI
cargo run --offline -- memory save "Always run cargo test --offline before opening a PR" --key pr_rule --tag rust --importance 5
cargo run --offline -- memory search "cargo test"
cargo run --offline -- memory list
cargo run --offline -- memory delete pr_rule
```

Agents can also manage memory autonomously via built-in `memory_save`, `memory_search`, and `memory_delete` tools.

#### Dynamic & Parallel Subagents
Spawn specialized subagents dynamically at runtime with custom `role`, `system_prompt`, `allowed_tools`, `model`, `max_steps`, or reusable `[[subagents]]` presets from `harness.toml`, or fan out concurrently with `subagents_parallel`:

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

#### Adding User Custom Tools (`harness tools`)
Extend the built-in toolset with sandboxed shell commands (`{{arg}}` single-quote escaped + `HARNESS_TOOL_ARGS_JSON` / `HARNESS_ARG_*`) or HTTP(S) webhooks — merged automatically into `ToolCatalog`:

```bash
# List all built-in + custom tools
cargo run --offline -- tools

# Register a shell tool or HTTP webhook tool in harness.toml
cargo run --offline -- tools add deploy_preview \
  --description "Deploy a preview branch" \
  --command "./scripts/deploy.sh {{branch}}" --local

cargo run --offline -- tools add jira_lookup \
  --description "Fetch Jira issue JSON" \
  --http-url "https://jira.example.com/rest/api/3/issue/{{key}}" \
  --http-method GET --read-only

cargo run --offline -- tools remove deploy_preview --local
```

### 8. Embedding via Headless SDK (`harness-sdk`) & WebAssembly (`harness-wasm`)

#### Rust Headless SDK (`crates/harness-sdk`)
```rust
use harness_sdk::{ExecutionMode, HeadlessHarness, PermissionMode, ToolOutput};
use serde_json::json;

let mut sdk = HeadlessHarness::builder(".")
    .model("gemini/gemini-3.5-flash")
    .execution_mode(ExecutionMode::Code)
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

#### WebAssembly for Web (`crates/harness-wasm`)
```bash
# Compile portable core & WebAssembly bindings for browser/Edge runtimes
cargo build --target wasm32-unknown-unknown --release -p harness-wasm

# Or build a JS/TS ESM web bundle with wasm-pack (demo in crates/harness-wasm/web/index.html)
wasm-pack build crates/harness-wasm --target web --out-dir web/pkg
```

### 9. Production Capabilities: Git Worktrees, Lazy LSP, Lifecycle Hooks & Background Tasks

- **Isolated Git Worktrees & Parallel Write Workers**: Manage ephemeral branches under `.harness/worktrees/<id>` with `harness worktree list|create|diff|merge|remove`, or spawn concurrent write workers via `subagents_parallel({ tasks: [{ role: "API", mode: "worker", isolation: "worktree", auto_merge: true, prompt: "..." }] })` (conflict-free auto-merge; preserves branch & conflict diff on conflict).
- **Lazy On-Demand LSP Intelligence**: Zero-cold-start stdio JSON-RPC `LspManager` auto-detects `rust-analyzer`, `typescript-language-server`, `pyright-langserver`, `gopls`, and `clangd` (plus `[[lsp_servers]]` overrides) and exposes read-only deferred tools `lsp_definition`, `lsp_references`, `lsp_hover`, `lsp_symbols`, and `lsp_diagnostics` with graceful fallback.
- **Lifecycle Hooks, TUI Approval Modal & Audit Trail**: Configure `[[hooks]]` (`PreToolUse`, `PostToolUse`, `PrePrompt`, `TurnFinished`, `SessionStart`) with JSON stdin, exit-`2` blocking, and optional stdout `updatedInput`/`additionalContext` rewriting; interactive TUI confirmation modal (`[y]` Allow once / `[a]` Always allow / `[n]` Deny); and structured `.harness/audit.jsonl`.
- **Managed Background Tasks**: Run concurrent sandboxed background shells via `task_start`, `task_status`, `task_output`, `task_list`, and `task_stop` with ring-buffered + `.harness/tasks/<id>.log` capture, TUI `bg:N` header badge, and automatic `SIGTERM`→`SIGKILL` process-group cleanup on exit.

### 10. Benchmarking (`harness bench`) & Multi-Model Evaluation (`harness eval`)

```bash
# Run Paradigm A/B/C (classic vs hybrid vs code, 9 workload rows) + 7 Rust engine micro-benchmarks
cargo run --offline --release -- bench --assert-budgets

# Run 6-task default eval suite or 4-task multi-file real-repo suite (with hidden post-run grading tests)
cargo run --offline --release -- eval --models mock://eval-solver --modes code,classic --assert-pass
cargo run --offline --release -- eval --suite real-repo --models mock://eval-solver --modes code,classic --report-md leaderboard.md --assert-pass
```

Observed `--release` benchmark & eval highlights:
- **Cold Init**: `348 µs` | **Peak RSS**: `17.17 MiB`
- **Code Mode vs Classic**: `98.6%` input token reduction | `15.68x` projected E2E speedup
- **6-Task Executable Eval**: `6/6 (100.0%)` Pass@1 in both `code` (`12,245` input tokens) and `classic` (`34,586` input tokens)
- **Micro-Benchmarks**: `codemode_vm_parse_and_exec` (`7 µs` p50), `ts_codemode_vm_typed_script` (`42 µs` p50), `repo_map_index_50_files` (`450 µs` p50), `tool_search_bm25_1000_tools` (`23 µs` p50 / `45 µs` p95), `sse_stream_parser_1000_ev` (`91 µs` p50).

### 11. Configuration & Project Instructions

Config files load in priority order:
1. Built-in defaults
2. `~/.config/coding-agent-harness/harness.toml`
3. `./harness.toml`
4. `--config <PATH>`
5. Environment variables (`HARNESS_MODEL`, `HARNESS_BASE_URL`, `HARNESS_API_KEY`, provider keys — auto-loaded from `.env` if not already exported) and CLI flags

Workspace rule files (`AGENTS.md`, `CLAUDE.md`, `.harness/instructions.md`) are automatically discovered and injected into the system prompt. See [harness.example.toml](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/harness.example.toml) and [CHANGELOG.md](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/CHANGELOG.md).
