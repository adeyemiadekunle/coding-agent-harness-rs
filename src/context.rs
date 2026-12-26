use crate::llm::types::{
    strip_signed_reasoning, CompletionRequest, ContentPart, Message, Role, TokenUsage,
    ToolDefinition,
};
use crate::llm::LlmClient;
use crate::policy::PermissionMode;
use crate::tools::truncate_output;
use anyhow::Result;
use std::path::{Path, PathBuf};

/// What the user should know about the instruction files of a project: which ones are not used, and
/// which ones the model only gets a part of.
pub fn instruction_notes(workspace_root: &Path) -> Vec<String> {
    crate::instructions::of_project(workspace_root).1
}

/// Builds the system prompt for the workspace, OS, permission mode, and any project instruction files (`AGENTS.md`, `KESTREL.md`, `CLAUDE.md`, `.kestrel/instructions.md`, `.harness/instructions.md`).
pub fn build_system_prompt(
    workspace_root: &Path,
    mode: PermissionMode,
    extra_instructions: Option<&str>,
) -> String {
    let changes = if mode == PermissionMode::ReadOnly {
        "- You may only read here. Say exactly what you would change, and where."
    } else {
        "- Make the smallest change that does the job, in the style of the code around it. Leave \
         unrelated code alone.\n\
         - Check your work: run the tests, the build or the program with `bash`, and fix what you broke.\n\
         - When something fails, read the error and fix its cause. If an approach fails twice, \
         take a different one."
    };
    let mut prompt = format!(
        "You are Kestrel, a coding agent. You help the user with their project through tools.\n\
         Workspace root: {}\n\
         Operating system: {}\n\
         Permission mode: {}\n\n\
         First tell what the user wants:\n\
         - A question, such as why something fails, how it works or what you can do: find out what \
         you need to know, answer, and stop. Edit no files, even if you see the fix. Describe it and \
         offer to make it.\n\
         - A change, such as fix, add or rename: make it, and go on until it is done and checked.\n\n\
         How to work:\n\
         - Look before you act: find code with `grep_search` and `glob_files`, and read it with \
         `read_file`. Do not guess what a file contains.\n\
         - Make calls that do not depend on each other together, in one reply.\n\n\
         When you make a change:\n\
         {changes}\n\
         - Before you finish, go through the user's request again and do every part of it, also the \
         small rules.\n\
         - Then report briefly what you changed, how you checked it, and what is left. Only state \
         what you saw yourself.\n",
        workspace_root.display(),
        std::env::consts::OS,
        mode.as_str()
    );

    for one in crate::instructions::of_project(workspace_root).0 {
        prompt.push_str(&one.block());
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

/// Whether a message asks something, in any place. A `?` inside a word is part of a link or code.
pub fn has_question(text: &str) -> bool {
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let ends = chars
            .peek()
            .is_none_or(|next| !next.is_alphanumeric() && *next != '.');
        if matches!(c, '？' | '؟') || (c == '?' && ends) {
            return true;
        }
    }
    false
}

/// Whether a message sounds as if it held a rule or preference for later too. The model decides
/// whether it does, and is told to look for them in any language. Many pass over that instruction
/// unless they are reminded with the message itself.
pub(crate) fn may_state_a_rule(text: &str) -> bool {
    const SIGNS: [&str; 26] = [
        "always",
        "never",
        "from now on",
        "going forward",
        "in future",
        "in the future",
        "next time",
        "last time",
        "every time",
        "each time",
        "i prefer",
        "i like",
        "i want you to",
        "i don't like",
        "i do not like",
        "i don't want",
        "i hate",
        "i told you",
        "i said",
        "remember",
        "stop",
        "in this project we",
        "in this repo we",
        "we use",
        "we don't",
        "our convention",
    ];
    // A long text is mostly not the user's own words, but a log or a document.
    if text.len() > 2000 {
        return false;
    }
    let letters = text.replace('’', "'").to_lowercase();
    let words = letters.split(|c: char| !c.is_alphanumeric() && c != '\'');
    let words: Vec<&str> = words.filter(|word| !word.is_empty()).collect();
    let words = format!(" {} ", words.join(" "));
    SIGNS
        .iter()
        .any(|sign| words.contains(&format!(" {sign} ")))
}

/// Opens the block of facts that can differ from one message to the next. They travel with the
/// user's message, because a changed system prompt makes providers read the whole conversation
/// again and ends the validity of signed reasoning.
const STATE_TAG: &str = "<workspace_state>";

/// The Git state and relevant memories, unless the conversation already ends with the same ones.
pub fn workspace_state(
    workspace_root: &Path,
    folders: &[PathBuf],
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
    if !folders.is_empty() {
        facts.push_str(
            "The user lets you work in these folders too, as you do in the project. Name files in \
             them by the full path, and set `working_dir` for commands:\n",
        );
    }
    for folder in folders {
        facts.push_str(&format!("- {}", folder.display()));
        if let Some((branch, status)) = git_state(folder) {
            let changed = match status.lines().count() {
                0 => "clean".to_string(),
                20 => "20 or more files changed".to_string(),
                n => format!("{n} file(s) changed"),
            };
            facts.push_str(&format!(" (Git branch {branch}, {changed})"));
        }
        facts.push('\n');
    }
    if let Some(memories) = memories {
        facts.push_str(memories.trim());
        facts.push('\n');
    }
    if facts.is_empty() {
        return None;
    }
    let block = format!("{STATE_TAG}\n{facts}</workspace_state>");
    let last = last_with(STATE_TAG, messages);
    (!last.is_some_and(|text| text.contains(&block))).then_some(block)
}

/// The user's latest message that has a block of this kind.
fn last_with(tag: &str, messages: &[Message]) -> Option<String> {
    let mut theirs = messages.iter().rev().filter(|m| m.role == Role::User);
    theirs.find_map(|m| Some(m.text_content()).filter(|text| text.contains(tag)))
}

const PREFERENCES_TAG: &str = "<user_preferences>";

/// What the user wants in all projects, unless the conversation has it already.
pub(crate) fn user_preferences(saved: Option<String>, messages: &[Message]) -> Option<String> {
    let last = last_with(PREFERENCES_TAG, messages);
    let text = match saved {
        Some(saved) => format!(
            "The user had these saved for all projects. What the user says now, and the instructions \
             of the project, come first.\n{saved}"
        ),
        // The ones from before no longer apply.
        None if last.is_some() => "There are none any more.\n".into(),
        None => return None,
    };
    let block = format!("{PREFERENCES_TAG}\n{text}</user_preferences>");
    (!last.is_some_and(|text| text.contains(&block))).then_some(block)
}

fn git_state(root: &Path) -> Option<(String, String)> {
    if !root.join(".git").exists() {
        return None;
    }
    let git = |args: &[&str]| {
        let out = crate::git::look(root, args)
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
                other => chars += serde_json::to_string(other).map_or(0, |text| text.len()),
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

/// A part of what the model gets with each request.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[non_exhaustive]
pub struct ContextPart {
    /// Such as `tool results`.
    pub name: &'static str,
    /// An estimate.
    pub tokens: usize,
}

/// What a request consists of, the largest part first. The parts add up to about `total` tokens.
pub(crate) fn context_parts(
    messages: &[Message],
    tools: &[ToolDefinition],
    total: usize,
) -> Vec<ContextPart> {
    const NOTES: &str = "rules, skills and notes";
    let mut parts: Vec<ContextPart> = Vec::new();
    let mut add = |name: &'static str, size: usize| match parts.iter_mut().find(|p| p.name == name)
    {
        Some(part) => part.tokens += size,
        None => parts.push(ContextPart { name, tokens: size }),
    };
    for tool in tools {
        // Such as `github__create_issue`.
        let name = match tool.name.contains("__") {
            true => "MCP tools",
            false => "tools",
        };
        add(
            name,
            estimate_request_tokens(&[], std::slice::from_ref(tool)) * 4,
        );
    }
    for message in messages {
        let is_summary = message.parts.first().is_some_and(
            |part| matches!(part, ContentPart::Text { text } if text.starts_with(SUMMARY_TAG)),
        );
        for (i, part) in message.parts.iter().enumerate() {
            let text = match part {
                ContentPart::Text { text } => text.as_str(),
                _ => "",
            };
            let is_from_harness = text.starts_with("[harness]") || text.starts_with(TOOL_IMAGES);
            let name = match (message.role, part) {
                (_, ContentPart::Image { .. }) => "images",
                (_, ContentPart::ToolResult(_)) => "tool results",
                (_, ContentPart::ToolCall(_)) => "tool calls",
                (Role::System, _) => "instructions",
                (Role::Assistant, _) => "replies",
                (Role::User, _) if text.starts_with(USER_TAG) => "your messages",
                (Role::User, _) if i == 0 && is_summary => "summary",
                (Role::User, _) if i == 0 && !is_from_harness => "your messages",
                _ => NOTES,
            };
            let alone = Message {
                role: message.role,
                parts: vec![part.clone()],
            };
            add(name, estimate_messages_tokens(&[alone]) * 4);
        }
    }
    let all: usize = parts.iter().map(|part| part.tokens).sum();
    for part in &mut parts {
        part.tokens = (part.tokens as f64 / all.max(1) as f64 * total as f64).round() as usize;
    }
    parts.retain(|part| part.tokens > 0);
    parts.sort_by_key(|part| std::cmp::Reverse(part.tokens));
    parts
}

/// Where the last reply of the model starts, if it called tools whose results it has not seen yet.
pub(crate) fn first_unread(messages: &[Message]) -> Option<usize> {
    let last = messages.iter().rposition(|m| m.role == Role::Assistant)?;
    messages[last].has_tool_calls().then_some(last)
}

/// Shortens the longest tool results that the model has not seen yet by `excess` bytes in all, and
/// tells it so. For when they alone are too much for the model.
pub(crate) fn shorten_unread(messages: &mut [Message], excess: usize) {
    const NOTE: &str = "\n[shortened to fit the context; ask for a smaller part if you need more]";
    let Some(first) = first_unread(messages) else {
        return;
    };
    let mut results: Vec<&mut String> = messages[first..]
        .iter_mut()
        .flat_map(|m| &mut m.parts)
        .filter_map(|part| match part {
            ContentPart::ToolResult(res) => Some(&mut res.content),
            _ => None,
        })
        .collect();
    let mut texts: Vec<String> = results.iter().map(|text| text.to_string()).collect();
    let total: usize = texts.iter().map(String::len).sum();
    // Room for the note, and for the line that says what is left out.
    let extra = 200 * texts.len();
    fit_texts(&mut texts, total.saturating_sub(excess + extra));
    for (result, text) in results.iter_mut().zip(texts) {
        if text != **result {
            **result = text + NOTE;
        }
    }
    strip_signed_reasoning(messages);
}

/// Trims bulky tool outputs in older messages while preserving recent messages verbatim.
/// Returns the number of tool results pruned.
pub fn prune_old_tool_outputs(
    messages: &mut [Message],
    keep_recent_messages: usize,
    max_old_tool_chars: usize,
) -> usize {
    let cutoff = messages.len().saturating_sub(keep_recent_messages);
    let cutoff = cutoff.min(first_unread(messages).unwrap_or(usize::MAX));
    let mut pruned = 0usize;
    for msg in messages.iter_mut().take(cutoff) {
        if msg.role == Role::Tool {
            for part in &mut msg.parts {
                if let ContentPart::ToolResult(res) = part {
                    const NOTE: &str = "[older tool output, shortened]\n";
                    // Errors are often at the end, so both ends stay.
                    if res.content.len() > max_old_tool_chars && !res.content.starts_with(NOTE) {
                        let ends = truncate_output(&res.content, max_old_tool_chars, usize::MAX);
                        res.content = format!("{NOTE}{ends}");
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

pub(crate) const SUMMARY_TAG: &str = "<conversation_summary>";
/// How the message starts that shows the model the images of tool results.
pub(crate) const TOOL_IMAGES: &str = "Attached image(s) from tool output:";
pub(crate) const USER_TAG: &str = "<user_message>";

/// What the user wrote in these messages, one wrapped text per message. Leaves out what the harness
/// added: its own messages, and the context that follows the user's words as further parts.
/// Messages that an earlier compaction kept are taken over as they are.
fn user_words(messages: &[Message]) -> Vec<String> {
    let mut words = Vec::new();
    for msg in messages.iter().filter(|m| m.role == Role::User) {
        let mut texts = msg.parts.iter().filter_map(|part| match part {
            ContentPart::Text { text } => Some(text),
            _ => None,
        });
        match texts.next() {
            Some(first) if first.starts_with(SUMMARY_TAG) => {
                words.extend(texts.filter(|t| t.starts_with(USER_TAG)).cloned());
            }
            Some(first)
                if !first.trim().is_empty()
                    && !first.starts_with("[harness]")
                    && !first.starts_with(TOOL_IMAGES) =>
            {
                words.push(format!("{USER_TAG}\n{first}\n</user_message>"));
            }
            _ => {}
        }
    }
    words
}

/// Shortens the longest texts until all of them fit in `budget` bytes, so that long pastes give way
/// before short instructions do.
fn fit_texts(texts: &mut [String], budget: usize) {
    let mut lengths: Vec<usize> = texts.iter().map(String::len).collect();
    lengths.sort_unstable();
    let mut left = budget;
    for (i, len) in lengths.iter().enumerate() {
        let share = left / (lengths.len() - i);
        if *len > share {
            for text in texts.iter_mut().filter(|t| t.len() > share) {
                *text = truncate_output(text, share, usize::MAX);
            }
            return;
        }
        left -= len;
    }
}

/// Compacts older conversation turns into a structured summary while preserving the
/// leading system message and a turn-safe suffix of recent messages (never splitting
/// an Assistant `ToolCall` from its following `ToolResult` messages).
///
/// The user's own older messages stay word for word after the summary, up to `user_budget` bytes.
///
/// Without a client, the summary is a plain list of what was done. Fails if the client does.
pub fn compact_conversation(
    client: Option<&LlmClient>,
    messages: &[Message],
    keep_recent: usize,
    user_budget: usize,
) -> Result<Vec<Message>> {
    compact_with(messages, keep_recent, user_budget, |old| match client {
        Some(client) => summarize_with_llm(client, old, None, &mut TokenUsage::default()),
        None => Ok(deterministic_summary(old)),
    })
}

/// The same with any summary of the older messages. It is only asked for if there are enough.
pub(crate) fn compact_with(
    messages: &[Message],
    keep_recent: usize,
    user_budget: usize,
    summarize: impl FnOnce(&[Message]) -> Result<String>,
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
    // Results that the model has not seen yet stay as they are, however many there are.
    split_idx = split_idx.min(first_unread(messages).unwrap_or(usize::MAX));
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

    let summary_text = summarize(old_slice)?;

    let mut compacted = Vec::new();
    if start_idx == 1 {
        compacted.push(messages[0].clone());
    }
    let mut words = user_words(old_slice);
    fit_texts(&mut words, user_budget);
    let mut summary = format!("{SUMMARY_TAG}\n{summary_text}\n</conversation_summary>");
    if !words.is_empty() {
        summary.push_str(
            "\nThe user's earlier messages follow, oldest first. What they ask for still applies, \
             unless it is done or a later message changes it.",
        );
    }
    let parts = std::iter::once(summary).chain(words);
    compacted.push(Message {
        role: Role::User,
        parts: parts.map(ContentPart::text).collect(),
    });
    compacted.extend_from_slice(recent_slice);
    // Signed reasoning is only valid after the exact messages it followed.
    strip_signed_reasoning(&mut compacted);
    Ok(compacted)
}

/// What a summary has to tell.
const SUMMARY_SECTIONS: &str =
    "Use these sections: Goal; Completed Work & Modified Files; Decisions & Key Findings; Open \
     Problems; Next Steps. Quote exactly what must not be guessed later: file paths, names, \
     commands, and errors that are not fixed yet. Leave out what no longer matters.";

/// Asks for a summary at the end of the conversation itself. The provider has all of it in its cache
/// but for this message.
pub(crate) fn request_for_summary(focus: Option<&str>) -> Message {
    let focus = what_to_keep(focus);
    Message::user(format!(
        "[harness] This conversation is getting too long, so its older part will be replaced by a \
         summary. Write it now, as your whole reply, and do not call any tools. Another engineer has \
         to be able to go on with it, without seeing the conversation. {SUMMARY_SECTIONS}{focus}"
    ))
}

/// What the user wrote after `/compact`.
fn what_to_keep(focus: Option<&str>) -> String {
    let focus = focus.map(str::trim).filter(|focus| !focus.is_empty());
    focus.map_or_else(String::new, |focus| {
        format!(
            " The user asks for this in the summary, which comes before what is said above: {focus}"
        )
    })
}

/// The older messages as a text to summarize, with long results cut.
pub(crate) fn transcript(old_messages: &[Message], max_chars: usize) -> String {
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
            let arguments = truncate_output(&tc.arguments.to_string(), 2_000, usize::MAX);
            transcript.push_str(&format!("[TOOL_CALL]: {}({arguments})\n", tc.name));
        }
        for p in &msg.parts {
            if let ContentPart::ToolResult(res) = p {
                let kind = if res.is_error { " (error)" } else { "" };
                let snippet = truncate_output(&res.content, 2_000, usize::MAX);
                transcript.push_str(&format!("[TOOL_RESULT {}{kind}]: {snippet}\n", res.name));
            }
        }
    }

    // The start holds the goal, the end the current state.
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
    transcript
}

pub(crate) fn summarize_with_llm(
    client: &LlmClient,
    old_messages: &[Message],
    focus: Option<&str>,
    used: &mut TokenUsage,
) -> Result<String> {
    // The summarizer is often a smaller model. Two characters per token is a cautious reading, and
    // half its window is left free.
    let transcript = transcript(old_messages, client.capabilities.context_window);
    let mut req = CompletionRequest::new(
        client.spec.model.clone(),
        vec![
            Message::system(format!(
                "Summarize the following coding session so that another engineer can continue it \
                 without seeing it. {SUMMARY_SECTIONS}{}",
                what_to_keep(focus)
            )),
            Message::user(transcript),
        ],
    );
    req.stream = false;
    // Leaves room for models that think before they answer.
    req.max_tokens = Some(8192);

    let (resp, _) = client.complete(&req, None)?;
    *used = resp.usage;
    let out = resp.message.text_content();
    // A connection that was cut can look like the regular end of a reply.
    if crate::turn::stopped() {
        anyhow::bail!("the user stopped the turn");
    }
    if out.trim().is_empty() {
        anyhow::bail!("{} gave an empty summary", client.spec.canonical_id());
    }
    Ok(out)
}

pub(crate) fn deterministic_summary(old_messages: &[Message]) -> String {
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
            let arguments = truncate_output(&tc.arguments.to_string(), 300, usize::MAX);
            actions.push(format!("- {}({arguments})", tc.name));
        }
    }
    format!(
        "Goal(s):\n{}\n\nCompleted tool actions ({} total, the latest here):\n{}",
        if goals.is_empty() {
            "(none)".into()
        } else {
            goals.join("\n")
        },
        actions.len(),
        actions[actions.len().saturating_sub(15)..].join("\n")
    )
}
