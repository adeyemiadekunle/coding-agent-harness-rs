//! Headless Rust SDK for embedding `coding-agent-harness` into services,
//! CI pipelines, IDE extensions, and custom developer tools.

use anyhow::Result;
pub use coding_agent_harness::agent::{
    AgentConfig, AgentHarness, CollectingEventSink, EventSink, HarnessEvent,
};
pub use coding_agent_harness::codemode::ExecutionMode;
pub use coding_agent_harness::config::{CatalogItem, HarnessConfig, ModelProfile};
pub use coding_agent_harness::llm::capabilities::{
    builtin_model_catalog, ModelCapabilities, ModelSpec, ProviderKind, ToolCallMode,
};
pub use coding_agent_harness::llm::types::{ContentPart, TokenUsage, ToolDefinition};
pub use coding_agent_harness::llm::{list_provider_models, ClientOptions, LlmClient, RemoteModelInfo};
pub use coding_agent_harness::policy::{PermissionMode, WorkspacePolicy};
pub use coding_agent_harness::router::ModelRouter;
pub use coding_agent_harness::sandbox::SandboxMode;
pub use coding_agent_harness::tools::{Tool, ToolContext, ToolOutput};
use coding_agent_harness::codemode::tool::CodeExecuteTool;
use coding_agent_harness::intel::repo_map::build_repo_map;
use coding_agent_harness::server::{handle_http_daemon_request, handle_jsonrpc_line};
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
pub struct TurnResult {
    pub reply: String,
    pub model: String,
    pub execution_mode: ExecutionMode,
    pub turns_completed: usize,
    pub usage: TokenUsage,
    pub estimated_cost_usd: f64,
    pub events: Vec<HarnessEvent>,
}

/// Fluent builder for constructing an embedded `HeadlessHarness`.
pub struct HeadlessHarnessBuilder {
    workspace: PathBuf,
    config_path: Option<PathBuf>,
    model: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    tool_mode: Option<ToolCallMode>,
    permission_mode: Option<PermissionMode>,
    execution_mode: Option<ExecutionMode>,
    sandbox_mode: Option<SandboxMode>,
    max_steps: Option<usize>,
    stream: Option<bool>,
    thinking_budget_tokens: Option<u32>,
    planner_model: Option<String>,
    fast_model: Option<String>,
    fallback_models: Vec<String>,
    custom_tools: Vec<Arc<dyn Tool>>,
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
            execution_mode: None,
            sandbox_mode: None,
            max_steps: None,
            stream: None,
            thinking_budget_tokens: None,
            planner_model: None,
            fast_model: None,
            fallback_models: Vec::new(),
            custom_tools: Vec::new(),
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

    pub fn execution_mode(mut self, mode: ExecutionMode) -> Self {
        self.execution_mode = Some(mode);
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

    pub fn stream(mut self, enabled: bool) -> Self {
        self.stream = Some(enabled);
        self
    }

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
        self.custom_tools
            .push(Arc::new(FnTool::new(name, description, parameters, read_only, func)));
        self
    }

    pub fn build(self) -> Result<HeadlessHarness> {
        let config = HarnessConfig::load(self.config_path.as_deref(), &self.workspace)?;
        let requested_model = self.model.unwrap_or_else(|| config.default_model.clone());
        let (resolved_spec, opts) = config.resolve_model_and_options(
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
        policy.sandbox_passthrough_env = config.sandbox_passthrough_env.clone();

        let agent_cfg = AgentConfig {
            max_steps: self.max_steps.unwrap_or(config.max_steps),
            stream: self.stream.unwrap_or(config.stream),
            thinking_budget_tokens: self.thinking_budget_tokens.or(config.thinking_budget_tokens),
            execution_mode: self.execution_mode.unwrap_or(config.default_execution_mode),
            ..Default::default()
        };

        let mut harness = AgentHarness::with_router(router, policy, agent_cfg);
        if !self.custom_tools.is_empty() {
            harness.set_extra_deferred_tools(self.custom_tools);
        }

        Ok(HeadlessHarness {
            inner: harness,
            config,
        })
    }
}

/// High-level headless coding agent harness for embedding into Rust apps,
/// servers, CI pipelines, and custom RPC/HTTP adapters.
pub struct HeadlessHarness {
    inner: AgentHarness,
    config: HarnessConfig,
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

    pub fn list_models(&self) -> Vec<CatalogItem> {
        self.config.all_models()
    }

    pub fn add_custom_model(&mut self, alias: impl Into<String>, profile: ModelProfile) {
        self.config.profiles.insert(alias.into(), profile);
    }

    pub fn switch_model(&mut self, spec_or_alias: &str) -> Result<ModelCapabilities> {
        let (resolved, opts) = self
            .config
            .resolve_model_and_options(spec_or_alias, None, None, None);
        self.inner.switch_model(&resolved, opts)
    }

    pub fn set_execution_mode(&mut self, mode: ExecutionMode) {
        self.inner.set_execution_mode(mode);
    }

    pub fn set_permission_mode(&mut self, mode: PermissionMode) {
        self.inner.set_permission_mode(mode);
    }

    /// Runs a single prompt turn and returns the reply, usage, cost, and captured events.
    pub fn prompt(&mut self, instruction: &str) -> Result<TurnResult> {
        let sink = CollectingEventSink::default();
        let reply = self.inner.run_prompt(instruction, Vec::new(), &sink)?;
        let events = sink.events.lock().unwrap().clone();
        let usage = self.inner.session.total_usage;
        let cost = self.inner.client.estimate_cost_usd(&usage);
        Ok(TurnResult {
            reply,
            model: self.inner.client.spec.canonical_id(),
            execution_mode: self.inner.config.execution_mode,
            turns_completed: self.inner.session.turns_completed,
            usage,
            estimated_cost_usd: cost,
            events,
        })
    }

    /// Runs a prompt turn while streaming every `HarnessEvent` to a user callback.
    pub fn prompt_with_callback<F>(&mut self, instruction: &str, on_event: F) -> Result<TurnResult>
    where
        F: Fn(&HarnessEvent) + Send + Sync,
    {
        let sink = CallbackSink(on_event);
        let reply = self.inner.run_prompt(instruction, Vec::new(), &sink)?;
        let usage = self.inner.session.total_usage;
        let cost = self.inner.client.estimate_cost_usd(&usage);
        Ok(TurnResult {
            reply,
            model: self.inner.client.spec.canonical_id(),
            execution_mode: self.inner.config.execution_mode,
            turns_completed: self.inner.session.turns_completed,
            usage,
            estimated_cost_usd: cost,
            events: Vec::new(),
        })
    }

    /// Executes a TypeScript/JS Code Mode script directly in the workspace sandbox.
    pub fn execute_code(&self, script: &str, dry_run: bool) -> ToolOutput {
        let ctx = self.inner.make_tool_context();
        CodeExecuteTool.execute(
            json!({ "code": script, "atomic": true, "dry_run": dry_run }),
            &ctx,
        )
    }

    /// Generates a ranked multi-language repository symbol map.
    pub fn repo_map(&self, query: Option<&str>, max_tokens: usize) -> String {
        build_repo_map(&self.inner.policy.canonical_root, query, max_tokens)
    }

    /// Reverts the last turn's file edits.
    pub fn undo(&self) -> Result<Vec<PathBuf>> {
        self.inner.checkpoints.undo_last_turn()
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
            .execution_mode(ExecutionMode::Code)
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
}
