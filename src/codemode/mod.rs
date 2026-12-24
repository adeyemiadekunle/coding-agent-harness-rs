pub mod tool;
pub mod tool_search;
pub mod vm;

use tool_search::ToolCatalog;

/// The tools every model starts with, besides `code_execute` and `tool_search`. All others are
/// named in the prompt and loaded with `tool_search`.
pub(crate) const CORE_TOOLS: [&str; 6] = [
    "read_file",
    "write_file",
    "edit_file",
    "glob_files",
    "grep_search",
    "bash",
];

/// Tells the model how to use its tools: which to change code with, which others there are, and
/// when a script is worth it.
pub fn render_tool_guide(catalog: &ToolCatalog) -> String {
    const NAMED: usize = 60;
    let (others, loaded): (Vec<_>, Vec<_>) =
        catalog.entries().iter().partition(|e| e.defer_loading);
    let has = |name: &str| catalog.get(name).is_some();

    let mut guide = String::new();
    if has("edit_file") {
        guide.push_str(
            "Change code with `edit_file`, even in many files: send several calls in one reply. Do \
             not write a script or shell command to rewrite code; quoting mistakes there cost more \
             than the edits.\n",
        );
    }
    // The list of skills says how to load them, and there is none without skills.
    let mut names: Vec<&str> = others
        .iter()
        .map(|e| e.definition.name.as_str())
        .filter(|name| !name.starts_with("skill_"))
        .collect();
    let more = names.len().saturating_sub(NAMED);
    names.truncate(NAMED);
    if !names.is_empty() {
        let mut list = names.join(", ");
        if more > 0 {
            list.push_str(&format!(" and {more} more"));
        }
        guide.push_str(&format!(
            "There are more tools: {list}. Load the ones you need by name with `tool_search`; then \
             call them directly or from a script.\n"
        ));
    }
    let signatures: Vec<String> = loaded
        .iter()
        .map(|e| format!("  {}: ToolResult;", e.ts_signature))
        .collect();
    format!(
        "\n<tool_guide>\n\
         {guide}\
         Use `code_execute` when one script replaces many calls, such as calling a tool for every \
         item of a list, or when only a small part of large results matters. Its JavaScript has no \
         imports, classes, timers or `fetch`, and only what it returns or logs reaches you:\n\
         ```ts\n\
         interface ToolResult {{ ok: boolean; is_error: boolean; content: string }} // a failed call does not throw\n\
         declare const tools: {{\n\
         {}\n\
         }}; // and the tools you loaded\n\
         declare function parallel(calls: Array<{{ tool: string; args: Record<string, any> }}>): ToolResult[];\n\
         ```\n\
         If a script fails, its file changes are undone.\n\
         </tool_guide>\n",
        signatures.join("\n")
    )
}
