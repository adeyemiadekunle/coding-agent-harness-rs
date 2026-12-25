use crate::types::{StreamEvent, ToolCall, ToolDefinition, ToolResultData};
use regex::Regex;
use std::collections::BTreeSet;
use std::sync::OnceLock;

/// Output extracted from a plain-text or open-weight model response.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ExtractedAssistantOutput {
    pub visible_text: String,
    pub thinking_blocks: Vec<String>,
    pub tool_calls: Vec<ToolCall>,
}

/// Renders tool definitions into a deterministic XML/ReAct prompt block for models
/// without native wire tool calling (or when `PromptXml` fallback is active).
pub fn render_xml_tools_prompt(tools: &[ToolDefinition]) -> String {
    if tools.is_empty() {
        return String::new();
    }

    let mut out = String::from(
        "\n\n<tools_instructions>\n\
You have access to the following tools. To invoke a tool, emit one or more <tool_call> blocks containing valid JSON with \"name\" and \"arguments\" fields:\n\
<tool_call>\n\
{\"name\": \"tool_name\", \"arguments\": {\"arg\": \"value\"}}\n\
</tool_call>\n\
Wait for the <tool_result> response before continuing. Only call tools listed below.\n\
</tools_instructions>\n\
<tools>\n",
    );

    for tool in tools {
        let schema_str = serde_json::to_string(&tool.parameters).unwrap_or_else(|_| "{}".into());
        out.push_str(&format!(
            "<tool name=\"{}\">\n<description>{}</description>\n<parameters>{}</parameters>\n</tool>\n",
            tool.name, tool.description, schema_str
        ));
    }
    out.push_str("</tools>");
    out
}

pub fn format_xml_tool_call(call: &ToolCall) -> String {
    let payload = serde_json::json!({
        "id": call.id,
        "name": call.name,
        "arguments": call.arguments,
    });
    format!("<tool_call>\n{}\n</tool_call>", payload)
}

pub fn format_xml_tool_result(res: &ToolResultData) -> String {
    let status = if res.is_error { "error" } else { "ok" };
    format!(
        "<tool_result id=\"{}\" name=\"{}\" status=\"{}\">\n{}\n</tool_result>",
        res.tool_call_id, res.name, status, res.content
    )
}

fn think_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)<think>(.*?)</think>").expect("valid think regex"))
}

fn xml_tool_call_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?is)<tool_call>\s*(.*?)\s*</tool_call>").expect("valid tool_call regex")
    })
}

fn fenced_tool_call_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?is)```tool_call\s*(.*?)\s*```").expect("valid fenced tool_call regex")
    })
}

fn trailing_comma_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r",(\s*[}\]])").expect("valid trailing comma regex"))
}

fn xml_code_mode_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?is)<code_mode>\s*(.*?)\s*</code_mode>").expect("valid code_mode regex")
    })
}

fn fenced_code_mode_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?is)```codemode\s*(.*?)\s*```").expect("valid fenced codemode regex")
    })
}

fn parse_tool_call_json(
    raw: &str,
    known_tools: Option<&BTreeSet<String>>,
    idx: usize,
) -> Option<ToolCall> {
    let trimmed = raw.trim();
    let parsed: serde_json::Value = serde_json::from_str(trimmed)
        .or_else(|_| {
            let repaired = trailing_comma_regex().replace_all(trimmed, "$1");
            serde_json::from_str(&repaired)
        })
        .ok()?;

    let obj = parsed.as_object()?;
    let name = obj.get("name")?.as_str()?.trim().to_string();
    if let Some(known) = known_tools {
        if !known.contains(&name) {
            return None;
        }
    }

    let arguments = obj
        .get("arguments")
        .or_else(|| obj.get("parameters"))
        .or_else(|| obj.get("args"))
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));

    let id = obj
        .get("id")
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("xml_call_{}", idx + 1));

    Some(ToolCall {
        id,
        name,
        arguments,
        thought_signature: None,
    })
}

/// Extracts `<think>...</think>` reasoning blocks and, when enabled, `<tool_call>` XML
/// or fenced `tool_call` blocks from assistant text.
pub fn extract_thinking_and_tool_calls(
    text: &str,
    known_tools: Option<&BTreeSet<String>>,
    parse_tool_calls: bool,
) -> ExtractedAssistantOutput {
    let mut thinking_blocks = Vec::new();
    let mut working = text.to_string();

    // 1. Extract closed <think>...</think> blocks.
    let mut cleaned = String::with_capacity(working.len());
    let mut last_end = 0;
    for caps in think_regex().captures_iter(&working) {
        if let (Some(full), Some(inner)) = (caps.get(0), caps.get(1)) {
            cleaned.push_str(&working[last_end..full.start()]);
            let thought = inner.as_str().trim();
            if !thought.is_empty() {
                thinking_blocks.push(thought.to_string());
            }
            last_end = full.end();
        }
    }
    cleaned.push_str(&working[last_end..]);
    working = cleaned;

    // Handle unclosed trailing <think> if model hit max_tokens mid-thought.
    if let Some(open_idx) = working.to_ascii_lowercase().find("<think>") {
        let thought = working[open_idx + 7..].trim();
        if !thought.is_empty() {
            thinking_blocks.push(thought.to_string());
        }
        working.truncate(open_idx);
    }

    let mut tool_calls = Vec::new();
    if parse_tool_calls {
        for re in [xml_tool_call_regex(), fenced_tool_call_regex()] {
            let mut next_working = String::with_capacity(working.len());
            let mut pos = 0;
            for caps in re.captures_iter(&working) {
                if let (Some(full), Some(inner)) = (caps.get(0), caps.get(1)) {
                    if let Some(tc) =
                        parse_tool_call_json(inner.as_str(), known_tools, tool_calls.len())
                    {
                        next_working.push_str(&working[pos..full.start()]);
                        tool_calls.push(tc);
                        pos = full.end();
                    }
                }
            }
            next_working.push_str(&working[pos..]);
            working = next_working;
        }

        // Also extract `<code_mode>...</code_mode>` or ```codemode ... ``` when `code_execute` is available.
        let has_code_execute = known_tools.is_none_or(|k| k.contains("code_execute"));
        if has_code_execute {
            for re in [xml_code_mode_regex(), fenced_code_mode_regex()] {
                let mut next_working = String::with_capacity(working.len());
                let mut pos = 0;
                for caps in re.captures_iter(&working) {
                    if let (Some(full), Some(inner)) = (caps.get(0), caps.get(1)) {
                        let script = inner.as_str().trim();
                        if !script.is_empty() {
                            next_working.push_str(&working[pos..full.start()]);
                            tool_calls.push(ToolCall {
                                id: format!("codemode_call_{}", tool_calls.len() + 1),
                                name: "code_execute".to_string(),
                                arguments: serde_json::json!({ "code": script }),
                                thought_signature: None,
                            });
                            pos = full.end();
                        }
                    }
                }
                next_working.push_str(&working[pos..]);
                working = next_working;
            }
        }
    }

    ExtractedAssistantOutput {
        visible_text: working.trim().to_string(),
        thinking_blocks,
        tool_calls,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum FilterState {
    #[default]
    Normal,
    InThink,
    InSuppressed(&'static str),
}

/// Incremental streaming filter that routes `<think>...</think>` deltas to
/// `StreamEvent::ThinkingDelta` and suppresses `<tool_call>` / `<code_mode>` blocks
/// from live `StreamEvent::TextDelta` output across arbitrary chunk boundaries.
#[derive(Debug, Default)]
pub struct XmlStreamFilter {
    buf: String,
    state: FilterState,
}

impl XmlStreamFilter {
    pub fn push(&mut self, delta: &str) -> Vec<StreamEvent> {
        self.buf.push_str(delta);
        self.drain(false)
    }

    pub fn finish(&mut self) -> Vec<StreamEvent> {
        self.drain(true)
    }

    fn drain(&mut self, flush_all: bool) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        loop {
            match self.state {
                FilterState::Normal => {
                    if let Some((idx, tag, next_state)) = find_earliest_open_tag(&self.buf) {
                        if idx > 0 {
                            let vis = self.buf[..idx].to_string();
                            events.push(StreamEvent::TextDelta(vis));
                        }
                        self.buf.drain(..idx + tag.len());
                        self.state = next_state;
                    } else {
                        let emit_len = if flush_all {
                            self.buf.len()
                        } else {
                            safe_prefix_before_partial_tag(&self.buf)
                        };
                        if emit_len > 0 {
                            let vis = self.buf[..emit_len].to_string();
                            self.buf.drain(..emit_len);
                            events.push(StreamEvent::TextDelta(vis));
                        }
                        break;
                    }
                }
                FilterState::InThink => {
                    if let Some(idx) = self.buf.to_ascii_lowercase().find("</think>") {
                        if idx > 0 {
                            let th = self.buf[..idx].to_string();
                            events.push(StreamEvent::ThinkingDelta(th));
                        }
                        self.buf.drain(..idx + "</think>".len());
                        self.state = FilterState::Normal;
                    } else {
                        let emit_len = if flush_all {
                            self.buf.len()
                        } else {
                            safe_prefix_before_partial_tag(&self.buf)
                        };
                        if emit_len > 0 {
                            let th = self.buf[..emit_len].to_string();
                            self.buf.drain(..emit_len);
                            events.push(StreamEvent::ThinkingDelta(th));
                        }
                        break;
                    }
                }
                FilterState::InSuppressed(close_tag) => {
                    if let Some(idx) = self.buf.to_ascii_lowercase().find(close_tag) {
                        self.buf.drain(..idx + close_tag.len());
                        self.state = FilterState::Normal;
                    } else {
                        if flush_all {
                            self.buf.clear();
                        } else if self.buf.len() > close_tag.len() {
                            let keep_from = self.buf.len() - close_tag.len();
                            let mut boundary = keep_from;
                            while !self.buf.is_char_boundary(boundary) {
                                boundary += 1;
                            }
                            self.buf.drain(..boundary);
                        }
                        break;
                    }
                }
            }
        }
        events
    }
}

fn find_earliest_open_tag(s: &str) -> Option<(usize, &'static str, FilterState)> {
    let lower = s.to_ascii_lowercase();
    let candidates = [
        ("<think>", FilterState::InThink),
        ("<tool_call>", FilterState::InSuppressed("</tool_call>")),
        ("<code_mode>", FilterState::InSuppressed("</code_mode>")),
    ];
    let mut best: Option<(usize, &'static str, FilterState)> = None;
    for (tag, st) in candidates {
        if let Some(idx) = lower.find(tag) {
            if best.is_none_or(|(b_idx, _, _)| idx < b_idx) {
                best = Some((idx, tag, st));
            }
        }
    }
    best
}

fn safe_prefix_before_partial_tag(s: &str) -> usize {
    if let Some(lt) = s.rfind('<') {
        if s.len() - lt <= 14 && !s[lt..].contains('>') {
            return lt;
        }
    }
    s.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_thinking_and_xml_tool_calls() {
        let raw = "<think>Let's inspect Cargo.toml</think>\nI'll read the file.\n<tool_call>\n{\"name\": \"read_file\", \"arguments\": {\"path\": \"Cargo.toml\",}}\n</tool_call>";
        let known = BTreeSet::from(["read_file".to_string()]);
        let out = extract_thinking_and_tool_calls(raw, Some(&known), true);
        assert_eq!(out.thinking_blocks, vec!["Let's inspect Cargo.toml"]);
        assert_eq!(out.visible_text, "I'll read the file.");
        assert_eq!(out.tool_calls.len(), 1);
        assert_eq!(out.tool_calls[0].name, "read_file");
        assert_eq!(out.tool_calls[0].arguments["path"], "Cargo.toml");
    }
}
