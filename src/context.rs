use crate::llm::types::{
    strip_signed_reasoning, CompletionRequest, ContentPart, Message, Role, ToolDefinition,
};
use crate::llm::LlmClient;
use crate::policy::PermissionMode;
use anyhow::Result;
use std::path::Path;
use std::process::Command;

/// Builds the system prompt for the workspace, OS, permission mode, and any project instruction files (`AGENTS.md`, `KESTREL.md`, `CLAUDE.md`, `.kestrel/instructions.md`, `.harness/instructions.md`).
pub fn build_system_prompt(
    workspace_root: &Path,
    mode: PermissionMode,
    extra_instructions: Option<&str>,
) -> String {
    let mut prompt = format!(
        "You are a precision software engineering coding agent running inside a universal Rust harness.\n\
         Workspace root: {}\n\
         Operating system: {}\n\
         Permission mode: {}\n\n\
         Core working principles:\n\
         1. Inspect files (`list_dir`, `glob_files`, `grep_search`, `read_file`) before editing.\n\
         2. Make surgical, idiomatic edits (`edit_file`, `apply_patch`, `write_file`) without breaking unrelated code.\n\
         3. Verify changes by running tests, linters, or builds via `bash` when possible.\n\
         4. Only state file paths, symbols, and command outputs you directly observed.\n",
        workspace_root.display(),
        std::env::consts::OS,
        mode.as_str()
    );

    for rule_rel in [
        "AGENTS.md",
        "KESTREL.md",
        "CLAUDE.md",
        ".kestrel/instructions.md",
        ".harness/instructions.md",
    ] {
        let rule_path = workspace_root.join(rule_rel);
        if rule_path.is_file() {
            if let Ok(content) = std::fs::read_to_string(&rule_path) {
                let capped = if content.len() > 8000 {
                    format!(
                        "{}...\n[truncated]",
                        &content[..crate::tools::floor_char_boundary(&content, 8000)]
                    )
                } else {
                    content
                };
                prompt.push_str(&format!(
                    "\n<project_instructions file=\"{rule_rel}\">\n{capped}\n</project_instructions>\n"
                ));
            }
        }
    }

    if let Some(extra) = extra_instructions {
        if !extra.trim().is_empty() {
            prompt.push_str(&format!(
                "\n<user_instructions>\n{extra}\n</user_instructions>\n"
            ));
        }
    }

    prompt
}

/// Opens the block of facts that can differ from one message to the next. They travel with the
/// user's message, because a changed system prompt makes providers read the whole conversation
/// again and ends the validity of signed reasoning.
const STATE_TAG: &str = "<workspace_state>";

/// The Git state and relevant memories, unless the conversation already ends with the same ones.
pub fn workspace_state(
    workspace_root: &Path,
    memories: Option<String>,
    messages: &[Message],
) -> Option<String> {
    let mut facts = String::new();
    if let Some((branch, status)) = git_state(workspace_root) {
        facts.push_str(&format!("Git branch: {branch}\n"));
        if status.is_empty() {
            facts.push_str("Git status: clean\n");
        } else {
            facts.push_str(&format!("Git status (top 20):\n{status}\n"));
        }
    }
    if let Some(memories) = memories {
        facts.push_str(memories.trim());
        facts.push('\n');
    }
    if facts.is_empty() {
        return None;
    }
    let block = format!("{STATE_TAG}\n{facts}</workspace_state>");
    let last = messages
        .iter()
        .rev()
        .filter(|m| m.role == Role::User)
        .map(Message::text_content)
        .find(|text| text.contains(STATE_TAG));
    (!last.is_some_and(|text| text.contains(&block))).then_some(block)
}

fn git_state(root: &Path) -> Option<(String, String)> {
    if !root.join(".git").exists() {
        return None;
    }
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .ok()
            .filter(|out| out.status.success())?;
        Some(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
    };
    let status = git(&["status", "--short"])?;
    let shown: Vec<&str> = status.lines().take(20).collect();
    // A repository without commits has no HEAD to name.
    let branch = git(&["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_else(|| "(none)".into());
    Some((branch, shown.join("\n")))
}

/// Fast character-based token estimator (~4 chars/token + per-message overhead).
pub fn estimate_messages_tokens(messages: &[Message]) -> usize {
    let mut chars = 0usize;
    let mut image_tokens = 0usize;
    for msg in messages {
        chars += 16;
        for part in &msg.parts {
            match part {
                ContentPart::Text { text } => chars += text.len(),
                ContentPart::Thinking { text, .. } => chars += text.len(),
                ContentPart::ToolCall(tc) => {
                    chars += tc.name.len() + tc.arguments.to_string().len() + 24;
                }
                ContentPart::ToolResult(res) => {
                    chars += res.name.len() + res.content.len() + 24;
                }
                ContentPart::Image { .. } => image_tokens += 1024,
            }
        }
    }
    (chars / 4) + image_tokens
}

/// Estimates a whole request. Tool definitions count too, and can outweigh a short conversation.
pub fn estimate_request_tokens(messages: &[Message], tools: &[ToolDefinition]) -> usize {
    let schemas: usize = tools
        .iter()
        .map(|t| t.name.len() + t.description.len() + t.parameters.to_string().len() + 40)
        .sum();
    estimate_messages_tokens(messages) + schemas / 4
}

/// Trims bulky tool outputs in older messages while preserving recent messages verbatim.
/// Returns the number of tool results pruned.
pub fn prune_old_tool_outputs(
    messages: &mut [Message],
    keep_recent_messages: usize,
    max_old_tool_chars: usize,
) -> usize {
    let cutoff = messages.len().saturating_sub(keep_recent_messages);
    let mut pruned = 0usize;
    for msg in messages.iter_mut().take(cutoff) {
        if msg.role == Role::Tool {
            for part in &mut msg.parts {
                if let ContentPart::ToolResult(res) = part {
                    if res.content.len() > max_old_tool_chars {
                        let preview: String =
                            res.content.chars().take(max_old_tool_chars).collect();
                        let orig_len = res.content.len();
                        res.content = format!(
                            "{preview}\n[... pruned {orig_len} chars from older tool output ...]"
                        );
                        pruned += 1;
                    }
                }
            }
        }
    }
    if pruned > 0 {
        strip_signed_reasoning(messages);
    }
    pruned
}

/// Compacts older conversation turns into a structured summary while preserving the
/// leading system message and a turn-safe suffix of recent messages (never splitting
/// an Assistant `ToolCall` from its following `ToolResult` messages).
pub fn compact_conversation(
    client: Option<&LlmClient>,
    messages: &[Message],
    keep_recent: usize,
) -> Result<Vec<Message>> {
    if messages.len() <= keep_recent + 2 {
        return Ok(messages.to_vec());
    }

    let start_idx = if messages.first().is_some_and(|m| m.role == Role::System) {
        1
    } else {
        0
    };

    // Find a safe split boundary near `messages.len() - keep_recent`.
    let mut split_idx = messages.len().saturating_sub(keep_recent).max(start_idx);
    while split_idx < messages.len() && messages[split_idx].role == Role::Tool {
        split_idx += 1;
    }
    // Also do not split right after an Assistant message that has pending tool calls.
    if split_idx > start_idx && split_idx < messages.len() {
        let prev = &messages[split_idx - 1];
        if prev.role == Role::Assistant && prev.has_tool_calls() {
            split_idx = split_idx.saturating_sub(1);
        }
    }

    if split_idx <= start_idx {
        return Ok(messages.to_vec());
    }

    let old_slice = &messages[start_idx..split_idx];
    let recent_slice = &messages[split_idx..];

    let summary_text = match client {
        Some(c) => {
            summarize_with_llm(c, old_slice).unwrap_or_else(|_| deterministic_summary(old_slice))
        }
        None => deterministic_summary(old_slice),
    };

    let mut compacted = Vec::new();
    if start_idx == 1 {
        compacted.push(messages[0].clone());
    }
    compacted.push(Message::user(format!(
        "<conversation_summary>\n{summary_text}\n</conversation_summary>"
    )));
    compacted.extend_from_slice(recent_slice);
    // Signed reasoning is only valid after the exact messages it followed.
    strip_signed_reasoning(&mut compacted);
    Ok(compacted)
}

fn summarize_with_llm(client: &LlmClient, old_messages: &[Message]) -> Result<String> {
    let mut transcript = String::new();
    for msg in old_messages {
        let role = match msg.role {
            Role::System => "SYSTEM",
            Role::User => "USER",
            Role::Assistant => "ASSISTANT",
            Role::Tool => "TOOL",
        };
        let txt = msg.text_content();
        if !txt.is_empty() {
            transcript.push_str(&format!("[{role}]: {txt}\n"));
        }
        for tc in msg.tool_calls() {
            transcript.push_str(&format!("[TOOL_CALL]: {}({})\n", tc.name, tc.arguments));
        }
        for p in &msg.parts {
            if let ContentPart::ToolResult(res) = p {
                let snippet: String = res.content.chars().take(300).collect();
                transcript.push_str(&format!("[TOOL_RESULT {}]: {snippet}\n", res.name));
            }
        }
    }

    // The summarizer is often a smaller model. Two characters per token is a cautious reading, and
    // half its window is left free. The start holds the goal, the end the current state.
    let max_chars = client.capabilities.context_window;
    if transcript.len() > max_chars {
        let head = crate::tools::floor_char_boundary(&transcript, max_chars / 4);
        let tail =
            crate::tools::ceil_char_boundary(&transcript, transcript.len() - max_chars / 4 * 3);
        transcript = format!(
            "{}\n[... middle of the session left out ...]\n{}",
            &transcript[..head],
            &transcript[tail..]
        );
    }

    let mut req = CompletionRequest::new(
        client.spec.model.clone(),
        vec![
            Message::system(
                "Summarize the following coding session concisely with sections: Goal, Completed Work & Modified Files, Key Findings, Next Steps.",
            ),
            Message::user(transcript),
        ],
    );
    req.stream = false;
    req.max_tokens = Some(4096);

    let (resp, _) = client.complete(&req, None)?;
    let out = resp.message.text_content();
    if out.trim().is_empty() {
        Ok(deterministic_summary(old_messages))
    } else {
        Ok(out)
    }
}

fn deterministic_summary(old_messages: &[Message]) -> String {
    let mut goals = Vec::new();
    let mut actions = Vec::new();
    for msg in old_messages {
        if msg.role == Role::User {
            let t = msg.text_content();
            if !t.is_empty() && goals.len() < 3 {
                let snip: String = t.chars().take(200).collect();
                goals.push(snip);
            }
        }
        for tc in msg.tool_calls() {
            actions.push(format!("- {}({})", tc.name, tc.arguments));
        }
    }
    format!(
        "Goal(s):\n{}\n\nCompleted tool actions ({} total):\n{}",
        if goals.is_empty() {
            "(none)".into()
        } else {
            goals.join("\n")
        },
        actions.len(),
        actions.into_iter().take(15).collect::<Vec<_>>().join("\n")
    )
}
