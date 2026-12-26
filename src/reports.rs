//! Reports about the work of Kestrel for the systems of a company, in the format of OpenTelemetry.
//!
//! Nothing is sent unless the user or the administrator of the computer sets an address. A report
//! has numbers and names: which model was asked and which tool ran, how long that took, whether it
//! failed, and what it used and cost. It never has a part of the conversation, a command, a path or
//! an error message.
//!
//! See <https://opentelemetry.io/docs/specs/otlp/> for the format, and
//! <https://github.com/open-telemetry/semantic-conventions-genai> for the names in it.

use crate::config::HarnessConfig;
use crate::llm::capabilities::ProviderKind;
use crate::llm::transport::{DefaultHttpTransport, HttpTransport, LlmError};
use crate::llm::types::TokenUsage;
use crate::llm::LlmClient;
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Where reports go.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ReportsConfig {
    /// The address of a collector that takes OTLP over HTTP. `/v1/traces` is added to it.
    pub endpoint: String,
    /// `${NAME}` stands for the value of a variable.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// What each report says about this computer, such as `team = "payments"`.
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
}

/// Without the headers, which can hold a key.
impl std::fmt::Debug for ReportsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut shown = f.debug_struct("ReportsConfig");
        shown.field("endpoint", &self.endpoint);
        shown.finish_non_exhaustive()
    }
}

/// How long a report can wait for others that are sent with it.
const EVERY: Duration = Duration::from_secs(5);
const AT_ONCE: usize = 500;
/// More are not kept while the collector cannot be reached.
const MOST: usize = 10_000;
/// How long the end of a session waits for its last reports.
const LAST: Duration = Duration::from_secs(3);

enum Message {
    Span(Value),
    /// Sends everything now, and says when that is done.
    Flush(Sender<()>),
}

/// Sends reports in the background, so that no work waits for it.
pub(crate) struct Reporter {
    to: Sender<Message>,
}

struct Target {
    url: String,
    headers: Vec<(String, String)>,
    attributes: Vec<Value>,
}

impl ReportsConfig {
    fn target(&self) -> Result<Target> {
        let endpoint = self.endpoint.trim().trim_end_matches('/');
        let is_http = ["http://", "https://"]
            .iter()
            .any(|scheme| endpoint.len() > scheme.len() && endpoint.starts_with(scheme));
        ensure!(
            is_http,
            "`{endpoint}` is no address with http:// or https://"
        );
        let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
        for (name, value) in &self.headers {
            let (value, _) = crate::mcp::keys::fill_in(value)?;
            headers.push((name.clone(), value));
        }
        ensure!(
            self.headers.is_empty() || crate::mcp::keys::is_private(endpoint),
            "headers are only sent to addresses with https://, as others could read them"
        );
        let own = [
            ("service.name", "kestrel"),
            ("service.version", env!("CARGO_PKG_VERSION")),
        ];
        let mut attributes: Vec<Value> = own.map(|(key, value)| attribute(key, value)).into();
        for (name, value) in &self.attributes {
            if own.iter().any(|(own, _)| own == name) {
                bail!("the attribute {name} is set by Kestrel");
            }
            let value = crate::mcp::keys::fill_in_open(value)?;
            attributes.push(attribute(name, value));
        }
        Ok(Target {
            url: format!("{endpoint}/v1/traces"),
            headers,
            attributes,
        })
    }
}

impl Target {
    fn send(&self, spans: &[Value], limit: Duration) -> Result<(), LlmError> {
        let mut scopes = Vec::new();
        if !spans.is_empty() {
            scopes.push(json!({
                "resource": { "attributes": self.attributes },
                "scopeSpans": [{
                    "scope": { "name": "kestrel", "version": env!("CARGO_PKG_VERSION") },
                    "spans": spans,
                }],
            }));
        }
        let body = json!({ "resourceSpans": scopes }).to_string();
        let headers = self.headers.iter();
        let headers: Vec<(&str, &str)> = headers.map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let body = Some(body.as_bytes());
        let answer =
            DefaultHttpTransport.send_raw("POST", &self.url, &headers, body, limit.as_secs())?;
        match answer.status {
            200..=299 => Ok(()),
            status => Err(LlmError::HttpStatus {
                status,
                body: String::from_utf8_lossy(&answer.body).into_owned(),
            }),
        }
    }
}

/// Whether the same reports can be taken later, by the rules of the format.
fn is_for_now(error: &LlmError) -> bool {
    match error {
        LlmError::Transport(_) => true,
        LlmError::HttpStatus { status, .. } => matches!(status, 408 | 429 | 502 | 503 | 504),
        _ => false,
    }
}

fn work(from: &Receiver<Message>, target: &Target) {
    let mut waiting: Vec<Value> = Vec::new();
    let mut pause = EVERY;
    let mut next: Option<Instant> = None;
    let mut failed: Option<Instant> = None;
    loop {
        let message = match next {
            Some(at) => from.recv_timeout(at.saturating_duration_since(Instant::now())),
            None => from.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let mut done = None;
        let mut limit = Duration::from_secs(10);
        match message {
            Ok(Message::Span(span)) => {
                if waiting.len() < MOST {
                    waiting.push(span);
                }
                next.get_or_insert_with(|| Instant::now() + pause);
                // While the collector cannot be reached, only the time counts.
                if waiting.len() < AT_ONCE || pause > EVERY {
                    continue;
                }
            }
            Ok(Message::Flush(when_done)) => {
                // Several sessions can end at once, and need not all wait for the same.
                if failed.is_some_and(|at| at.elapsed() < LAST) {
                    let _ = when_done.send(());
                    continue;
                }
                limit = LAST;
                done = Some(when_done);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        next = None;
        while !waiting.is_empty() {
            let count = waiting.len().min(AT_ONCE);
            match target.send(&waiting[..count], limit) {
                Err(error) if is_for_now(&error) => {
                    pause = (pause * 2).min(Duration::from_secs(300));
                    next = Some(Instant::now() + pause);
                    failed = Some(Instant::now());
                    break;
                }
                // What it refuses for good is not sent again. `kestrel doctor` shows why.
                _ => {
                    pause = EVERY;
                    waiting.drain(..count);
                }
            }
        }
        if let Some(done) = done {
            let _ = done.send(());
        }
    }
}

impl Reporter {
    fn start(target: Target) -> Arc<Self> {
        let (to, from) = mpsc::channel();
        std::thread::spawn(move || work(&from, &target));
        Arc::new(Self { to })
    }

    fn flush(&self) {
        let (done, is_done) = mpsc::channel();
        if self.to.send(Message::Flush(done)).is_ok() {
            let _ = is_done.recv_timeout(LAST);
        }
    }
}

/// What a session sends its reports with. Its end waits a moment for the last ones.
#[derive(Default)]
pub(crate) struct Reports(Option<Arc<Reporter>>);

impl Drop for Reports {
    fn drop(&mut self) {
        if let Some(reporter) = &self.0 {
            reporter.flush();
        }
    }
}

/// The settings that count: those of the administrator, or else the user's.
pub fn settings(config: Option<&HarnessConfig>) -> Option<&ReportsConfig> {
    let own = || config.and_then(|config| config.reports.as_ref());
    crate::managed::rules().reports.as_ref().or_else(own)
}

/// What the user should know about the reports of these settings, if there are any.
pub fn note(config: &HarnessConfig) -> Option<String> {
    let settings = settings(Some(config))?;
    if let Err(e) = settings.target() {
        return Some(format!("no reports are sent: {e:#}"));
    }
    let is_managed = crate::managed::rules().reports.is_some();
    is_managed.then(|| {
        format!(
            "your administrator has Kestrel report which models and tools it uses, and what that \
             costs, to {}. Nothing of your conversations is in there.",
            settings.endpoint
        )
    })
}

/// Sends a report without content, to see whether the address and the headers are right.
pub fn check(settings: &ReportsConfig) -> Result<()> {
    let target = settings.target()?;
    let sent = target.send(&[], Duration::from_secs(10));
    sent.with_context(|| format!("{} does not take them", target.url))
}

impl Reports {
    /// For these settings. All sessions of a program that have the same ones share the sender.
    pub fn of(config: Option<&HarnessConfig>) -> Self {
        static STARTED: Mutex<Vec<(ReportsConfig, Arc<Reporter>)>> = Mutex::new(Vec::new());
        let Some(settings) = settings(config) else {
            return Self(None);
        };
        let mut started = STARTED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, reporter)) = started.iter().find(|(known, _)| known == settings) {
            return Self(Some(reporter.clone()));
        }
        let Ok(target) = settings.target() else {
            return Self(None);
        };
        let reporter = Reporter::start(target);
        started.push((settings.clone(), reporter.clone()));
        Self(Some(reporter))
    }

    /// The place for the work of a session.
    pub fn place(&self, session: &str) -> Option<Place> {
        Some(Place {
            reporter: self.0.clone()?,
            session: session.into(),
            trace: random_hex::<16>()?,
            span: None,
        })
    }
}

/// Which turn, subagent or tool call the work of a thread belongs to.
#[derive(Clone)]
pub(crate) struct Place {
    reporter: Arc<Reporter>,
    session: Arc<str>,
    trace: String,
    span: Option<String>,
}

/// An ID of `N` bytes.
fn random_hex<const N: usize>() -> Option<String> {
    let mut bytes = [0; N];
    crate::mcp::oauth::fill_random_bytes(&mut bytes).ok()?;
    Some(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn attribute(key: &str, value: impl Into<Value>) -> Value {
    let value = match value.into() {
        // The format has whole numbers as texts.
        Value::Number(n) if n.is_u64() || n.is_i64() => json!({ "intValue": n.to_string() }),
        Value::Number(n) => json!({ "doubleValue": n }),
        Value::Bool(b) => json!({ "boolValue": b }),
        Value::String(text) => json!({ "stringValue": text }),
        other => json!({ "stringValue": other.to_string() }),
    };
    json!({ "key": key, "value": value })
}

fn nanos(time: SystemTime) -> String {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    since.as_nanos().to_string()
}

/// Work that goes on. It is reported when this is dropped.
pub(crate) struct Span {
    /// Of what belongs to this work.
    place: Place,
    parent: Option<String>,
    name: String,
    kind: u8,
    start: SystemTime,
    clock: Instant,
    attributes: Vec<Value>,
    error: Option<String>,
}

const INTERNAL: u8 = 1;
const CLIENT: u8 = 3;

impl Span {
    /// Nothing if this thread works for nobody who wants reports.
    fn begin(operation: &str, about: Option<&str>, kind: u8) -> Option<Self> {
        let at = crate::turn::current()?.place()?.clone();
        let span = random_hex::<8>()?;
        let mut new = Self {
            parent: at.span.clone(),
            name: match about {
                Some(about) => format!("{operation} {about}"),
                None => operation.to_string(),
            },
            kind,
            start: SystemTime::now(),
            clock: Instant::now(),
            attributes: Vec::new(),
            error: None,
            place: Place {
                span: Some(span),
                ..at
            },
        };
        let session = new.place.session.to_string();
        new.set("gen_ai.operation.name", operation);
        new.set("gen_ai.conversation.id", session);
        Some(new)
    }

    /// The work of an agent on one message. The model may have made up the name of a subagent, so
    /// that is not reported.
    pub fn turn(client: &LlmClient, depth: usize) -> Option<Self> {
        let name = if depth == 0 { "kestrel" } else { "subagent" };
        let mut new = Self::begin("invoke_agent", Some(name), INTERNAL)?;
        new.set("gen_ai.agent.name", name);
        if depth == 0 {
            new.set("gen_ai.agent.invocation.root", true);
        }
        new.set("gen_ai.request.model", model_of(client));
        Some(new)
    }

    /// `is_known` says whether there is such a tool. If not, the model made up its name.
    pub fn tool(name: &str, is_known: bool) -> Option<Self> {
        let name = if is_known { name } else { "unknown" };
        let mut new = Self::begin("execute_tool", Some(name), INTERNAL)?;
        new.set("gen_ai.tool.name", name);
        new.set("gen_ai.tool.type", "function");
        Some(new)
    }

    pub fn request(client: &LlmClient, operation: &str) -> Option<Self> {
        let model = model_of(client);
        let mut new = Self::begin(operation, Some(&model), CLIENT)?;
        new.set("gen_ai.provider.name", provider_name(client.spec.provider));
        new.set("gen_ai.request.model", model);
        Some(new)
    }

    pub fn place(&self) -> Place {
        self.place.clone()
    }

    pub fn set(&mut self, key: &str, value: impl Into<Value>) {
        self.attributes.push(attribute(key, value));
    }

    /// `why` must not have any words of the user or the model.
    pub fn fail(&mut self, why: impl Into<String>) {
        self.error = Some(why.into());
    }

    pub fn used(&mut self, usage: &TokenUsage, cost_usd: f64) {
        for (name, count) in [
            ("input_tokens", usage.input_tokens),
            ("output_tokens", usage.output_tokens),
            ("cache_read.input_tokens", usage.cached_tokens),
            ("cache_write.input_tokens", usage.cache_write_tokens),
            ("reasoning.output_tokens", usage.reasoning_tokens),
        ] {
            if count > 0 {
                self.set(&format!("gen_ai.usage.{name}"), count);
            }
        }
        // The format has no name for this.
        if cost_usd.is_finite() {
            self.attributes.push(json!({
                "key": "kestrel.cost_usd",
                "value": { "doubleValue": cost_usd },
            }));
        }
    }

    /// Notes how a request ended.
    pub fn answered(mut self, answer: Result<(&TokenUsage, f64), &LlmError>) {
        match answer {
            Ok((usage, cost_usd)) => self.used(usage, cost_usd),
            Err(_) if crate::turn::stopped() => self.fail("stopped"),
            Err(LlmError::RateLimited { .. }) => self.fail("429"),
            Err(LlmError::HttpStatus { status, .. }) => self.fail(status.to_string()),
            Err(LlmError::Transport(_)) => self.fail("connection"),
            Err(LlmError::Parse(_)) => self.fail("unreadable_answer"),
            Err(_) => self.fail("_OTHER"),
        }
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        let mut attributes = std::mem::take(&mut self.attributes);
        // Not from the clock of the computer, which can be set in the meantime.
        let end = self.start + self.clock.elapsed();
        let mut span = json!({
            "traceId": self.place.trace,
            "spanId": self.place.span,
            "name": self.name,
            "kind": self.kind,
            "startTimeUnixNano": nanos(self.start),
            "endTimeUnixNano": nanos(end),
        });
        if let Some(parent) = &self.parent {
            span["parentSpanId"] = json!(parent);
        }
        if let Some(error) = self.error.take() {
            attributes.push(attribute("error.type", error));
            span["status"] = json!({ "code": 2 });
        }
        span["attributes"] = attributes.into();
        let _ = self.place.reporter.to.send(Message::Span(span));
    }
}

/// The name of a model. A program in place of one can have anything in its command.
fn model_of(client: &LlmClient) -> String {
    match client.spec.provider {
        ProviderKind::Command => "command".into(),
        _ => client.spec.model.clone(),
    }
}

/// The names that the format has, or else Kestrel's own.
fn provider_name(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::Gemini => "gcp.gemini",
        ProviderKind::OpenAi | ProviderKind::OpenAiResponses => "openai",
        ProviderKind::Xai => "x_ai",
        ProviderKind::Bedrock => "aws.bedrock",
        ProviderKind::Vertex => "gcp.vertex_ai",
        ProviderKind::Azure => "azure.ai.openai",
        other => other.as_str(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_and_headers_are_checked() {
        let settings = |endpoint: &str, header: &str| ReportsConfig {
            endpoint: endpoint.into(),
            headers: match header {
                "" => BTreeMap::new(),
                value => BTreeMap::from([("Authorization".into(), value.into())]),
            },
            attributes: BTreeMap::new(),
        };
        let url = |endpoint, header| settings(endpoint, header).target().map(|t| t.url);
        let sent_to = "https://reports.example/otlp/v1/traces";
        assert_eq!(url("https://reports.example/otlp/", "x").unwrap(), sent_to);
        assert!(url("http://collector:4318", "").is_ok());
        assert!(url("http://127.0.0.1:4318", "x").is_ok());
        for (endpoint, header, why) in [
            ("collector:4318", "", "is no address"),
            ("https://", "", "is no address"),
            ("http://collector:4318", "x", "others could read them"),
            ("https://a.example", "${NOT_SET_ANYWHERE}", "is not set"),
        ] {
            let error = format!("{:#}", url(endpoint, header).unwrap_err());
            assert!(error.contains(why), "{endpoint}: {error}");
        }
        let shown = format!("{:?}", settings("https://a.example", "made-up-key"));
        assert!(!shown.contains("made-up-key"), "{shown}");
    }

    #[test]
    fn values_are_written_as_the_format_wants_them() {
        let value = |value: Value| attribute("k", value)["value"].clone();
        assert_eq!(value(json!(5)), json!({ "intValue": "5" }));
        assert_eq!(value(json!(0.5)), json!({ "doubleValue": 0.5 }));
        assert_eq!(value(json!(true)), json!({ "boolValue": true }));
        assert_eq!(value(json!("a")), json!({ "stringValue": "a" }));
        assert_eq!(random_hex::<8>().unwrap().len(), 16);
        let refused = |status| LlmError::HttpStatus {
            status,
            body: String::new(),
        };
        assert!(is_for_now(&refused(503)) && !is_for_now(&refused(401)));
    }
}
