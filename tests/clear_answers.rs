//! What the user is told about costs, failed requests, instruction files and MCP servers.

use kestrel::context::{build_system_prompt, instruction_notes};
use kestrel::llm::capabilities::{estimate_cost_usd, ModelSpec};
use kestrel::llm::transport::{classify_http_error, HttpTransport, LlmError};
use kestrel::llm::types::{CompletionRequest, Message, TokenUsage};
use kestrel::llm::{ClientOptions, LlmClient};
use kestrel::mcp::McpClient;
use kestrel::policy::PermissionMode;
use kestrel::router::{ModelRole, ModelRouter};
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

type Reply = Result<(u16, Vec<(String, String)>, String), LlmError>;
type Asked = Vec<(Vec<(String, String)>, Value)>;

/// Answers each request with a function, which also gets the number of earlier ones.
struct Server<F>(F, Mutex<Asked>);

impl<F: Fn(usize, &Value, &[(&str, &str)]) -> Reply + Send + Sync> HttpTransport for Server<F> {
    fn send_stream(
        &self,
        _method: &str,
        _url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        _timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        let body: Value = body
            .and_then(|b| serde_json::from_slice(b).ok())
            .unwrap_or_default();
        let kept = headers.iter().map(|(k, v)| (k.to_string(), v.to_string()));
        let mut asked = self.1.lock().unwrap();
        let before = asked.len();
        asked.push((kept.collect(), body.clone()));
        drop(asked);
        let (status, headers, text) = self.0(before, &body, headers)?;
        on_chunk(text.as_bytes())?;
        Ok((status, headers))
    }
}

fn server<F>(answer: F) -> Arc<Server<F>>
where
    F: Fn(usize, &Value, &[(&str, &str)]) -> Reply + Send + Sync + 'static,
{
    Arc::new(Server(answer, Mutex::default()))
}

fn client(model: &str, transport: Arc<dyn HttpTransport>) -> LlmClient {
    let options = ClientOptions {
        base_url: Some("http://mock.local".into()),
        api_key: Some("k".into()),
        transport: Some(transport),
        ..Default::default()
    };
    LlmClient::from_spec(model, options)
}

fn answered(text: &str) -> Reply {
    let body = json!({ "choices": [{ "message": { "content": text }, "finish_reason": "stop" }] });
    Ok((200, Vec::new(), body.to_string()))
}

fn kestrel(home: &Path, ws: &Path, args: &[&str], input: &str) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_kestrel"));
    command.args(args).current_dir(ws).env_clear();
    for name in ["PATH", "SystemRoot", "TEMP", "TMP"] {
        command.envs(std::env::var_os(name).map(|value| (name, value)));
    }
    let mut child = command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("APPDATA", home.join("AppData"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("KESTREL_CREDENTIAL_STORE", "file")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // Some commands end without reading it.
    let _ = stdin.write_all(input.as_bytes());
    drop(stdin);
    child.wait_with_output().unwrap()
}

fn text(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
}

#[test]
fn input_from_the_cache_counts_at_its_own_price() {
    let cost = |model: &str, input: u64, cached: u64| {
        let mut usage = TokenUsage::default();
        (usage.input_tokens, usage.cached_tokens) = (input, cached);
        estimate_cost_usd(&ModelSpec::parse(model), &usage)
    };
    // Dollars for 100,000 tokens, of which 90,000 come from the cache.
    for (model, expected) in [
        ("openai/gpt-6.2-sol", 0.02 + 0.009),
        ("openai/gpt-6-astra", 0.1 + 0.09),
        ("openai/gpt-5.5", 0.05 + 0.045),
        ("openai/gpt-5.4-mini", 0.0075 + 0.00675),
        ("gemini/gemini-4-carbon", 0.04 + 0.018),
        ("gemini/gemini-4-hydrogen", 0.015 + 0.00675),
        ("meta/muse-spark-1.3", 0.0125 + 0.0135),
        ("meta/muse-ember-1.1", 0.0007 + 0.00018),
        ("deepseek/deepseek-v4-pro", 0.0132 + 0.00396),
        ("xai/grok-4.7", 0.02 + 0.045),
        (
            "anthropic/claude-sonnet-5-6",
            cost("anthropic/claude-sonnet-5-6", 10_000, 0) * 1.45,
        ),
        // Its price is not known, so it counts in full.
        ("mistral/mistral-large", 0.1),
    ] {
        let shown = cost(model, 100_000, 90_000);
        assert!(
            (shown - expected).abs() < 1e-6,
            "{model}: {shown}, not {expected}"
        );
    }
    // A long request costs twice as much for each token.
    let long = cost("openai/gpt-6.2-sol", 300_000, 0);
    assert!((long - 1.2).abs() < 1e-9, "{long}");
    let short = cost("openai/gpt-6.2-sol", 272_000, 0);
    assert!((short - 0.544).abs() < 1e-9, "{short}");
}

#[test]
fn the_users_own_prices_can_name_one_for_the_cache() {
    let usage = json!({
        "choices": [{ "message": { "content": "Hi" }, "finish_reason": "stop" }],
        "usage": {
            "prompt_tokens": 1_000_000, "completion_tokens": 0,
            "prompt_tokens_details": { "cached_tokens": 500_000, "cache_write_tokens": 100_000 },
        },
    });
    let cost = |cached_input: Option<f64>| {
        let usage = usage.to_string();
        let options = ClientOptions {
            base_url: Some("http://mock.local".into()),
            api_key: Some("k".into()),
            input_cost_per_m: Some(10.0),
            output_cost_per_m: Some(20.0),
            cached_input_cost_per_m: cached_input,
            transport: Some(server(move |_, _, _| Ok((200, Vec::new(), usage.clone())))),
            ..Default::default()
        };
        let client = LlmClient::from_spec("openai/gpt-6.2-sol", options);
        let mut request = CompletionRequest::new("gpt-6.2-sol", vec![Message::user("Hi")]);
        request.stream = false;
        let (reply, _) = client.complete(&request, None).unwrap();
        client.estimate_cost_usd(&reply.usage)
    };
    // Half at the full price, half from the cache, and a quarter on top for what went into it.
    assert!((cost(Some(2.0)) - (5.0 + 1.0 + 0.25)).abs() < 1e-9);
    assert!((cost(None) - (5.0 + 0.25 + 0.25)).abs() < 1e-9);
}

#[test]
fn a_failed_request_says_what_to_do() {
    let error = |model: &str, status: u16, body: Value| {
        let dir = TempDir::new().unwrap();
        let body = body.to_string();
        let client = client(
            model,
            server(move |_, _, _| Err(classify_http_error(status, &[], &body))),
        );
        let policy = kestrel::policy::WorkspacePolicy::new(
            dir.path().to_path_buf(),
            PermissionMode::ReadOnly,
        );
        let mut agent = kestrel::agent::AgentHarness::new(
            Arc::new(client),
            policy.unwrap(),
            kestrel::agent::AgentConfig::default(),
        );
        let sink = kestrel::agent::CollectingEventSink::default();
        format!(
            "{:#}",
            agent.run_prompt("Hi", Vec::new(), &sink).unwrap_err()
        )
    };
    let refused = error(
        "openai/gpt-6.2-sol",
        401,
        json!({ "error": { "message": "Incorrect API key provided", "type": "invalid_request_error" } }),
    );
    for part in [
        "did not accept the API key that was given for this model",
        "kestrel auth login openai",
        "Incorrect API key provided",
    ] {
        assert!(refused.contains(part), "{part}: {refused}");
    }
    assert!(!refused.contains('{'), "{refused}");
    let gemini = error(
        "gemini/gemini-4-neon",
        400,
        json!([{ "error": { "code": 400, "message": "API key not valid. Please pass a valid API key." } }]),
    );
    assert!(gemini.contains("kestrel auth login gemini"), "{gemini}");
    let broke = error(
        "deepseek/deepseek-v4-pro",
        402,
        json!({ "error": { "message": "Insufficient Balance" } }),
    );
    assert!(broke.contains("no credit left"), "{broke}");
    let unknown = error(
        "openai/gpt-7-nova",
        404,
        json!({ "error": { "message": "The model does not exist", "code": "model_not_found" } }),
    );
    assert!(
        unknown.contains("does not offer `gpt-7-nova`")
            && unknown.contains("kestrel models --live"),
        "{unknown}"
    );
}

#[test]
fn a_short_limit_is_waited_for_and_a_switch_says_why() {
    let mut request = CompletionRequest::new("m", vec![Message::user("Hi")]);
    request.stream = false;
    let limited = |wait_secs: &'static str| {
        server(move |before, _, _| match before {
            0 => {
                let wait = [("retry-after".to_string(), wait_secs.to_string())];
                let body = json!({ "error": { "message": "slow down" } }).to_string();
                Err(classify_http_error(429, &wait, &body))
            }
            _ => answered("from the first"),
        })
    };
    let route = |first: Arc<dyn HttpTransport>| {
        let other = client("openai/other", server(|_, _, _| answered("from the other")));
        let router = ModelRouter::new(Arc::new(client("openai/first", first)))
            .with_fallbacks(vec![Arc::new(other)]);
        let done = router.complete_for_role(ModelRole::Executor, &request, false, None);
        let (reply, _, switch) = done.unwrap();
        (reply.message.text_content(), switch)
    };
    let (said, switch) = route(limited("1"));
    assert_eq!(said, "from the first", "{switch:?}");
    assert!(switch.is_none());
    let (said, switch) = route(limited("600"));
    assert_eq!(said, "from the other");
    let switch = switch.unwrap();
    assert!(switch.reason.contains("slow down"), "{}", switch.reason);
    assert_eq!(switch.to, "openai/other");
}

#[test]
fn instructions_come_from_the_whole_repository() {
    let dir = TempDir::new().unwrap();
    let top = dir.path().canonicalize().unwrap();
    let app = top.join("repo/packages/app");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::create_dir_all(top.join("repo/.git")).unwrap();
    std::fs::write(top.join("repo/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(top.join("AGENTS.md"), "not of this repository").unwrap();
    std::fs::write(top.join("repo/AGENTS.md"), "rules for all").unwrap();
    std::fs::write(app.join("AGENTS.md"), "rules for the app").unwrap();
    std::fs::write(app.join("CLAUDE.md"), "rules for the app").unwrap();

    let prompt = build_system_prompt(&app, PermissionMode::ReadOnly, None);
    let at = |text: &str| {
        prompt
            .find(text)
            .unwrap_or_else(|| panic!("no {text}: {prompt}"))
    };
    assert!(at("rules for all") < at("rules for the app"));
    assert_eq!(prompt.matches("rules for the app").count(), 1);
    assert!(!prompt.contains("not of this repository"));
    assert_eq!(instruction_notes(&app), [""; 0]);

    // A long file is used for a good part, and nobody has to guess that there is more.
    let long: String = (1..=5_000).map(|n| format!("rule {n}\n")).collect();
    std::fs::write(app.join("AGENTS.md"), &long).unwrap();
    let prompt = build_system_prompt(&app, PermissionMode::ReadOnly, None);
    assert!(prompt.contains("rule 3000\n") && !prompt.contains("rule 5000\n"));
    assert!(prompt.contains("Read `AGENTS.md` from line"), "{prompt}");
    let notes = instruction_notes(&app);
    assert!(
        notes.len() == 1 && notes[0].contains("AGENTS.md is long"),
        "{notes:?}"
    );
}

/// The answer of a small MCP server on the web to one request.
fn mcp_answer(body: &Value) -> String {
    let result = match body["method"].as_str() {
        Some("initialize") => json!({ "protocolVersion": "2025-06-18", "capabilities": {} }),
        Some("tools/call") => json!({ "content": [{ "type": "text", "text": "done" }] }),
        _ => {
            let error = json!({ "code": -32601, "message": "no" });
            return json!({ "jsonrpc": "2.0", "id": body["id"], "error": error }).to_string();
        }
    };
    json!({ "jsonrpc": "2.0", "id": body["id"], "result": result }).to_string()
}

#[test]
fn a_new_session_starts_when_a_web_server_has_ended_the_old_one() {
    let sessions = Arc::new(Mutex::new(0));
    let is_gone = Arc::new(Mutex::new(false));
    let site = server({
        let (sessions, is_gone) = (sessions.clone(), is_gone.clone());
        move |_, body, headers| {
            let mut sessions = sessions.lock().unwrap();
            if body["method"] == "initialize" {
                *sessions += 1;
                *is_gone.lock().unwrap() = false;
                let id = vec![("Mcp-Session-Id".into(), format!("s{sessions}"))];
                return Ok((200, id, mcp_answer(body)));
            }
            let sent = headers.iter().find(|(k, _)| *k == "Mcp-Session-Id");
            let is_known = sent.is_some_and(|(_, id)| *id == format!("s{sessions}"));
            if *is_gone.lock().unwrap() || !is_known {
                return Ok((404, Vec::new(), "no such session".into()));
            }
            Ok((200, Vec::new(), mcp_answer(body)))
        }
    });
    let client = McpClient::connect_http("web", "http://mock.local/mcp", Some(site)).unwrap();
    assert_eq!(client.call_tool("go", json!({})).unwrap().content, "done");
    *is_gone.lock().unwrap() = true;
    assert_eq!(client.call_tool("go", json!({})).unwrap().content, "done");
    assert_eq!(*sessions.lock().unwrap(), 2);
}

#[test]
fn a_server_goes_on_after_a_line_that_is_not_json() {
    let (home, ws) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let hello = json!({ "jsonrpc": "2.0", "id": 7, "method": "initialize", "params": {} });
    let input = format!("this is no message\n{hello}\n");
    for args in [
        &["-m", "mock://echo", "serve", "--mcp"][..],
        &["-m", "mock://echo", "serve", "--stdio"][..],
    ] {
        let out = text(&kestrel(home.path(), ws.path(), args, &input));
        assert!(out.contains("-32700"), "{out}");
        assert!(out.contains("\"id\":7"), "{out}");
    }
}

#[cfg(unix)]
mod local {
    use super::*;
    use kestrel::mcp::McpServerConfig;
    use std::time::{Duration, Instant};

    /// Says things that are no messages, and answers. `deaf` makes it stop reading.
    const CHATTY: &str = r#"
echo 'Welcome to the server!'
printf 'caf\351\n'
while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  echo 'working on it...'
  case "$line" in
    *'"deaf"'*) sleep 300 ;;
    *'"slow"'*) sleep 3 ;;
    *'"crash"'*) exit 1 ;;
    *'"long"'*) text=$(yes 'a line of the answer' | head -n 5000 | sed 's/$/\\n/' | tr -d '\n') ;;
    *) text=hello ;;
  esac
  case "$line" in
    *initialize\"*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{\"tools\":{}}}}" ;;
    *tools/list*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"long\",\"description\":\"d\",\"inputSchema\":{\"type\":\"object\"}}]}}" ;;
    *tools/call*) printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"$text\"}]}}" ;;
    *'"id"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"error\":{\"code\":-32601,\"message\":\"no\"}}" ;;
  esac
done
"#;

    fn chatty(timeout_secs: Option<u64>) -> McpServerConfig {
        McpServerConfig {
            name: "chatty".into(),
            command: Some("sh".into()),
            args: vec!["-c".into(), CHATTY.into()],
            timeout_secs,
            ..Default::default()
        }
    }

    #[test]
    fn a_local_server_may_print_other_text() {
        let client = chatty(None).connect(&[]).unwrap();
        for _ in 0..2 {
            assert_eq!(client.call_tool("hi", json!({})).unwrap().content, "hello");
        }
        let gone = client
            .call_tool("crash", json!({}))
            .unwrap_err()
            .to_string();
        assert!(gone.contains("Welcome to the server!"), "{gone}");
    }

    #[test]
    fn a_tool_can_have_a_time_limit() {
        let client = chatty(Some(1)).connect(&[]).unwrap();
        let late = client.call_tool("slow", json!({})).unwrap_err().to_string();
        assert!(late.contains("within 1 seconds"), "{late}");
    }

    #[test]
    fn a_server_that_does_not_read_holds_nobody_up() {
        // A shell reads slowly, above all on a busy computer.
        let client = chatty(Some(3)).connect(&[]).unwrap();
        let start = Instant::now();
        client.call_tool("deaf", json!({})).unwrap_err();
        // More than fits into a pipe.
        let big = json!({ "text": "x".repeat(200_000) });
        assert_eq!(client.call_tool("hi", big).unwrap().content, "hello");
        assert!(start.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn a_long_answer_is_shortened_for_the_model_and_kept_in_a_file() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut config = kestrel::config::HarnessConfig::default();
        config.mcp_servers.push(chatty(None));
        let model = server(|before, body, _| {
            if before > 0 {
                return answered("Done.");
            }
            let tools = body["tools"].to_string();
            assert!(tools.contains("chatty__long"), "{tools}");
            let call = json!({ "id": "c1", "type": "function",
                               "function": { "name": "chatty__long", "arguments": "{}" } });
            let message = json!({ "content": null, "tool_calls": [call] });
            let choice = json!({ "message": message, "finish_reason": "tool_calls" });
            Ok((200, Vec::new(), json!({ "choices": [choice] }).to_string()))
        });
        let policy =
            kestrel::policy::WorkspacePolicy::new(root.clone(), PermissionMode::WorkspaceWrite);
        let settings = kestrel::agent::AgentConfig {
            stream: false,
            ..Default::default()
        };
        let mut agent = kestrel::agent::AgentHarness::new(
            Arc::new(client("openai/gpt-6.2-sol", model)),
            policy.unwrap(),
            settings,
        );
        for tool in config.connect_mcp().tools {
            agent.tools.register(tool);
        }
        let sink = kestrel::agent::CollectingEventSink::default();
        agent.run_prompt("Go", Vec::new(), &sink).unwrap();
        let seen = serde_json::to_string(&agent.session.messages).unwrap();
        assert!(seen.len() < 60_000, "{}", seen.len());
        assert!(seen.contains(".kestrel/output/"), "{seen}");
        let kept = std::fs::read_dir(root.join(".kestrel/output")).unwrap();
        let sizes = kept.map(|f| f.unwrap().metadata().unwrap().len());
        assert!(sizes.max().unwrap() > 90_000);
    }

    #[test]
    fn a_server_can_be_added_and_removed_with_a_command() {
        let (home, ws) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let run = |args: &[&str]| {
            let out = kestrel(home.path(), ws.path(), args, "");
            (out.status.success(), text(&out))
        };
        std::fs::write(ws.path().join("kestrel.toml"), "# mine\nmax_steps = 9\n").unwrap();
        let (ok, said) = run(&["mcp", "add", "chatty", "--local", "--", "sh", "-c", CHATTY]);
        assert!(
            ok && said.contains("Added the MCP server `chatty`"),
            "{said}"
        );
        assert!(said.contains("1 tool"), "{said}");
        let file = std::fs::read_to_string(ws.path().join("kestrel.toml")).unwrap();
        assert!(
            file.contains("# mine") && file.contains("[[mcp_servers]]"),
            "{file}"
        );
        // The user has just typed it, so it needs no `kestrel trust`.
        let (_, listed) = run(&["mcp", "list"]);
        assert!(
            listed.contains("1 tool") && !listed.contains("off:"),
            "{listed}"
        );

        let (ok, said) = run(&["mcp", "remove", "chatty", "--local"]);
        assert!(ok, "{said}");
        let (ok, said) = run(&["mcp", "remove", "chatty", "--local"]);
        assert!(!ok && said.contains("no MCP server `chatty`"), "{said}");
        let (ok, _) = run(&["mcp", "add", "nothing"]);
        assert!(!ok);
    }
}
