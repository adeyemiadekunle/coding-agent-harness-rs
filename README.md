# Universal Rust Coding Agent Harness (`coding-agent-harness`)

A fast, zero-bloat coding agent harness written from scratch in Rust that supports **all types of LLM models**, **TypeScript-tolerant Code Mode** (`tool_search` + `code_execute` + persistent `state` + atomic rollback), **MCP Client & Server**, **Role-Based Multi-Model Routing & Failover**, **Codebase Intelligence (`repo_map` + `diagnostics`)**, **Secret-Scrubbing OS Sandboxing**, **Headless Daemon (`stdio` / `mcp` / `http`+SSE)**, and **Speed/Eval Benchmarking (`harness bench` & `harness eval`)**.

- **Cold Harness Init**: `237 µs` (`--release`)
- **Peak RSS Footprint**: `16.95 MiB` (benchmark suite) / `6.38 MiB` (`eval`)
- **Code Mode Efficiency**: **98.6% input token reduction** and **15.70x projected E2E speedup** vs. Classic JSON tool-calling
- **Tests**: 31/31 offline unit & integration tests passing with zero external network dependencies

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
|  Session & Context (JSON Persistence, Turn-Safe Compaction)  |  CheckpointManager (Savepoints)    |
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
|   - Anthropic Messages (Thinking + Signatures)    |   |  12 Built-in Tools:                       |
|   - Google Gemini (Schema Sanitizer + Signatures) |   |   fs/patch, list/glob/grep, bash, plan,   |
|   - Ollama Native (NDJSON)                        |   |   subagent, repo_map, diagnostics         |
|   - Command (`cmd://`) & Offline Mock (`mock://`) |   |                                           |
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
| [src/main.rs](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/main.rs) | CLI entrypoint dispatching `repl`, `run`, `models`, `doctor`, `demo`, `sessions`, `bench`, `exec-code`, `serve`, and `eval` |
| [src/agent.rs](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/agent.rs) | Core `AgentHarness` loop, `HarnessEvent` stream, parallel read-only tools, loop-breaker, retries, and subagent spawner |
| [src/router.rs](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/router.rs) | `ModelRouter` (`Planner` / `Executor` / `Fast`) and automatic failover across fallback models |
| [src/codemode/](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/codemode/mod.rs) | `ExecutionMode`, `ToolCatalog` Okapi BM25/Regex search, `CodeExecuteTool`, and TypeScript-tolerant `CodeModeVm` |
| [src/intel/](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/intel/mod.rs) | Multi-language reference-ranked `repo_map` and compiler `diagnostics` primitive |
| [src/mcp/mod.rs](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/mcp/mod.rs) | `McpClient` (`stdio` and `HTTP`) bridging external MCP servers into `ToolCatalog` |
| [src/server.rs](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/server.rs) | `harness serve` implementations (`serve_mcp_stdio`, `serve_jsonrpc_stdio`, `handle_http_daemon_request` / `serve_http`) |
| [src/sandbox.rs](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/sandbox.rs) | Secret env scrubbing + OS kernel sandboxing (`sandbox-exec` / `bwrap`) with nested-sandbox detection |
| [src/policy.rs](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/policy.rs) | Workspace path confinement and `read-only` / `workspace-write` / `interactive` / `yolo` permission enforcement |
| [src/checkpoint.rs](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/checkpoint.rs) | Turn checkpoints (`/diff`, `/undo`) and nested transactional savepoints (`atomic`, `dry_run`) |
| [src/llm/](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/llm/mod.rs) | Canonical message types, capability inference, request normalization, XML/CodeMode extractor, transport, and 6 provider adapters |
| [src/tools/](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/tools/mod.rs) | `Tool` trait, `ToolRegistry`, and built-in coding tools (`read_file`, `write_file`, `edit_file`, `apply_patch`, `list_dir`, `glob_files`, `grep_search`, `bash`, `task_plan`, `subagent`) |
| [src/bench.rs](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/bench.rs) & [src/eval.rs](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/src/eval.rs) | Paradigm & Rust micro-benchmark profiler (`harness bench`) and executable coding eval matrix (`harness eval`) |
| [tests/](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/tests/mcp_router_server_eval.rs) | Offline test suites: `universal_models`, `agent_harness_e2e`, `codemode_and_bench`, and `mcp_router_server_eval` |

---

## Universal LLM Model Support

Pass any model via `--model <spec>` or `HARNESS_MODEL`. The harness infers wire protocol and behavioral constraints automatically:

| Model Spec Example | Wire Protocol | Auth Env Var(s) | Automatic Behavioral Adaptations |
| :--- | :--- | :--- | :--- |
| `openai/gpt-4o` | OpenAI Chat | `OPENAI_API_KEY` | Parallel tools, vision, SSE streaming |
| `openai/o3` | OpenAI Chat | `OPENAI_API_KEY` | `developer` system role, `max_completion_tokens`, `reasoning_effort`, temperature omitted |
| `openai-responses/gpt-5-codex` | OpenAI Responses | `OPENAI_API_KEY` | `/v1/responses`, `reasoning.effort` + summaries, `function_call_output` |
| `azure/<deployment>` | Azure OpenAI | `AZURE_OPENAI_API_KEY` / `OPENAI_API_KEY` | `/openai/deployments/{id}/chat/completions`, `api-key` header, `AZURE_OPENAI_ENDPOINT` |
| `anthropic/claude-sonnet-4-20250514` | Anthropic Messages | `ANTHROPIC_API_KEY` | Ephemeral `cache_control` (system + last tool), extended `thinking`, strict alternation |
| `nvidia/<org>/<model>` | NVIDIA NIM | `NVIDIA_API_KEY` / `NGC_API_KEY` | `integrate.api.nvidia.com/v1`, preserves `<org>/<model>` IDs |
| `bedrock/<model>` | OpenAI-Compat / Gateway | `BEDROCK_API_KEY` / `OPENAI_API_KEY` | `BEDROCK_BASE_URL` routing for Bedrock gateways |
| `gemini/gemini-2.5-pro` | Google Gemini | `GEMINI_API_KEY` / `GOOGLE_API_KEY` | 1M context, `thoughtSignature`, JSON schema sanitizer, SSE |
| `deepseek/deepseek-reasoner` | OpenAI Chat | `DEEPSEEK_API_KEY` | `reasoning_content` round-tripping, auto XML fallback if needed |
| `openrouter/meta-llama/llama-3.3-70b-instruct` | OpenAI Chat | `OPENROUTER_API_KEY` | Multi-slash model ID routing |
| `groq/llama-3.3-70b-versatile` | OpenAI Chat | `GROQ_API_KEY` | High-speed OpenAI-compatible inference |
| `fireworks/<model>` / `cerebras/<model>` / `sambanova/<model>` | OpenAI Chat | `FIREWORKS_API_KEY` / `CEREBRAS_API_KEY` / `SAMBANOVA_API_KEY` | High-throughput OpenAI-compatible inference |
| `perplexity/sonar-pro` / `cohere/<model>` / `hf/<model>` | OpenAI Chat | `PERPLEXITY_API_KEY` / `COHERE_API_KEY` / `HF_TOKEN` | Web-grounded, enterprise, and Hugging Face Inference Providers |
| `ollama/qwen2.5-coder:32b` | Ollama Native | *(none; `OLLAMA_HOST`)* | NDJSON streaming, object `arguments`, auto XML fallback |
| `compatible/gemma-2-9b-it` | OpenAI-Compatible | `OPENAI_API_KEY` / `LLM_API_KEY` | `MergeFirstUser` system instructions + strict alternation |
| `cmd://llama-cli -m model.gguf -p -` | Local Subprocess | *(none)* | Stdin/stdout execution using XML/CodeMode tool extraction |
| `mock://demo` / `mock://eval-solver` | Offline Mock | *(none)* | Built-in offline coding demo & 6-task eval solver |

---

## How to Use It

### 1. Build, Inspect, and Run the Offline Demo

```bash
# Build optimized release binary (target/release/harness)
cargo build --release

# Run all 38 unit & integration tests offline
cargo test --offline

# Check environment keys, config paths, and workspace status
cargo run --offline -- doctor

# List supported provider routing patterns or inspect inferred capabilities for any model
cargo run --offline -- models
cargo run --offline -- models anthropic/claude-sonnet-4-20250514

# Query live coding-suitable /models directly from configured providers (pass --all to include TTS/image/embed/etc.)
cargo run --offline -- models --live
cargo run --offline -- models --live gemini
cargo run --offline -- models --live nvidia --all

# Run the self-contained offline Code Mode repair demo
cargo run --offline -- demo
```

### 2. Interactive Coding Agent REPL

```bash
# Start REPL with any model (Code Mode is enabled by default)
cargo run -- --model anthropic/claude-sonnet-4-20250514

# Or use a local Ollama model with classic tool calling
cargo run -- --model ollama/qwen2.5-coder:32b --execution-mode classic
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

### 7. Embedding as a Rust SDK

```rust
use coding_agent_harness::agent::{AgentConfig, AgentHarness, TerminalEventSink};
use coding_agent_harness::llm::{ClientOptions, LlmClient};
use coding_agent_harness::policy::{PermissionMode, WorkspacePolicy};
use coding_agent_harness::router::ModelRouter;
use std::path::PathBuf;
use std::sync::Arc;

let executor = Arc::new(LlmClient::from_spec("anthropic/claude-sonnet-4-20250514", ClientOptions::default()));
let fallback = Arc::new(LlmClient::from_spec("openai/gpt-4o", ClientOptions::default()));
let router = ModelRouter::new(executor).with_fallbacks(vec![fallback]);

let policy = WorkspacePolicy::new(PathBuf::from("."), PermissionMode::WorkspaceWrite)?;
let mut harness = AgentHarness::with_router(router, policy, AgentConfig::default());
let reply = harness.run_prompt("Audit src/ for panics and fix them", vec![], &TerminalEventSink::new(false))?;
```

### 8. Benchmarking (`harness bench`) & Multi-Model Evaluation (`harness eval`)

```bash
# Run Paradigm A/B/C (classic vs hybrid vs code, 9 workload rows) + 7 Rust engine micro-benchmarks
cargo run --offline --release -- bench --assert-budgets

# Run 6 real rustc --test & JSON coding tasks across models and execution modes
cargo run --offline --release -- eval --models mock://eval-solver --modes code,classic --assert-pass
```

Observed `--release` benchmark & eval highlights:
- **Cold Init**: `348 µs` | **Peak RSS**: `17.17 MiB`
- **Code Mode vs Classic**: `98.6%` input token reduction | `15.68x` projected E2E speedup
- **6-Task Executable Eval**: `6/6 (100.0%)` Pass@1 in both `code` (`12,245` input tokens) and `classic` (`34,586` input tokens)
- **Micro-Benchmarks**: `codemode_vm_parse_and_exec` (`7 µs` p50), `ts_codemode_vm_typed_script` (`42 µs` p50), `repo_map_index_50_files` (`450 µs` p50), `tool_search_bm25_1000_tools` (`23 µs` p50 / `45 µs` p95), `sse_stream_parser_1000_ev` (`91 µs` p50).

### 9. Configuration & Project Instructions

Config files load in priority order:
1. Built-in defaults
2. `~/.config/coding-agent-harness/harness.toml`
3. `./harness.toml`
4. `--config <PATH>`
5. Environment variables (`HARNESS_MODEL`, `HARNESS_BASE_URL`, `HARNESS_API_KEY`, provider keys — auto-loaded from `.env` if not already exported) and CLI flags

Workspace rule files (`AGENTS.md`, `CLAUDE.md`, `.harness/instructions.md`) are automatically discovered and injected into the system prompt. See [harness.example.toml](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/harness.example.toml) and [CHANGELOG.md](file:///Users/adeyemiadekunle/Desktop/Kunemi/coding-agent-harness/CHANGELOG.md).
