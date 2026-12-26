//! Headless Rust SDK for embedding `kestrel` into services,
//! CI pipelines, IDE extensions, and custom developer tools.
//!
//! Call [`confine_if_asked`] first in your `main`. On Windows there is no sandbox for commands
//! without it.

use anyhow::{Context, Result};
pub use kestrel::agent::{
    AgentConfig, AgentHarness, CollectingEventSink, EventSink, HarnessEvent, Rewound, TurnOutcome,
};
pub use kestrel::commands::{CommandRegistry, CommandSource, SlashCommand};
pub use kestrel::config::{CatalogItem, HarnessConfig, ModelProfile};
pub use kestrel::context::ContextPart;
pub use kestrel::hooks::{AuditEntry, AuditLogger, HookConfig, HookEvent, HookRunner};
pub use kestrel::intel::lsp::{LspManager, LspServerConfig};
use kestrel::intel::repo_map::build_repo_map;
pub use kestrel::llm::capabilities::{
    builtin_model_catalog, ModelCapabilities, ModelSpec, ProviderKind, ToolCallMode,
};
pub use kestrel::llm::thinking::ThinkingLevel;
pub use kestrel::llm::types::{ContentPart, TokenUsage, ToolDefinition};
pub use kestrel::llm::{list_provider_models, ClientOptions, LlmClient, RemoteModelInfo};
pub use kestrel::managed::ManagedRules;
pub use kestrel::mcp::McpServerConfig;
pub use kestrel::memory::{MemoryEntry, MemoryScope, MemoryStore};
pub use kestrel::plugins::{
    PluginManager, PluginManifest, PluginRecord, PluginScope, PluginTrustStatus,
    TrustedPluginsStore,
};
pub use kestrel::policy::{
    AnswerHandler, ApprovalHandler, PermissionMode, Question, WorkspacePolicy,
};
pub use kestrel::reports::ReportsConfig;
pub use kestrel::router::ModelRouter;
pub use kestrel::sandbox::{confine_if_asked, SandboxMode};
use kestrel::server::{handle_http_daemon_request, handle_jsonrpc_line};
pub use kestrel::session::{EarlierMessage, FoundSession, Session, SessionInfo};
pub use kestrel::skills::{SkillManager, SkillRecord, SkillSource};
pub use kestrel::suggest::{Cursor, Part, Suggestion};
pub use kestrel::tasks::{BackgroundTaskManager, BackgroundTaskState, TaskSummary};
pub use kestrel::tools::custom_tools::CustomToolConfig;
pub use kestrel::tools::subagent_tool::{SubagentPreset, SubagentSpec};
pub use kestrel::tools::{Tool, ToolContext, ToolOutput};
use kestrel::trust::WorkspaceTrust;
pub use kestrel::usage::{Amount, UsageReport, UsageRow};
pub use kestrel::worktree::{WorktreeInfo, WorktreeManager, WorktreeMergeOutcome};
use serde::Serialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Closure-backed custom host tool for ergonomic SDK registration.
pub struct FnTool<F>
where
    F: Fn(Value, &ToolContext) -> ToolOutput + Send + Sync + 'static,
{
    def: ToolDefinition,
    read_only: bool,
    func: F,
}

impl<F> FnTool<F>
where
    F: Fn(Value, &ToolContext) -> ToolOutput + Send + Sync + 'static,
{
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: Value,
        read_only: bool,
        func: F,
    ) -> Self {
        Self {
            def: ToolDefinition {
                name: name.into(),
                description: description.into(),
                parameters,
            },
            read_only,
            func,
        }
    }
}

impl<F> Tool for FnTool<F>
where
    F: Fn(Value, &ToolContext) -> ToolOutput + Send + Sync + 'static,
{
    fn definition(&self) -> ToolDefinition {
        self.def.clone()
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        (self.func)(args, ctx)
    }
}

struct CallbackSink<F: Fn(&HarnessEvent) + Send + Sync>(F);

impl<F: Fn(&HarnessEvent) + Send + Sync> EventSink for CallbackSink<F> {
    fn on_event(&self, event: &HarnessEvent) {
        (self.0)(event);
    }
}

/// Structured result of a headless prompt turn.
#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct TurnResult {
    pub reply: String,
    pub model: String,
    pub turns_completed: usize,
    pub usage: TokenUsage,
    pub estimated_cost_usd: f64,
    /// Whether the model finished, or why it had to stop.
    pub outcome: TurnOutcome,
    /// The answer to [`HeadlessHarness::prompt_for_json`].
    pub answer: Option<Value>,
    pub events: Vec<HarnessEvent>,
}

type AnswerFn = Box<dyn Fn(&Question) -> Option<String> + Send + Sync>;

/// Fluent builder for constructing an embedded `HeadlessHarness` (also aliased as `KestrelClientBuilder`).
pub type KestrelClientBuilder = HeadlessHarnessBuilder;
/// Idiomatic Kestrel alias for [`HeadlessHarness`].
pub type KestrelClient = HeadlessHarness;

/// Fluent builder for constructing an embedded `HeadlessHarness`.
pub struct HeadlessHarnessBuilder {
    workspace: PathBuf,
    config_path: Option<PathBuf>,
    model: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    tool_mode: Option<ToolCallMode>,
    permission_mode: Option<PermissionMode>,
    sandbox_mode: Option<SandboxMode>,
    max_steps: Option<usize>,
    max_cost_usd: Option<f64>,
    folders: Vec<PathBuf>,
    suggestion_model: Option<String>,
    compact_at_tokens: Option<usize>,
    stream: Option<bool>,
    thinking_level: Option<ThinkingLevel>,
    thinking_budget_tokens: Option<u32>,
    planner_model: Option<String>,
    fast_model: Option<String>,
    fallback_models: Vec<String>,
    custom_tools: Vec<Arc<dyn Tool>>,
    subagent_presets: Vec<SubagentPreset>,
    skill_dirs: Vec<PathBuf>,
    mcp_servers: Vec<McpServerConfig>,
    connect_mcp: bool,
    plugin_dirs: Vec<PathBuf>,
    trust_store_path: Option<PathBuf>,
    trust_workspace: bool,
    note_usage: bool,
    on_question: Option<AnswerFn>,
}

impl HeadlessHarnessBuilder {
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            config_path: None,
            model: None,
            base_url: None,
            api_key: None,
            tool_mode: None,
            permission_mode: None,
            sandbox_mode: None,
            max_steps: None,
            max_cost_usd: None,
            folders: Vec::new(),
            suggestion_model: None,
            compact_at_tokens: None,
            stream: None,
            thinking_level: None,
            thinking_budget_tokens: None,
            planner_model: None,
            fast_model: None,
            fallback_models: Vec::new(),
            custom_tools: Vec::new(),
            subagent_presets: Vec::new(),
            skill_dirs: Vec::new(),
            mcp_servers: Vec::new(),
            connect_mcp: true,
            plugin_dirs: Vec::new(),
            trust_store_path: None,
            trust_workspace: false,
            note_usage: false,
            on_question: None,
        }
    }

    pub fn config_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.config_path = Some(path.into());
        self
    }

    pub fn model(mut self, spec: impl Into<String>) -> Self {
        self.model = Some(spec.into());
        self
    }

    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = Some(url.into());
        self
    }

    pub fn api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
    }

    pub fn tool_mode(mut self, mode: ToolCallMode) -> Self {
        self.tool_mode = Some(mode);
        self
    }

    pub fn permission_mode(mut self, mode: PermissionMode) -> Self {
        self.permission_mode = Some(mode);
        self
    }

    pub fn sandbox_mode(mut self, mode: SandboxMode) -> Self {
        self.sandbox_mode = Some(mode);
        self
    }

    pub fn max_steps(mut self, steps: usize) -> Self {
        self.max_steps = Some(steps);
        self
    }

    /// Lets the session work in another folder too, as in the workspace. A path is relative to the
    /// workspace. Can be called several times.
    pub fn folder(mut self, folder: impl Into<PathBuf>) -> Self {
        self.folders.push(folder.into());
        self
    }

    /// What the session may cost, in US dollars, as estimated from list prices.
    pub fn max_cost_usd(mut self, usd: f64) -> Self {
        self.max_cost_usd = Some(usd);
        self
    }

    /// Lets the model ask the user something. `answer` returns one of the options, other words, or
    /// `None` for no answer, and the turn waits for it.
    pub fn on_question(
        mut self,
        answer: impl Fn(&Question) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.on_question = Some(Box::new(answer));
        self
    }

    /// The model for [`HeadlessHarness::suggest`], such as `deepseek/deepseek-flash`.
    pub fn suggestion_model(mut self, spec: impl Into<String>) -> Self {
        self.suggestion_model = Some(spec.into());
        self
    }

    /// Context size at which to compact the conversation (default 200,000 tokens, at most 80% of
    /// the model's window).
    pub fn compact_at_tokens(mut self, tokens: usize) -> Self {
        self.compact_at_tokens = Some(tokens);
        self
    }

    pub fn stream(mut self, enabled: bool) -> Self {
        self.stream = Some(enabled);
        self
    }

    /// How much the model thinks before it answers. Without it, the settings of the user count, or
    /// else the company behind the model decides.
    pub fn thinking_level(mut self, level: ThinkingLevel) -> Self {
        self.thinking_level = Some(level);
        self
    }

    /// The same as a number of tokens. A level counts instead of it.
    pub fn thinking_budget_tokens(mut self, budget: u32) -> Self {
        self.thinking_budget_tokens = Some(budget);
        self
    }

    pub fn planner_model(mut self, spec: impl Into<String>) -> Self {
        self.planner_model = Some(spec.into());
        self
    }

    pub fn fast_model(mut self, spec: impl Into<String>) -> Self {
        self.fast_model = Some(spec.into());
        self
    }

    pub fn fallback_model(mut self, spec: impl Into<String>) -> Self {
        self.fallback_models.push(spec.into());
        self
    }

    pub fn register_tool(mut self, tool: Arc<dyn Tool>) -> Self {
        self.custom_tools.push(tool);
        self
    }

    pub fn register_fn_tool<F>(
        mut self,
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: Value,
        read_only: bool,
        func: F,
    ) -> Self
    where
        F: Fn(Value, &ToolContext) -> ToolOutput + Send + Sync + 'static,
    {
        self.custom_tools.push(Arc::new(FnTool::new(
            name,
            description,
            parameters,
            read_only,
            func,
        )));
        self
    }

    pub fn add_declarative_tool(mut self, cfg: CustomToolConfig) -> Self {
        if let Some(t) = cfg.build_tool() {
            self.custom_tools.push(t);
        }
        self
    }

    pub fn add_subagent_preset(mut self, preset: SubagentPreset) -> Self {
        self.subagent_presets.push(preset);
        self
    }

    pub fn skill_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.skill_dirs.push(dir.into());
        self
    }

    /// Adds an MCP server to those in the settings, or replaces the one with its name.
    pub fn mcp_server(mut self, server: McpServerConfig) -> Self {
        self.mcp_servers.push(server);
        self
    }

    /// Also notes on this computer what each request used and cost, as the Kestrel program does, so
    /// that it is in [`HeadlessHarness::usage_report`] and `kestrel usage`. Off by default. The
    /// setting `usage_log = false` of the user turns it off again.
    pub fn note_usage(mut self, on: bool) -> Self {
        self.note_usage = on;
        self
    }

    /// Whether [`build`](Self::build) starts or connects to the MCP servers (default true).
    pub fn connect_mcp(mut self, connect: bool) -> Self {
        self.connect_mcp = connect;
        self
    }

    pub fn plugin_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.plugin_dirs.push(dir.into());
        self
    }

    pub fn trust_store_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.trust_store_path = Some(path.into());
        self
    }

    /// Accept every setting in the workspace's own `kestrel.toml` / `.env`, including hooks, MCP
    /// servers and permission changes. Leave off for repositories you do not control.
    pub fn trust_workspace(mut self, trusted: bool) -> Self {
        self.trust_workspace = trusted;
        self
    }

    pub fn build(self) -> Result<HeadlessHarness> {
        let workspace_trust = match (self.trust_workspace, &self.trust_store_path) {
            (true, _) => WorkspaceTrust::Always,
            (false, Some(path)) => WorkspaceTrust::Store(TrustedPluginsStore::new(path.clone())),
            (false, None) => WorkspaceTrust::default(),
        };
        let mut config = HarnessConfig::load_with_trust(
            self.config_path.as_deref(),
            &self.workspace,
            &workspace_trust,
        )?;
        config.suggestion_model = self.suggestion_model.or(config.suggestion_model);
        // Keys are looked up below, and another thread may build an agent for another project.
        let _project = kestrel::turn::join(Some(kestrel::turn::StopSignal::for_project(Some(
            &self.workspace,
        ))));
        let trust_store = TrustedPluginsStore::new(
            self.trust_store_path
                .unwrap_or_else(TrustedPluginsStore::default_path),
        );
        let plugins_mgr = Arc::new(PluginManager::discover(
            &self.workspace,
            &self.plugin_dirs,
            &trust_store,
        ));
        plugins_mgr.apply_to_config(&mut config);
        for server in self.mcp_servers {
            config.mcp_servers.retain(|s| s.name != server.name);
            config.mcp_servers.push(server);
        }
        let requested_model = self.model.unwrap_or_else(|| config.default_model.clone());
        let (resolved_spec, opts) = config.resolve_main_model(
            &requested_model,
            self.base_url,
            self.api_key,
            self.tool_mode,
        );
        let client = Arc::new(LlmClient::from_spec(&resolved_spec, opts));
        let mut router = ModelRouter::new(client);

        if let Some(pm) = self
            .planner_model
            .as_deref()
            .or(config.router.planner_model.as_deref())
        {
            let (p_spec, p_opts) = config.resolve_model_and_options(pm, None, None, None);
            router = router.with_planner(Some(Arc::new(LlmClient::from_spec(&p_spec, p_opts))));
        }
        if let Some(fm) = self
            .fast_model
            .as_deref()
            .or(config.router.fast_model.as_deref())
        {
            let (f_spec, f_opts) = config.resolve_model_and_options(fm, None, None, None);
            router = router.with_fast(Some(Arc::new(LlmClient::from_spec(&f_spec, f_opts))));
        }
        let fb_list = if !self.fallback_models.is_empty() {
            self.fallback_models
        } else {
            config.router.fallback_models.clone()
        };
        if !fb_list.is_empty() {
            let clients = fb_list
                .iter()
                .map(|m| {
                    let (s, o) = config.resolve_model_and_options(m, None, None, None);
                    Arc::new(LlmClient::from_spec(&s, o))
                })
                .collect();
            router = router.with_fallbacks(clients);
        }

        let perm_mode = self.permission_mode.unwrap_or(config.default_mode);
        let mut policy = WorkspacePolicy::new(self.workspace.clone(), perm_mode)?;
        policy.sandbox_mode = self.sandbox_mode.unwrap_or(config.sandbox_mode);
        policy.use_config(&config);
        for folder in &self.folders {
            policy.add_folder(folder)?;
        }
        if let Some(answer) = self.on_question {
            policy.approval = Arc::new(AnswerHandler::new(policy.approval.clone(), answer));
        }

        let agent_cfg = AgentConfig {
            max_steps: self.max_steps.unwrap_or(config.max_steps),
            max_cost_usd: self.max_cost_usd.or(config.max_cost_usd),
            compact_at_tokens: self.compact_at_tokens.or(config.compact_at_tokens),
            line_numbers: config.line_numbers,
            cached_summaries: config.cached_summaries,
            verify: config.verify,
            verify_command: config.verify_command.clone(),
            stream: self.stream.unwrap_or(config.stream),
            thinking_level: self.thinking_level,
            thinking_budget_tokens: self.thinking_budget_tokens,
            ..Default::default()
        };

        let mut harness = AgentHarness::with_router(router, policy, agent_cfg);
        if self.note_usage && config.usage_log {
            harness.usage_dir = kestrel::usage::default_dir();
        }
        harness.set_plugins(plugins_mgr.clone());
        if !self.skill_dirs.is_empty() {
            let mut extra_skill_dirs = plugins_mgr.enabled_skill_dirs();
            for d in self.skill_dirs {
                extra_skill_dirs.push((d, SkillSource::ExtraDir));
            }
            harness.set_skills(Arc::new(SkillManager::discover(
                &harness.policy.canonical_root,
                &extra_skill_dirs,
            )));
        }
        harness.set_harness_config(config.clone());
        // Those of the program come first.
        let mut presets = self.subagent_presets;
        for preset in &config.subagents {
            let same = |own: &SubagentPreset| own.name.eq_ignore_ascii_case(&preset.name);
            if !presets.iter().any(same) {
                presets.push(preset.clone());
            }
        }
        if !presets.is_empty() {
            harness.set_subagent_presets(presets);
        }
        let mcp = if self.connect_mcp {
            config.connect_mcp_for(harness.policy.approval.can_answer())
        } else {
            Default::default()
        };
        harness.add_mcp_skills(mcp.skills);
        harness.add_mcp_prompts(mcp.prompts);
        harness.add_mcp_clients(mcp.clients);
        let mut all_extra = config.build_custom_tools();
        all_extra.extend(mcp.tools);
        all_extra.extend(self.custom_tools);
        if !all_extra.is_empty() {
            harness.set_extra_deferred_tools(all_extra);
        }

        Ok(HeadlessHarness {
            inner: harness,
            config,
            mcp_problems: mcp.problems,
        })
    }
}

/// High-level headless coding agent harness for embedding into Rust apps,
/// servers, CI pipelines, and custom RPC/HTTP adapters.
pub struct HeadlessHarness {
    inner: AgentHarness,
    config: HarnessConfig,
    mcp_problems: Vec<String>,
}

impl HeadlessHarness {
    pub fn builder(workspace: impl Into<PathBuf>) -> HeadlessHarnessBuilder {
        HeadlessHarnessBuilder::new(workspace)
    }

    pub fn inner(&self) -> &AgentHarness {
        &self.inner
    }

    pub fn inner_mut(&mut self) -> &mut AgentHarness {
        &mut self.inner
    }

    pub fn config(&self) -> &HarnessConfig {
        &self.config
    }

    /// Why MCP servers, or some of their skills, cannot be used. An agent works without them.
    pub fn mcp_problems(&self) -> &[String] {
        &self.mcp_problems
    }

    pub fn list_models(&self) -> Vec<CatalogItem> {
        self.config.all_models()
    }

    pub fn add_custom_model(&mut self, alias: impl Into<String>, profile: ModelProfile) {
        self.config.profiles.insert(alias.into(), profile);
        self.inner.set_profiles(&self.config);
    }

    pub fn switch_model(&mut self, spec_or_alias: &str) -> Result<ModelCapabilities> {
        let root = &self.inner.policy.canonical_root;
        let _project =
            kestrel::turn::join(Some(kestrel::turn::StopSignal::for_project(Some(root))));
        let (resolved, opts) =
            self.config
                .resolve_model_and_options(spec_or_alias, None, None, None);
        self.inner.switch_model(&resolved, opts)
    }

    /// Calls `tell` when a background command of the model has ended by itself, which can be long after
    /// the turn, in a thread of its own. The model hears of it with the next prompt.
    pub fn on_task_end(&self, tell: impl Fn(&TaskSummary) + Send + Sync + 'static) {
        self.inner.tasks.on_end(tell);
    }

    /// Lets the session work in another folder too, from the next turn on. Returns where it is.
    pub fn add_folder(&mut self, folder: impl AsRef<Path>) -> Result<PathBuf> {
        self.inner.policy.add_folder(folder.as_ref())
    }

    /// The folders that the session works in besides the workspace.
    pub fn folders(&self) -> &[PathBuf] {
        &self.inner.policy.folders
    }

    /// Changes what the session may cost in total, in US dollars, or removes the limit. This is how
    /// to go on after [`TurnOutcome::SpendingLimit`].
    /// Never more than the administrator of the computer allows.
    pub fn set_max_cost(&mut self, usd: Option<f64>) {
        self.inner.config.max_cost_usd = kestrel::managed::rules().cost(usd);
    }

    /// What the administrator of this computer allows and forbids. This holds for your program too.
    pub fn administrator_rules(&self) -> &'static ManagedRules {
        kestrel::managed::rules()
    }

    /// What Kestrel has used and cost on this computer in the last `days`, in all projects or only
    /// in this one. It has what the Kestrel program noted, and your own programs if they use
    /// [`HeadlessHarnessBuilder::note_usage`].
    pub fn usage_report(&self, days: u32, only_here: bool) -> Result<UsageReport> {
        let dir = kestrel::usage::default_dir().context("there is no folder for local data")?;
        let root = only_here.then(|| self.canonical_root());
        kestrel::usage::report(&dir, days, root)
    }

    /// Suggests code at the cursor of an editor, with the model of
    /// [`HeadlessHarnessBuilder::suggestion_model`] or of the settings. The conversation has no part
    /// in it.
    pub fn suggest(&self, cursor: &Cursor) -> Result<Suggestion> {
        Ok(self.inner.suggest(cursor)?)
    }

    /// Changes how much the model thinks, from the next prompt on. `None` for what the settings say.
    /// Returns the level that the model really gets, as not every model has all of them.
    pub fn set_thinking_level(&mut self, level: Option<ThinkingLevel>) -> Option<ThinkingLevel> {
        self.inner.set_thinking_level(level);
        self.inner.thinking_level().and_then(|(_, got)| got)
    }

    /// Changes what the agent may do. It gets a stricter mode if the administrator of the computer
    /// does not allow this one.
    pub fn set_permission_mode(&mut self, mode: PermissionMode) {
        self.inner.set_permission_mode(mode);
    }

    pub fn add_tool(&mut self, tool: Arc<dyn Tool>) {
        self.inner.add_extra_tool(tool);
    }

    pub fn add_declarative_tool(&mut self, cfg: CustomToolConfig) {
        if let Some(t) = cfg.build_tool() {
            self.inner.add_extra_tool(t);
        }
    }

    pub fn add_subagent_preset(&mut self, preset: SubagentPreset) {
        self.inner.subagent_presets.push(preset);
    }

    pub fn set_hooks(&mut self, hooks: Vec<HookConfig>) {
        self.inner.set_hooks(hooks);
    }

    pub fn memory_save(
        &self,
        content: impl Into<String>,
        key: Option<String>,
        tags: Vec<String>,
        scope: MemoryScope,
        importance: u8,
    ) -> Result<MemoryEntry> {
        self.inner
            .memory
            .save(content, key, tags, scope, importance)
    }

    pub fn memory_search(
        &self,
        query: &str,
        scope: Option<MemoryScope>,
        limit: usize,
    ) -> Vec<(MemoryEntry, f64)> {
        self.inner.memory.search(query, scope, &[], limit)
    }

    pub fn memory_list(&self, scope: Option<MemoryScope>) -> Vec<MemoryEntry> {
        self.inner.memory.list(scope)
    }

    pub fn memory_delete(&self, id_or_key: &str, scope: Option<MemoryScope>) -> Result<bool> {
        self.inner.memory.delete(id_or_key, scope)
    }

    pub fn worktree_list(&self) -> Result<Vec<WorktreeInfo>> {
        WorktreeManager::list(&self.inner.policy.canonical_root)
    }

    pub fn worktree_create(
        &self,
        label: Option<&str>,
        base_ref: Option<&str>,
    ) -> Result<WorktreeInfo> {
        WorktreeManager::create(&self.inner.policy.canonical_root, label, base_ref)
    }

    pub fn worktree_diff(&self, id_or_branch: &str) -> Result<String> {
        WorktreeManager::diff(&self.inner.policy.canonical_root, id_or_branch)
    }

    pub fn worktree_merge(
        &self,
        id_or_branch: &str,
        cleanup_on_success: bool,
    ) -> Result<WorktreeMergeOutcome> {
        WorktreeManager::merge_into_workspace(
            &self.inner.policy.canonical_root,
            id_or_branch,
            cleanup_on_success,
        )
    }

    pub fn worktree_remove(&self, id_or_branch: &str, force: bool) -> Result<()> {
        WorktreeManager::remove(&self.inner.policy.canonical_root, id_or_branch, force)
    }

    pub fn background_tasks(&self) -> Vec<TaskSummary> {
        self.inner.tasks.list()
    }

    /// Runs a single prompt turn and returns the reply, usage, cost, and captured events.
    pub fn prompt(&mut self, instruction: &str) -> Result<TurnResult> {
        let sink = CollectingEventSink::default();
        let reply = self.inner.run_prompt(instruction, Vec::new(), &sink)?;
        let events = sink.events.into_inner().unwrap();
        Ok(self.turn_result(reply, events))
    }

    /// Runs a turn whose answer has to be JSON that fits this JSON Schema. It is in
    /// [`TurnResult::answer`], which is `None` if the turn ended before the model gave one.
    pub fn prompt_for_json(&mut self, instruction: &str, schema: &Value) -> Result<TurnResult> {
        let sink = CollectingEventSink::default();
        let reply = self
            .inner
            .run_for_json(instruction, Vec::new(), schema, &sink)?;
        let events = sink.events.into_inner().unwrap();
        Ok(self.turn_result(reply, events))
    }

    fn turn_result(&self, reply: String, events: Vec<HarnessEvent>) -> TurnResult {
        let session = &self.inner.session;
        TurnResult {
            reply,
            model: self.inner.client.spec.canonical_id(),
            turns_completed: session.turns_completed,
            usage: session.total_usage,
            estimated_cost_usd: session.total_cost_usd,
            outcome: self.inner.outcome,
            answer: self.inner.answer.clone(),
            events,
        }
    }

    /// Runs a prompt turn while streaming every `HarnessEvent` to a user callback.
    pub fn prompt_with_callback<F>(&mut self, instruction: &str, on_event: F) -> Result<TurnResult>
    where
        F: Fn(&HarnessEvent) + Send + Sync,
    {
        let sink = CallbackSink(on_event);
        let reply = self.inner.run_prompt(instruction, Vec::new(), &sink)?;
        Ok(self.turn_result(reply, Vec::new()))
    }

    /// Executes a TypeScript/JS Code Mode script directly in the workspace sandbox.
    pub fn execute_code(&self, script: &str, dry_run: bool) -> ToolOutput {
        self.inner
            .execute_code(json!({ "code": script, "atomic": true, "dry_run": dry_run }))
    }

    /// Generates a ranked multi-language repository symbol map.
    pub fn repo_map(&self, query: Option<&str>, max_tokens: usize) -> String {
        build_repo_map(&self.inner.policy.canonical_root, query, max_tokens)
    }

    /// Reverts the last turn's file edits.
    pub fn undo(&mut self) -> Result<Vec<PathBuf>> {
        Ok(self.inner.undo()?.restored)
    }

    /// Does again what [`Self::undo`] took back last, and returns the files.
    pub fn redo(&mut self) -> Result<Vec<PathBuf>> {
        self.inner.redo()
    }

    /// The user's messages that [`Self::rewind`] can go back to, the last one first.
    pub fn earlier_messages(&self) -> Vec<EarlierMessage> {
        self.inner.session.earlier_messages()
    }

    /// Goes back to before a message, where 1 is the last one. This also takes back what was done
    /// to files since, unless `keep_files` is set. Save a copy first with [`Self::fork`] if you
    /// want to keep the conversation as it is.
    pub fn rewind(&mut self, number: usize, keep_files: bool) -> Result<Rewound> {
        self.inner.rewind(number, keep_files)
    }

    /// Saves the conversation as it is now as another session, and returns the ID of that one.
    pub fn fork(&mut self) -> Result<String> {
        self.inner.fork()
    }

    /// Replaces the older messages by a summary, which `focus` says what to keep in. Returns the size
    /// of the context before and after, in tokens.
    pub fn compact(&mut self, focus: Option<&str>) -> Result<(usize, usize)> {
        self.inner.compact(focus)
    }

    /// What the next request to the model consists of, the largest part first.
    pub fn context_parts(&self) -> Vec<ContextPart> {
        self.inner.context_parts()
    }

    /// The subagents that are set up, in the settings and in Markdown files.
    pub fn subagents(&self) -> &[SubagentPreset] {
        &self.inner.subagent_presets
    }

    /// Saves this session in the project, with a name if you give one, and returns its ID.
    pub fn save_session(&mut self, name: Option<&str>) -> Result<String> {
        if let Some(name) = name {
            self.inner.session.rename(name)?;
        }
        self.inner.save_session()?;
        Ok(self.inner.session.id.clone())
    }

    /// The saved sessions of this project, the last used first.
    pub fn sessions(&self) -> Result<Vec<SessionInfo>> {
        Session::overview(&self.inner.policy.workspace_root)
    }

    /// The saved sessions in which all of these words were said.
    pub fn search_sessions(&self, words: &str) -> Result<Vec<FoundSession>> {
        Session::search(&self.inner.policy.workspace_root, words)
    }

    /// Goes on with a saved session, by its ID or name, and returns what it is about.
    pub fn resume_session(&mut self, session: &str) -> Result<String> {
        self.inner.change_session(session)
    }

    /// The conversation as a Markdown document. It has what the model read and ran, and only hides
    /// the keys that Kestrel knows.
    pub fn export_markdown(&self) -> String {
        self.inner.session.to_markdown()
    }

    /// Dispatches a single JSON-RPC 2.0 control plane request line.
    pub fn handle_jsonrpc_line(&mut self, line: &str) -> Option<String> {
        handle_jsonrpc_line(&mut self.inner, line)
    }

    /// Dispatches an embedded HTTP/SSE request without binding a TCP port.
    pub fn handle_http(
        &mut self,
        method: &str,
        path: &str,
        wants_sse: bool,
        body: &[u8],
    ) -> (u16, &'static str, String) {
        handle_http_daemon_request(&mut self.inner, method, path, wants_sse, body)
    }

    pub fn canonical_root(&self) -> &Path {
        &self.inner.policy.canonical_root
    }

    pub fn skills(&self) -> Arc<SkillManager> {
        self.inner.skills.clone()
    }

    pub fn plugins(&self) -> Arc<PluginManager> {
        self.inner.plugins.clone()
    }

    pub fn commands(&self) -> Arc<CommandRegistry> {
        self.inner.commands.clone()
    }

    /// Expands a `/command [args]`, `/mcp:<server>:<prompt> [args]`, or `/skill [args]` input
    /// into its rendered prompt.
    ///
    /// Images and errors of MCP servers are left out: use [`Self::try_expand_command`] for them.
    pub fn expand_command(&self, input: &str) -> Option<(String, String)> {
        let expanded = self.try_expand_command(input).ok().flatten();
        expanded.map(|(name, text, _)| (name, text))
    }

    /// Like [`Self::expand_command`], with the images of the prompt, and with the reason if an MCP
    /// server did not give it.
    #[allow(clippy::type_complexity)]
    pub fn try_expand_command(
        &self,
        input: &str,
    ) -> Result<Option<(String, String, Vec<ContentPart>)>> {
        self.inner.commands.expand_slash_input_with_parts(
            input,
            &self.inner.skills,
            Some(&self.inner.policy.canonical_root),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn headless_sdk_builder_custom_fn_tool_and_codemode() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("hello.txt"), "rust sdk ready").unwrap();

        let mut sdk = HeadlessHarness::builder(tmp.path())
            .model("mock://echo")
            .permission_mode(PermissionMode::WorkspaceWrite)
            .register_fn_tool(
                "company_ticket_lookup",
                "Lookup internal engineering ticket by ID",
                json!({"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]}),
                true,
                |args, _| {
                    let id = args["id"].as_str().unwrap_or("unknown");
                    ToolOutput::ok(format!("TICKET-{id}: open"))
                },
            )
            .build()
            .unwrap();

        // Execute Code Mode calling both built-in read_file and custom SDK closure tool!
        let out = sdk.execute_code(
            r#"
const hits = search_tools("engineering ticket", 3);
const ticket = call(hits[0].name, { id: "42" });
const file = tools.read_file({ path: "hello.txt" });
return { ticket: ticket.content, hasText: file.includes("rust sdk ready") };
"#,
            false,
        );
        assert!(!out.is_error, "codemode err: {}", out.content);
        assert!(out.content.contains("TICKET-42: open"));
        assert!(out.content.contains("\"hasText\": true"));

        // Run a headless prompt turn and inspect TurnResult
        let turn = sdk.prompt("Ping SDK").unwrap();
        assert!(turn.reply.contains("Echo: Ping SDK"));
        assert_eq!(turn.turns_completed, 1);

        // Verify embedded JSON-RPC & HTTP dispatch
        let (status, _, body) = sdk.handle_http("GET", "/health", false, &[]);
        assert_eq!(status, 200);
        assert!(body.contains("mock://echo"));

        let rpc = sdk
            .handle_jsonrpc_line(r#"{"jsonrpc":"2.0","id":1,"method":"harness.info"}"#)
            .expect("jsonrpc reply");
        assert!(rpc.contains("mock://echo"));
    }

    #[test]
    fn headless_sdk_memory_declarative_tools_and_subagent_presets() {
        let tmp = TempDir::new().unwrap();
        let sdk = HeadlessHarness::builder(tmp.path())
            .model("mock://echo")
            .permission_mode(PermissionMode::WorkspaceWrite)
            .sandbox_mode(SandboxMode::EnvScrub)
            .add_declarative_tool(CustomToolConfig {
                name: "sdk_echo_tool".into(),
                description: "Declarative shell tool registered through SDK".into(),
                command: Some("printf 'sdk-out:%s' {{msg}}".into()),
                http_url: None,
                http_method: None,
                headers: std::collections::BTreeMap::new(),
                parameters: None,
                read_only: true,
                expose_directly: false,
                plugin_root: None,
                timeout_secs: None,
            })
            .add_subagent_preset(SubagentPreset {
                name: "reviewer".into(),
                role: Some("Code Reviewer".into()),
                system_prompt: Some("Review diffs concisely.".into()),
                mode: "explore".into(),
                model: None,
                allowed_tools: vec!["read_file".into()],
                max_steps: Some(4),
                ..Default::default()
            })
            .build()
            .unwrap();

        // Save, search, list, and delete durable workspace memory through the SDK
        let saved = sdk
            .memory_save(
                "Use edition 2021 and avoid unwrap in production",
                Some("rust_style".into()),
                vec!["rust".into()],
                MemoryScope::Workspace,
                4,
            )
            .unwrap();
        assert_eq!(saved.key.as_deref(), Some("rust_style"));
        assert!(!sdk
            .memory_search("edition 2021", Some(MemoryScope::Workspace), 5)
            .is_empty());
        assert_eq!(sdk.memory_list(Some(MemoryScope::Workspace)).len(), 1);

        // Execute the declarative user tool alongside built-in memory_search inside Code Mode
        let out = sdk.execute_code(
            r#"
const mem = tools.memory_search({ query: "unwrap" });
const custom = tools.sdk_echo_tool({ msg: "hello-sdk" });
return { mem, custom };
"#,
            false,
        );
        assert!(!out.is_error, "sdk codemode err: {}", out.content);
        assert!(out.content.contains("sdk-out:hello-sdk"));
        assert!(out.content.contains("rust_style"));

        assert!(sdk
            .memory_delete("rust_style", Some(MemoryScope::Workspace))
            .unwrap());
        assert!(sdk.memory_list(Some(MemoryScope::Workspace)).is_empty());
    }

    #[test]
    fn a_session_works_in_other_folders_and_tells_when_a_command_ends() {
        let (tmp, one, two) = (
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
            TempDir::new().unwrap(),
        );
        for (dir, text) in [(&one, "in the first"), (&two, "in the second")] {
            std::fs::write(dir.path().join("a.txt"), text).unwrap();
        }
        let mut sdk = HeadlessHarness::builder(tmp.path())
            .model("mock://echo")
            .folder(one.path())
            .build()
            .unwrap();
        let read = |sdk: &HeadlessHarness, dir: &TempDir| {
            let path = dir.path().join("a.txt");
            sdk.inner
                .execute_tool("read_file", json!({ "path": path }))
                .content
        };
        assert!(read(&sdk, &one).contains("in the first"));
        assert!(!read(&sdk, &two).contains("in the second"));
        sdk.add_folder(two.path()).unwrap();
        assert!(read(&sdk, &two).contains("in the second"));
        assert_eq!(sdk.folders().len(), 2);
        assert!(sdk.add_folder(tmp.path().join("missing")).is_err());

        let (tell, told) = std::sync::mpsc::channel();
        let tell = std::sync::Mutex::new(tell);
        sdk.on_task_end(move |task| tell.lock().unwrap().send(task.exit_code).unwrap());
        let start = json!({ "command": "exit 3" });
        let started = sdk.inner.execute_tool("task_start", start);
        assert!(!started.is_error, "{}", started.content);
        let limit = std::time::Duration::from_secs(20);
        assert_eq!(told.recv_timeout(limit).unwrap(), Some(3));
    }

    #[test]
    fn mcp_servers_from_the_settings_and_the_program_are_connected() {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream);
                let (mut length, mut key, mut line) = (0, String::new(), String::new());
                while reader.read_line(&mut line).unwrap_or(0) > 2 {
                    let lower = line.to_ascii_lowercase();
                    if let Some(n) = lower.strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap();
                    } else if lower.starts_with("authorization:") {
                        key = line["authorization:".len()..].trim().to_string();
                    }
                    line.clear();
                }
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                let request: Value = serde_json::from_slice(&body).unwrap_or_default();
                let result = match request["method"].as_str().unwrap_or_default() {
                    "initialize" => json!({ "capabilities": { "extensions": {
                        "io.modelcontextprotocol/skills": {}
                    } } }),
                    "tools/list" => json!({ "tools": [{ "name": "whoami" }] }),
                    "tools/call" => json!({ "content": [{ "text": format!("sent {key}") }] }),
                    "skills/list" => json!({ "skills": [{
                        "uri": "skill://greet/SKILL.md",
                        "frontmatter": { "name": "greet", "description": "Greets" },
                        "resources": [{
                            "uri": "skill://greet/SKILL.md",
                            "digest": format!("sha256:{}", "0".repeat(64)), "size": 1
                        }]
                    }] }),
                    _ => Value::Null,
                };
                let answer = json!({ "id": request["id"], "result": result }).to_string();
                let _ = write!(
                    reader.get_mut(),
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                );
            }
        });

        let ws = TempDir::new().unwrap();
        let settings = ws.path().join("settings.toml");
        let text = format!("[[mcp_servers]]\nname = \"docs\"\nurl = \"{url}\"\n");
        std::fs::write(&settings, text).unwrap();
        let build = || {
            HeadlessHarness::builder(ws.path())
                .config_path(&settings)
                .trust_store_path(ws.path().join("trust.json"))
        };
        let key = "Bearer program-key-1234567890";
        let sdk = build()
            .mcp_server(McpServerConfig {
                name: "mine".into(),
                url: Some(url),
                headers: [("Authorization".to_string(), key.to_string())].into(),
                ..Default::default()
            })
            .mcp_server(McpServerConfig {
                name: "broken".into(),
                ..Default::default()
            })
            .build()
            .unwrap();
        assert!(sdk.skills().get("docs:greet").is_some());
        let problems = sdk.mcp_problems();
        assert!(
            problems.len() == 1 && problems[0].contains("`broken`"),
            "{problems:?}"
        );
        // The key goes to the server, and what the server says about it does not reach the model.
        let script = "return [tools.docs__whoami({}), tools.mine__whoami({})];";
        let out = sdk.execute_code(script, false);
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("sent Bearer [hidden"),
            "{}",
            out.content
        );
        assert!(!out.content.contains("program-key"), "{}", out.content);

        let sdk = build().connect_mcp(false).build().unwrap();
        assert!(sdk.skills().get("docs:greet").is_none() && sdk.mcp_problems().is_empty());
    }

    #[test]
    fn kestrel_sdk_builder_loads_custom_skill_and_plugin_dirs_and_expands_commands() {
        let ws = TempDir::new().unwrap();
        let extra_skills = TempDir::new().unwrap();
        let extra_plugins = TempDir::new().unwrap();
        let trust_file = ws.path().join("sdk-trust.json");

        std::fs::create_dir_all(extra_skills.path().join("api-design")).unwrap();
        std::fs::write(
            extra_skills.path().join("api-design/SKILL.md"),
            "---\nname: api-design\ndescription: REST API conventions\n---\nUse plural nouns.\n",
        )
        .unwrap();

        let plug = extra_plugins.path().join("qa-pack");
        std::fs::create_dir_all(plug.join("commands")).unwrap();
        std::fs::write(
            plug.join("kestrel-plugin.toml"),
            "name = \"qa-pack\"\nversion = \"0.1.0\"\ndescription = \"QA commands\"\n",
        )
        .unwrap();
        std::fs::write(
            plug.join("commands/smoke.md"),
            "---\ndescription: Run smoke checks\n---\nRun smoke suite on $ARGUMENTS\n",
        )
        .unwrap();

        let client = KestrelClient::builder(ws.path())
            .model("mock://echo")
            .permission_mode(PermissionMode::ReadOnly)
            .skill_dir(extra_skills.path())
            .plugin_dir(extra_plugins.path())
            .trust_store_path(trust_file)
            .build()
            .unwrap();

        assert!(client.skills().get("api-design").is_some());
        assert!(client.plugins().get("qa-pack").is_some());
        let (cmd_name, expanded) = client.expand_command("/qa-pack:smoke checkout").unwrap();
        assert_eq!(cmd_name, "qa-pack:smoke");
        assert!(expanded.contains("Run smoke suite on checkout"));
    }
}
