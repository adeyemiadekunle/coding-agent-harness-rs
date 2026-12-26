//! Suggests code at the cursor of an editor, with one short request to a model of its own.
//!
//! Nothing here uses the agent, its tools or its conversation: a suggestion has to be there before
//! the user types on.

use crate::config::HarnessConfig;
use crate::llm::transport::{
    classify_http_error, DefaultHttpTransport, HttpResponse, HttpTransport, LlmError,
};
use crate::llm::types::{CompletionRequest, Message, TokenUsage};
use crate::llm::{capabilities::ProviderKind, thinking::ThinkingLevel};
use crate::llm::{effective_base_url, resolve_api_key, LlmClient};
use crate::usage::{Amount, ByModel};
use kestrel_core::suggest::INSTRUCTIONS;
pub use kestrel_core::suggest::{Cursor, Part};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

/// Later than this, nobody waits for it any more.
const TIME_LIMIT_SECS: u64 = 10;
const MOST_TOKENS: u32 = 256;

/// Gives up in time, also where a conversation would wait for minutes.
struct Hurry(DefaultHttpTransport);

impl HttpTransport for Hurry {
    fn send_raw(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout_secs: u64,
    ) -> Result<HttpResponse, LlmError> {
        let limit = timeout_secs.min(TIME_LIMIT_SECS);
        self.0.send_raw(method, url, headers, body, limit)
    }

    fn send_raw_stream(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        let limit = timeout_secs.min(TIME_LIMIT_SECS);
        self.0
            .send_raw_stream(method, url, headers, body, limit, on_chunk)
    }

    fn send_stream(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        let limit = timeout_secs.min(TIME_LIMIT_SECS);
        self.0
            .send_stream(method, url, headers, body, limit, on_chunk)
    }
}

/// A piece of code to insert at the cursor.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
#[non_exhaustive]
pub struct Suggestion {
    /// `None` if the model had nothing to add.
    pub text: Option<String>,
    pub cost_usd: f64,
}

/// How a server fills a gap in code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    /// `/fim/completions`, of Mistral and Inception.
    Fim,
    /// `/infill` of llama.cpp.
    Infill,
    /// `/completions` with a `suffix`, of DeepSeek and others.
    Suffix,
    Ollama,
    /// A question to a model for conversations.
    Chat,
}

/// What to try with a server that speaks OpenAI's protocol, until one works.
const WAYS: [Way; 4] = [Way::Fim, Way::Infill, Way::Suffix, Way::Chat];

/// Made when the first suggestion is wanted, as reading a key can take a moment.
pub(crate) struct Suggestions {
    /// The model as the user named it.
    pub model: Option<String>,
    /// What one session may cost. It counts for the suggestions on their own too.
    pub max_cost_usd: Mutex<Option<f64>>,
    #[allow(clippy::type_complexity)]
    made: LazyLock<Option<Suggester>, Box<dyn FnOnce() -> Option<Suggester> + Send>>,
    reports: crate::reports::Reports,
}

impl Suggestions {
    pub fn new(config: Option<&HarnessConfig>, root: &Path, usage_dir: Option<&Path>) -> Self {
        let reports = crate::reports::Reports::of(config);
        let model = config.and_then(|config| config.suggestion_model.clone());
        let model = model.filter(|model| !model.trim().is_empty());
        let config = config.cloned().unwrap_or_default();
        let (root, usage_dir) = (root.to_path_buf(), usage_dir.map(Path::to_path_buf));
        let chosen = model.clone();
        let make = move || {
            let (spec, mut options) =
                config.resolve_model_and_options(chosen.as_deref()?, None, None, None);
            let transport: Arc<dyn HttpTransport> = Arc::new(Hurry(DefaultHttpTransport));
            options.transport = Some(transport.clone());
            let client = LlmClient::from_spec(&spec, options);
            let suggester = Suggester::new(client, transport, &root);
            Some(suggester.with_usage_log(usage_dir))
        };
        Self {
            model,
            max_cost_usd: Mutex::default(),
            made: LazyLock::new(Box::new(make)),
            reports,
        }
    }

    pub fn suggest(&self, cursor: &Cursor) -> Result<Suggestion, LlmError> {
        let made = self.made.as_ref().ok_or_else(|| {
            LlmError::Setup(
                "no model is chosen for suggestions. Set suggestion_model in your settings".into(),
            )
        })?;
        // They belong to no conversation.
        let signal = self.reports.place("suggestions").map(|place| {
            let signal = crate::turn::current().unwrap_or_default();
            signal.within(place)
        });
        let _reported = signal.map(|signal| crate::turn::join(Some(signal)));
        made.suggest(cursor, *self.max_cost_usd.lock().unwrap())
    }
}

/// Asks one model for all suggestions of a project.
pub struct Suggester {
    client: LlmClient,
    transport: Arc<dyn HttpTransport>,
    root: PathBuf,
    base_url: String,
    key: Option<String>,
    /// Where `kestrel usage` finds what this cost.
    usage_dir: Option<PathBuf>,
    spent_usd: Mutex<f64>,
    /// The first of [`WAYS`] that the server may know.
    way: AtomicU8,
}

impl Suggester {
    pub fn new(client: LlmClient, transport: Arc<dyn HttpTransport>, root: &Path) -> Self {
        let spec = &client.spec;
        let base_url = effective_base_url(spec.provider, client.base_url_override.as_deref());
        // Once, as the keychain of the system takes its time.
        let key = client.api_key_override.clone();
        let key = key.or_else(|| resolve_api_key(spec.provider, &base_url));
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            key: key.filter(|key| !key.is_empty()),
            client,
            transport,
            root: root.to_path_buf(),
            usage_dir: None,
            spent_usd: Mutex::new(0.0),
            way: AtomicU8::new(0),
        }
    }

    /// Adds what the suggestions cost to the log of `kestrel usage` in this folder.
    pub fn with_usage_log(mut self, dir: Option<PathBuf>) -> Self {
        self.usage_dir = dir;
        self
    }

    /// Asks for a suggestion, unless all of them together have cost `max_cost_usd` already.
    pub fn suggest(
        &self,
        cursor: &Cursor,
        max_cost_usd: Option<f64>,
    ) -> Result<Suggestion, LlmError> {
        self.client.check_allowed()?;
        // The same goes for the model of the conversation: it does not see these files either.
        if crate::secrets::is_env_file(Path::new(&cursor.path)) {
            return Ok(Suggestion::default());
        }
        let spent = *self.spent_usd.lock().unwrap();
        if let Some(most) = max_cost_usd.filter(|most| spent >= *most) {
            let why = format!("suggestions have cost ${most:.2}, which is your limit");
            return Err(LlmError::Setup(why));
        }
        let cursor = self.without_secrets(cursor.shortened());
        let began = Instant::now();
        let (answer, usage) = self.ask(&cursor).map_err(|e| match e {
            LlmError::Transport(_) if began.elapsed().as_secs() >= TIME_LIMIT_SECS => {
                let model = self.client.spec.canonical_id();
                let why = format!("{model} took more than {TIME_LIMIT_SECS} seconds. A smaller model, or one made for code completion, is faster");
                LlmError::Setup(why)
            }
            e => e,
        })?;
        let cost_usd = self.client.estimate_cost_usd(&usage);
        *self.spent_usd.lock().unwrap() += cost_usd;
        if let Some(dir) = &self.usage_dir {
            let model = self.client.spec.canonical_id();
            let used = ByModel::from([(model, Amount::of(&usage, cost_usd))]);
            let _ = crate::usage::note(dir, &self.root, "suggestions", &used);
        }
        Ok(Suggestion {
            text: cursor.suggestion(&answer),
            cost_usd,
        })
    }

    fn without_secrets(&self, mut cursor: Cursor) -> Cursor {
        cursor
            .others
            .retain(|part| !crate::secrets::is_env_file(Path::new(&part.path)));
        let texts = cursor.others.iter_mut().map(|part| &mut part.text);
        for text in texts.chain([&mut cursor.before, &mut cursor.after]) {
            if let Some(redacted) = crate::secrets::redact(text, &self.root) {
                *text = redacted;
            }
        }
        cursor
    }

    fn ask(&self, cursor: &Cursor) -> Result<(String, TokenUsage), LlmError> {
        let is_openai = self.base_url.starts_with("https://api.openai.com/");
        match self.client.spec.provider {
            ProviderKind::Ollama => self.ask_by(Way::Ollama, cursor),
            ProviderKind::DeepSeek => self.ask_by(Way::Suffix, cursor),
            ProviderKind::OpenAi if is_openai => self.ask_by(Way::Chat, cursor),
            ProviderKind::OpenAi | ProviderKind::OpenAiCompatible => loop {
                let at = self.way.load(Ordering::Relaxed);
                let answer = self.ask_by(WAYS[usize::from(at)], cursor);
                match answer {
                    Err(LlmError::HttpStatus {
                        status: 404 | 405 | 501,
                        ..
                    }) if usize::from(at) + 1 < WAYS.len() => {
                        // Another request may have found the same in the meantime.
                        let order = Ordering::Relaxed;
                        let _ = self.way.compare_exchange(at, at + 1, order, order);
                    }
                    answer => return answer,
                }
            },
            _ => self.ask_by(Way::Chat, cursor),
        }
    }

    fn ask_by(&self, way: Way, cursor: &Cursor) -> Result<(String, TokenUsage), LlmError> {
        if way == Way::Chat {
            return self.ask_in_chat(cursor);
        }
        let span = crate::reports::Span::request(&self.client, "text_completion");
        let answer = self.ask_to_fill(way, cursor);
        if let Some(span) = span {
            let used = |usage| (usage, self.client.estimate_cost_usd(usage));
            span.answered(answer.as_ref().map(|(_, usage)| used(usage)));
        }
        answer
    }

    fn ask_to_fill(&self, way: Way, cursor: &Cursor) -> Result<(String, TokenUsage), LlmError> {
        let spec = &self.client.spec;
        let base = self.base_url.as_str();
        let host = base.strip_suffix("/v1").unwrap_or(base);
        let mut body = json!({
            "model": spec.model,
            "prompt": cursor.prefix(),
            "suffix": cursor.after,
            "max_tokens": MOST_TOKENS,
            "temperature": 0,
            "stream": false,
        });
        let url = match way {
            Way::Fim => format!("{base}/fim/completions"),
            Way::Suffix if spec.provider == ProviderKind::DeepSeek => {
                format!("{}/beta/completions", host.trim_end_matches("/beta"))
            }
            Way::Suffix => format!("{base}/completions"),
            Way::Infill => {
                let others = cursor.others.iter();
                let others = others.map(|part| json!({"filename": part.path, "text": part.text}));
                body = json!({
                    "input_prefix": cursor.before,
                    "input_suffix": cursor.after,
                    "input_extra": others.collect::<Vec<_>>(),
                    "n_predict": MOST_TOKENS,
                    "temperature": 0,
                    "stream": false,
                });
                format!("{host}/infill")
            }
            Way::Ollama | Way::Chat => {
                body = json!({
                    "model": spec.model,
                    "prompt": cursor.prefix(),
                    "suffix": cursor.after,
                    "stream": false,
                    "options": { "temperature": 0, "num_predict": MOST_TOKENS },
                });
                format!("{host}/api/generate")
            }
        };
        let bearer = self.key.as_ref().map(|key| format!("Bearer {key}"));
        let mut headers = vec![("Content-Type", "application/json")];
        if let Some(bearer) = &bearer {
            headers.push(("Authorization", bearer));
        }
        for (name, value) in &self.client.default_headers {
            headers.push((name, value));
        }
        let body = body.to_string();
        let sent = Some(body.as_bytes());
        let answer = self
            .transport
            .send_raw("POST", &url, &headers, sent, TIME_LIMIT_SECS)?;
        let text = String::from_utf8_lossy(&answer.body);
        if !(200..300).contains(&answer.status) {
            if way == Way::Ollama && text.contains("does not support insert") {
                let model = spec.canonical_id();
                let why = format!("{model} cannot fill in code. Choose one that can, such as ollama/qwen2.5-coder:1.5b-base");
                return Err(LlmError::Setup(why));
            }
            // Such a server is asked in another way next. Some have the address, but no suffix.
            let has_no_suffix =
                way == Way::Suffix && answer.status == 400 && text.contains("suffix");
            if has_no_suffix || matches!(answer.status, 404 | 405 | 501) {
                let status = if has_no_suffix { 404 } else { answer.status };
                let body = text.into_owned();
                return Err(LlmError::HttpStatus { status, body });
            }
            return Err(classify_http_error(answer.status, &answer.headers, &text));
        }
        let answer: Value = serde_json::from_str(&text)
            .map_err(|_| LlmError::Setup("the server gave no JSON".into()))?;
        Ok(read_answer(&answer))
    }

    fn ask_in_chat(&self, cursor: &Cursor) -> Result<(String, TokenUsage), LlmError> {
        let messages = vec![
            Message::system(INSTRUCTIONS),
            Message::user(cursor.question()),
        ];
        let mut request = CompletionRequest::new(self.client.spec.model.clone(), messages);
        request.temperature = Some(0.0);
        request.stream = false;
        request.max_tokens = Some(MOST_TOKENS);
        if self.client.thinking_level(ThinkingLevel::Low).is_some() {
            // It would take several seconds. Some models do it anyway, and need room for it.
            request.thinking_budget_tokens = Some(0);
            request.max_tokens = Some(4 * MOST_TOKENS);
        }
        let (answer, _) = self.client.complete(&request, None)?;
        Ok((answer.message.text_content(), answer.usage))
    }
}

/// The text and the tokens in the answers of all servers for filling gaps.
fn read_answer(answer: &Value) -> (String, TokenUsage) {
    let choice = &answer["choices"][0];
    let texts = [
        &choice["text"],
        &choice["message"]["content"],
        &answer["response"],
        &answer["content"],
    ];
    let text = texts.iter().find_map(|text| text.as_str());
    let number = |values: [&Value; 3]| values.iter().find_map(|n| n.as_u64()).unwrap_or(0);
    let usage = TokenUsage {
        input_tokens: number([
            &answer["usage"]["prompt_tokens"],
            &answer["prompt_eval_count"],
            &answer["tokens_evaluated"],
        ]),
        output_tokens: number([
            &answer["usage"]["completion_tokens"],
            &answer["eval_count"],
            &answer["tokens_predicted"],
        ]),
        ..Default::default()
    };
    (text.unwrap_or_default().to_string(), usage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ClientOptions;

    /// Answers at one address, and has nothing at all others.
    struct Server {
        at: &'static str,
        answer: Value,
        asked: Mutex<Vec<(String, Value)>>,
    }

    impl HttpTransport for Server {
        fn send_stream(
            &self,
            _: &str,
            url: &str,
            _: &[(&str, &str)],
            body: Option<&[u8]>,
            _: u64,
            on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
        ) -> Result<(u16, Vec<(String, String)>), LlmError> {
            let body = serde_json::from_slice(body.unwrap()).unwrap();
            self.asked.lock().unwrap().push((url.to_string(), body));
            if !url.ends_with(self.at) {
                let (status, body) = (404, "no such page".to_string());
                return Err(LlmError::HttpStatus { status, body });
            }
            on_chunk(self.answer.to_string().as_bytes())?;
            Ok((200, Vec::new()))
        }
    }

    fn suggester(model: &str, base: &str, server: &Arc<Server>, root: &Path) -> Suggester {
        let transport: Arc<dyn HttpTransport> = server.clone();
        let options = ClientOptions {
            base_url: Some(base.into()),
            api_key: Some("made-up".into()),
            input_cost_per_m: Some(1.0),
            output_cost_per_m: Some(1.0),
            transport: Some(transport.clone()),
            ..Default::default()
        };
        Suggester::new(LlmClient::from_spec(model, options), transport, root)
    }

    fn server(at: &'static str, answer: Value) -> Arc<Server> {
        Arc::new(Server {
            at,
            answer,
            asked: Mutex::default(),
        })
    }

    fn cursor() -> Cursor {
        Cursor {
            path: "a.rs".into(),
            before: "let x = ".into(),
            after: ";\n".into(),
            others: Vec::new(),
        }
    }

    #[test]
    fn each_server_is_asked_in_its_way() {
        let dir = tempfile::tempdir().unwrap();
        let fim = json!({"choices": [{"message": {"content": "b()"}}], "usage": {"prompt_tokens": 1_000_000, "completion_tokens": 0}});
        let plain = json!({"choices": [{"text": "b();"}]});
        let cases = [
            (
                "deepseek/deepseek-flash",
                "https://d.test/v1",
                "d.test/beta/completions",
                plain.clone(),
                1,
            ),
            (
                "ollama/coder",
                "http://o.test",
                "o.test/api/generate",
                json!({"response": "b()"}),
                1,
            ),
            (
                "openai-compatible/m",
                "https://m.test/v1",
                "m.test/v1/fim/completions",
                fim,
                1,
            ),
            (
                "openai-compatible/m",
                "https://l.test/v1",
                "l.test/infill",
                json!({"content": "b()"}),
                2,
            ),
            (
                "openai-compatible/m",
                "https://v.test/v1",
                "v.test/v1/completions",
                plain,
                3,
            ),
        ];
        for (model, base, at, answer, tries) in cases {
            let server = server(at, answer);
            let suggester = suggester(model, base, &server, dir.path());
            for _ in 0..2 {
                let suggestion = suggester.suggest(&cursor(), None).unwrap();
                assert_eq!(suggestion.text.as_deref(), Some("b()"), "{at}");
            }
            let asked = server.asked.lock().unwrap();
            // What does not work is not tried again.
            assert_eq!(asked.len(), tries + 1, "{at}: {asked:?}");
            let body = &asked.last().unwrap().1;
            let before = body.get("prompt").or(body.get("input_prefix"));
            assert_eq!(before.unwrap(), "let x = ");
        }
    }

    #[test]
    fn a_chat_model_gets_a_question() {
        let dir = tempfile::tempdir().unwrap();
        let answer = json!({"choices": [{"message": {"content": "```\nb()\n```"}, "finish_reason": "stop"}]});
        let server = server("/v1/chat/completions", answer);
        let suggester = suggester(
            "nvidia/some-model",
            "https://c.test/v1",
            &server,
            dir.path(),
        );
        let suggestion = suggester.suggest(&cursor(), None).unwrap();
        assert_eq!(suggestion.text.as_deref(), Some("b()"));
        let asked = server.asked.lock().unwrap();
        let (_, body) = asked.last().unwrap();
        assert!(body.to_string().contains("let x = <cursor/>;"));
        assert_eq!(body["reasoning_effort"], "none");
    }

    #[test]
    fn secrets_stay_here_and_the_limit_holds() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "API_KEY=made-up-value-12345\n").unwrap();
        let answer = json!({"response": "b()", "prompt_eval_count": 1_000_000});
        let server = server("/api/generate", answer);
        let suggester = suggester("ollama/coder", "http://o.test", &server, dir.path());
        let mut cursor = cursor();
        cursor.path = "sub/.env.local".into();
        assert_eq!(
            suggester.suggest(&cursor, Some(1.0)).unwrap(),
            Suggestion::default()
        );
        assert!(server.asked.lock().unwrap().is_empty());

        cursor.path = "a.rs".into();
        cursor.before = "let k = \"made-up-value-12345\"; let x = ".into();
        cursor.others = vec![Part {
            path: ".env".into(),
            text: "API_KEY=other".into(),
        }];
        assert_eq!(suggester.suggest(&cursor, Some(1.0)).unwrap().cost_usd, 1.0);
        let sent = server.asked.lock().unwrap()[0].1.to_string();
        assert!(
            !sent.contains("made-up-value") && !sent.contains("API_KEY"),
            "{sent}"
        );
        let error = suggester
            .suggest(&cursor, Some(1.0))
            .unwrap_err()
            .to_string();
        assert!(error.contains("your limit"), "{error}");
    }

    #[test]
    fn a_model_that_cannot_do_it_is_named() {
        struct Refuses;
        impl HttpTransport for Refuses {
            fn send_stream(
                &self,
                _: &str,
                _: &str,
                _: &[(&str, &str)],
                _: Option<&[u8]>,
                _: u64,
                _: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
            ) -> Result<(u16, Vec<(String, String)>), LlmError> {
                unreachable!()
            }
            fn send_raw(
                &self,
                _: &str,
                _: &str,
                _: &[(&str, &str)],
                _: Option<&[u8]>,
                _: u64,
            ) -> Result<HttpResponse, LlmError> {
                Ok(HttpResponse {
                    status: 400,
                    headers: Vec::new(),
                    body: br#"{"error":"registry.ollama.ai/library/x does not support insert"}"#
                        .to_vec(),
                })
            }
        }
        let client = LlmClient::from_spec("ollama/x", ClientOptions::default());
        let suggester = Suggester::new(client, Arc::new(Refuses), Path::new("."));
        let error = suggester.suggest(&cursor(), None).unwrap_err().to_string();
        assert!(error.contains("ollama/x cannot fill in code"), "{error}");
    }
}
