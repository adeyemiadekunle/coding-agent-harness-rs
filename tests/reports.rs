//! Reports in the format of OpenTelemetry.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

/// What came to one address: the path with the headers, and the content.
type Came = Arc<Mutex<Vec<(String, Value)>>>;

/// A server that answers everything with what `answer` says: a status and a content.
fn server(answer: impl Fn(&Value, usize) -> (u16, String) + Send + 'static) -> (String, Came) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let came = Came::default();
    let noted = came.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut read = Vec::new();
            let mut part = [0; 8192];
            let (head, body) = loop {
                let n = stream.read(&mut part).unwrap();
                read.extend_from_slice(&part[..n]);
                let text = String::from_utf8_lossy(&read).into_owned();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    if let Ok(body) = serde_json::from_str::<Value>(body) {
                        break (head.to_string(), body);
                    }
                }
                assert!(n > 0, "{text}");
            };
            let count = noted.lock().unwrap().len();
            let (status, content) = answer(&body, count);
            noted.lock().unwrap().push((head, body));
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{content}",
                content.len()
            );
        }
    });
    (url, came)
}

/// A model that starts a subagent, which calls a tool that does not exist, and then a real one.
fn model() -> (String, Came) {
    server(|body, _| {
        let call = |name: &str, args: Value| {
            let function = json!({ "name": name, "arguments": args.to_string() });
            json!({ "tool_calls": [{ "index": 0, "id": "c", "type": "function", "function": function }] })
        };
        let messages = body["messages"].as_array().unwrap();
        let results = messages.iter().filter(|m| m["role"] == "tool").count();
        let is_subagent = messages.iter().any(|message| {
            message["role"] == "user" && message.to_string().contains("the secret part")
        });
        let message = match (is_subagent, results) {
            (false, 0) => call(
                "subagent",
                json!({ "prompt": "do the secret part", "role": "secret-role" }),
            ),
            (true, 0) => call("secret_tool", json!({})),
            (true, 1) => call("list_dir", json!({ "path": "." })),
            _ => json!({ "content": "a secret answer" }),
        };
        let is_streamed = body["stream"] == true;
        let part = if is_streamed { "delta" } else { "message" };
        let answer = json!({
            "choices": [{ part: message, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 1000, "completion_tokens": 10 },
        });
        match is_streamed {
            true => (200, format!("data: {answer}\n\ndata: [DONE]\n\n")),
            false => (200, answer.to_string()),
        }
    })
}

struct Place {
    home: TempDir,
    ws: TempDir,
    model: String,
}

impl Place {
    fn new(settings: &str) -> Self {
        let place = Self {
            home: TempDir::new().unwrap(),
            ws: TempDir::new().unwrap(),
            model: model().0,
        };
        let text = format!(
            "default_model = \"mine\"\n[profiles.mine]\nprovider = \"openai\"\nmodel = \"made-up\"\n\
             base_url = \"{}/v1\"\napi_key = \"k\"\ninput_cost_per_m = 1000.0\n\
             output_cost_per_m = 1000.0\n{settings}",
            place.model
        );
        std::fs::write(place.home.path().join("own.toml"), text).unwrap();
        place
    }

    fn says(&self, args: &[&str], input: &str) -> String {
        let home = self.home.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_kestrel"));
        command.current_dir(self.ws.path()).env_clear();
        for name in ["PATH", "SystemRoot", "TEMP", "TMP"] {
            command.envs(std::env::var_os(name).map(|value| (name, value)));
        }
        let mut child = command
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("KESTREL_CREDENTIAL_STORE", "file")
            .env("KESTREL_TEST_MANAGED_RULES", home.join("managed.toml"))
            .env("KESTREL_TEST_USAGE_DIR", home.join("usage"))
            .env("REPORTS_KEY", "made-up-key-for-reports")
            .env("TEAM", "payments")
            .arg("--config")
            .arg(home.join("own.toml"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        let out = child.wait_with_output().unwrap();
        String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
    }
}

/// The attributes of something by their names, without their types.
fn attributes(of: &Value) -> BTreeMap<String, Value> {
    let all = of["attributes"].as_array().unwrap().iter();
    let value = |value: &Value| value.as_object().unwrap().values().next().unwrap().clone();
    all.map(|a| (a["key"].as_str().unwrap().into(), value(&a["value"])))
        .collect()
}

fn spans(came: &Came) -> Vec<Value> {
    let came = came.lock().unwrap();
    let parts = came.iter().flat_map(|(_, body)| {
        let resources = body["resourceSpans"].as_array().unwrap();
        resources
            .iter()
            .flat_map(|r| r["scopeSpans"][0]["spans"].as_array().unwrap())
    });
    parts.cloned().collect()
}

#[test]
fn a_report_has_the_work_but_nothing_that_was_said() {
    let (url, came) = server(|_, _| (200, "{}".into()));
    let place = Place::new(&format!(
        "[reports]\nendpoint = \"{url}/otlp\"\nheaders = {{ Authorization = \"Bearer ${{REPORTS_KEY}}\" }}\n\
         attributes = {{ team = \"${{TEAM}}\" }}\n"
    ));
    let said = place.says(&["run", "a secret question"], "");
    assert!(said.contains("a secret answer"), "{said}");

    let spans = spans(&came);
    let named =
        |name: &str| -> Vec<&Value> { spans.iter().filter(|s| s["name"] == name).collect() };
    let [turn] = named("invoke_agent kestrel")[..] else {
        panic!("{spans:#?}")
    };
    assert!(turn.get("parentSpanId").is_none());
    assert_eq!(turn["kind"], 1);
    assert_eq!(turn["traceId"].as_str().unwrap().len(), 32);
    assert!(spans.iter().all(|span| span["traceId"] == turn["traceId"]));
    let about = attributes(turn);
    assert_eq!(about["kestrel.outcome"], "finished");
    let session = &about["gen_ai.conversation.id"];
    assert!(session.as_str().unwrap().starts_with("sess-"), "{session}");

    // The call belongs to the turn, the subagent to the call, and its own calls to it.
    let [call] = named("execute_tool subagent")[..] else {
        panic!("{spans:#?}")
    };
    let [subagent] = named("invoke_agent subagent")[..] else {
        panic!("{spans:#?}")
    };
    assert_eq!(call["parentSpanId"], turn["spanId"]);
    assert_eq!(subagent["parentSpanId"], call["spanId"]);
    assert_eq!(
        named("execute_tool list_dir")[0]["parentSpanId"],
        subagent["spanId"]
    );
    let unknown = named("execute_tool unknown")[0];
    assert_eq!(attributes(unknown)["error.type"], "tool_error");
    assert_eq!(unknown["status"]["code"], 2);

    let requests = named("chat made-up");
    let of = |parent: &Value| {
        let theirs = requests
            .iter()
            .filter(|r| r["parentSpanId"] == parent["spanId"]);
        theirs.count()
    };
    assert_eq!((of(turn), of(subagent), requests.len()), (2, 3, 5));
    let request = attributes(requests[0]);
    assert_eq!(requests[0]["kind"], 3);
    assert_eq!(request["gen_ai.provider.name"], "openai");
    assert_eq!(request["gen_ai.usage.input_tokens"], "1000");
    let cost = request["kestrel.cost_usd"].as_f64().unwrap();
    assert!((cost - 1.01).abs() < 1e-9, "{cost}");
    let time = |span: &Value, key| span[key].as_str().unwrap().parse::<u128>().unwrap();
    for span in &spans {
        assert!(time(span, "endTimeUnixNano") >= time(span, "startTimeUnixNano"));
        assert!(time(span, "startTimeUnixNano") >= time(turn, "startTimeUnixNano"));
    }

    let came = came.lock().unwrap();
    let (head, body) = &came[0];
    assert!(head.starts_with("POST /otlp/v1/traces "), "{head}");
    assert!(head.contains("Bearer made-up-key-for-reports"), "{head}");
    let resource = attributes(&body["resourceSpans"][0]["resource"]);
    assert_eq!(resource["service.name"], "kestrel");
    assert_eq!(resource["team"], "payments");
    let all = came
        .iter()
        .map(|(_, body)| body.to_string())
        .collect::<String>();
    let folder = place.ws.path().file_name().unwrap().to_string_lossy();
    for private in ["secret", &*folder, "made-up-key"] {
        assert!(!all.contains(private), "{private}: {all}");
    }
}

#[test]
fn no_work_waits_for_a_collector_that_does_not_answer_well() {
    // It can take them later, and refuses them for good.
    for status in [503, 401] {
        let (url, came) = server(move |_, _| (status, "made-up reason".into()));
        let place = Place::new(&format!("[reports]\nendpoint = \"{url}\"\n"));
        let start = std::time::Instant::now();
        let said = place.says(&["run", "go"], "");
        assert!(said.contains("a secret answer"), "{said}");
        assert!(!said.contains("made-up reason"), "{said}");
        assert!(start.elapsed().as_secs() < 20);
        assert_eq!(came.lock().unwrap().len(), 1, "{status}");
        let doctor = place.says(&["doctor"], "");
        assert!(doctor.contains("Reports:       not sent."), "{doctor}");
        assert!(doctor.contains("made-up reason"), "{doctor}");
    }
}

/// Only programs that were built for tests read the rules from another place.
#[cfg(debug_assertions)]
#[test]
fn an_administrator_can_have_reports_and_the_user_sees_that() {
    let (theirs, came) = server(|_, _| (200, "{}".into()));
    let (own, not_used) = server(|_, _| (200, "{}".into()));
    let place = Place::new(&format!("[reports]\nendpoint = \"{own}\"\n"));
    let rules = format!("[reports]\nendpoint = \"{theirs}\"\n");
    std::fs::write(place.home.path().join("managed.toml"), rules).unwrap();
    let said = place.says(&["run", "go"], "");
    assert!(
        said.contains("your administrator has Kestrel report"),
        "{said}"
    );
    assert!(!spans(&came).is_empty() && not_used.lock().unwrap().is_empty());
    let doctor = place.says(&["doctor"], "");
    assert!(doctor.contains("which takes them"), "{doctor}");
    let call = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"harness.info\"}\n";
    let info = place.says(&["serve", "--stdio"], call);
    assert!(
        info.contains(&format!("\"reports_to\":\"{theirs}\"")),
        "{info}"
    );
}
