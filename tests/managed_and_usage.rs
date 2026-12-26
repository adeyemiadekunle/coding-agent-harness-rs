//! Rules that an administrator sets, and the log of what was used.

use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink};
use kestrel::llm::transport::{HttpTransport, LlmError};
use kestrel::llm::{ClientOptions, LlmClient};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use kestrel::router::ModelRouter;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

/// A user, a project, and a model that makes one call and then repeats what came back.
struct Place {
    home: TempDir,
    ws: TempDir,
    url: String,
    asked: Arc<Mutex<Vec<Value>>>,
}

impl Place {
    fn new(tool: &'static str, args: Value) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let noted = asked.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut read = Vec::new();
                let mut part = [0; 8192];
                let body = loop {
                    let n = stream.read(&mut part).unwrap();
                    read.extend_from_slice(&part[..n]);
                    let text = String::from_utf8_lossy(&read).into_owned();
                    if let Some((_, body)) = text.split_once("\r\n\r\n") {
                        if let Ok(body) = serde_json::from_str::<Value>(body) {
                            break body;
                        }
                    }
                    assert!(n > 0, "{text}");
                };
                let last = body["messages"].as_array().unwrap().last().unwrap().clone();
                noted.lock().unwrap().push(body);
                let message = match last["role"] == "tool" {
                    true => json!({ "content": last["content"] }),
                    false => {
                        let function = json!({ "name": tool, "arguments": args.to_string() });
                        let call = json!({ "index": 0, "id": "c", "type": "function", "function": function });
                        json!({ "tool_calls": [call] })
                    }
                };
                let event = json!({
                    "choices": [{ "delta": message, "finish_reason": "stop" }],
                    "usage": { "prompt_tokens": 1000, "completion_tokens": 0 },
                });
                let body = format!("data: {event}\n\ndata: [DONE]\n\n");
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self {
            home: TempDir::new().unwrap(),
            ws: TempDir::new().unwrap(),
            url,
            asked,
        }
    }

    /// The settings of the user, with a model that costs one dollar for each request.
    fn settings(&self, more: &str) {
        let text = format!(
            "default_model = \"mine\"\n{more}\n[profiles.mine]\nprovider = \"openai\"\n\
             model = \"made-up\"\nbase_url = \"{}\"\napi_key = \"k\"\ninput_cost_per_m = 1000.0\n\
             output_cost_per_m = 1000.0\n",
            self.url
        );
        std::fs::write(self.home.path().join("own.toml"), text).unwrap();
    }

    fn rules(&self, text: &str) {
        std::fs::write(self.home.path().join("managed.toml"), text).unwrap();
    }

    fn run(&self, args: &[&str], input: &str) -> Output {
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
            .arg("--config")
            .arg(home.join("own.toml"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        child.wait_with_output().unwrap()
    }

    fn says(&self, args: &[&str]) -> String {
        let out = self.run(args, "");
        String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
    }
}

/// Only programs that were built for tests read the rules from another place.
#[cfg(debug_assertions)]
mod managed {
    use super::*;

    #[test]
    fn nothing_that_the_user_sets_goes_further_than_the_rules() {
        let place = Place::new("write_file", json!({ "path": "a.txt", "content": "x" }));
        place.settings("default_mode = \"workspace-write\"\nweb = true\nmax_cost_usd = 50");
        let go = ["--mode", "workspace-write", "run", "go"];
        place.says(&go);
        assert!(place.ws.path().join("a.txt").is_file());
        std::fs::remove_file(place.ws.path().join("a.txt")).unwrap();
        let has_web = |request: &Value| request.to_string().contains("web_fetch");
        assert!(has_web(&place.asked.lock().unwrap()[0]));

        place.asked.lock().unwrap().clear();
        place.rules(
            "contact = \"it@example.com\"\nmost_permissive_mode = \"read-only\"\nweb = false\n\
             max_cost_usd = 1.5",
        );
        let said = place.says(&go);
        assert!(!place.ws.path().join("a.txt").exists(), "{said}");
        assert!(
            said.contains("does not allow the mode workspace-write. Ask it@example.com"),
            "{said}"
        );
        assert!(!has_web(&place.asked.lock().unwrap()[0]));

        let doctor = place.says(&["doctor"]);
        for part in ["managed.toml", "mode: at most read-only", "at most $1.50"] {
            assert!(doctor.contains(part), "{doctor}");
        }
        // The same for programs that use Kestrel.
        let calls = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"harness.info\"}\n\
                     {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session.set_max_cost\",\"params\":{\"max_cost_usd\":9}}\n";
        let out = place.run(&["serve", "--stdio"], calls);
        let answers = String::from_utf8_lossy(&out.stdout).into_owned();
        let answers: Vec<Value> = answers
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        let result = |id: u64| &answers.iter().find(|a| a["id"] == id).unwrap()["result"];
        assert_eq!(result(1)["permission_mode"], "read-only");
        assert_eq!(
            result(1)["administrator_rules"][0],
            "mode: at most read-only"
        );
        assert_eq!(result(2)["max_cost_usd"], 1.5);
    }

    #[test]
    fn a_rule_of_the_user_does_not_allow_a_command_that_is_denied() {
        let place = Place::new("bash", json!({ "command": "echo hello-there" }));
        place.settings("[[command_rules]]\ncommand = \"echo *\"\naction = \"allow\"\n");
        let go = ["--mode", "workspace-write", "run", "go"];
        assert!(place.says(&go).contains("hello-there"));
        place.rules("[[command_rules]]\ncommand = \"echo *\"\naction = \"deny\"");
        let said = place.says(&go);
        assert!(
            said.contains("does not allow this command, by the rule `echo *`"),
            "{said}"
        );
        assert!(place.says(&["rules"]).contains("set by the administrator"));
        // With `ask`, there is nobody to ask here.
        place.rules("[[command_rules]]\ncommand = \"echo *\"\naction = \"ask\"");
        let said = place.says(&go);
        assert!(
            said.contains("nobody can be asked here, as the administrator"),
            "{said}"
        );
        assert!(!said.contains("kestrel rules add"), "{said}");
    }

    #[test]
    fn a_hook_does_not_answer_where_the_administrator_wants_a_person() {
        let place = Place::new("bash", json!({ "command": "echo hello-there" }));
        let hook = r#"echo '{\"decision\":\"allow\"}'"#;
        let hook = format!("[[hooks]]\nevent = \"PermissionRequest\"\ncommand = \"{hook}\"\n");
        place.settings(&hook);
        let go = ["--mode", "interactive", "run", "go"];
        let said = place.says(&go);
        assert!(said.contains("hello-there\n"), "{said}");
        place.rules("[[command_rules]]\ncommand = \"echo *\"\naction = \"ask\"");
        let said = place.says(&go);
        assert!(said.contains("nobody can be asked"), "{said}");
    }

    #[test]
    fn only_the_allowed_models_and_servers_are_reached() {
        let place = Place::new("list_dir", json!({ "path": "." }));
        place.settings(
            "[[mcp_servers]]\nname = \"other\"\ncommand = \"made-up-server\"\nargs = [\"-x\"]\n",
        );
        place.rules("models = [\"anthropic/*\"]");
        let said = place.says(&["run", "go"]);
        assert!(
            said.contains("does not allow the model openai/made-up"),
            "{said}"
        );
        // The name is right, but the requests would go somewhere else.
        place.rules("models = [\"openai/*\"]\nmcp_servers = []");
        let said = place.says(&["run", "go"]);
        assert!(
            said.contains("does not allow openai/made-up at the address"),
            "{said}"
        );
        assert!(
            said.contains("does not allow the MCP server made-up-server -x"),
            "{said}"
        );
        let broken = "modles = [\"openai/*\"]";
        place.rules(broken);
        let out = place.run(&["run", "go"], "");
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!out.status.success() && said.contains("modles"), "{said}");
        assert!(place.asked.lock().unwrap().is_empty());

        let gateway = format!("models = [\"openai/*\"]\nbase_urls = [\"{}\"]", place.url);
        place.rules(&gateway);
        place.says(&["run", "go"]);
        assert_eq!(place.asked.lock().unwrap().len(), 2);
        let models = place.says(&["models"]);
        assert!(
            models.contains("openai/") && !models.contains("anthropic/"),
            "{models}"
        );
    }
}

#[test]
#[cfg_attr(not(debug_assertions), ignore = "would use the real log")]
fn a_report_has_what_every_session_used() {
    let place = Place::new("list_dir", json!({ "path": "." }));
    place.settings("");
    assert!(place
        .says(&["usage"])
        .contains("no model in the last 30 days"));
    place.says(&["run", "go"]);
    place.says(&["run", "again"]);
    let report = |args: &[&str]| -> Value {
        let out = place.run(&[&["usage", "--json"], args].concat(), "");
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let all = report(&[]);
    assert_eq!(all["sessions"], 2);
    assert_eq!(all["total"]["requests"], 4);
    assert_eq!(all["total"]["cost_usd"], 4.0);
    assert_eq!(all["by_model"][0]["name"], "openai/made-up");
    assert_eq!(all["by_day"].as_array().unwrap().len(), 1);
    let root = place.ws.path().canonicalize().unwrap();
    let project = all["by_project"][0]["name"].as_str().unwrap().to_string();
    assert!(root.display().to_string().ends_with(&project), "{project}");
    assert_eq!(report(&["--here", "--days", "1"])["total"]["requests"], 4);
    let text = place.says(&["usage"]);
    assert!(
        text.contains("$4.00") && text.contains("openai/made-up"),
        "{text}"
    );

    // The same for programs, which also note what they use.
    let call = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session.prompt\",\"params\":{\"prompt\":\"go\"}}\n\
                {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"usage.report\",\"params\":{\"days\":0}}\n";
    let out = place.run(&["serve", "--stdio"], call);
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(said.contains("days has to be from 1 to 366"), "{said}");
    assert_eq!(report(&[])["total"]["requests"], 6);

    // A project cannot hide what it costs, but the user can turn the log off.
    let project = place.ws.path().join("kestrel.toml");
    std::fs::write(&project, "usage_log = false\n").unwrap();
    place.says(&["run", "go"]);
    assert_eq!(report(&[])["total"]["requests"], 8);
    std::fs::remove_file(project).unwrap();
    place.settings("usage_log = false");
    place.says(&["run", "go"]);
    assert_eq!(report(&[])["total"]["requests"], 8);
}

/// Starts a subagent if it is the big model, and is done otherwise.
struct Models;

impl HttpTransport for Models {
    fn send_stream(
        &self,
        _method: &str,
        _url: &str,
        _headers: &[(&str, &str)],
        body: Option<&[u8]>,
        _timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        let body: Value = serde_json::from_slice(body.unwrap()).unwrap();
        let is_answered = body["messages"].as_array().unwrap().last().unwrap()["role"] == "tool";
        let message = match body["model"] == "big" && !is_answered {
            true => {
                let args = json!({ "prompt": "look" }).to_string();
                let function = json!({ "name": "subagent", "arguments": args });
                json!({ "content": null, "tool_calls": [{ "id": "c", "type": "function", "function": function }] })
            }
            false => json!({ "content": "Done." }),
        };
        let reply = json!({
            "choices": [{ "message": message, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 1000, "completion_tokens": 0 },
        });
        on_chunk(reply.to_string().as_bytes())?;
        Ok((200, Vec::new()))
    }
}

#[test]
fn a_subagent_counts_under_its_own_model() {
    let (dir, home) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let client = |model: &str, cost: f64| {
        let options = ClientOptions {
            base_url: Some("http://mock.local".into()),
            api_key: Some("k".into()),
            transport: Some(Arc::new(Models)),
            input_cost_per_m: Some(cost),
            output_cost_per_m: Some(cost),
            ..Default::default()
        };
        Arc::new(LlmClient::from_spec(model, options))
    };
    let mut router = ModelRouter::new(client("openai/big", 1000.0));
    router.fast = Some(client("openai/small", 100.0));
    let policy = WorkspacePolicy::new(dir.path().into(), PermissionMode::WorkspaceWrite).unwrap();
    let config = AgentConfig {
        stream: false,
        ..Default::default()
    };
    let mut agent = AgentHarness::with_router(router, policy, config);
    agent.usage_dir = Some(home.path().join("usage"));
    agent
        .run_prompt("go", Vec::new(), &CollectingEventSink::default())
        .unwrap();
    let report = kestrel::usage::report(&home.path().join("usage"), 1, None).unwrap();
    let rows = report.by_model.iter();
    let rows: Vec<_> = rows.map(|r| (r.name.as_str(), r.amount.requests)).collect();
    assert_eq!(rows, [("openai/big", 2), ("openai/small", 1)]);
    let total = agent.session.total_cost_usd;
    assert!((report.total.cost_usd - total).abs() < 1e-9 && total > 2.0);
}
