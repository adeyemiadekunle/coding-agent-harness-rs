use crate::llm::capabilities::ModelCapabilities;
use crate::llm::level_cap::LevelCap;
use crate::llm::normalize::PreparedRequest;
use crate::llm::thinking::ThinkingLevel;
use crate::llm::transport::{stream_reply, HttpTransport, LlmError, NdjsonReader, ReplyEnd};
use crate::llm::types::{
    parse_tool_arguments, CompletionResponse, ContentPart, Message, Role, StopReason, StreamEvent,
    TokenUsage, ToolCall,
};
use crate::llm::LlmProvider;
use serde_json::{json, Value};
use std::cell::Cell;
use std::sync::Arc;

/// Ollama native `/api/chat` adapter supporting NDJSON streaming, object-typed
/// `tool_calls.function.arguments`, `thinking` blocks, and vision `images`.
#[non_exhaustive]
pub struct OllamaProvider {
    pub base_url: String,
    pub transport: Arc<dyn HttpTransport>,
    levels: LevelCap,
}

impl OllamaProvider {
    pub fn new(base_url: String, transport: Arc<dyn HttpTransport>) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            transport,
            levels: LevelCap::default(),
        }
    }

    fn build_payload(&self, prep: &PreparedRequest, caps: &ModelCapabilities) -> Value {
        let req = &prep.request;
        let mut messages_json = Vec::new();

        for msg in &req.messages {
            match msg.role {
                Role::System => {
                    messages_json.push(json!({
                        "role": "system",
                        "content": msg.text_content(),
                    }));
                }
                Role::User => {
                    let images: Vec<String> = msg
                        .parts
                        .iter()
                        .filter_map(|p| match p {
                            ContentPart::Image { data_base64, .. } => Some(data_base64.clone()),
                            _ => None,
                        })
                        .collect();
                    let mut obj = serde_json::Map::new();
                    obj.insert("role".into(), json!("user"));
                    obj.insert("content".into(), json!(msg.text_content()));
                    if !images.is_empty() {
                        obj.insert("images".into(), json!(images));
                    }
                    messages_json.push(Value::Object(obj));
                }
                Role::Assistant => {
                    let mut obj = serde_json::Map::new();
                    obj.insert("role".into(), json!("assistant"));
                    obj.insert("content".into(), json!(msg.text_content()));
                    let tcs = msg.tool_calls();
                    if !tcs.is_empty() {
                        let arr: Vec<Value> = tcs
                            .iter()
                            .map(|tc| {
                                json!({
                                    "function": {
                                        "name": tc.name,
                                        "arguments": tc.arguments,
                                    }
                                })
                            })
                            .collect();
                        obj.insert("tool_calls".into(), Value::Array(arr));
                    }
                    messages_json.push(Value::Object(obj));
                }
                Role::Tool => {
                    for p in &msg.parts {
                        if let ContentPart::ToolResult(res) = p {
                            messages_json.push(json!({
                                "role": "tool",
                                "tool_name": res.name,
                                "content": res.content,
                            }));
                        }
                    }
                }
            }
        }

        let mut options = serde_json::Map::new();
        if let Some(temp) = req.temperature {
            options.insert("temperature".into(), json!(temp));
        }
        if let Some(max_tok) = req.max_tokens {
            options.insert("num_predict".into(), json!(max_tok));
        }
        options.insert("num_ctx".into(), json!(caps.context_window));

        let mut body = serde_json::Map::new();
        body.insert("model".into(), json!(req.model));
        body.insert("messages".into(), Value::Array(messages_json));
        body.insert("stream".into(), json!(req.stream));
        body.insert("options".into(), Value::Object(options));
        if let Some(level) = self.levels.for_request(req) {
            body.insert("think".into(), json!(level));
        }

        if !req.tools.is_empty() {
            let tools_json: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters,
                        }
                    })
                })
                .collect();
            body.insert("tools".into(), Value::Array(tools_json));
        }

        Value::Object(body)
    }
}

impl LlmProvider for OllamaProvider {
    fn complete(
        &self,
        prep: &PreparedRequest,
        caps: &ModelCapabilities,
        mut on_event: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError> {
        loop {
            let level = self.levels.for_request(&prep.request);
            match (self.execute_once(prep, caps, &mut on_event), level) {
                // Many models only think or do not, and say so.
                (Err(LlmError::HttpStatus { status: 400, body }), Some(level))
                    if body.contains("think") =>
                {
                    self.levels.refuse(level);
                }
                (result, _) => return result,
            }
        }
    }

    fn thinking_level(&self, level: ThinkingLevel) -> Option<ThinkingLevel> {
        self.levels.apply(level)
    }
}

impl OllamaProvider {
    fn execute_once(
        &self,
        prep: &PreparedRequest,
        caps: &ModelCapabilities,
        on_event: &mut Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError> {
        let url = format!("{}/api/chat", self.base_url);
        let payload = self.build_payload(prep, caps);
        let body_bytes =
            serde_json::to_vec(&payload).map_err(|e| LlmError::Parse(e.to_string()))?;

        let mut header_pairs = vec![("Content-Type".to_string(), "application/json".to_string())];
        for (k, v) in &prep.request.extra_headers {
            header_pairs.push((k.clone(), v.clone()));
        }
        let header_refs: Vec<(&str, &str)> = header_pairs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();

        let mut text_buf = String::new();
        let mut thinking_buf = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut usage = TokenUsage::default();
        let mut hit_length_limit = false;
        let end = Cell::new(ReplyEnd::NotSeen);
        let mut cb = on_event.as_deref_mut();

        let mut process_line = |line: &str| -> Result<(), LlmError> {
            let v: Value = serde_json::from_str(line)
                .map_err(|e| LlmError::Parse(format!("invalid Ollama JSON: {e}")))?;
            if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
                return Err(crate::llm::transport::classify_http_error(400, &[], err));
            }
            if let Some(msg) = v.get("message") {
                if let Some(think) = msg.get("thinking").and_then(|s| s.as_str()) {
                    if !think.is_empty() {
                        thinking_buf.push_str(think);
                        if let Some(ref mut f) = cb {
                            f(StreamEvent::ThinkingDelta(think.to_string()));
                        }
                    }
                }
                if let Some(content) = msg.get("content").and_then(|s| s.as_str()) {
                    if !content.is_empty() {
                        text_buf.push_str(content);
                        if let Some(ref mut f) = cb {
                            f(StreamEvent::TextDelta(content.to_string()));
                        }
                    }
                }
                if let Some(tcs) = msg.get("tool_calls").and_then(|t| t.as_array()) {
                    for tc in tcs {
                        if let Some(func) = tc.get("function") {
                            let name = func
                                .get("name")
                                .and_then(|s| s.as_str())
                                .unwrap_or("")
                                .to_string();
                            let args = match func.get("arguments") {
                                Some(Value::String(s)) => parse_tool_arguments(s),
                                Some(other) => other.clone(),
                                None => json!({}),
                            };
                            if !name.is_empty() {
                                let id = format!("ollama_call_{}", tool_calls.len() + 1);
                                if let Some(ref mut f) = cb {
                                    f(StreamEvent::ToolCallStart {
                                        index: tool_calls.len(),
                                        id: id.clone(),
                                        name: name.clone(),
                                    });
                                }
                                tool_calls.push(ToolCall {
                                    id,
                                    name,
                                    arguments: args,
                                    thought_signature: None,
                                });
                            }
                        }
                    }
                }
            }
            if v.get("done").and_then(|d| d.as_bool()).unwrap_or(false) {
                end.set(ReplyEnd::Last);
                hit_length_limit = v.get("done_reason").and_then(|r| r.as_str()) == Some("length");
                usage.input_tokens = v
                    .get("prompt_eval_count")
                    .and_then(|n| n.as_u64())
                    .unwrap_or(0);
                usage.output_tokens = v.get("eval_count").and_then(|n| n.as_u64()).unwrap_or(0);
            }
            Ok(())
        };

        if !prep.request.stream {
            let resp = self
                .transport
                .send("POST", &url, &header_refs, Some(&body_bytes), 300)?;
            let text = String::from_utf8_lossy(&resp.body);
            process_line(&text)?;
        } else {
            let mut ndjson = NdjsonReader::default();
            stream_reply(
                &*self.transport,
                &url,
                &header_refs,
                &body_bytes,
                &end,
                &mut |piece| {
                    let lines = match piece {
                        Some(piece) => ndjson.feed(piece),
                        None => ndjson.finish(),
                    };
                    for line in lines {
                        process_line(&line)?;
                    }
                    Ok(())
                },
            )?;
        }

        let mut parts = Vec::new();
        if !thinking_buf.is_empty() {
            parts.push(ContentPart::Thinking {
                text: thinking_buf,
                signature: None,
            });
        }
        if !text_buf.is_empty() {
            parts.push(ContentPart::text(text_buf));
        }
        for tc in tool_calls {
            parts.push(ContentPart::ToolCall(tc));
        }

        let stop_reason = if parts.iter().any(|p| matches!(p, ContentPart::ToolCall(_))) {
            StopReason::ToolUse
        } else if hit_length_limit {
            StopReason::MaxTokens
        } else {
            StopReason::EndTurn
        };

        Ok(CompletionResponse {
            message: Message {
                role: Role::Assistant,
                parts,
            },
            stop_reason,
            usage,
            model: prep.request.model.clone(),
            raw_provider: "ollama".to_string(),
        })
    }
}
