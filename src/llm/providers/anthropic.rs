use crate::llm::capabilities::{claude_version, ModelCapabilities};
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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

/// Marks a `ContentPart::Thinking` signature that holds the data of a `redacted_thinking` block.
const REDACTED_PREFIX: &str = "redacted_thinking:";

/// Claude 4.6 and later choose their own thinking depth; from 4.7 on, a token budget is an error.
fn uses_adaptive_thinking(model: &str) -> bool {
    claude_version(model).is_some_and(|(_, major, minor)| (major, minor) >= (4, 6))
}

/// Whether an error says that the model does not take the thinking level.
fn is_about_effort(error: &str) -> bool {
    error.contains("effort") || error.contains("output_config")
}

/// The thinking block to keep for later requests, which must return it unchanged. Its text may be
/// empty: the signature carries the reasoning.
fn thinking_part(text: String, signature: String) -> Option<ContentPart> {
    if text.is_empty() && signature.is_empty() {
        return None;
    }
    Some(ContentPart::Thinking {
        text,
        signature: (!signature.is_empty()).then_some(signature),
    })
}

/// Anthropic Messages API adapter (`/v1/messages`).
/// Supports extended thinking (`thinking` + `signature`), vision, and tool_use/tool_result.
#[non_exhaustive]
pub struct AnthropicProvider {
    pub base_url: String,
    pub api_key: Option<String>,
    pub transport: Arc<dyn HttpTransport>,
    pub strip_thinking: AtomicBool,
    levels: LevelCap,
    /// Thinking blocks in this many leading messages are left out, because the API refused them.
    pub drop_reasoning_before: AtomicUsize,
    /// Keeps the conversation in the provider's cache for an hour instead of 5 minutes.
    pub long_cache: bool,
    /// The name to send, if the user's cloud has another one for the model.
    pub deployment: Option<String>,
    /// Google Cloud wants the model in the address, and the version in the body.
    pub on_vertex: bool,
}

impl AnthropicProvider {
    pub fn new(
        base_url: String,
        api_key: Option<String>,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            transport,
            strip_thinking: AtomicBool::new(false),
            levels: LevelCap::default(),
            drop_reasoning_before: AtomicUsize::new(0),
            long_cache: false,
            deployment: None,
            on_vertex: false,
        }
    }

    fn url(&self, model: &str, stream: bool) -> String {
        if !self.on_vertex {
            return format!("{}/messages", self.base_url);
        }
        let action = if stream {
            "streamRawPredict"
        } else {
            "rawPredict"
        };
        format!("{}/models/{model}:{action}", self.base_url)
    }

    fn cache_mark(&self) -> Value {
        if self.long_cache {
            json!({ "type": "ephemeral", "ttl": "1h" })
        } else {
            json!({ "type": "ephemeral" })
        }
    }

    fn build_payload(
        &self,
        prep: &PreparedRequest,
        caps: &ModelCapabilities,
        strip_thinking: bool,
    ) -> Value {
        let req = &prep.request;
        let mut messages_json: Vec<Value> = Vec::new();

        let drop_before = self.drop_reasoning_before.load(Ordering::Relaxed);
        for (msg_idx, msg) in req.messages.iter().enumerate() {
            match msg.role {
                Role::System => {}
                Role::User => {
                    let mut blocks = Vec::new();
                    for p in &msg.parts {
                        match p {
                            ContentPart::Text { text } => {
                                blocks.push(json!({"type": "text", "text": text}));
                            }
                            ContentPart::Image {
                                media_type,
                                data_base64,
                            } => {
                                blocks.push(json!({
                                    "type": "image",
                                    "source": {
                                        "type": "base64",
                                        "media_type": media_type,
                                        "data": data_base64,
                                    }
                                }));
                            }
                            _ => {}
                        }
                    }
                    push_or_coalesce_anthropic(&mut messages_json, "user", blocks);
                }
                Role::Assistant => {
                    let mut blocks = Vec::new();
                    for p in &msg.parts {
                        match p {
                            ContentPart::Thinking {
                                text,
                                signature: Some(sig),
                            } => {
                                if msg_idx < drop_before {
                                    continue;
                                }
                                blocks.push(match sig.strip_prefix(REDACTED_PREFIX) {
                                    Some(data) => {
                                        json!({"type": "redacted_thinking", "data": data})
                                    }
                                    None => json!({
                                        "type": "thinking",
                                        "thinking": text,
                                        "signature": sig,
                                    }),
                                });
                            }
                            ContentPart::Text { text } => {
                                if !text.is_empty() {
                                    blocks.push(json!({"type": "text", "text": text}));
                                }
                            }
                            ContentPart::ToolCall(tc) => {
                                blocks.push(json!({
                                    "type": "tool_use",
                                    "id": tc.id,
                                    "name": tc.name,
                                    "input": tc.arguments,
                                }));
                            }
                            _ => {}
                        }
                    }
                    if !blocks.is_empty() {
                        push_or_coalesce_anthropic(&mut messages_json, "assistant", blocks);
                    }
                }
                Role::Tool => {
                    let mut blocks = Vec::new();
                    for p in &msg.parts {
                        if let ContentPart::ToolResult(res) = p {
                            blocks.push(json!({
                                "type": "tool_result",
                                "tool_use_id": res.tool_call_id,
                                "content": res.content,
                                "is_error": res.is_error,
                            }));
                        }
                    }
                    if !blocks.is_empty() {
                        push_or_coalesce_anthropic(&mut messages_json, "user", blocks);
                    }
                }
            }
        }

        mark_for_cache(&mut messages_json, &self.cache_mark());
        let mut max_tokens = req.max_tokens.unwrap_or(caps.default_max_tokens);
        let mut body = serde_json::Map::new();
        if self.on_vertex {
            body.insert("anthropic_version".into(), json!("vertex-2023-10-16"));
        } else {
            let model = self.deployment.as_ref().unwrap_or(&req.model);
            body.insert("model".into(), json!(model));
        }
        body.insert("messages".into(), Value::Array(messages_json));
        body.insert("stream".into(), json!(req.stream));

        if let Some(sys) = &prep.system_prompt {
            body.insert(
                "system".into(),
                json!([{
                    "type": "text",
                    "text": sys,
                    "cache_control": self.cache_mark()
                }]),
            );
        }

        let budget = req.thinking_budget_tokens.filter(|budget| *budget >= 1024);
        let budget = budget.filter(|_| !strip_thinking);
        let level = req.thinking_level.filter(|_| !strip_thinking);
        if uses_adaptive_thinking(&req.model) && (level.is_some() || budget.is_some()) {
            body.insert(
                "thinking".into(),
                json!({"type": "adaptive", "display": "summarized"}),
            );
            let level = level.or(budget.map(ThinkingLevel::from_budget));
            if let Some(level) = level.and_then(|level| self.levels.apply(level)) {
                body.insert("output_config".into(), json!({ "effort": level }));
            }
            max_tokens = max_tokens.max(budget.map_or(0, |budget| budget + 4096));
        } else if let Some(budget) = level.map(ThinkingLevel::budget_tokens).or(budget) {
            if max_tokens <= budget {
                max_tokens = budget + 4096;
            }
            body.insert(
                "thinking".into(),
                json!({"type": "enabled", "budget_tokens": budget}),
            );
        } else if let Some(temp) = req.temperature {
            body.insert("temperature".into(), json!(temp));
        }

        body.insert("max_tokens".into(), json!(max_tokens));

        if !req.stop_sequences.is_empty() {
            body.insert("stop_sequences".into(), json!(req.stop_sequences));
        }

        if !req.tools.is_empty() {
            let mut tools_json: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "input_schema": t.parameters,
                    })
                })
                .collect();
            if let Some(Value::Object(last_tool)) = tools_json.last_mut() {
                last_tool.insert("cache_control".into(), self.cache_mark());
            }
            body.insert("tools".into(), Value::Array(tools_json));
            match &req.tool_choice {
                ToolChoice::Required => {
                    body.insert("tool_choice".into(), json!({"type": "any"}));
                }
                ToolChoice::Specific(name) => {
                    body.insert("tool_choice".into(), json!({"type": "tool", "name": name}));
                }
                ToolChoice::None => {
                    body.insert("tool_choice".into(), json!({"type": "none"}));
                }
                _ => {
                    body.insert("tool_choice".into(), json!({"type": "auto"}));
                }
            }
        }

        Value::Object(body)
    }

    fn parse_non_streaming(
        &self,
        body: &[u8],
        model: &str,
    ) -> Result<CompletionResponse, LlmError> {
        let v: Value = serde_json::from_slice(body)
            .map_err(|e| LlmError::Parse(format!("invalid Anthropic JSON: {e}")))?;

        if let Some(err) = provider_error(&v) {
            return Err(err);
        }

        let mut parts = Vec::new();
        if let Some(content) = v.get("content").and_then(|c| c.as_array()) {
            for block in content {
                match block.get("type").and_then(|t| t.as_str()) {
                    Some("thinking") => {
                        let thinking = block
                            .get("thinking")
                            .and_then(|t| t.as_str())
                            .unwrap_or("")
                            .to_string();
                        let signature = block
                            .get("signature")
                            .and_then(|s| s.as_str())
                            .unwrap_or("")
                            .to_string();
                        parts.extend(thinking_part(thinking, signature));
                    }
                    Some("redacted_thinking") => {
                        let data = block.get("data").and_then(|d| d.as_str()).unwrap_or("");
                        parts.extend(thinking_part(
                            String::new(),
                            format!("{REDACTED_PREFIX}{data}"),
                        ));
                    }
                    Some("text") => {
                        if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                            if !text.is_empty() {
                                parts.push(ContentPart::text(text));
                            }
                        }
                    }
                    Some("tool_use") => {
                        let id = block
                            .get("id")
                            .and_then(|s| s.as_str())
                            .unwrap_or("toolu_1")
                            .to_string();
                        let name = block
                            .get("name")
                            .and_then(|s| s.as_str())
                            .unwrap_or("")
                            .to_string();
                        let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                        if !name.is_empty() {
                            parts.push(ContentPart::ToolCall(ToolCall {
                                id,
                                name,
                                arguments: input,
                                thought_signature: None,
                            }));
                        }
                    }
                    _ => {}
                }
            }
        }

        let stop_reason = match v.get("stop_reason").and_then(|s| s.as_str()) {
            Some("tool_use") => StopReason::ToolUse,
            Some("max_tokens" | "model_context_window_exceeded") => StopReason::MaxTokens,
            Some("stop_sequence") => StopReason::StopSequence,
            _ => {
                if parts.iter().any(|p| matches!(p, ContentPart::ToolCall(_))) {
                    StopReason::ToolUse
                } else {
                    StopReason::EndTurn
                }
            }
        };

        let usage = parse_anthropic_usage(v.get("usage"));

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
            raw_provider: "anthropic".to_string(),
        })
    }
}

/// Each step sends the whole conversation again. Marking its end lets the next step read it from the
/// cache. The message before that is marked too, as the cache is only looked for a limited number of
/// blocks back. With the instructions and tools, that makes the four marks that are allowed.
fn mark_for_cache(messages: &mut [Value], mark: &Value) {
    let from_user = messages.iter_mut().rev().filter(|m| m["role"] == "user");
    for message in from_user.take(2) {
        let blocks = message["content"].as_array_mut();
        if let Some(block) = blocks.and_then(|b| b.last_mut()?.as_object_mut()) {
            block.insert("cache_control".into(), mark.clone());
        }
    }
}

fn push_or_coalesce_anthropic(messages: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if let Some(last) = messages.last_mut() {
        if last.get("role").and_then(|r| r.as_str()) == Some(role) {
            if let Some(arr) = last.get_mut("content").and_then(|c| c.as_array_mut()) {
                arr.extend(blocks);
                return;
            }
        }
    }
    messages.push(json!({
        "role": role,
        "content": blocks,
    }));
}

fn parse_anthropic_usage(u_opt: Option<&Value>) -> TokenUsage {
    let Some(u) = u_opt else {
        return TokenUsage::default();
    };
    let cache_read = u
        .get("cache_read_input_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let cache_create = u
        .get("cache_creation_input_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    TokenUsage {
        // `input_tokens` excludes cache traffic here, unlike every other provider.
        input_tokens: u.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0)
            + cache_create
            + cache_read,
        output_tokens: u.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
        reasoning_tokens: 0,
        cached_tokens: cache_read,
        cache_write_tokens: cache_create,
        cost_usd: None,
    }
}

enum AnthropicBlockAcc {
    Text(String),
    Thinking {
        text: String,
        signature: String,
    },
    ToolUse {
        id: String,
        name: String,
        json_buf: String,
    },
}

impl LlmProvider for AnthropicProvider {
    fn complete(
        &self,
        prep: &PreparedRequest,
        caps: &ModelCapabilities,
        mut on_event: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError> {
        // At most one retry for each of the adjustments below, and two for the level.
        for _ in 0..4 {
            let stripped = self.strip_thinking.load(Ordering::Relaxed);
            let body = match self.execute_once(prep, caps, stripped, &mut on_event) {
                Err(LlmError::HttpStatus { status: 400, body }) => body,
                other => return other,
            };
            let lower = body.to_ascii_lowercase();
            let messages = &prep.request.messages;
            let dropped = self.drop_reasoning_before.load(Ordering::Relaxed);
            let sent_reasoning = messages.iter().skip(dropped).any(|m| {
                m.parts.iter().any(|p| {
                    matches!(
                        p,
                        ContentPart::Thinking {
                            signature: Some(_),
                            ..
                        }
                    )
                })
            });
            if sent_reasoning
                && (lower.contains("signature")
                    || lower.contains("different conversation")
                    || lower.contains("thinking block")
                    || lower.contains("thinking` block"))
            {
                // Signed reasoning is tied to the exact history before it. Continue without it.
                self.drop_reasoning_before
                    .store(messages.len(), Ordering::Relaxed);
            } else if let Some(level) = self
                .levels
                .for_request(&prep.request)
                .filter(|_| !stripped && is_about_effort(&lower))
            {
                self.levels.refuse(level);
            } else if !stripped
                && (prep.request.thinking_budget_tokens.is_some()
                    || prep.request.thinking_level.is_some())
                && lower.contains("thinking")
            {
                self.strip_thinking.store(true, Ordering::Relaxed);
            } else {
                return Err(LlmError::HttpStatus { status: 400, body });
            }
        }
        let stripped = self.strip_thinking.load(Ordering::Relaxed);
        self.execute_once(prep, caps, stripped, &mut on_event)
    }

    fn thinking_level(&self, level: ThinkingLevel) -> Option<ThinkingLevel> {
        let stripped = self.strip_thinking.load(Ordering::Relaxed);
        self.levels.apply(level).filter(|_| !stripped)
    }

    fn has_web_search(&self) -> bool {
        // Amazon does not offer it.
        self.on_vertex
            || web_search::is_at(&self.base_url, "api.anthropic.com")
            || web_search::is_at(&self.base_url, ".services.ai.azure.com")
    }

    fn web_search(
        &self,
        model: &str,
        query: &str,
        extra_headers: &BTreeMap<String, String>,
    ) -> Result<WebAnswer, LlmError> {
        let Some(key) = &self.api_key else {
            return Err(crate::llm::auth_missing(
                crate::llm::capabilities::ProviderKind::Anthropic,
            ));
        };
        let url = self.url(model, false);
        let headers = [
            ("x-api-key", key.as_str()),
            ("anthropic-version", "2023-06-01"),
        ];
        let mut body = json!({
            "max_tokens": web_search::MAX_TOKENS,
            "messages": [{ "role": "user", "content": web_search::question(query) }],
            "tools": [web_search::claude_tool()],
        });
        if self.on_vertex {
            body["anthropic_version"] = "vertex-2023-10-16".into();
        } else {
            body["model"] = json!(self.deployment.as_deref().unwrap_or(model));
        }
        let mut answer = WebAnswer::default();
        let mut failed = None;
        // A long search comes in several replies, each of which is sent back to get the next.
        for _ in 0..4 {
            let reply = web_search::post(&*self.transport, &url, &headers, extra_headers, &body)?;
            answer
                .usage
                .accumulate(&parse_anthropic_usage(reply.get("usage")));
            failed = web_search::add_claude(&mut answer, &reply).or(failed);
            if reply["stop_reason"] != "pause_turn" {
                break;
            }
            if let Some(messages) = body["messages"].as_array_mut() {
                messages.push(json!({ "role": "assistant", "content": reply["content"] }));
            }
        }
        match failed.filter(|_| answer.searches == 0) {
            Some(why) => Err(LlmError::Transport(format!("the search failed: {why}"))),
            None => Ok(answer),
        }
    }
}

impl AnthropicProvider {
    fn execute_once(
        &self,
        prep: &PreparedRequest,
        caps: &ModelCapabilities,
        strip_thinking: bool,
        on_event: &mut Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError> {
        let Some(key) = &self.api_key else {
            return Err(crate::llm::auth_missing(
                crate::llm::capabilities::ProviderKind::Anthropic,
            ));
        };

        let url = self.url(&prep.request.model, prep.request.stream);
        let payload = self.build_payload(prep, caps, strip_thinking);
        let body_bytes =
            serde_json::to_vec(&payload).map_err(|e| LlmError::Parse(e.to_string()))?;

        let mut header_pairs = vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            ("x-api-key".to_string(), key.clone()),
            ("anthropic-version".to_string(), "2023-06-01".to_string()),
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
            return self.parse_non_streaming(&resp.body, &prep.request.model);
        }

        let mut sse = SseReader::default();
        let mut blocks: BTreeMap<usize, AnthropicBlockAcc> = BTreeMap::new();
        let mut stop_reason_str: Option<String> = None;
        let end = Cell::new(ReplyEnd::NotSeen);
        let mut usage = TokenUsage::default();
        let mut resp_model = prep.request.model.clone();
        let mut cb = on_event.as_deref_mut();

        let mut handle_event = |ev: Option<String>, data: &str| -> Result<(), LlmError> {
            let trimmed = data.trim();
            if trimmed.is_empty() {
                return Ok(());
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                return Ok(());
            };
            if let Some(err) = provider_error(&v) {
                return Err(err);
            }
            let kind = ev
                .as_deref()
                .or_else(|| v.get("type").and_then(|t| t.as_str()))
                .unwrap_or("");

            match kind {
                "message_start" => {
                    if let Some(msg) = v.get("message") {
                        if let Some(m) = msg.get("model").and_then(|s| s.as_str()) {
                            resp_model = m.to_string();
                        }
                        let u = parse_anthropic_usage(msg.get("usage"));
                        usage.input_tokens = u.input_tokens;
                        usage.cached_tokens = u.cached_tokens;
                    }
                }
                "content_block_start" => {
                    let idx = v.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                    if let Some(cb_obj) = v.get("content_block") {
                        match cb_obj.get("type").and_then(|t| t.as_str()) {
                            Some("text") => {
                                let initial = cb_obj
                                    .get("text")
                                    .and_then(|s| s.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                blocks.insert(idx, AnthropicBlockAcc::Text(initial));
                            }
                            Some("thinking") => {
                                let initial = cb_obj
                                    .get("thinking")
                                    .and_then(|s| s.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let sig = cb_obj
                                    .get("signature")
                                    .and_then(|s| s.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                blocks.insert(
                                    idx,
                                    AnthropicBlockAcc::Thinking {
                                        text: initial,
                                        signature: sig,
                                    },
                                );
                            }
                            Some("redacted_thinking") => {
                                let data =
                                    cb_obj.get("data").and_then(|s| s.as_str()).unwrap_or("");
                                blocks.insert(
                                    idx,
                                    AnthropicBlockAcc::Thinking {
                                        text: String::new(),
                                        signature: format!("{REDACTED_PREFIX}{data}"),
                                    },
                                );
                            }
                            Some("tool_use") => {
                                let id = cb_obj
                                    .get("id")
                                    .and_then(|s| s.as_str())
                                    .unwrap_or("toolu_1")
                                    .to_string();
                                let name = cb_obj
                                    .get("name")
                                    .and_then(|s| s.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                blocks.insert(
                                    idx,
                                    AnthropicBlockAcc::ToolUse {
                                        id: id.clone(),
                                        name: name.clone(),
                                        json_buf: String::new(),
                                    },
                                );
                                if let Some(ref mut f) = cb {
                                    f(StreamEvent::ToolCallStart {
                                        index: idx,
                                        id,
                                        name,
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "content_block_delta" => {
                    let idx = v.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                    if let Some(delta) = v.get("delta") {
                        match delta.get("type").and_then(|t| t.as_str()) {
                            Some("text_delta") => {
                                if let Some(t) = delta.get("text").and_then(|s| s.as_str()) {
                                    if let Some(AnthropicBlockAcc::Text(buf)) = blocks.get_mut(&idx)
                                    {
                                        buf.push_str(t);
                                    }
                                    if let Some(ref mut f) = cb {
                                        f(StreamEvent::TextDelta(t.to_string()));
                                    }
                                }
                            }
                            Some("thinking_delta") => {
                                if let Some(t) = delta.get("thinking").and_then(|s| s.as_str()) {
                                    if let Some(AnthropicBlockAcc::Thinking { text, .. }) =
                                        blocks.get_mut(&idx)
                                    {
                                        text.push_str(t);
                                    }
                                    if t.is_empty() {
                                        return Ok(());
                                    }
                                    if let Some(ref mut f) = cb {
                                        f(StreamEvent::ThinkingDelta(t.to_string()));
                                    }
                                }
                            }
                            Some("signature_delta") => {
                                if let Some(s) = delta.get("signature").and_then(|s| s.as_str()) {
                                    if let Some(AnthropicBlockAcc::Thinking { signature, .. }) =
                                        blocks.get_mut(&idx)
                                    {
                                        signature.push_str(s);
                                    }
                                }
                            }
                            Some("input_json_delta") => {
                                if let Some(pj) = delta.get("partial_json").and_then(|s| s.as_str())
                                {
                                    if let Some(AnthropicBlockAcc::ToolUse { json_buf, .. }) =
                                        blocks.get_mut(&idx)
                                    {
                                        json_buf.push_str(pj);
                                    }
                                    if let Some(ref mut f) = cb {
                                        f(StreamEvent::ToolCallDelta {
                                            index: idx,
                                            arguments_delta: pj.to_string(),
                                        });
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "message_stop" if end.get() == ReplyEnd::Whole => end.set(ReplyEnd::Last),
                "message_delta" => {
                    if let Some(delta) = v.get("delta") {
                        if let Some(sr) = delta.get("stop_reason").and_then(|s| s.as_str()) {
                            stop_reason_str = Some(sr.to_string());
                            end.set(ReplyEnd::Whole);
                        }
                    }
                    if let Some(u) = v.get("usage") {
                        if let Some(out) = u.get("output_tokens").and_then(|o| o.as_u64()) {
                            usage.output_tokens = out;
                        }
                        if let Some(ref mut f) = cb {
                            f(StreamEvent::Usage(usage));
                        }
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

        let mut parts = Vec::new();
        for (_, block) in blocks {
            match block {
                AnthropicBlockAcc::Thinking { text, signature } => {
                    parts.extend(thinking_part(text, signature));
                }
                AnthropicBlockAcc::Text(t) => {
                    if !t.is_empty() {
                        parts.push(ContentPart::text(t));
                    }
                }
                AnthropicBlockAcc::ToolUse { id, name, json_buf } => {
                    if !name.is_empty() {
                        parts.push(ContentPart::ToolCall(ToolCall {
                            id,
                            name,
                            arguments: parse_tool_arguments(&json_buf),
                            thought_signature: None,
                        }));
                    }
                }
            }
        }

        let stop_reason = match stop_reason_str.as_deref() {
            Some("tool_use") => StopReason::ToolUse,
            Some("max_tokens" | "model_context_window_exceeded") => StopReason::MaxTokens,
            Some("stop_sequence") => StopReason::StopSequence,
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
            raw_provider: "anthropic".to_string(),
        })
    }
}
