pub mod tool;
pub mod tool_search;
pub mod vm;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use tool_search::ToolCatalog;

/// Controls how tools are exposed to the LLM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ExecutionMode {
    /// Scripts that can call every tool, plus direct tools to read, write, edit and run commands.
    /// Configs written for the old hybrid mode mean this one.
    #[default]
    #[serde(alias = "hybrid")]
    #[value(alias = "hybrid")]
    Code,
    /// Every tool is called directly. Rarely used ones are loaded with `tool_search`.
    Classic,
}

impl ExecutionMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Classic => "classic",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        <Self as ValueEnum>::from_str(name.trim(), true).ok()
    }
}

/// Renders a compact TypeScript ambient SDK summary for the system prompt so the model
/// knows how to call `tools.*`, `parallel(...)`, and `search_tools(...)` inside `code_execute`.
pub fn render_codemode_system_section(catalog: &ToolCatalog, mode: ExecutionMode) -> String {
    if mode == ExecutionMode::Classic {
        let has = |name: &str| catalog.get(name).is_some();
        return if has("lsp_definition") || has("task_list") || has("worktree_list") {
            "\nMore tools are loaded with `tool_search`: code navigation through language servers, \
             background tasks and Git worktrees.\n"
                .into()
        } else {
            String::new()
        };
    }

    let mut sigs = Vec::new();
    let mut deferred_count = 0usize;
    for entry in catalog.entries() {
        if entry.defer_loading {
            deferred_count += 1;
        } else {
            sigs.push(format!("  {}: ToolResult;", entry.ts_signature));
        }
    }

    let deferred_note = if deferred_count > 0 {
        format!(
            "\n// + {deferred_count} deferred tools indexed via `tool_search(query)` / `search_tools(query)`."
        )
    } else {
        String::new()
    };

    format!(
        "\n<code_mode_sdk>\n\
         Call `read_file`, `write_file`, `edit_file` and `bash` directly. Change code with `edit_file`, even in many files: send several calls in one reply. \
         Do not rewrite code with regular expressions, in scripts or in the shell. \
         Use one `code_execute` script when it replaces many calls, such as searching and filtering across files, or replacing one exact text everywhere, and look at what it changed. Every other tool is called from scripts.\n\
         Inside `code_execute`, you have a sandboxed JS/TS-subset runtime with:\n\
         ```ts\n\
         // A failed call does not throw: check `ok`. `read_file` gives the exact text, without line numbers.\n\
         interface ToolResult {{ ok: boolean; is_error: boolean; content: string; /* also supports .lines(), .split(), .trim(), .includes(), .match() */ }}\n\
         declare const tools: {{\n\
         {}\n\
         }};{}\n\
         declare function parallel(calls: Array<{{ tool: string; args: Record<string, any> }}>): ToolResult[];\n\
         declare function search_tools(query: string, limit?: number): Array<{{ name: string; signature: string; description: string }}>;\n\
         declare function assert(cond: any, msg?: string): void;\n\
         ```\n\
         Calls finish before the script goes on, so `await` is optional; use `parallel` to run them at the same time. \
         That works for reads, `bash` and read-only subagents; edits, and commands that need approval, still run one after another. \
         There are no classes, imports, timers, `fetch` or Node.js modules: use `tools.*`.\n\
         Scripts run atomically by default (`atomic: true`): any unhandled error or `assert()` failure automatically rolls back file writes.\n\
         </code_mode_sdk>\n",
        sigs.join("\n"),
        deferred_note
    )
}
