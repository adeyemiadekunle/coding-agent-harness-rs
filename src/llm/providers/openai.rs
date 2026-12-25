use crate::llm::capabilities::{ModelCapabilities, ProviderKind, SystemRoleMode};
use crate::llm::level_cap::LevelCap;
use crate::llm::normalize::PreparedRequest;
use crate::llm::openrouter::add_reasoning_details;
use crate::llm::thinking::ThinkingLevel;
use crate::llm::transport::{
    provider_error, stream_reply, HttpTransport, LlmError, ReplyEnd, SseReader,
};
use crate::llm::types::{
    parse_tool_arguments, CompletionRequest, CompletionResponse, ContentPart, Message, Role,
    StopReason, StreamEvent, TokenUsage, ToolCall, ToolChoice,
};
use crate::llm::web_search::{is_at, WebAnswer};
use crate::llm::LlmProvider;
use serde_json::{json, Value};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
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
    if is_about_effort(body) {
        bits |= ADAPT_STRIP_REASONING_EFFORT;
    }
    if lower.contains("developer") && lower.contains("role") {
        bits |= ADAPT_DEMOTE_DEVELOPER_ROLE;
    }
    bits
}

/// Whether an error says that the model does not take this thinking level, or none.
pub(super) fn is_about_effort(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    ["reasoning_effort", "reasoning.effort", "reasoning effort"]
        .iter()
        .any(|name| lower.contains(name))
}

/// OpenAI Chat Completions adapter covering OpenAI, NVIDIA NIM, OpenRouter, DeepSeek, Groq,
/// Together, Mistral, xAI, and any local/cloud OpenAI-compatible server (vLLM, llama.cpp, LM Studio).
#[non_exhaustive]
pub struct OpenAiChatProvider {
    pub provider_kind: ProviderKind,
    pub base_url: String,
    pub api_key: Option<String>,
    pub transport: Arc<dyn HttpTransport>,
    pub adaptations: AtomicU8,
    levels: LevelCap,
    /// The name to send, if the user's cloud has another one for the model.
    pub deployment: Option<String>,
}

/// The same for every request of a conversation, and different for others.
pub(super) fn cache_key(req: &CompletionRequest) -> String {
    let mut hasher = std::hash::DefaultHasher::new();
    let mut beginning = req.messages.iter();
    for message in beginning.by_ref() {
        message.text_content().hash(&mut hasher);
        if message.role == Role::User {
            break;
        }
    }
    format!("kestrel-{:016x}", hasher.finish())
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
            levels: LevelCap::default(),
            deployment: None,
        }
    }

    fn build_payload(&self, prep: &PreparedRequest, caps: &ModelCapabilities, flags: u8) -> Value {
        let req = &prep.request;
        let mut messages_json = Vec::with_capacity(req.messages.len());

        for msg in &req.messages {
            match msg.role {
                Role::System => {
                    let role_str = match caps.system_role_mode {
                        SystemRoleMode::Developer if (flags & ADAPT_DEMOTE_DEVELOPER_ROLE) == 0 => {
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
                    if self.provider_kind == ProviderKind::OpenRouter {
                        let details = signed_reasoning_details(msg);
                        if !details.is_empty() {
                            obj.insert("reasoning_details".into(), Value::Array(details));
                        }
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
        let model = self.deployment.as_ref().unwrap_or(&req.model);
        body.insert("model".into(), json!(model));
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
                _ => {
                    body.insert("tool_choice".into(), json!("auto"));
                }
            }
        }
        if req.stream && (flags & ADAPT_STRIP_STREAM_OPTIONS) == 0 {
            body.insert("stream_options".into(), json!({"include_usage": true}));
        }
        if (flags & ADAPT_STRIP_REASONING_EFFORT) == 0 {
            if let Some(effort) = self.levels.for_request(req) {
                if self.provider_kind == ProviderKind::OpenRouter {
                    body.insert("reasoning".into(), json!({ "effort": effort }));
                } else {
                    body.insert("reasoning_effort".into(), json!(effort));
                }
            }
        }
        // Most companies cache on their own. Claude does only when asked, and an agent sends the same
        // long beginning at every step.
        if self.provider_kind == ProviderKind::OpenRouter
            && req.model.trim_start_matches('~').starts_with("anthropic/")
        {
            body.insert("cache_control".into(), json!({ "type": "ephemeral" }));
        }
        // Sends a conversation to where its beginning is cached.
        if self.provider_kind == ProviderKind::OpenAi && self.base_url.contains("//api.openai.com")
        {
            body.insert("prompt_cache_key".into(), json!(cache_key(req)));
        }
        Value::Object(body)
    }

    fn parse_usage(&self, usage: Option<&Value>) -> TokenUsage {
        let mut parsed = parse_openai_usage(usage);
        if self.provider_kind == ProviderKind::OpenRouter {
            parsed.cost_usd = usage.and_then(openrouter_cost);
        }
        parsed
    }

    /// The reasoning in a reply. OpenRouter's structured form is kept as the signature, since it has
    /// to go back unchanged and means nothing to other providers.
    fn thinking_part(&self, text: String, details: Vec<Value>) -> Option<ContentPart> {
        let signature = (self.provider_kind == ProviderKind::OpenRouter && !details.is_empty())
            .then(|| Value::Array(details).to_string());
        (!text.is_empty() || signature.is_some())
            .then_some(ContentPart::Thinking { text, signature })
    }

    fn parse_non_streaming(
        &self,
        body: &[u8],
        model: &str,
    ) -> Result<CompletionResponse, LlmError> {
        let v: Value = serde_json::from_slice(body)
            .map_err(|e| LlmError::Parse(format!("invalid OpenAI JSON response: {e}")))?;
        if let Some(err) = provider_error(&v) {
            return Err(err);
        }

        let choice = v
            .get("choices")
            .and_then(|c| c.get(0))
            .ok_or_else(|| LlmError::Parse("missing choices[0] in OpenAI response".into()))?;
        let msg_obj = choice
            .get("message")
            .ok_or_else(|| LlmError::Parse("missing message in OpenAI choice".into()))?;

        let mut parts = Vec::new();
        let reasoning = msg_obj
            .get("reasoning_content")
            .or_else(|| msg_obj.get("reasoning"))
            .and_then(|r| r.as_str())
            .unwrap_or("");
        let details = msg_obj
            .get("reasoning_details")
            .and_then(|d| d.as_array())
            .cloned()
            .unwrap_or_default();
        parts.extend(self.thinking_part(reasoning.to_string(), details));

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
                    Some(Value::String(s)) => parse_tool_arguments(s),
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

        let usage = self.parse_usage(v.get("usage"));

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

/// The structured reasoning that [`OpenAiChatProvider::thinking_part`] kept in a message.
fn signed_reasoning_details(msg: &Message) -> Vec<Value> {
    msg.parts
        .iter()
        .filter_map(|p| match p {
            ContentPart::Thinking {
                signature: Some(s), ..
            } => serde_json::from_str::<Vec<Value>>(s).ok(),
            _ => None,
        })
        .flatten()
        .collect()
}

/// What a request cost in dollars. With the user's own key for a company, OpenRouter's charge is
/// only its fee, and that company bills the rest.
fn openrouter_cost(usage: &Value) -> Option<f64> {
    let valid = |v: Option<&Value>| {
        v.and_then(Value::as_f64)
            .filter(|c| c.is_finite() && *c >= 0.0)
    };
    let charged = valid(usage.get("cost"))?;
    let own_key = usage.get("is_byok").and_then(Value::as_bool) == Some(true);
    let upstream = valid(usage.pointer("/cost_details/upstream_inference_cost"));
    Some(charged + upstream.filter(|_| own_key).unwrap_or(0.0))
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
    let cache_write_tokens = u
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cache_write_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    TokenUsage {
        cache_write_tokens,
        input_tokens,
        output_tokens,
        reasoning_tokens,
        cached_tokens,
        cost_usd: None,
    }
}

impl LlmProvider for OpenAiChatProvider {
    fn complete(
        &self,
        prep: &PreparedRequest,
        caps: &ModelCapabilities,
        mut on_event: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError> {
        for _attempt in 0..5 {
            let flags = self.adaptations.load(Ordering::Relaxed);
            match self.execute_once(prep, caps, flags, &mut on_event) {
                Ok(resp) => return Ok(resp),
                Err(LlmError::HttpStatus { status, body }) if matches!(status, 400 | 422) => {
                    if let Some(level) = self.levels.for_request(&prep.request) {
                        if (flags & ADAPT_STRIP_REASONING_EFFORT) == 0
                            && level > ThinkingLevel::High
                            && is_about_effort(&body)
                        {
                            self.levels.refuse(level);
                            continue;
                        }
                    }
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

    fn thinking_level(&self, level: ThinkingLevel) -> Option<ThinkingLevel> {
        let flags = self.adaptations.load(Ordering::Relaxed);
        let level = self.levels.apply(level);
        level.filter(|_| (flags & ADAPT_STRIP_REASONING_EFFORT) == 0)
    }

    fn has_web_search(&self) -> bool {
        self.provider_kind == ProviderKind::OpenAi && is_at(&self.base_url, "api.openai.com")
    }

    fn web_search(
        &self,
        model: &str,
        query: &str,
        extra_headers: &BTreeMap<String, String>,
    ) -> Result<WebAnswer, LlmError> {
        // OpenAI only offers it in its newer API, for these models as well.
        let (key, transport) = (self.api_key.clone(), self.transport.clone());
        super::openai_responses::OpenAiResponsesProvider::new(self.base_url.clone(), key, transport)
            .web_search(model, query, extra_headers)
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
        let url = format!("{}/chat/completions", self.base_url);
        let payload = self.build_payload(prep, caps, flags);
        let body_bytes =
            serde_json::to_vec(&payload).map_err(|e| LlmError::Parse(e.to_string()))?;

        let mut header_pairs: Vec<(String, String)> =
            vec![("Content-Type".into(), "application/json".into())];
        if let Some(key) = &self.api_key {
            header_pairs.push(("Authorization".into(), format!("Bearer {key}")));
        } else if !self.provider_kind.env_api_key_vars().is_empty()
            && self.provider_kind != ProviderKind::OpenAiCompatible
        {
            return Err(crate::llm::auth_missing(self.provider_kind));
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
        let mut reasoning_details: Vec<Value> = Vec::new();
        let mut tool_acc: BTreeMap<usize, (String, String, String)> = BTreeMap::new();
        let mut finish_reason: Option<String> = None;
        // Unknown servers may give no sign of the end at all.
        let end = Cell::new(match self.provider_kind {
            ProviderKind::OpenAiCompatible => ReplyEnd::Whole,
            _ => ReplyEnd::NotSeen,
        });
        let mut usage = TokenUsage::default();
        let mut resp_model = prep.request.model.clone();
        let mut cb = on_event.as_deref_mut();

        let mut process_data = |data: &str| -> Result<(), LlmError> {
            let trimmed = data.trim();
            if trimmed == "[DONE]" {
                end.set(ReplyEnd::Last);
            }
            if trimmed.is_empty() || trimmed == "[DONE]" {
                return Ok(());
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                return Ok(());
            };
            if let Some(err) = provider_error(&v) {
                return Err(err);
            }
            if let Some(m) = v.get("model").and_then(|m| m.as_str()) {
                resp_model = m.to_string();
            }
            if v.get("usage").is_some_and(|u| !u.is_null()) {
                usage = self.parse_usage(v.get("usage"));
                if let Some(ref mut f) = cb {
                    f(StreamEvent::Usage(usage));
                }
            }
            if let Some(choice) = v.get("choices").and_then(|c| c.get(0)) {
                if let Some(fr) = choice.get("finish_reason").and_then(|s| s.as_str()) {
                    finish_reason = Some(fr.to_string());
                    if end.get() == ReplyEnd::NotSeen {
                        end.set(ReplyEnd::Whole);
                    }
                }
                if let Some(delta) = choice.get("delta") {
                    if let Some(pieces) = delta.get("reasoning_details").and_then(|d| d.as_array())
                    {
                        add_reasoning_details(&mut reasoning_details, pieces);
                    }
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
                            // Some compatible servers leave out `index`: a new ID then starts a
                            // new call, and anything else continues the latest one.
                            let new_id = tc
                                .get("id")
                                .and_then(|s| s.as_str())
                                .filter(|s| !s.is_empty());
                            let idx = match tc.get("index").and_then(|i| i.as_u64()) {
                                Some(i) => i as usize,
                                None => match (new_id, tool_acc.last_key_value()) {
                                    (_, None) => 0,
                                    (Some(id), Some((last, acc))) if acc.0 != id => last + 1,
                                    (_, Some((last, _))) => *last,
                                },
                            };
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
                for (_, data) in events {
                    process_data(&data)?;
                }
                Ok(())
            },
        )?;

        let mut parts = Vec::new();
        parts.extend(self.thinking_part(thinking_buf, reasoning_details));
        if !text_buf.is_empty() {
            parts.push(ContentPart::text(text_buf));
        }
        for (_, (id, name, args_str)) in tool_acc {
            if !name.is_empty() {
                let arguments = parse_tool_arguments(&args_str);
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
