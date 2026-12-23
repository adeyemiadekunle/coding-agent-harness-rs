pub mod bash_tool;
pub mod custom_tools;
pub mod fs_tools;
pub mod gate;
pub mod memory_tools;
pub mod patch;
pub mod plan_tool;
pub mod search_tools;
pub mod skill_tools;
pub mod subagent_tool;
pub mod task_tools;
pub mod web_tools;
pub mod worktree_tools;

use crate::checkpoint::CheckpointManager;
use crate::codemode::tool::CodeExecuteTool;
use crate::codemode::tool_search::{ToolCatalog, ToolSearchTool};
use crate::codemode::ExecutionMode;
use crate::intel::diagnostics::DiagnosticsTool;
use crate::intel::lsp::{
    LspDefinitionTool, LspDiagnosticsTool, LspHoverTool, LspManager, LspReferencesTool,
    LspSymbolsTool,
};
use crate::intel::repo_map::RepoMapTool;
use crate::llm::types::{ContentPart, ToolDefinition};
use crate::policy::WorkspacePolicy;
use crate::session::PlanStep;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// Result returned by executing a tool.
#[derive(Debug, Clone)]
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
    pub skills: Arc<crate::skills::SkillManager>,
    pub depth: usize,
    pub max_depth: usize,
    /// Hook + audit choke point applied to every tool call made through this context.
    pub gate: gate::ToolGate,
}

pub trait Tool: Send + Sync {
    fn definition(&self) -> ToolDefinition;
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

    /// Builds both the LLM-visible `ToolRegistry` and the full `ToolCatalog` for
    /// `Code` or `Classic` execution mode.
    pub fn for_mode(
        exec_mode: ExecutionMode,
        read_only: bool,
        include_subagent: bool,
        extra_deferred_tools: Vec<Arc<dyn Tool>>,
    ) -> (Self, Arc<ToolCatalog>) {
        Self::for_mode_filtered(
            exec_mode,
            read_only,
            include_subagent,
            extra_deferred_tools,
            None,
        )
    }

    /// Builds `ToolRegistry` and `ToolCatalog` with an optional dynamic `allowed_tools` allowlist
    /// (used by specialized dynamic subagents).
    pub fn for_mode_filtered(
        exec_mode: ExecutionMode,
        read_only: bool,
        include_subagent: bool,
        extra_deferred_tools: Vec<Arc<dyn Tool>>,
        allowed_tools: Option<&[String]>,
    ) -> (Self, Arc<ToolCatalog>) {
        let mut host_entries: Vec<(Arc<dyn Tool>, bool)> = vec![
            (Arc::new(fs_tools::ReadFileTool), false),
            (Arc::new(search_tools::ListDirTool), false),
            (Arc::new(search_tools::GlobFilesTool), false),
            (Arc::new(search_tools::GrepSearchTool), false),
            (Arc::new(RepoMapTool), false),
            (Arc::new(DiagnosticsTool), false),
            (Arc::new(memory_tools::MemorySearchTool), false),
            (Arc::new(skill_tools::SkillListTool), false),
            (Arc::new(skill_tools::SkillLoadTool), false),
            (Arc::new(skill_tools::SkillReadResourceTool), false),
            (Arc::new(worktree_tools::WorktreeListTool), false),
            (Arc::new(worktree_tools::WorktreeDiffTool), false),
            (Arc::new(LspDefinitionTool), true),
            (Arc::new(LspReferencesTool), true),
            (Arc::new(LspHoverTool), true),
            (Arc::new(LspSymbolsTool), true),
            (Arc::new(LspDiagnosticsTool), true),
            (Arc::new(task_tools::TaskListTool), true),
            (Arc::new(task_tools::TaskStatusTool), true),
            (Arc::new(task_tools::TaskOutputTool), true),
        ];
        if !read_only {
            host_entries.push((Arc::new(fs_tools::WriteFileTool), false));
            host_entries.push((Arc::new(fs_tools::EditFileTool), false));
            host_entries.push((Arc::new(fs_tools::ApplyPatchTool), false));
            host_entries.push((Arc::new(bash_tool::BashTool), false));
            host_entries.push((Arc::new(plan_tool::TaskPlanTool), false));
            host_entries.push((Arc::new(memory_tools::MemorySaveTool), false));
            host_entries.push((Arc::new(memory_tools::MemoryDeleteTool), false));
            host_entries.push((Arc::new(worktree_tools::WorktreeCreateTool), false));
            host_entries.push((Arc::new(worktree_tools::WorktreeMergeTool), false));
            host_entries.push((Arc::new(worktree_tools::WorktreeRemoveTool), false));
            host_entries.push((Arc::new(task_tools::TaskStartTool), true));
            host_entries.push((Arc::new(task_tools::TaskStopTool), true));
            if include_subagent {
                host_entries.push((Arc::new(subagent_tool::SubagentTool), false));
                host_entries.push((Arc::new(subagent_tool::ParallelSubagentsTool), false));
            }
        }
        let extra_names: Vec<String> = extra_deferred_tools
            .iter()
            .map(|t| t.definition().name)
            .collect();
        for extra in extra_deferred_tools {
            if read_only && !extra.is_read_only() {
                continue;
            }
            host_entries.push((extra, true));
        }

        let allowed_tools = allowed_tools.filter(|allow| !allow.is_empty());
        if let Some(allow) = allowed_tools {
            host_entries.retain(|(t, _)| {
                let name = t.definition().name;
                allow.iter().any(|a| a.eq_ignore_ascii_case(&name))
            });
        }

        let catalog = Arc::new(ToolCatalog::build(host_entries.clone()));
        let mut visible = Self::default();

        match exec_mode {
            ExecutionMode::Code => {
                visible.register(Arc::new(ToolSearchTool));
                visible.register(Arc::new(CodeExecuteTool));
                for (tool, _) in &host_entries {
                    if matches!(
                        tool.definition().name.as_str(),
                        "read_file" | "write_file" | "edit_file" | "bash"
                    ) {
                        visible.register(tool.clone());
                    }
                }
            }
            ExecutionMode::Classic => {
                let mut hidden = false;
                for (tool, defer) in host_entries {
                    let name = tool.definition().name;
                    let rare = (defer || name.starts_with("worktree_"))
                        && !extra_names.contains(&name)
                        && allowed_tools.is_none();
                    if rare {
                        hidden = true;
                    } else {
                        visible.register(tool);
                    }
                }
                if hidden {
                    visible.register(Arc::new(ToolSearchTool));
                }
            }
        }

        (visible, catalog)
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.definition().name;
        self.tools.insert(name, tool);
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
    let (head, tail, omitted_lines) = if lines.len() > max_lines && max_lines >= 4 {
        let h = lines[..head_lines_count].join("\n");
        let t = lines[lines.len() - tail_lines_count..].join("\n");
        let omitted = lines
            .len()
            .saturating_sub(head_lines_count + tail_lines_count);
        // Long lines can still exceed the byte budget after trimming by line count.
        let h_end = floor_char_boundary(&h, head_bytes.min(h.len()));
        let t_start = ceil_char_boundary(&t, t.len().saturating_sub(tail_bytes));
        (h[..h_end].to_string(), t[t_start..].to_string(), omitted)
    } else {
        let h_end = floor_char_boundary(text, head_bytes.min(text.len()));
        let t_start = ceil_char_boundary(text, text.len().saturating_sub(tail_bytes));
        (text[..h_end].to_string(), text[t_start..].to_string(), 0)
    };

    let omitted_bytes = text.len().saturating_sub(head.len() + tail.len());
    format!("{head}\n\n[... truncated {omitted_lines} lines / {omitted_bytes} bytes ...]\n\n{tail}")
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
