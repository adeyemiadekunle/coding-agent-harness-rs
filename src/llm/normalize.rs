use crate::llm::capabilities::{ModelCapabilities, SystemRoleMode, ToolCallMode};
use crate::llm::react_xml::{format_xml_tool_call, format_xml_tool_result, render_xml_tools_prompt};
use crate::llm::types::{CompletionRequest, ContentPart, Message, Role, ToolChoice};

/// A normalized request ready for a specific provider adapter.
#[derive(Debug, Clone)]
pub struct PreparedRequest {
    pub request: CompletionRequest,
    pub system_prompt: Option<String>,
    pub using_xml_tools: bool,
}

/// Normalizes a canonical `CompletionRequest` according to `ModelCapabilities`.
///
/// Handles:
/// - `PromptXml` tool injection & historical tool-call/result rewriting
/// - Vision stripping on text-only models
/// - `SystemRoleMode::MergeFirstUser` for system-restricted models (e.g. Gemma)
/// - `strict_turn_alternation` message coalescing
/// - Temperature stripping for reasoning models
pub fn prepare_request(
    req: &CompletionRequest,
    caps: &ModelCapabilities,
    force_xml_tools: bool,
) -> PreparedRequest {
    let mut prepared = req.clone();

    let using_xml_tools = !prepared.tools.is_empty()
        && prepared.tool_choice != ToolChoice::None
        && (force_xml_tools || caps.tool_call_mode == ToolCallMode::PromptXml);

    if caps.tool_call_mode == ToolCallMode::Disabled || prepared.tool_choice == ToolChoice::None {
        prepared.tools.clear();
    }

    // 1. Collect system messages.
    let mut system_parts = Vec::new();
    let mut non_system = Vec::with_capacity(prepared.messages.len());
    for msg in prepared.messages {
        if msg.role == Role::System {
            let txt = msg.text_content();
            if !txt.trim().is_empty() {
                system_parts.push(txt);
            }
        } else {
            non_system.push(msg);
        }
    }

    if using_xml_tools {
        system_parts.push(render_xml_tools_prompt(&prepared.tools));
        prepared.tools.clear();
    }

    let combined_system = if system_parts.is_empty() {
        None
    } else {
        Some(system_parts.join("\n\n"))
    };

    // 2. Rewrite messages (XML tool history + vision stripping).
    let mut rewritten = Vec::with_capacity(non_system.len());
    for msg in non_system {
        if using_xml_tools && msg.role == Role::Tool {
            let mut texts = Vec::new();
            for part in msg.parts {
                match part {
                    ContentPart::ToolResult(res) => texts.push(format_xml_tool_result(&res)),
                    ContentPart::Text { text } => texts.push(text),
                    _ => {}
                }
            }
            if !texts.is_empty() {
                rewritten.push(Message {
                    role: Role::User,
                    parts: vec![ContentPart::text(texts.join("\n"))],
                });
            }
            continue;
        }

        let mut parts = Vec::with_capacity(msg.parts.len());
        for part in msg.parts {
            match part {
                ContentPart::Image { .. } if !caps.supports_vision => {
                    parts.push(ContentPart::text(
                        "[Image omitted: active model does not support vision inputs]",
                    ));
                }
                ContentPart::ToolCall(tc) if using_xml_tools => {
                    parts.push(ContentPart::text(format_xml_tool_call(&tc)));
                }
                other => parts.push(other),
            }
        }

        if !parts.is_empty() {
            rewritten.push(Message {
                role: msg.role,
                parts,
            });
        }
    }

    // 3. Apply SystemRoleMode.
    let system_prompt = match caps.system_role_mode {
        SystemRoleMode::MergeFirstUser => {
            if let Some(sys) = combined_system {
                let prefix = format!("<system_instructions>\n{}\n</system_instructions>\n\n", sys);
                if let Some(first_user) = rewritten.iter_mut().find(|m| m.role == Role::User) {
                    first_user.parts.insert(0, ContentPart::text(prefix));
                } else {
                    rewritten.insert(0, Message::user(prefix));
                }
            }
            None
        }
        SystemRoleMode::System | SystemRoleMode::Developer => {
            if let Some(ref sys) = combined_system {
                rewritten.insert(0, Message::system(sys.clone()));
            }
            combined_system
        }
    };

    // 4. Coalesce consecutive turns if strict_turn_alternation is required.
    if caps.strict_turn_alternation {
        let mut coalesced: Vec<Message> = Vec::with_capacity(rewritten.len());
        for msg in rewritten {
            let can_merge = coalesced.last().is_some_and(|prev| {
                prev.role == msg.role && matches!(msg.role, Role::User | Role::Assistant)
            });
            if can_merge {
                if let Some(prev) = coalesced.last_mut() {
                    prev.parts.extend(msg.parts);
                }
            } else {
                coalesced.push(msg);
            }
        }
        rewritten = coalesced;
    }

    prepared.messages = rewritten;

    // 5. Reasoning & generation parameter constraints.
    if !caps.supports_temperature {
        prepared.temperature = None;
    }
    if prepared.max_tokens.is_none() {
        prepared.max_tokens = Some(caps.default_max_tokens);
    }
    if !caps.supports_streaming {
        prepared.stream = false;
    }

    PreparedRequest {
        request: prepared,
        system_prompt,
        using_xml_tools,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::capabilities::ModelSpec;
    use crate::llm::types::{ToolCall, ToolDefinition};

    #[test]
    fn merges_system_into_first_user_for_gemma() {
        let spec = ModelSpec::parse("compatible/gemma-2-9b-it");
        let caps = ModelCapabilities::infer(&spec);
        let req = CompletionRequest::new(
            "gemma-2-9b-it",
            vec![Message::system("Be concise."), Message::user("Hello")],
        );
        let prep = prepare_request(&req, &caps, false);
        assert!(prep.system_prompt.is_none());
        assert_eq!(prep.request.messages.len(), 1);
        assert_eq!(prep.request.messages[0].role, Role::User);
        assert!(prep.request.messages[0]
            .text_content()
            .contains("<system_instructions>\nBe concise.\n</system_instructions>"));
    }

    #[test]
    fn rewrites_tools_to_xml_when_forced() {
        let spec = ModelSpec::parse("ollama/llama3:8b");
        let caps = ModelCapabilities::infer(&spec);
        let mut req = CompletionRequest::new(
            "llama3:8b",
            vec![
                Message::system("Sys"),
                Message::user("Read Cargo.toml"),
                Message {
                    role: Role::Assistant,
                    parts: vec![ContentPart::ToolCall(ToolCall {
                        id: "1".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "Cargo.toml"}),
                        thought_signature: None,
                    })],
                },
                Message::tool_result("1", "read_file", "[package]", false),
            ],
        );
        req.tools = vec![ToolDefinition {
            name: "read_file".into(),
            description: "Read file".into(),
            parameters: serde_json::json!({"type": "object"}),
        }];

        let prep = prepare_request(&req, &caps, true);
        assert!(prep.using_xml_tools);
        assert!(prep.request.tools.is_empty());
        assert!(prep.system_prompt.unwrap().contains("<tools>"));
        assert_eq!(prep.request.messages.last().unwrap().role, Role::User);
        assert!(prep
            .request
            .messages
            .last()
            .unwrap()
            .text_content()
            .contains("<tool_result"));
    }
}
