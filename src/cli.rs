use crate::llm::capabilities::ToolCallMode;
use crate::policy::PermissionMode;
use crate::sandbox::SandboxMode;
use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliToolMode {
    Auto,
    Native,
    Xml,
    None,
}

impl From<CliToolMode> for ToolCallMode {
    fn from(v: CliToolMode) -> Self {
        match v {
            CliToolMode::Auto => ToolCallMode::Auto,
            CliToolMode::Native => ToolCallMode::Native,
            CliToolMode::Xml => ToolCallMode::PromptXml,
            CliToolMode::None => ToolCallMode::Disabled,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "kestrel",
    version,
    about = "Kestrel — Universal Rust coding agent harness with Code Mode, TUI, WASM, and Headless SDK"
)]
pub struct Cli {
    /// Model spec (e.g. openai/gpt-6.2-sol, anthropic/claude-sonnet-5-6, gemini/gemini-4-neon, ollama/qwen4:35b-a3b, cmd://..., mock://demo) or profile name
    #[arg(long, short = 'm', global = true)]
    pub model: Option<String>,

    /// Override provider base URL
    #[arg(long, global = true)]
    pub base_url: Option<String>,

    /// API key for the main model. Other programs can see it here: prefer `kestrel auth login` or KESTREL_API_KEY
    #[arg(long, global = true)]
    pub api_key: Option<String>,

    /// Target workspace directory (defaults to current directory)
    #[arg(long, short = 'w', global = true)]
    pub workspace: Option<PathBuf>,

    /// Permission mode
    #[arg(long, value_enum, global = true)]
    pub mode: Option<PermissionMode>,

    /// Has no effect any more; kept so that old scripts still run
    #[arg(
        long = "execution-mode",
        alias = "exec-mode",
        hide = true,
        global = true
    )]
    pub execution_mode: Option<String>,

    /// Sandbox mode for child shell commands
    #[arg(long, value_enum, global = true)]
    pub sandbox: Option<SandboxMode>,

    /// Optional Planner/Architect model spec
    #[arg(long, global = true)]
    pub planner_model: Option<String>,

    /// Optional Fast model spec for compaction and explore subagents
    #[arg(long, global = true)]
    pub fast_model: Option<String>,

    /// Fallback model spec(s) when primary executor fails
    #[arg(long = "fallback-model", global = true)]
    pub fallback_models: Vec<String>,

    /// Tool calling strategy
    #[arg(long, value_enum, global = true)]
    pub tool_mode: Option<CliToolMode>,

    /// Maximum agent steps per turn
    #[arg(long, global = true)]
    pub max_steps: Option<usize>,

    /// Most that this session may cost, in US dollars, as estimated from list prices
    #[arg(long, global = true, value_name = "USD", value_parser = crate::config::parse_usd)]
    pub max_cost: Option<f64>,

    /// Model that suggests code while you type in an editor, such as deepseek/deepseek-flash
    #[arg(long, global = true, value_name = "MODEL")]
    pub suggestion_model: Option<String>,

    /// Context size in tokens at which to compact the conversation (default 200000, at most 80% of the model's window)
    #[arg(long, global = true, value_name = "TOKENS")]
    pub compact_at: Option<usize>,

    /// Disable streaming output
    #[arg(long, global = true)]
    pub no_stream: bool,

    /// How much the model thinks before it answers: low, medium, high, xhigh or max. More takes
    /// longer and costs more.
    #[arg(long, global = true, value_name = "LEVEL")]
    pub thinking: Option<crate::llm::thinking::ThinkingLevel>,

    /// The same as a number of tokens, for models that take one
    #[arg(long, global = true)]
    pub thinking_budget: Option<u32>,

    /// Show model thinking deltas in terminal output
    #[arg(long, global = true)]
    pub show_thinking: bool,

    /// Path to custom kestrel.toml (or legacy harness.toml) config file
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,

    /// Work in this folder too, as in the project. Can be given several times
    #[arg(long = "add-dir", global = true, value_name = "FOLDER")]
    pub add_dirs: Vec<PathBuf>,

    /// Go on with a saved session, by its number, name or ID. Without one, shows the list to choose from
    #[arg(long, global = true, num_args = 0..=1, default_missing_value = "", value_name = "SESSION")]
    pub resume: Option<String>,

    /// Go on with the last session in this project
    #[arg(
        short = 'c',
        long = "continue",
        global = true,
        conflicts_with = "resume"
    )]
    pub continue_last: bool,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Start full-screen interactive coding agent TUI (default on TTY)
    Tui,

    /// Start classic line-based coding agent REPL
    Repl,

    /// Run a single coding prompt headlessly
    Run {
        /// What to do. Text that is piped in is added to it, and `-` takes all of it from there
        prompt: String,

        /// Attach one or more image files for vision-capable models
        #[arg(long = "image")]
        images: Vec<PathBuf>,

        /// Emit structured JSONL events to stdout
        #[arg(long)]
        json_events: bool,

        /// Answer with JSON that fits this JSON Schema, and write nothing else to stdout. Takes a
        /// file, or the schema itself
        #[arg(long, value_name = "FILE OR JSON")]
        schema: Option<String>,
    },

    /// List curated & custom models, inspect capabilities, add/remove custom models, or query live /models API
    Models {
        #[command(subcommand)]
        action: Option<ModelAction>,

        /// Optional model spec/alias to inspect, or provider name when used with --live
        spec: Option<String>,

        /// Filter catalog by provider (gemini, openai, anthropic, grok, nvidia, meta, deepseek, openrouter)
        #[arg(long)]
        provider: Option<String>,

        /// Query live model list directly from the provider's /models endpoint
        #[arg(long)]
        live: bool,

        /// Include models that do not suit coding (speech, image, music, embeddings, guards) when used with --live
        #[arg(long)]
        all: bool,
    },

    /// Decide in advance about individual commands: allow, ask or deny
    Rules {
        #[command(subcommand)]
        action: Option<RulesAction>,
    },

    /// Save, list or remove provider API keys
    Auth {
        #[command(subcommand)]
        action: AuthAction,
    },

    /// List MCP servers, and save or remove their keys
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },

    /// Diagnose API keys, config files, and workspace status
    Doctor,

    /// Show what Kestrel has used and cost on this computer, by model, project and day
    Usage {
        /// How many days to go back, with today
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=366))]
        days: u32,

        /// Only this project
        #[arg(long)]
        here: bool,

        /// Print JSON
        #[arg(long)]
        json: bool,
    },

    /// Look for a newer version of Kestrel, and show how to get it
    Update,

    /// Print what your shell needs to complete commands, flags and models with Tab
    Completions {
        #[arg(value_enum)]
        shell: crate::completions::Shell,
    },

    /// Run a self-contained offline multi-turn coding agent repair demo
    Demo,

    /// Allow this workspace's kestrel.toml and .env to run programs, loosen permissions, and set API endpoints
    Trust {
        /// Withdraw trust instead of granting it
        #[arg(long)]
        revoke: bool,
        /// Only list the settings that are waiting for trust
        #[arg(long, conflicts_with = "revoke")]
        list: bool,
    },

    /// List the saved sessions of this project, or find, name or export one
    Sessions {
        #[command(subcommand)]
        action: Option<SessionsAction>,
    },

    /// Run Code Mode vs Classic token & speed benchmarks
    Bench {
        /// Output machine-readable JSON report
        #[arg(long)]
        json: bool,

        /// Iterations for Rust engine micro-benchmarks
        #[arg(long, default_value_t = 50)]
        iterations: usize,

        /// Simulated LLM time-to-first-token (ms) for end-to-end projection
        #[arg(long, default_value_t = 350)]
        sim_ttft_ms: u64,

        /// Simulated LLM generation throughput (tokens/sec) for end-to-end projection
        #[arg(long, default_value_t = 85)]
        sim_tps: u64,

        /// Fail with non-zero exit code if SLO budgets are violated
        #[arg(long)]
        assert_budgets: bool,
    },

    /// Execute a Code Mode script directly against the workspace (inline or @file)
    ExecCode {
        /// Inline script or @path/to/script.js
        script: String,

        /// Preview changes and roll back all file writes
        #[arg(long)]
        dry_run: bool,
    },

    /// Start headless daemon (stdio JSON-RPC 2.0, MCP server, or HTTP/SSE)
    Serve {
        /// Run JSON-RPC 2.0 control plane over stdio (default)
        #[arg(long)]
        stdio: bool,

        /// Run MCP 2024-11-05 tool server over stdio
        #[arg(long)]
        mcp: bool,

        /// Run HTTP + SSE daemon on address (e.g. 127.0.0.1:7788)
        #[arg(long)]
        http: Option<String>,
    },

    /// Work inside an editor that speaks the Agent Client Protocol, such as Zed or a JetBrains IDE
    Acp,

    /// Run executable multi-model coding task evaluation matrix
    Eval {
        /// Comma-separated model specs (default: mock://eval-solver)
        #[arg(long, default_value = "mock://eval-solver")]
        models: String,

        /// Has no effect any more; kept so that old scripts still run
        #[arg(long, hide = true)]
        modes: Option<String>,

        /// Built-in suite name (`default`, `real-repo`, `polyglot`, `long`, `all`) or path to a `.toml`/`.jsonl` eval suite
        #[arg(long)]
        suite: Option<PathBuf>,

        /// Attempts per task for Pass@k scoring (default 1, max 5)
        #[arg(long, default_value_t = 1)]
        attempts: usize,

        /// Run each task this many times, also after it passed, to see how reliably it passes
        #[arg(long, conflicts_with = "attempts")]
        repeat: Option<usize>,

        /// Only these tasks of the suite, separated by commas
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,

        /// Runs at a time. More are faster, but a provider can refuse too many requests
        #[arg(long, default_value_t = 1)]
        jobs: usize,

        /// Compare with an earlier --json report, and say whether this version is better
        #[arg(long)]
        compare: Option<PathBuf>,

        /// Write a Markdown leaderboard report to this file path
        #[arg(long)]
        report_md: Option<PathBuf>,

        /// Output machine-readable JSON leaderboard
        #[arg(long)]
        json: bool,

        /// Fail with non-zero exit if any task fails
        #[arg(long)]
        assert_pass: bool,
    },

    /// Manage durable cross-session memory (workspace & global)
    Memory {
        #[command(subcommand)]
        action: Option<MemoryAction>,
    },

    /// List built-in & custom tools, or add/remove user declarative tools
    Tools {
        #[command(subcommand)]
        action: Option<ToolAction>,
    },

    /// Manage isolated Kestrel git worktrees (.kestrel/worktrees/)
    Worktree {
        #[command(subcommand)]
        action: Option<WorktreeAction>,
    },

    /// List, inspect, or scaffold SKILL.md agent skills
    Skill {
        #[command(subcommand)]
        action: Option<SkillAction>,
    },

    /// Manage unified Kestrel plugins (skills, commands, tools, hooks, subagents, MCP, LSP)
    Plugin {
        #[command(subcommand)]
        action: Option<PluginAction>,
    },
}

#[derive(Debug, Subcommand)]
pub enum AuthAction {
    /// Save an API key in the system's credential store. Reads it from a hidden prompt, or from
    /// stdin when piped. Use --base-url for a key that belongs to another endpoint
    Login {
        /// Provider: anthropic, openai, gemini, grok, nvidia, meta, deepseek, openrouter or compatible
        provider: String,

        /// Save without asking the provider whether the key works
        #[arg(long)]
        no_verify: bool,
    },

    /// Show which providers have a key and where it comes from, never the key itself
    List,

    /// Remove a provider's saved keys, or only the one for --base-url
    Logout { provider: String },
}

#[derive(Debug, Subcommand)]
pub enum McpAction {
    /// Show each MCP server in kestrel.toml, where its key comes from, and what it offers
    List,
    /// Add an MCP server to kestrel.toml, for all projects unless `--local` is given, and try it
    ///
    /// On this computer: `kestrel mcp add files -- npx -y @modelcontextprotocol/server-filesystem .`
    /// On the web: `kestrel mcp add github --url https://api.githubcopilot.com/mcp/`
    #[command(verbatim_doc_comment)]
    Add {
        /// A short name, which starts the names of its tools
        name: String,
        /// The address of a server on the web
        #[arg(long, conflicts_with = "command", required_unless_present = "command")]
        url: Option<String>,
        /// The variable that holds the key for `--url`. Without it, use `kestrel mcp login`
        #[arg(long, requires = "url")]
        api_key_env: Option<String>,
        /// A variable for the command, as NAME=VALUE. Can be given more than once
        #[arg(long, requires = "command")]
        env: Vec<String>,
        /// Write to this project's kestrel.toml instead
        #[arg(long)]
        local: bool,
        /// The command that starts a server on this computer, after `--`
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Remove an MCP server from kestrel.toml
    Remove {
        /// Server name in kestrel.toml
        name: String,
        /// Remove it from this project's kestrel.toml instead
        #[arg(long)]
        local: bool,
    },
    /// Authenticate with an HTTP MCP server (auto-detects OAuth 2.1 browser sign-in or static key)
    Login {
        /// Server name in kestrel.toml
        name: String,
        /// Save without trying the token or key against the server
        #[arg(long)]
        no_verify: bool,
        /// Force OAuth 2.1 browser sign-in instead of auto-detecting
        #[arg(long, conflicts_with = "token")]
        oauth: bool,
        /// Force static Bearer token prompt instead of auto-detecting OAuth
        #[arg(long, conflicts_with = "oauth")]
        token: bool,
        /// Print the OAuth authorization URL without opening a browser (for SSH / headless)
        #[arg(long)]
        no_browser: bool,
    },
    /// Remove the saved key or OAuth session of an MCP server
    Logout {
        /// Server name in kestrel.toml
        name: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum ModelAction {
    /// Register a custom model alias in kestrel.toml
    Add {
        /// Short alias name used with `-m <alias>` (e.g. my-qwen, local-coder)
        alias: String,

        /// Provider/model spec (e.g. compatible/qwen4-35b-a3b, gemini/gemini-4-neon, nvidia/nemotron-3.5-super-vl-120b-a12b)
        #[arg(long)]
        spec: String,

        /// Custom OpenAI-compatible or provider base URL
        #[arg(long)]
        base_url: Option<String>,

        /// Environment variable holding the API key (e.g. OPENROUTER_API_KEY, NVIDIA_API_KEY)
        #[arg(long)]
        api_key_env: Option<String>,

        /// Override context window size in tokens
        #[arg(long)]
        context_window: Option<usize>,

        /// Mark model as vision-capable
        #[arg(long)]
        vision: bool,

        /// Mark model as a reasoning model
        #[arg(long)]
        reasoning: bool,

        /// Optional description shown in `kestrel models`
        #[arg(long)]
        notes: Option<String>,

        /// Save to workspace `./kestrel.toml` instead of user config
        #[arg(long)]
        local: bool,
    },

    /// Remove a custom model alias from kestrel.toml
    Remove {
        /// Alias name to remove
        alias: String,

        /// Remove from workspace `./kestrel.toml` instead of user config
        #[arg(long)]
        local: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum MemoryAction {
    /// List durable memory entries
    List {
        /// Optional scope filter: workspace or global
        #[arg(long)]
        scope: Option<String>,
    },
    /// Save or upsert a durable memory entry
    Save {
        /// Fact, rule, or preference to remember across sessions
        content: String,
        /// Optional unique key for upsert
        #[arg(long)]
        key: Option<String>,
        /// Optional tag(s)
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// Storage scope: workspace (default) or global
        #[arg(long, default_value = "workspace")]
        scope: String,
        /// Importance 1..5 (default 3)
        #[arg(long, default_value_t = 3)]
        importance: u8,
    },
    /// Search durable memory entries using BM25
    Search {
        /// Search query
        query: String,
        /// Optional scope filter: workspace or global
        #[arg(long)]
        scope: Option<String>,
        /// Max results (default 10)
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Delete a durable memory entry by ID or key
    Delete {
        /// Memory ID or upsert key
        id_or_key: String,
        /// Optional scope filter: workspace or global
        #[arg(long)]
        scope: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ToolAction {
    /// List all built-in and user-added custom tools
    List,
    /// Register a declarative custom shell or HTTP tool alongside built-in tools
    Add {
        /// Unique tool name (e.g. deploy_preview, jira_lookup)
        name: String,
        /// Clear description for LLM discovery (BM25 tool_search)
        #[arg(long)]
        description: String,
        /// Sandboxed shell command template (supports {{arg}} interpolation & KESTREL_TOOL_ARGS_JSON)
        #[arg(long)]
        command: Option<String>,
        /// HTTP(S) webhook URL template (supports {{arg}} interpolation)
        #[arg(long)]
        http_url: Option<String>,
        /// HTTP method when using --http-url (default POST)
        #[arg(long)]
        http_method: Option<String>,
        /// Optional JSON Schema string for tool parameters
        #[arg(long)]
        schema: Option<String>,
        /// Mark tool as read-only (safe for parallel execution & read-only mode)
        #[arg(long)]
        read_only: bool,
        /// Save to workspace `./kestrel.toml` instead of user config
        #[arg(long)]
        local: bool,
    },
    /// Remove a user custom tool from kestrel.toml
    Remove {
        /// Tool name to remove
        name: String,
        /// Remove from workspace `./kestrel.toml` instead of user config
        #[arg(long)]
        local: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum WorktreeAction {
    /// List active Kestrel-managed git worktrees
    List,
    /// Create a new isolated git worktree under .kestrel/worktrees/
    Create {
        /// Optional short label for the worktree ID & branch name
        #[arg(long)]
        label: Option<String>,
        /// Base git ref/branch/commit (default HEAD)
        #[arg(long)]
        base: Option<String>,
    },
    /// Show diff of a worktree relative to HEAD
    Diff {
        /// Worktree ID (wt-...) or branch name (kestrel/wt-...)
        id: String,
    },
    /// Merge a worktree branch back into the workspace (aborts cleanly on conflict)
    Merge {
        /// Worktree ID (wt-...) or branch name (kestrel/wt-...)
        id: String,
        /// Keep the worktree and branch after a clean merge
        #[arg(long)]
        keep: bool,
    },
    /// Remove a Kestrel worktree and delete its ephemeral branch
    Remove {
        /// Worktree ID (wt-...) or branch name (kestrel/wt-...)
        id: String,
        /// Do not force removal if worktree has uncommitted changes
        #[arg(long)]
        no_force: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum SkillAction {
    /// List all skills: built-in, your own, and those of plugins and MCP servers
    List,
    /// Show metadata, bundled resources, and full SKILL.md body for a skill
    Show {
        /// Skill name
        name: String,
    },
    /// Scaffold a new SKILL.md skill directory
    New {
        /// Skill name (e.g. rust-audit, sql-migrations)
        name: String,
        /// Short description shown in <available_skills>
        #[arg(long, default_value = "")]
        description: String,
        /// Create in ~/.config/kestrel/skills/ instead of workspace .kestrel/skills/
        #[arg(long)]
        global: bool,
    },
    /// Turn a skill off in all projects
    Disable {
        /// Skill name
        name: String,
    },
    /// Turn a skill on again
    Enable {
        /// Skill name
        name: String,
    },
    /// Let Kestrel use a skill of an MCP server without asking, until the skill changes
    Trust {
        /// Skill name (`<server>:<skill>`)
        name: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum PluginAction {
    /// List all discovered plugins with scope, enabled state, capabilities, and SHA-256 trust status
    List,
    /// Search configured static JSON/TOML plugin catalogs
    Search {
        /// Optional search query
        #[arg(default_value = "")]
        query: String,
        /// Additional catalog file path or URL to search
        #[arg(long = "catalog")]
        catalogs: Vec<String>,
    },
    /// Install a plugin from a local directory or Git URL (supports @ref and #subdir)
    Install {
        /// Local directory path or Git URL (e.g. `./my-plugin`, `https://github.com/org/repo@v1#sub`)
        source: String,
        /// Install into user ~/.config/kestrel/plugins/ instead of workspace .kestrel/plugins/
        #[arg(long)]
        global: bool,
        /// Trust executable capabilities (tools, hooks, MCP, LSP) immediately upon install
        #[arg(long)]
        trust: bool,
    },
    /// Remove an installed plugin
    Remove {
        /// Plugin name to remove
        name: String,
        /// Remove from user ~/.config/kestrel/plugins/ instead of workspace .kestrel/plugins/
        #[arg(long)]
        global: bool,
    },
    /// Enable a disabled plugin
    Enable {
        /// Plugin name
        name: String,
        /// Modify user plugin state instead of workspace state
        #[arg(long)]
        global: bool,
    },
    /// Disable a plugin without removing it
    Disable {
        /// Plugin name
        name: String,
        /// Modify user plugin state instead of workspace state
        #[arg(long)]
        global: bool,
    },
    /// Explicitly trust a plugin's current kestrel-plugin.toml SHA-256 digest for executable capabilities
    Trust {
        /// Plugin name to trust
        name: String,
    },
    /// Scaffold a new plugin bundle directory with kestrel-plugin.toml, skill, and command
    New {
        /// Plugin name
        name: String,
        /// Short description
        #[arg(long, default_value = "")]
        description: String,
        /// Create in ~/.config/kestrel/plugins/ instead of workspace .kestrel/plugins/
        #[arg(long)]
        global: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum SessionsAction {
    /// Find the sessions in which all of these words were said
    Search {
        #[arg(required = true)]
        words: Vec<String>,
    },
    /// Give a session a name, which `--resume` takes too
    Rename {
        /// Its number, name or ID
        session: String,
        /// An empty one takes the name away
        name: String,
    },
    /// Write a conversation to a Markdown file
    Export {
        /// Its number, name or ID
        session: String,
        /// The new file, or `-` for the terminal. Without one, a file in this folder
        file: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum RulesAction {
    /// List the rules that apply in this project
    List,
    /// Add a rule. Without --ask or --deny, it allows the command
    Add {
        /// The whole command, or its start and a star, such as "npm install *"
        command: String,

        /// Also let the command use the network
        #[arg(long, conflicts_with_all = ["ask", "deny"])]
        network: bool,

        /// Ask before running it
        #[arg(long, conflicts_with = "deny")]
        ask: bool,

        /// Never run it
        #[arg(long)]
        deny: bool,

        /// For all your projects, not only this one
        #[arg(long)]
        everywhere: bool,
    },
    /// Remove the rule for a command
    Remove {
        /// As `kestrel rules` shows it
        command: String,
    },
}
