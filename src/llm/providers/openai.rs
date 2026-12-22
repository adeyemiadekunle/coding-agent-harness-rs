use crate::llm::capabilities::{ModelCapabilities, ProviderKind, SystemRoleMode};
use crate::llm::normalize::PreparedRequest;
use crate::llm::transport::{HttpTransport, LlmError, SseReader};
use crate::llm::types::{
    CompletionResponse, ContentPart, Message, Role, StopReason, StreamEvent, TokenUsage, ToolCall,
    ToolChoice,
};
use crate::llm::LlmProvider;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

const ADAPT_MAX_COMPLETION_TOKENS: u8 = 1 << 0;
const ADAPT_STRIP_TEMPERATURE: u8 = 1 << 1;
const ADAPT_STRIP_STREAM_OPTIONS: u8 = 1 << 2;
const ADAPT_STRIP_REASONING_EFFORT: u8 = 1 << 3;
const ADAPT_DEMOTE_DEVELOPER_ROLE: u8 = 1 << 4;

fn detect_openai_param_adaptation(body: &str) -> u8 {
    let lower = body.to_ascii_lowercase();
    let mut bits = 0u8;
    if lower.contains("max_completion_tokens")
        || (lower.contains("max_tokens")
            && (lower.contains("unsupported") || lower.contains("not supported")))
    {
        bits |= ADAPT_MAX_COMPLETION_TOKENS;
    }
    if lower.contains("temperature")
        && (lower.contains("unsupported")
            || lower.contains("not supported")
            || lower.contains("does not support")
            || lower.contains("only the default"))
    {
        bits |= ADAPT_STRIP_TEMPERATURE;
    }
    if lower.contains("stream_options") {
        bits |= ADAPT_STRIP_STREAM_OPTIONS;
    }
    if lower.contains("reasoning_effort") {
        bits |= ADAPT_STRIP_REASONING_EFFORT;
    }
    if lower.contains("developer") && lower.contains("role") {
        bits |= ADAPT_DEMOTE_DEVELOPER_ROLE;
    }
    bits
}

/// OpenAI Chat Completions adapter covering OpenAI, NVIDIA NIM, OpenRouter, DeepSeek, Groq,
/// Together, Mistral, xAI, and any local/cloud OpenAI-compatible server (vLLM, llama.cpp, LM Studio).
pub struct OpenAiChatProvider {
    pub provider_kind: ProviderKind,
    pub base_url: String,
    pub api_key: Option<String>,
    pub transport: Arc<dyn HttpTransport>,
    pub adaptations: AtomicU8,
}

impl OpenAiChatProvider {
    pub fn new(
        provider_kind: ProviderKind,
        base_url: String,
        api_key: Option<String>,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        Self {
            provider_kind,
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            transport,
            adaptations: AtomicU8::new(0),
        }
    }

    fn build_payload(&self, prep: &PreparedRequest, caps: &ModelCapabilities, flags: u8) -> Value {
        let req = &prep.request;
        let mut messages_json = Vec::with_capacity(req.messages.len());

        for msg in &req.messages {
            match msg.role {
                Role::System => {
                    let role_str = match caps.system_role_mode {
                        SystemRoleMode::Developer
                            if (flags & ADAPT_DEMOTE_DEVELOPER_ROLE) == 0 =>
                        {
                            "developer"
                        }
                        _ => "system",
                    };
                    messages_json.push(json!({
                        "role": role_str,
                        "content": msg.text_content(),
                    }));
                }
                Role::User => {
                    let has_images = msg
                        .parts
                        .iter()
                        .any(|p| matches!(p, ContentPart::Image { .. }));
                    if has_images {
                        let content_parts: Vec<Value> = msg
                            .parts
                            .iter()
                            .filter_map(|p| match p {
                                ContentPart::Text { text } => {
                                    Some(json!({"type": "text", "text": text}))
                                }
                                ContentPart::Image {
                                    media_type,
                                    data_base64,
                                } => Some(json!({
                                    "type": "image_url",
                                    "image_url": {
                                        "url": format!("data:{media_type};base64,{data_base64}")
                                    }
                                })),
                                _ => None,
                            })
                            .collect();
                        messages_json.push(json!({
                            "role": "user",
                            "content": content_parts,
                        }));
                    } else {
                        messages_json.push(json!({
                            "role": "user",
                            "content": msg.text_content(),
                        }));
                    }
                }
                Role::Assistant => {
                    let text = msg.text_content();
                    let thinking = msg.thinking_content();
                    let tool_calls = msg.tool_calls();

                    let mut obj = serde_json::Map::new();
                    obj.insert("role".into(), json!("assistant"));
                    if text.is_empty() && !tool_calls.is_empty() {
                        obj.insert("content".into(), Value::Null);
                    } else {
                        obj.insert("content".into(), json!(text));
                    }
                    if !thinking.is_empty() && self.provider_kind == ProviderKind::DeepSeek {
                        obj.insert("reasoning_content".into(), json!(thinking));
                    }
                    if !tool_calls.is_empty() {
                        let tcs: Vec<Value> = tool_calls
                            .iter()
                            .map(|tc| {
                                let args_str = serde_json::to_string(&tc.arguments)
                                    .unwrap_or_else(|_| "{}".into());
                                json!({
                                    "id": tc.id,
                                    "type": "function",
                                    "function": {
                                        "name": tc.name,
                                        "arguments": args_str,
                                    }
                                })
                            })
                            .collect();
                        obj.insert("tool_calls".into(), Value::Array(tcs));
                    }
                    messages_json.push(Value::Object(obj));
                }
                Role::Tool => {
                    for part in &msg.parts {
                        if let ContentPart::ToolResult(res) = part {
                            messages_json.push(json!({
                                "role": "tool",
                                "tool_call_id": res.tool_call_id,
                                "content": res.content,
                            }));
                        }
                    }
                }
            }
        }

        let mut body = serde_json::Map::new();
        body.insert("model".into(), json!(req.model));
        body.insert("messages".into(), Value::Array(messages_json));
        body.insert("stream".into(), json!(req.stream));

        if (flags & ADAPT_STRIP_TEMPERATURE) == 0 {
            if let Some(temp) = req.temperature {
                body.insert("temperature".into(), json!(temp));
            }
        }
        if let Some(max_tok) = req.max_tokens {
            if caps.is_reasoning_model || (flags & ADAPT_MAX_COMPLETION_TOKENS) != 0 {
                body.insert("max_completion_tokens".into(), json!(max_tok));
            } else {
                body.insert("max_tokens".into(), json!(max_tok));
            }
        }
        if !req.stop_sequences.is_empty() {
            body.insert("stop".into(), json!(req.stop_sequences));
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
            match &req.tool_choice {
                ToolChoice::Auto => {
                    body.insert("tool_choice".into(), json!("auto"));
                }
                ToolChoice::None => {
                    body.insert("tool_choice".into(), json!("none"));
                }
                ToolChoice::Required => {
                    body.insert("tool_choice".into(), json!("required"));
                }
                ToolChoice::Specific(name) => {
                    body.insert(
                        "tool_choice".into(),
                        json!({"type": "function", "function": {"name": name}}),
                    );
                }
            }
        }
        if req.stream
            && self.provider_kind != ProviderKind::Mistral
            && (flags & ADAPT_STRIP_STREAM_OPTIONS) == 0
        {
            body.insert("stream_options".into(), json!({"include_usage": true}));
        }
        if (flags & ADAPT_STRIP_REASONING_EFFORT) == 0 {
            if let Some(budget) = req.thinking_budget_tokens {
                let effort = if budget <= 2048 {
                    "low"
                } else if budget <= 8192 {
                    "medium"
                } else {
                    "high"
                };
                body.insert("reasoning_effort".into(), json!(effort));
            }
        }
        Value::Object(body)
    }

    fn parse_non_streaming(&self, body: &[u8], model: &str) -> Result<CompletionResponse, LlmError> {
        let v: Value = serde_json::from_slice(body)
            .map_err(|e| LlmError::Parse(format!("invalid OpenAI JSON response: {e}")))?;

        let choice = v
            .get("choices")
            .and_then(|c| c.get(0))
            .ok_or_else(|| LlmError::Parse("missing choices[0] in OpenAI response".into()))?;
        let msg_obj = choice
            .get("message")
            .ok_or_else(|| LlmError::Parse("missing message in OpenAI choice".into()))?;

        let mut parts = Vec::new();
        if let Some(reasoning) = msg_obj
            .get("reasoning_content")
            .or_else(|| msg_obj.get("reasoning"))
            .and_then(|r| r.as_str())
        {
            if !reasoning.is_empty() {
                parts.push(ContentPart::Thinking {
                    text: reasoning.to_string(),
                    signature: None,
                });
            }
        }

        if let Some(content) = msg_obj.get("content").and_then(|c| c.as_str()) {
            if !content.is_empty() {
                parts.push(ContentPart::text(content));
            }
        }

        if let Some(tcs) = msg_obj.get("tool_calls").and_then(|t| t.as_array()) {
            for (idx, tc) in tcs.iter().enumerate() {
                let id = tc
                    .get("id")
                    .and_then(|s| s.as_str())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| format!("call_{}", idx + 1));
                let func = tc.get("function").unwrap_or(&Value::Null);
                let name = func
                    .get("name")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string();
                let args_val = match func.get("arguments") {
                    Some(Value::String(s)) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
                    Some(other) if other.is_object() => other.clone(),
                    _ => json!({}),
                };
                if !name.is_empty() {
                    parts.push(ContentPart::ToolCall(ToolCall {
                        id,
                        name,
                        arguments: args_val,
                        thought_signature: None,
                    }));
                }
            }
        }

        let stop_reason = match choice.get("finish_reason").and_then(|f| f.as_str()) {
            Some("tool_calls") | Some("function_call") => StopReason::ToolUse,
            Some("length") => StopReason::MaxTokens,
            Some("content_filter") => StopReason::StopSequence,
            _ => {
                if parts.iter().any(|p| matches!(p, ContentPart::ToolCall(_))) {
                    StopReason::ToolUse
                } else {
                    StopReason::EndTurn
                }
            }
        };

        let usage = parse_openai_usage(v.get("usage"));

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
            raw_provider: self.provider_kind.as_str().to_string(),
        })
    }
}

fn parse_openai_usage(usage_opt: Option<&Value>) -> TokenUsage {
    let Some(u) = usage_opt else {
        return TokenUsage::default();
    };
    let input_tokens = u.get("prompt_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
    let output_tokens = u
        .get("completion_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let reasoning_tokens = u
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let cached_tokens = u
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    TokenUsage {
        input_tokens,
        output_tokens,
        reasoning_tokens,
        cached_tokens,
    }
}

impl LlmProvider for OpenAiChatProvider {
    fn complete(
        &self,
        prep: &PreparedRequest,
        caps: &ModelCapabilities,
        mut on_event: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError> {
        for _attempt in 0..4 {
            let flags = self.adaptations.load(Ordering::Relaxed);
            match self.execute_once(prep, caps, flags, &mut on_event) {
                Ok(resp) => return Ok(resp),
                Err(LlmError::HttpStatus { status, body })
                    if matches!(status, 400 | 422) =>
                {
                    let new_bits = detect_openai_param_adaptation(&body);
                    if (new_bits & !flags) != 0 {
                        self.adaptations.fetch_or(new_bits, Ordering::Relaxed);
                        continue;
                    }
                    return Err(LlmError::HttpStatus { status, body });
                }
                Err(e) => return Err(e),
            }
        }
        let flags = self.adaptations.load(Ordering::Relaxed);
        self.execute_once(prep, caps, flags, &mut on_event)
    }
}

impl OpenAiChatProvider {
    fn execute_once(
        &self,
        prep: &PreparedRequest,
        caps: &ModelCapabilities,
        flags: u8,
        on_event: &mut Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError> {
        let url = if self.provider_kind == ProviderKind::AzureOpenAi {
            if self.base_url.contains("/deployments/") {
                format!("{}/chat/completions?api-version=2024-10-21", self.base_url)
            } else {
                let deployment = prep
                    .request
                    .model
                    .strip_prefix("azure/")
                    .unwrap_or(&prep.request.model);
                format!(
                    "{}/openai/deployments/{}/chat/completions?api-version=2024-10-21",
                    self.base_url, deployment
                )
            }
        } else {
            format!("{}/chat/completions", self.base_url)
        };
        let payload = self.build_payload(prep, caps, flags);
        let body_bytes =
            serde_json::to_vec(&payload).map_err(|e| LlmError::Parse(e.to_string()))?;

        let mut header_pairs: Vec<(String, String)> =
            vec![("Content-Type".into(), "application/json".into())];
        if let Some(key) = &self.api_key {
            if self.provider_kind == ProviderKind::AzureOpenAi {
                header_pairs.push(("api-key".into(), key.clone()));
            } else {
                header_pairs.push(("Authorization".into(), format!("Bearer {key}")));
            }
        } else if !self.provider_kind.env_api_key_vars().is_empty()
            && self.provider_kind != ProviderKind::OpenAiCompatible
        {
            return Err(LlmError::AuthMissing(format!(
                "set {} or pass --api-key for {}",
                self.provider_kind.env_api_key_vars().join(" / "),
                self.provider_kind
            )));
        }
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
            return self.parse_non_streaming(&resp.body, &prep.request.model);
        }

        let mut sse = SseReader::default();
        let mut text_buf = String::new();
        let mut thinking_buf = String::new();
        let mut tool_acc: BTreeMap<usize, (String, String, String)> = BTreeMap::new();
        let mut finish_reason: Option<String> = None;
        let mut usage = TokenUsage::default();
        let mut resp_model = prep.request.model.clone();
        let mut cb = on_event.as_deref_mut();

        let mut process_data = |data: &str| {
            let trimmed = data.trim();
            if trimmed.is_empty() || trimmed == "[DONE]" {
                return;
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                return;
            };
            if let Some(m) = v.get("model").and_then(|m| m.as_str()) {
                resp_model = m.to_string();
            }
            if v.get("usage").is_some_and(|u| !u.is_null()) {
                usage = parse_openai_usage(v.get("usage"));
                if let Some(ref mut f) = cb {
                    f(StreamEvent::Usage(usage));
                }
            }
            if let Some(choice) = v.get("choices").and_then(|c| c.get(0)) {
                if let Some(fr) = choice.get("finish_reason").and_then(|s| s.as_str()) {
                    finish_reason = Some(fr.to_string());
                }
                if let Some(delta) = choice.get("delta") {
                    if let Some(r) = delta
                        .get("reasoning_content")
                        .or_else(|| delta.get("reasoning"))
                        .and_then(|s| s.as_str())
                    {
                        if !r.is_empty() {
                            thinking_buf.push_str(r);
                            if let Some(ref mut f) = cb {
                                f(StreamEvent::ThinkingDelta(r.to_string()));
                            }
                        }
                    }
                    if let Some(c) = delta.get("content").and_then(|s| s.as_str()) {
                        if !c.is_empty() {
                            text_buf.push_str(c);
                            if let Some(ref mut f) = cb {
                                f(StreamEvent::TextDelta(c.to_string()));
                            }
                        }
                    }
                    if let Some(tcs) = delta.get("tool_calls").and_then(|t| t.as_array()) {
                        for tc in tcs {
                            let idx = tc.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                            let entry = tool_acc.entry(idx).or_insert_with(|| {
                                (format!("call_{}", idx + 1), String::new(), String::new())
                            });
                            if let Some(id) = tc.get("id").and_then(|s| s.as_str()) {
                                if !id.is_empty() {
                                    entry.0 = id.to_string();
                                }
                            }
                            if let Some(func) = tc.get("function") {
                                if let Some(name) = func.get("name").and_then(|s| s.as_str()) {
                                    if !name.is_empty() {
                                        entry.1 = name.to_string();
                                        if let Some(ref mut f) = cb {
                                            f(StreamEvent::ToolCallStart {
                                                index: idx,
                                                id: entry.0.clone(),
                                                name: entry.1.clone(),
                                            });
                                        }
                                    }
                                }
                                if let Some(args) = func.get("arguments").and_then(|s| s.as_str()) {
                                    entry.2.push_str(args);
                                    if let Some(ref mut f) = cb {
                                        f(StreamEvent::ToolCallDelta {
                                            index: idx,
                                            arguments_delta: args.to_string(),
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
        };

        self.transport.send_stream(
            "POST",
            &url,
            &header_refs,
            Some(&body_bytes),
            300,
            &mut |chunk| {
                for (_, data) in sse.feed(chunk) {
                    process_data(&data);
                }
                Ok(())
            },
        )?;
        for (_, data) in sse.finish() {
            process_data(&data);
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
        for (_, (id, name, args_str)) in tool_acc {
            if !name.is_empty() {
                let arguments = if args_str.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(&args_str).unwrap_or_else(|_| json!({}))
                };
                parts.push(ContentPart::ToolCall(ToolCall {
                    id,
                    name,
                    arguments,
                    thought_signature: None,
                }));
            }
        }

        let stop_reason = match finish_reason.as_deref() {
            Some("tool_calls") | Some("function_call") => StopReason::ToolUse,
            Some("length") => StopReason::MaxTokens,
            Some("content_filter") => StopReason::StopSequence,
            _ => {
                if parts.iter().any(|p| matches!(p, ContentPart::ToolCall(_))) {
                    StopReason::ToolUse
                } else {
                    StopReason::EndTurn
                }
            }
        };

        Ok(CompletionResponse {
            message: Message {
                role: Role::Assistant,
                parts,
            },
            stop_reason,
            usage,
            model: resp_model,
            raw_provider: self.provider_kind.as_str().to_string(),
        })
    }
}
