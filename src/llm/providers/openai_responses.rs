use crate::llm::capabilities::ModelCapabilities;
use crate::llm::level_cap::LevelCap;
use crate::llm::normalize::PreparedRequest;
use crate::llm::thinking::ThinkingLevel;
use crate::llm::transport::{
    provider_error, stream_reply, HttpTransport, LlmError, ReplyEnd, SseReader,
};
use crate::llm::types::{
    parse_tool_arguments, CompletionResponse, ContentPart, Message, Role, StopReason, StreamEvent,
    TokenUsage, ToolCall, ToolChoice,
};
use crate::llm::web_search::{self, WebAnswer};
use crate::llm::LlmProvider;
use serde_json::{json, Value};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Adapter for the OpenAI Responses API (`/v1/responses`), supporting reasoning
/// summaries and `function_call` / `function_call_output` items.
#[non_exhaustive]
pub struct OpenAiResponsesProvider {
    pub base_url: String,
    pub api_key: Option<String>,
    pub transport: Arc<dyn HttpTransport>,
    /// The name to send, if the user's cloud has another one for the model.
    pub deployment: Option<String>,
    levels: LevelCap,
}

impl OpenAiResponsesProvider {
    pub fn new(
        base_url: String,
        api_key: Option<String>,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            transport,
            deployment: None,
            levels: LevelCap::default(),
        }
    }

    fn build_payload(&self, prep: &PreparedRequest) -> Value {
        let req = &prep.request;
        let mut input_items = Vec::new();

        for msg in &req.messages {
            match msg.role {
                Role::System => {}
                Role::User => {
                    let mut content = Vec::new();
                    for p in &msg.parts {
                        match p {
                            ContentPart::Text { text } => {
                                content.push(json!({"type": "input_text", "text": text}));
                            }
                            ContentPart::Image {
                                media_type,
                                data_base64,
                            } => {
                                content.push(json!({
                                    "type": "input_image",
                                    "image_url": format!("data:{media_type};base64,{data_base64}"),
                                }));
                            }
                            _ => {}
                        }
                    }
                    input_items.push(json!({
                        "type": "message",
                        "role": "user",
                        "content": content,
                    }));
                }
                Role::Assistant => {
                    for part in &msg.parts {
                        match part {
                            ContentPart::Text { text } if !text.is_empty() => {
                                input_items.push(json!({
                                    "type": "message",
                                    "role": "assistant",
                                    "content": [{"type": "output_text", "text": text}],
                                }));
                            }
                            ContentPart::Thinking {
                                signature: Some(kept),
                                ..
                            } => input_items.extend(kept_reasoning(kept, &req.model)),
                            ContentPart::ToolCall(tc) => {
                                let arguments = serde_json::to_string(&tc.arguments);
                                input_items.push(json!({
                                    "type": "function_call",
                                    "call_id": tc.id,
                                    "name": tc.name,
                                    "arguments": arguments.unwrap_or_else(|_| "{}".into()),
                                }));
                            }
                            _ => {}
                        }
                    }
                }
                Role::Tool => {
                    for p in &msg.parts {
                        if let ContentPart::ToolResult(res) = p {
                            input_items.push(json!({
                                "type": "function_call_output",
                                "call_id": res.tool_call_id,
                                "output": res.content,
                            }));
                        }
                    }
                }
            }
        }

        let mut body = serde_json::Map::new();
        let model = self.deployment.as_ref().unwrap_or(&req.model);
        body.insert("model".into(), json!(model));
        body.insert("input".into(), Value::Array(input_items));
        body.insert("stream".into(), json!(req.stream));
        let is_at = |place: &str| self.base_url.contains(place);
        let takes_cache_key = is_at("//api.openai.com") || is_at(".azure.com/");
        if takes_cache_key {
            body.insert(
                "prompt_cache_key".into(),
                json!(super::openai::cache_key(req)),
            );
        }
        if takes_cache_key || is_at("//bedrock-") {
            // The reply then holds the model's reasoning, encrypted, for us to send back.
            body.insert("store".into(), json!(false));
        }

        if let Some(sys) = &prep.system_prompt {
            body.insert("instructions".into(), json!(sys));
        }
        if let Some(max_tok) = req.max_tokens {
            body.insert("max_output_tokens".into(), json!(max_tok));
        }
        if let Some(temp) = req.temperature {
            body.insert("temperature".into(), json!(temp));
        }
        if let Some(effort) = self.levels.for_request(req) {
            body.insert(
                "reasoning".into(),
                json!({ "effort": effort, "summary": "auto" }),
            );
        }
        if !req.tools.is_empty() {
            let tools_json: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    })
                })
                .collect();
            body.insert("tools".into(), Value::Array(tools_json));
            body.insert(
                "tool_choice".into(),
                match &req.tool_choice {
                    ToolChoice::None => json!("none"),
                    ToolChoice::Required => json!("required"),
                    ToolChoice::Specific(name) => json!({"type": "function", "name": name}),
                    _ => json!("auto"),
                },
            );
        }

        Value::Object(body)
    }

    fn parse_response_object(
        &self,
        v: &Value,
        model: &str,
    ) -> Result<CompletionResponse, LlmError> {
        if let Some(err) = provider_error(v) {
            return Err(err);
        }
        let mut parts = Vec::new();
        if let Some(outputs) = v.get("output").and_then(|o| o.as_array()) {
            for item in outputs {
                match item.get("type").and_then(|t| t.as_str()) {
                    Some("reasoning") => {
                        let summary = item.get("summary").and_then(|s| s.as_array());
                        let texts = summary.into_iter().flatten();
                        let texts: Vec<&str> = texts.filter_map(|s| s["text"].as_str()).collect();
                        let text = texts.join("\n");
                        let is_whole = item["encrypted_content"].is_string();
                        let signature = is_whole
                            .then(|| json!({ "model": model, "reasoning": item }).to_string());
                        if !text.is_empty() || signature.is_some() {
                            parts.push(ContentPart::Thinking { text, signature });
                        }
                    }
                    Some("message") => {
                        if let Some(content) = item.get("content").and_then(|c| c.as_array()) {
                            for c in content {
                                if let Some(text) = c.get("text").and_then(|t| t.as_str()) {
                                    if !text.is_empty() {
                                        parts.push(ContentPart::text(text));
                                    }
                                }
                            }
                        }
                    }
                    Some("function_call") => {
                        let id = item
                            .get("call_id")
                            .or_else(|| item.get("id"))
                            .and_then(|s| s.as_str())
                            .unwrap_or("call_1")
                            .to_string();
                        let name = item
                            .get("name")
                            .and_then(|s| s.as_str())
                            .unwrap_or("")
                            .to_string();
                        let args_str = item
                            .get("arguments")
                            .and_then(|s| s.as_str())
                            .unwrap_or("{}");
                        let arguments = parse_tool_arguments(args_str);
                        if !name.is_empty() {
                            parts.push(ContentPart::ToolCall(ToolCall {
                                id,
                                name,
                                arguments,
                                thought_signature: None,
                            }));
                        }
                    }
                    _ => {}
                }
            }
        }

        let usage = parse_responses_usage(v.get("usage"));
        let stop_reason = if parts.iter().any(|p| matches!(p, ContentPart::ToolCall(_))) {
            StopReason::ToolUse
        } else if v
            .pointer("/incomplete_details/reason")
            .and_then(|r| r.as_str())
            == Some("max_output_tokens")
        {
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
            model: v
                .get("model")
                .and_then(|m| m.as_str())
                .unwrap_or(model)
                .to_string(),
            raw_provider: "openai-responses".to_string(),
        })
    }
}

/// The reasoning item in the signature of a thinking part, for the model that wrote it.
fn kept_reasoning(signature: &str, model: &str) -> Option<Value> {
    let mut kept: Value = serde_json::from_str(signature).ok()?;
    (kept["model"] == model && kept["reasoning"]["type"] == "reasoning")
        .then(|| kept["reasoning"].take())
}

fn parse_responses_usage(u_opt: Option<&Value>) -> TokenUsage {
    let Some(u) = u_opt else {
        return TokenUsage::default();
    };
    TokenUsage {
        cache_write_tokens: u
            .get("input_tokens_details")
            .and_then(|d| d.get("cache_write_tokens"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        input_tokens: u.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
        output_tokens: u.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
        reasoning_tokens: u
            .get("output_tokens_details")
            .and_then(|d| d.get("reasoning_tokens"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        cached_tokens: u
            .get("input_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        cost_usd: None,
    }
}

impl OpenAiResponsesProvider {
    fn execute_once(
        &self,
        prep: &PreparedRequest,
        on_event: &mut Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError> {
        let Some(key) = &self.api_key else {
            return Err(crate::llm::auth_missing(
                crate::llm::capabilities::ProviderKind::OpenAiResponses,
            ));
        };

        let url = format!("{}/responses", self.base_url);
        let payload = self.build_payload(prep);
        let body_bytes =
            serde_json::to_vec(&payload).map_err(|e| LlmError::Parse(e.to_string()))?;

        let mut header_pairs = vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            ("Authorization".to_string(), format!("Bearer {key}")),
        ];
        for (k, v) in &prep.request.extra_headers {
            header_pairs.push((k.clone(), v.clone()));
        }
        let header_refs: Vec<(&str, &str)> = header_pairs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();

        if !prep.request.stream {
            let resp = self
                .transport
                .send("POST", &url, &header_refs, Some(&body_bytes), 300)?;
            let v: Value = serde_json::from_slice(&resp.body)
                .map_err(|e| LlmError::Parse(format!("invalid Responses JSON: {e}")))?;
            return self.parse_response_object(&v, &prep.request.model);
        }

        let mut sse = SseReader::default();
        let mut text_buf = String::new();
        let mut thinking_buf = String::new();
        let mut calls: BTreeMap<usize, (String, String, String)> = BTreeMap::new();
        let mut completed_resp: Option<Value> = None;
        let end = Cell::new(ReplyEnd::NotSeen);
        let mut usage = TokenUsage::default();
        let mut cb = on_event.as_deref_mut();

        let mut handle_event = |ev: Option<String>, data: &str| -> Result<(), LlmError> {
            let trimmed = data.trim();
            if trimmed.is_empty() || trimmed == "[DONE]" {
                return Ok(());
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                return Ok(());
            };
            let kind = ev
                .as_deref()
                .or_else(|| v.get("type").and_then(|t| t.as_str()))
                .unwrap_or("");
            match kind {
                "response.output_text.delta" => {
                    if let Some(d) = v.get("delta").and_then(|s| s.as_str()) {
                        text_buf.push_str(d);
                        if let Some(ref mut f) = cb {
                            f(StreamEvent::TextDelta(d.to_string()));
                        }
                    }
                }
                "response.reasoning_summary_text.delta" => {
                    if let Some(d) = v.get("delta").and_then(|s| s.as_str()) {
                        thinking_buf.push_str(d);
                        if let Some(ref mut f) = cb {
                            f(StreamEvent::ThinkingDelta(d.to_string()));
                        }
                    }
                }
                "response.output_item.added" => {
                    let idx = v.get("output_index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                    if let Some(item) = v.get("item") {
                        if item.get("type").and_then(|t| t.as_str()) == Some("function_call") {
                            let id = item
                                .get("call_id")
                                .or_else(|| item.get("id"))
                                .and_then(|s| s.as_str())
                                .unwrap_or("call_1")
                                .to_string();
                            let name = item
                                .get("name")
                                .and_then(|s| s.as_str())
                                .unwrap_or("")
                                .to_string();
                            calls.insert(idx, (id.clone(), name.clone(), String::new()));
                            if let Some(ref mut f) = cb {
                                f(StreamEvent::ToolCallStart {
                                    index: idx,
                                    id,
                                    name,
                                });
                            }
                        }
                    }
                }
                "response.function_call_arguments.delta" => {
                    let idx = v.get("output_index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                    if let Some(d) = v.get("delta").and_then(|s| s.as_str()) {
                        let entry = calls.entry(idx).or_insert_with(|| {
                            (format!("call_{}", idx + 1), String::new(), String::new())
                        });
                        entry.2.push_str(d);
                        if let Some(ref mut f) = cb {
                            f(StreamEvent::ToolCallDelta {
                                index: idx,
                                arguments_delta: d.to_string(),
                            });
                        }
                    }
                }
                "error" => {
                    // The fields sit at the top level here, or under `error`.
                    let wrapped = json!({ "error": v });
                    return Err(provider_error(&v)
                        .or_else(|| provider_error(&wrapped))
                        .unwrap_or_else(|| LlmError::Transport(trimmed.to_string())));
                }
                "response.failed" => {
                    return Err(v
                        .get("response")
                        .and_then(provider_error)
                        .unwrap_or_else(|| LlmError::Transport("response failed".into())));
                }
                "response.completed" | "response.incomplete" => {
                    end.set(ReplyEnd::Last);
                    if let Some(resp) = v.get("response") {
                        usage = parse_responses_usage(resp.get("usage"));
                        completed_resp = Some(resp.clone());
                    }
                }
                _ => {}
            }
            Ok(())
        };

        stream_reply(
            &*self.transport,
            &url,
            &header_refs,
            &body_bytes,
            &end,
            &mut |piece| {
                let events = match piece {
                    Some(piece) => sse.feed(piece),
                    None => sse.finish(),
                };
                for (ev, data) in events {
                    handle_event(ev, &data)?;
                }
                Ok(())
            },
        )?;

        let mut stopped_early = false;
        if let Some(resp) = completed_resp {
            let parsed = self.parse_response_object(&resp, &prep.request.model)?;
            if !parsed.message.parts.is_empty() {
                return Ok(parsed);
            }
            stopped_early = parsed.stop_reason == StopReason::MaxTokens;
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
        for (_, (id, name, args)) in calls {
            if !name.is_empty() {
                let arguments = parse_tool_arguments(&args);
                parts.push(ContentPart::ToolCall(ToolCall {
                    id,
                    name,
                    arguments,
                    thought_signature: None,
                }));
            }
        }
        let stop_reason = if parts.iter().any(|p| matches!(p, ContentPart::ToolCall(_))) {
            StopReason::ToolUse
        } else if stopped_early {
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
            raw_provider: "openai-responses".to_string(),
        })
    }
}

impl LlmProvider for OpenAiResponsesProvider {
    fn complete(
        &self,
        prep: &PreparedRequest,
        _caps: &ModelCapabilities,
        mut on_event: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError> {
        loop {
            let level = self.levels.for_request(&prep.request);
            match (self.execute_once(prep, &mut on_event), level) {
                (Err(LlmError::HttpStatus { status: 400, body }), Some(level))
                    if super::openai::is_about_effort(&body) =>
                {
                    // At most twice: then none is left to refuse.
                    self.levels.refuse(level);
                }
                (result, _) => return result,
            }
        }
    }

    fn thinking_level(&self, level: ThinkingLevel) -> Option<ThinkingLevel> {
        self.levels.apply(level)
    }

    fn has_web_search(&self) -> bool {
        web_search::is_at(&self.base_url, "api.openai.com")
    }

    fn web_search(
        &self,
        model: &str,
        query: &str,
        extra_headers: &BTreeMap<String, String>,
    ) -> Result<WebAnswer, LlmError> {
        let Some(key) = &self.api_key else {
            return Err(crate::llm::auth_missing(
                crate::llm::capabilities::ProviderKind::OpenAiResponses,
            ));
        };
        let body = json!({
            "model": model,
            "input": web_search::question(query),
            "tools": [{ "type": "web_search" }],
            "max_tool_calls": web_search::MAX_SEARCHES,
            "max_output_tokens": web_search::MAX_TOKENS,
            "store": false,
        });
        let reply = web_search::post(
            &*self.transport,
            &format!("{}/responses", self.base_url),
            &[("Authorization", &format!("Bearer {key}"))],
            extra_headers,
            &body,
        )?;
        let mut answer = web_search::read_openai(&reply);
        answer.usage = parse_responses_usage(reply.get("usage"));
        Ok(answer)
    }
}
