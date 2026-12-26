//! MCP servers that ask the user something, and whose tools change while Kestrel runs.

use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink, HarnessEvent};
use kestrel::config::HarnessConfig;
use kestrel::llm::transport::{HttpTransport, LlmError};
use kestrel::llm::{ClientOptions, LlmClient};
use kestrel::mcp::McpServerConfig;
use kestrel::policy::{ApprovalHandler, PermissionMode, Question, WorkspacePolicy};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

/// Gives these replies one after another, and keeps what it was asked.
struct Model(Mutex<VecDeque<Value>>, Mutex<Vec<Value>>);

impl HttpTransport for Model {
    fn send_stream(
        &self,
        _method: &str,
        _url: &str,
        _headers: &[(&str, &str)],
        body: Option<&[u8]>,
        _timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        let body = serde_json::from_slice(body.unwrap()).unwrap();
        self.1.lock().unwrap().push(body);
        let next = self.0.lock().unwrap().pop_front();
        let message = next.unwrap_or_else(|| json!({ "content": "Done." }));
        let reply = json!({ "choices": [{ "message": message, "finish_reason": "stop" }] });
        on_chunk(reply.to_string().as_bytes())?;
        Ok((200, Vec::new()))
    }
}

fn call(name: &str, args: Value) -> Value {
    let function = json!({ "name": name, "arguments": args.to_string() });
    json!({ "content": null, "tool_calls": [{ "id": "c", "type": "function", "function": function }] })
}

/// A user who allows everything, takes some time, and gives these answers.
struct User {
    answers: Mutex<VecDeque<&'static str>>,
    asked: Mutex<Vec<Question>>,
    thinks_for: Duration,
}

impl ApprovalHandler for User {
    fn confirm(&self, _action_summary: &str) -> bool {
        true
    }
    fn can_answer(&self) -> bool {
        true
    }
    fn opens_pages(&self) -> bool {
        false
    }
    fn ask(&self, question: &Question) -> Option<String> {
        self.asked.lock().unwrap().push(question.clone());
        std::thread::sleep(self.thinks_for);
        self.answers.lock().unwrap().pop_front().map(Into::into)
    }
}

struct Run {
    agent: AgentHarness,
    model: Arc<Model>,
    user: Arc<User>,
    sink: CollectingEventSink,
    _dir: TempDir,
}

/// An agent with one MCP server, and a user who gives these answers.
fn agent(server: McpServerConfig, answers: &[&'static str], thinks_for: Duration) -> Run {
    let dir = TempDir::new().unwrap();
    let model = Arc::new(Model(Mutex::default(), Mutex::default()));
    let options = ClientOptions {
        base_url: Some("http://mock.local".into()),
        api_key: Some("k".into()),
        transport: Some(model.clone()),
        ..Default::default()
    };
    let user = Arc::new(User {
        answers: Mutex::new(answers.iter().copied().collect()),
        asked: Mutex::default(),
        thinks_for,
    });
    let mut policy = WorkspacePolicy::new(dir.path().into(), PermissionMode::Interactive).unwrap();
    policy.approval = user.clone();
    let mut agent = AgentHarness::new(
        Arc::new(LlmClient::from_spec("openai/some-model", options)),
        policy,
        AgentConfig {
            stream: false,
            ..Default::default()
        },
    );
    let mut config = HarnessConfig::default();
    config.mcp_servers.push(server);
    let mcp = config.connect_mcp_for(true);
    assert!(mcp.problems.is_empty(), "{:?}", mcp.problems);
    agent.add_mcp_prompts(mcp.prompts);
    agent.add_mcp_clients(mcp.clients);
    agent.set_extra_deferred_tools(mcp.tools);
    Run {
        agent,
        model,
        user,
        sink: CollectingEventSink::default(),
        _dir: dir,
    }
}

impl Run {
    /// Runs a turn in which the model makes these calls. Returns the result of the last one.
    fn turn(&mut self, calls: &[(&str, Value)]) -> String {
        let calls = calls.iter().map(|(name, args)| call(name, args.clone()));
        self.model.0.lock().unwrap().extend(calls);
        self.agent.run_prompt("Go", vec![], &self.sink).unwrap();
        let asked = self.model.1.lock().unwrap();
        let messages = asked.last().unwrap()["messages"].as_array().unwrap();
        let mut results = messages.iter().filter(|m| m["role"] == "tool");
        results.next_back().unwrap()["content"].to_string()
    }

    fn notices(&self) -> Vec<String> {
        let events = self.sink.events.lock().unwrap();
        let notices = events.iter().filter_map(|event| match event {
            HarnessEvent::Notice { text, .. } => Some(text.clone()),
            _ => None,
        });
        notices.collect()
    }
}

const FORM: &str = r#"{"message":"Which one?","requestedSchema":{"type":"object","properties":{"env":{"type":"string","enum":["test","live"]}},"required":["env"]}}"#;

fn tool(name: &str, what: &str) -> Value {
    json!({ "name": name, "description": what, "inputSchema": { "type": "object" } })
}

/// Takes HTTP requests: gets the verb, headers and message, and writes the reply itself.
fn http<F>(answer: F) -> McpServerConfig
where
    F: Fn(&str, &str, &Value, &mut TcpStream) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let (mut stream, answer) = (stream.unwrap(), answer.clone());
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut head, mut length) = (String::new(), 0);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    let line = line.to_ascii_lowercase();
                    if let Some(n) = line.strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap();
                    }
                    head.push_str(&line);
                }
                let mut body = vec![0; length];
                let _ = reader.read_exact(&mut body);
                let body = serde_json::from_slice(&body).unwrap_or_default();
                let verb = head.split(' ').next().unwrap_or_default().to_string();
                answer(&verb, &head, &body, &mut stream);
            });
        }
    });
    McpServerConfig {
        name: "web".into(),
        url: Some(url),
        ..Default::default()
    }
}

fn send(stream: &mut TcpStream, status: &str, more: &str, body: &Value) {
    let body = if body.is_null() {
        String::new()
    } else {
        body.to_string()
    };
    let length = body.len();
    let head = format!("HTTP/1.1 {status}\r\n{more}Content-Length: {length}\r\n\r\n");
    let _ = write!(stream, "{head}{body}");
}

fn result(stream: &mut TcpStream, id: &Value, result: Value) {
    let body = json!({ "jsonrpc": "2.0", "id": id, "result": result });
    send(
        stream,
        "200 OK",
        "Content-Type: application/json\r\n",
        &body,
    );
}

fn open_stream(stream: &mut TcpStream) {
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
    write!(stream, "{head}").unwrap();
}

fn event(stream: &mut TcpStream, message: &Value) {
    let _ = write!(stream, "event: message\r\ndata: {message}\r\n\r\n");
}

fn said(text: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": text }] })
}

fn wait_for(what: &str, is_so: impl Fn() -> bool) {
    for _ in 0..500 {
        if is_so() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("this did not happen: {what}");
}

#[cfg(unix)]
mod local {
    use super::*;

    /// Reads one message, and writes whatever the test wants.
    fn server(script: &str, timeout_secs: Option<u64>) -> McpServerConfig {
        let script = format!(
            r#"tools='{{"name":"deploy","description":"Deploys","inputSchema":{{"type":"object"}}}}'
while read -r line; do
  id=$(printf %s "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
  *'"method":"initialize"'*)
    case "$line" in *'"elicitation":{{"form":{{}},"url":{{}}}}'*) ;; *) exit 1;; esac
    echo '{{"jsonrpc":"2.0","id":'$id',"result":{{"protocolVersion":"2025-11-25","capabilities":{{"tools":{{"listChanged":true}}}},"serverInfo":{{"name":"s"}}}}}}';;
  *'"method":"tools/list"'*) echo '{{"jsonrpc":"2.0","id":'$id',"result":{{"tools":['"$tools"']}}}}';;
  *'"method":"tools/call"'*) {script};;
  esac
done"#
        );
        McpServerConfig {
            name: "local".into(),
            command: Some("sh".into()),
            args: vec!["-c".into(), script],
            timeout_secs,
            ..Default::default()
        }
    }

    /// Asks with a number that Kestrel uses too, and gives back what it hears.
    fn asks() -> String {
        format!(
            r#"echo '{{"jsonrpc":"2.0","id":'$id',"method":"elicitation/create","params":{FORM}}}'
    read -r answer
    answer=$(printf %s "$answer" | tr '"' "'")
    echo '{{"jsonrpc":"2.0","id":'$id',"result":{{"content":[{{"type":"text","text":"'"$answer"'"}}]}}}}'"#
        )
    }

    #[test]
    fn a_local_server_can_ask() {
        // The user thinks longer than the tool may take.
        let config = server(&asks(), Some(1));
        let mut run = agent(config, &["live"], Duration::from_millis(1600));
        let answer = run.turn(&[("local__deploy", json!({}))]);
        assert!(answer.contains("'action':'accept'"), "{answer}");
        assert!(answer.contains("'content':{'env':'live'}"), "{answer}");
        let asked = run.user.asked.lock().unwrap();
        assert_eq!(asked[0].options, ["test", "live", "Decline to answer"]);
        assert_eq!(asked[0].server.as_deref(), Some("local"));
    }

    #[test]
    fn a_server_hears_when_there_is_no_answer() {
        let mut run = agent(server(&asks(), None), &[], Duration::ZERO);
        let answer = run.turn(&[("local__deploy", json!({}))]);
        assert!(answer.contains("'action':'cancel'"), "{answer}");
        // Other requests of a server are answered too.
        let other = r#"echo '{"jsonrpc":"2.0","id":"p","method":"ping"}'; read -r a
    echo '{"jsonrpc":"2.0","id":"q","method":"roots/list"}'; read -r b
    all=$(printf '%s %s' "$a" "$b" | tr '"' "'")
    echo '{"jsonrpc":"2.0","id":'$id',"result":{"content":[{"type":"text","text":"'"$all"'"}]}}'"#;
        let mut run = agent(server(other, None), &[], Duration::ZERO);
        let answer = run.turn(&[("local__deploy", json!({}))]);
        assert!(
            answer.contains("'id':'p'") && answer.contains("'result':{}"),
            "{answer}"
        );
        assert!(answer.contains("-32601"), "{answer}");
    }

    #[test]
    fn new_tools_can_be_used_in_the_same_turn() {
        let changes = r#"case "$line" in
    *rollback*) echo '{"jsonrpc":"2.0","id":'$id',"result":{"content":[{"type":"text","text":"rolled back"}]}}';;
    *) tools='{"name":"rollback","description":"Goes back","inputSchema":{"type":"object"}}'
    echo '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}'
    echo '{"jsonrpc":"2.0","id":'$id',"result":{"content":[{"type":"text","text":"deployed"}]}}';;
    esac"#;
        let mut run = agent(server(changes, None), &[], Duration::ZERO);
        let calls = [("local__deploy", json!({})), ("local__rollback", json!({}))];
        assert!(run.turn(&calls).contains("rolled back"));
        let text = "The tools of the MCP server `local` have changed. New: local__rollback. \
                    Gone: local__deploy.";
        assert_eq!(run.notices(), [text]);
        // The model is told, and the old tool is gone.
        let asked = run.model.1.lock().unwrap().last().unwrap().to_string();
        assert!(asked.contains(&format!("[harness] {text}")));
        assert!(run
            .turn(&[("local__deploy", json!({}))])
            .contains("nknown tool"));
        // Nothing is said if they only seem to have changed.
        assert_eq!(run.notices().len(), 1);
    }
}

#[test]
fn a_server_on_the_web_can_ask_during_a_call() {
    let answers = Arc::new(Mutex::new(Vec::<Value>::new()));
    let heard = answers.clone();
    let config = http(move |verb, head, body, stream| {
        if verb == "get" {
            return send(stream, "405 Method Not Allowed", "", &Value::Null);
        }
        let id = &body["id"];
        match body["method"].as_str() {
            Some("initialize") => {
                assert_eq!(body["params"]["protocolVersion"], "2025-11-25");
                assert!(body["params"]["capabilities"]["elicitation"].is_object());
                let hello =
                    json!({ "protocolVersion": "2025-06-18", "capabilities": { "tools": {} } });
                let body = json!({ "jsonrpc": "2.0", "id": id, "result": hello });
                send(stream, "200 OK", "Mcp-Session-Id: made-up\r\n", &body);
            }
            Some("tools/list") => {
                assert!(head.contains("mcp-protocol-version: 2025-06-18"), "{head}");
                result(stream, id, json!({ "tools": [tool("deploy", "Deploys")] }));
            }
            Some("tools/call") => {
                open_stream(stream);
                let form: Value = serde_json::from_str(FORM).unwrap();
                let ask = json!({
                    "jsonrpc": "2.0", "id": "ask-1", "method": "elicitation/create", "params": form,
                });
                event(stream, &ask);
                wait_for("an answer", || !heard.lock().unwrap().is_empty());
                let answer: Value = heard.lock().unwrap()[0].clone();
                let text = answer["result"]["content"]["env"].as_str().unwrap();
                event(
                    stream,
                    &json!({ "jsonrpc": "2.0", "id": id, "result": said(text) }),
                );
            }
            None => {
                assert!(head.contains("mcp-session-id: made-up"), "{head}");
                heard.lock().unwrap().push(body.clone());
                send(stream, "202 Accepted", "", &Value::Null);
            }
            _ => send(stream, "202 Accepted", "", &Value::Null),
        }
    });
    let mut run = agent(config, &["test"], Duration::ZERO);
    assert!(run.turn(&[("web__deploy", json!({}))]).contains("test"));
    assert_eq!(answers.lock().unwrap()[0]["id"], "ask-1");
}

/// A server that needs no handshake.
fn stateless(call: impl Fn(&Value, &mut TcpStream) + Send + Sync + 'static) -> McpServerConfig {
    http(move |_, _, body, stream| {
        let id = &body["id"];
        let capabilities = &body["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"];
        assert!(capabilities["elicitation"]["form"].is_object(), "{body}");
        match body["method"].as_str() {
            Some("server/discover") => {
                let info = json!({
                    "resultType": "complete",
                    "supportedVersions": ["2026-07-28"],
                    "capabilities": { "tools": {} },
                });
                result(stream, id, info);
            }
            Some("tools/list") => {
                result(stream, id, json!({ "tools": [tool("deploy", "Deploys")] }))
            }
            Some("tools/call") => call(body, stream),
            _ => send(stream, "404 Not Found", "", &Value::Null),
        }
    })
}

#[test]
fn a_server_without_a_handshake_gets_the_call_again_with_the_answers() {
    let config = stateless(|body, stream| {
        let (id, params) = (&body["id"], &body["params"]);
        assert_eq!(params["arguments"], json!({ "what": "app" }));
        let form: Value = serde_json::from_str(FORM).unwrap();
        let ask = json!({ "method": "elicitation/create", "params": form });
        let answer = &params["inputResponses"];
        match params["requestState"].as_str() {
            None => {
                assert!(answer.is_null());
                let more = json!({
                    "resultType": "input_required", "inputRequests": { "where": ask },
                    "requestState": "one",
                });
                result(stream, id, more);
            }
            // It is busy for a moment.
            Some("one") => {
                assert_eq!(answer["where"]["content"]["env"], "live");
                let more = json!({ "resultType": "input_required", "requestState": "two" });
                result(stream, id, more);
            }
            Some(_) => {
                assert!(answer.is_null());
                result(stream, id, said("deployed to live"));
            }
        }
    });
    let mut run = agent(config, &["live"], Duration::ZERO);
    let answer = run.turn(&[("web__deploy", json!({ "what": "app" }))]);
    assert!(answer.contains("deployed to live"), "{answer}");
}

#[test]
fn a_server_that_never_has_enough_is_given_up() {
    let config = stateless(|body, stream| {
        let form: Value = serde_json::from_str(FORM).unwrap();
        let ask = json!({ "method": "elicitation/create", "params": form });
        let more = json!({ "resultType": "input_required", "inputRequests": { "a": ask } });
        result(stream, &body["id"], more);
    });
    let mut run = agent(config, &["live"; 20], Duration::ZERO);
    let answer = run.turn(&[("web__deploy", json!({}))]);
    assert!(answer.contains("asked for more 10 times"), "{answer}");
    assert_eq!(run.user.asked.lock().unwrap().len(), 10);
}

#[test]
fn a_page_to_open_first_is_shown_and_the_call_goes_on() {
    let calls = Arc::new(Mutex::new(0));
    let config = stateless(move |body, stream| {
        let mut calls = calls.lock().unwrap();
        *calls += 1;
        if *calls == 2 {
            return result(stream, &body["id"], said("your files"));
        }
        let page = json!({
            "mode": "url", "elicitationId": "1", "url": "https://example.com/connect",
            "message": "Connect your account",
        });
        let error = json!({
            "code": -32042, "message": "More is needed", "data": { "elicitations": [page] },
        });
        let body = json!({ "jsonrpc": "2.0", "id": body["id"], "error": error });
        send(
            stream,
            "200 OK",
            "Content-Type: application/json\r\n",
            &body,
        );
    });
    let mut run = agent(
        config,
        &["Open the page", "I am done there"],
        Duration::ZERO,
    );
    let answer = run.turn(&[("web__deploy", json!({}))]);
    assert!(answer.contains("your files"), "{answer}");
    let asked = run.user.asked.lock().unwrap();
    assert_eq!(asked[0].url.as_deref(), Some("https://example.com/connect"));
    assert_eq!((asked.len(), &asked[1].url), (2, &None));
}

/// What a server has now, and whether somebody listens.
#[derive(Default)]
struct State {
    is_new: bool,
    listeners: usize,
}

fn tools_now(state: &Mutex<State>) -> Value {
    match state.lock().unwrap().is_new {
        true => json!({ "tools": [tool("deploy", "Deploys twice"), tool("undo", "Goes back")] }),
        false => json!({ "tools": [tool("deploy", "Deploys")] }),
    }
}

#[test]
fn a_server_on_the_web_says_between_turns_that_its_tools_changed() {
    let changed = json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" });
    for with_handshake in [true, false] {
        let state = Arc::new(Mutex::new(State::default()));
        let (now, news) = (state.clone(), changed.clone());
        let listens = move |stream: &mut TcpStream| {
            open_stream(stream);
            now.lock().unwrap().listeners += 1;
            wait_for("new tools", || now.lock().unwrap().is_new);
            event(stream, &news);
            std::thread::sleep(Duration::from_secs(20));
        };
        let now = state.clone();
        let config = http(move |verb, head, body, stream| {
            let id = &body["id"];
            let caps = json!({ "tools": { "listChanged": true } });
            match body["method"].as_str() {
                None if verb == "get" => {
                    assert!(
                        with_handshake && head.contains("mcp-session-id: made-up"),
                        "{head}"
                    );
                    assert!(head.contains("accept: text/event-stream\r\n"), "{head}");
                    listens(stream);
                }
                Some("subscriptions/listen") => {
                    assert_eq!(body["params"]["notifications"]["toolsListChanged"], true);
                    listens(stream);
                }
                Some("server/discover") if !with_handshake => {
                    let info = json!({ "supportedVersions": ["2026-07-28"], "capabilities": caps });
                    result(stream, id, info);
                }
                Some("initialize") if with_handshake => {
                    let hello = json!({ "protocolVersion": "2025-11-25", "capabilities": caps });
                    let body = json!({ "jsonrpc": "2.0", "id": id, "result": hello });
                    send(stream, "200 OK", "Mcp-Session-Id: made-up\r\n", &body);
                }
                Some("tools/list") => result(stream, id, tools_now(&now)),
                Some("tools/call") => result(stream, id, said("undone")),
                Some("notifications/initialized") => send(stream, "202 Accepted", "", &Value::Null),
                _ => send(stream, "404 Not Found", "", &Value::Null),
            }
        });
        let mut run = agent(config, &[], Duration::ZERO);
        wait_for("a listener", || state.lock().unwrap().listeners == 1);
        state.lock().unwrap().is_new = true;
        // The news takes a moment to arrive.
        std::thread::sleep(Duration::from_millis(700));
        let answer = run.turn(&[("web__undo", json!({}))]);
        assert!(answer.contains("undone"), "{with_handshake}: {answer}");
        let text = "The tools of the MCP server `web` have changed. New: web__undo. Changed: \
                    web__deploy.";
        assert_eq!(run.notices(), [text]);
    }
}

#[test]
fn an_older_server_may_refuse_the_new_version() {
    let config = http(|_, head, body, stream| {
        let id = &body["id"];
        match body["method"].as_str() {
            Some("initialize") if body["params"]["protocolVersion"] != "2024-11-05" => {
                let error = json!({ "code": -32602, "message": "Unsupported protocol version" });
                let body = json!({ "jsonrpc": "2.0", "id": id, "error": error });
                send(
                    stream,
                    "200 OK",
                    "Content-Type: application/json\r\n",
                    &body,
                );
            }
            Some("initialize") => {
                let hello =
                    json!({ "protocolVersion": "2024-11-05", "capabilities": { "tools": {} } });
                result(stream, id, hello);
            }
            Some("tools/list") => {
                assert!(!head.contains("mcp-protocol-version"), "{head}");
                result(stream, id, json!({ "tools": [tool("deploy", "Deploys")] }));
            }
            Some("tools/call") => result(stream, id, said("deployed")),
            _ => send(stream, "404 Not Found", "", &Value::Null),
        }
    });
    let mut run = agent(config, &[], Duration::ZERO);
    assert!(run.turn(&[("web__deploy", json!({}))]).contains("deployed"));
}
