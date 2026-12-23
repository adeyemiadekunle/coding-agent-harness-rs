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
    /// Latest Code Mode: exposes only `tool_search` and `code_execute` (~350 tokens).
    #[default]
    Code,
    /// Hybrid Mode: exposes `tool_search`, `code_execute`, plus `read_file`, `edit_file`, `bash`.
    Hybrid,
    /// Classic Mode: exposes all individual tool JSON schemas upfront.
    Classic,
}

impl ExecutionMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Hybrid => "hybrid",
            Self::Classic => "classic",
        }
    }
}

/// Renders a compact TypeScript ambient SDK summary for the system prompt so the model
/// knows how to call `tools.*`, `parallel(...)`, and `search_tools(...)` inside `code_execute`.
pub fn render_codemode_system_section(catalog: &ToolCatalog, mode: ExecutionMode) -> String {
    if mode == ExecutionMode::Classic {
        return String::new();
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
         You are running in `{}` execution mode. Prefer batching multi-step file discovery, filtering, and multi-file edits inside a single `code_execute` script instead of making sequential tool calls.\n\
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
        mode.as_str(),
        sigs.join("\n"),
        deferred_note
    )
}
