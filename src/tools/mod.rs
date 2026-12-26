#[doc(hidden)]
pub mod answer_tool;
pub mod ask_tool;
pub mod bash_tool;
#[doc(hidden)]
pub mod browser_tool;
pub mod custom_tools;
#[doc(hidden)]
pub mod fs_tools;
pub mod gate;
#[doc(hidden)]
pub mod mcp_tools;
#[doc(hidden)]
pub mod memory_tools;
#[doc(hidden)]
pub mod patch;
#[doc(hidden)]
pub mod plan_tool;
#[doc(hidden)]
pub mod search_tools;
#[doc(hidden)]
pub mod skill_tools;
pub mod subagent_tool;
#[doc(hidden)]
pub mod task_tools;
#[doc(hidden)]
pub mod web_tools;
#[doc(hidden)]
pub mod worktree_tools;

use crate::checkpoint::CheckpointManager;
use crate::codemode::tool::CodeExecuteTool;
use crate::codemode::tool_search::{ToolCatalog, ToolSearchTool};
use crate::codemode::CORE_TOOLS;
use crate::intel::diagnostics::DiagnosticsTool;
use crate::intel::lsp::{
    LspDefinitionTool, LspDiagnosticsTool, LspHoverTool, LspManager, LspReferencesTool,
    LspSymbolsTool,
};
use crate::intel::repo_map::RepoMapTool;
use crate::llm::types::{ContentPart, ToolDefinition};
use crate::llm::web_search::WebAnswer;
use crate::llm::LlmClient;
use crate::paths::PathExt;
use crate::policy::WorkspacePolicy;
use crate::session::PlanStep;
use crate::usage::{Amount, Spent};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// Result returned by executing a tool.
#[derive(Debug, Clone, Default)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
    pub extra_parts: Vec<ContentPart>,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            extra_parts: Vec::new(),
        }
    }

    pub fn err(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            extra_parts: Vec::new(),
        }
    }
}

/// Shared execution context passed to all tools.
#[derive(Clone)]
pub struct ToolContext {
    pub policy: WorkspacePolicy,
    pub checkpoints: Arc<CheckpointManager>,
    pub plan: Arc<Mutex<Vec<PlanStep>>>,
    pub subagent_runner: Option<Arc<dyn subagent_tool::SubagentRunner>>,
    pub catalog: Option<Arc<ToolCatalog>>,
    pub vm_state: Arc<Mutex<BTreeMap<String, Value>>>,
    pub memory: Arc<crate::memory::MemoryStore>,
    pub lsp: Arc<LspManager>,
    pub tasks: Arc<crate::tasks::BackgroundTaskManager>,
    pub browser: Arc<crate::browser::BrowserSlot>,
    /// The model of the session, for tools that ask it something themselves.
    pub model: Option<ModelAccess>,
    pub skills: Arc<crate::skills::SkillManager>,
    pub depth: usize,
    pub max_depth: usize,
    pub line_numbers: fs_tools::LineNumbers,
    /// The folders of the files that tools opened or changed. They can have rules of their own.
    pub folders: Arc<Mutex<std::collections::BTreeSet<std::path::PathBuf>>>,
    /// Hook + audit choke point applied to every tool call made through this context.
    pub gate: gate::ToolGate,
}

impl ToolContext {
    /// A context for calling tools without an agent. It has no subagents, skills or hooks.
    pub fn new(mut policy: WorkspacePolicy) -> Self {
        policy.keep_to_rules();
        let root = policy.workspace_root.clone();
        Self {
            policy,
            checkpoints: Arc::default(),
            plan: Arc::default(),
            subagent_runner: None,
            catalog: None,
            vm_state: Arc::default(),
            memory: Arc::new(crate::memory::MemoryStore::new(&root)),
            lsp: Arc::new(LspManager::new(root.clone(), Vec::new())),
            tasks: Arc::new(crate::tasks::BackgroundTaskManager::new(root)),
            browser: Arc::default(),
            model: None,
            skills: Arc::new(crate::skills::SkillManager::empty()),
            depth: 0,
            max_depth: 1,
            line_numbers: Default::default(),
            folders: Arc::default(),
            gate: Default::default(),
        }
    }

    /// Notes that the model works with this file.
    pub(crate) fn opened(&self, file: &std::path::Path) {
        if let Some(dir) = file.parent() {
            self.folders.lock().unwrap().insert(dir.to_path_buf());
        }
    }
}

/// Lets a tool use the model of the session, and adds what that costs to the session.
#[derive(Clone)]
#[non_exhaustive]
pub struct ModelAccess {
    pub client: Arc<LlmClient>,
    spent: Arc<Mutex<Spent>>,
    /// What is left of the spending limit, in dollars.
    budget: Option<Arc<Mutex<f64>>>,
}

impl ModelAccess {
    pub(crate) fn new(
        client: Arc<LlmClient>,
        spent: Arc<Mutex<Spent>>,
        budget: Option<Arc<Mutex<f64>>>,
    ) -> Self {
        Self {
            client,
            spent,
            budget,
        }
    }

    /// Searches the web with the search of the model's company.
    pub fn web_search(&self, query: &str) -> Result<WebAnswer, String> {
        let left = self.budget.as_ref().map(|budget| *budget.lock().unwrap());
        if left.is_some_and(|left| left.is_nan() || left <= 0.0) {
            return Err("the spending limit is reached".into());
        }
        let (answer, cost) = self.client.web_search(query).map_err(|e| e.to_string())?;
        if let Some(budget) = &self.budget {
            *budget.lock().unwrap() -= cost;
        }
        let mut spent = self.spent.lock().unwrap();
        spent.tokens.accumulate(&answer.usage);
        spent.cost_usd += cost;
        let model = spent.by_model.entry(self.client.spec.canonical_id());
        model.or_default().add(&Amount::of(&answer.usage, cost));
        if answer.text.trim().is_empty() {
            return Err("the search came back without an answer".into());
        }
        Ok(answer)
    }
}

pub trait Tool: Send + Sync {
    fn definition(&self) -> ToolDefinition;
    /// The MCP server that has this tool, if it is one of those.
    fn mcp_client(&self) -> Option<&Arc<crate::mcp::McpClient>> {
        None
    }
    /// Whether the tool is of use with this model, or without one.
    fn works_with(&self, _model: Option<&LlmClient>) -> bool {
        true
    }
    fn is_read_only(&self) -> bool {
        false
    }
    /// Whether a script may run this call at the same time as others.
    fn runs_alongside(&self, _args: &Value, _ctx: &ToolContext) -> bool {
        self.is_read_only()
    }
    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput;
    /// The variant scripts use, if they need other output than the model does.
    fn for_scripts(&self) -> Option<Arc<dyn Tool>> {
        None
    }
}

/// Registry holding all active tools for the harness.
#[derive(Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn default_coding_tools(include_subagent: bool) -> Self {
        let mut reg = Self::default();
        reg.register(Arc::new(fs_tools::ReadFileTool));
        reg.register(Arc::new(fs_tools::WriteFileTool));
        reg.register(Arc::new(fs_tools::EditFileTool));
        reg.register(Arc::new(fs_tools::ApplyPatchTool));
        reg.register(Arc::new(search_tools::ListDirTool));
        reg.register(Arc::new(search_tools::GlobFilesTool));
        reg.register(Arc::new(search_tools::GrepSearchTool));
        reg.register(Arc::new(bash_tool::BashTool));
        reg.register(Arc::new(plan_tool::TaskPlanTool));
        if include_subagent {
            reg.register(Arc::new(subagent_tool::SubagentTool));
        }
        reg
    }

    pub fn read_only_tools() -> Self {
        let mut reg = Self::default();
        reg.register(Arc::new(fs_tools::ReadFileTool));
        reg.register(Arc::new(search_tools::ListDirTool));
        reg.register(Arc::new(search_tools::GlobFilesTool));
        reg.register(Arc::new(search_tools::GrepSearchTool));
        reg.register(Arc::new(RepoMapTool));
        reg.register(Arc::new(DiagnosticsTool));
        reg
    }

    /// Builds the tools the model starts with, and the catalog of all tools.
    pub fn with_catalog(
        read_only: bool,
        include_subagent: bool,
        extra_deferred_tools: Vec<Arc<dyn Tool>>,
    ) -> (Self, Arc<ToolCatalog>) {
        Self::with_catalog_filtered(read_only, include_subagent, extra_deferred_tools, None)
    }

    /// Builds `ToolRegistry` and `ToolCatalog` with an optional dynamic `allowed_tools` allowlist
    /// (used by specialized dynamic subagents).
    pub fn with_catalog_filtered(
        read_only: bool,
        include_subagent: bool,
        extra_deferred_tools: Vec<Arc<dyn Tool>>,
        allowed_tools: Option<&[String]>,
    ) -> (Self, Arc<ToolCatalog>) {
        let allowed = allowed_tools.unwrap_or_default();
        Self::with_catalog_chosen(
            read_only,
            include_subagent,
            extra_deferred_tools,
            allowed,
            &[],
        )
    }

    /// The same without the `disallowed` tools. An empty list of `allowed` ones allows all.
    pub(crate) fn with_catalog_chosen(
        read_only: bool,
        include_subagent: bool,
        extra_deferred_tools: Vec<Arc<dyn Tool>>,
        allowed: &[String],
        disallowed: &[String],
    ) -> (Self, Arc<ToolCatalog>) {
        let mut tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(fs_tools::ReadFileTool),
            Arc::new(search_tools::ListDirTool),
            Arc::new(search_tools::GlobFilesTool),
            Arc::new(search_tools::GrepSearchTool),
            Arc::new(RepoMapTool),
            Arc::new(DiagnosticsTool),
            Arc::new(memory_tools::MemorySearchTool),
            Arc::new(skill_tools::SkillListTool),
            Arc::new(skill_tools::SkillLoadTool),
            Arc::new(skill_tools::SkillReadResourceTool),
            Arc::new(worktree_tools::WorktreeListTool),
            Arc::new(worktree_tools::WorktreeDiffTool),
            Arc::new(LspDefinitionTool),
            Arc::new(LspReferencesTool),
            Arc::new(LspHoverTool),
            Arc::new(LspSymbolsTool),
            Arc::new(LspDiagnosticsTool),
            Arc::new(task_tools::TaskListTool),
            Arc::new(task_tools::TaskStatusTool),
            Arc::new(task_tools::TaskOutputTool),
        ];
        if !read_only {
            tools.push(Arc::new(fs_tools::WriteFileTool));
            tools.push(Arc::new(fs_tools::EditFileTool));
            tools.push(Arc::new(fs_tools::ApplyPatchTool));
            tools.push(Arc::new(bash_tool::BashTool));
            tools.push(Arc::new(plan_tool::TaskPlanTool));
            tools.push(Arc::new(memory_tools::MemorySaveTool));
            tools.push(Arc::new(memory_tools::MemoryDeleteTool));
            tools.push(Arc::new(worktree_tools::WorktreeCreateTool));
            tools.push(Arc::new(worktree_tools::WorktreeMergeTool));
            tools.push(Arc::new(worktree_tools::WorktreeRemoveTool));
            tools.push(Arc::new(task_tools::TaskStartTool));
            tools.push(Arc::new(task_tools::TaskStopTool));
            if include_subagent {
                tools.push(Arc::new(subagent_tool::SubagentTool));
                tools.push(Arc::new(subagent_tool::ParallelSubagentsTool));
            }
        }
        for extra in extra_deferred_tools {
            if !read_only || extra.is_read_only() {
                tools.push(extra);
            }
        }

        let is_in = |list: &[String], name: &str| {
            let name = name.to_ascii_lowercase();
            list.iter().any(|entry| {
                let entry = entry.trim().to_ascii_lowercase();
                match entry.strip_suffix('*') {
                    Some(start) => name.starts_with(start),
                    None => name == entry,
                }
            })
        };
        tools.retain(|t| {
            let name = t.definition().name;
            (allowed.is_empty() || is_in(allowed, &name)) && !is_in(disallowed, &name)
        });

        // A subagent's own list of tools is short, and what it was given to use.
        let waits = |t: &Arc<dyn Tool>| {
            allowed.is_empty() && !CORE_TOOLS.contains(&t.definition().name.as_str())
        };
        let mut visible = Self::default();
        visible.register(Arc::new(CodeExecuteTool));
        for tool in tools.iter().filter(|t| !waits(t)) {
            visible.register(tool.clone());
        }
        if tools.iter().any(waits) {
            visible.register(Arc::new(ToolSearchTool));
        }
        let entries = tools.into_iter().map(|t| {
            let waits = waits(&t);
            (t, waits)
        });
        (visible, Arc::new(ToolCatalog::build(entries.collect())))
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.definition().name;
        self.tools.insert(name, tool);
    }

    pub(crate) fn remove(&mut self, name: &str) {
        self.tools.remove(name);
    }

    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.tools.values().map(|t| t.definition()).collect()
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }
}

/// Truncates large tool output keeping head (60%) and tail (40%) with an explicit marker.
pub fn truncate_output(text: &str, max_bytes: usize, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if text.len() <= max_bytes && lines.len() <= max_lines {
        return text.to_string();
    }

    let head_lines_count = ((max_lines as f64) * 0.6).ceil() as usize;
    let tail_lines_count = max_lines.saturating_sub(head_lines_count);

    let head_bytes = ((max_bytes as f64) * 0.6) as usize;
    let tail_bytes = max_bytes.saturating_sub(head_bytes);
    let (head, tail) = if lines.len() > max_lines && max_lines >= 4 {
        let h = lines[..head_lines_count].join("\n");
        let t = lines[lines.len() - tail_lines_count..].join("\n");
        // Long lines can still exceed the byte budget after trimming by line count.
        let h_end = floor_char_boundary(&h, head_bytes.min(h.len()));
        let t_start = ceil_char_boundary(&t, t.len().saturating_sub(tail_bytes));
        (h[..h_end].to_string(), t[t_start..].to_string())
    } else {
        let h_end = floor_char_boundary(text, head_bytes.min(text.len()));
        let t_start = ceil_char_boundary(text, text.len().saturating_sub(tail_bytes));
        (text[..h_end].to_string(), text[t_start..].to_string())
    };

    let omitted_bytes = text.len().saturating_sub(head.len() + tail.len());
    // A line that is cut in two counts as shown.
    let shown_lines = head.lines().count() + tail.lines().count();
    let omitted = match lines.len().saturating_sub(shown_lines) {
        0 => format!("{omitted_bytes} bytes"),
        n => format!("{n} lines / {omitted_bytes} bytes"),
    };
    format!("{head}\n\n[... truncated {omitted} ...]\n\n{tail}")
}

/// The same for the output of a command, which cannot be had again without running it once more. The
/// whole of it goes to a file that the model can search and read.
pub(crate) fn truncate_keeping_all(
    text: &str,
    max_bytes: usize,
    max_lines: usize,
    root: &std::path::Path,
) -> String {
    const KEPT_OUTPUTS: usize = 50;
    let shown = truncate_output(text, max_bytes, max_lines);
    if shown == text {
        return shown;
    }
    let redacted = crate::secrets::redact(text, root);
    let all = redacted.as_deref().unwrap_or(text);
    match crate::own_files::save(root, "output", all, KEPT_OUTPUTS) {
        Ok(path) => {
            let path = path.strip_prefix(root).unwrap_or(&path).slashed();
            format!(
                "{shown}\n[All {} lines are in {path}. Search it with grep_search, or read a part of it with \
                 read_file, instead of running this again.]",
                text.lines().count()
            )
        }
        Err(_) => shown,
    }
}

pub(crate) fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

pub(crate) fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}
