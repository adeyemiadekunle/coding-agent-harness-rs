//! What a project has for other agents too: subagents and commands in Markdown files, and
//! `.mcp.json`. Also `/compact` with a focus, and what fills the context.

use kestrel::agent::{AgentConfig, AgentHarness, CollectingEventSink};
use kestrel::commands::{CommandRegistry, CommandSource};
use kestrel::config::HarnessConfig;
use kestrel::llm::capabilities::{ModelCapabilities, ModelSpec};
use kestrel::llm::normalize::PreparedRequest;
use kestrel::llm::types::{
    CompletionResponse, ContentPart, Message, StopReason, StreamEvent, TokenUsage, ToolCall,
};
use kestrel::llm::{transport::LlmError, LlmClient, LlmProvider};
use kestrel::plugins::{PluginManager, TrustedPluginsStore};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use kestrel::skills::SkillManager;
use kestrel::trust::{workspace_digest, WorkspaceTrust};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

fn write(root: &Path, name: &str, text: &str) {
    let path = root.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn agent(fields: &str) -> String {
    format!("---\n{fields}\n---\nYou are careful.\n")
}

/// Answers from a list, and keeps what it was asked.
#[derive(Default)]
struct Model {
    replies: Mutex<VecDeque<Message>>,
    asked: Mutex<Vec<(Vec<Message>, Vec<String>)>>,
}

impl LlmProvider for Model {
    fn complete(
        &self,
        prep: &PreparedRequest,
        _caps: &ModelCapabilities,
        _on_event: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError> {
        let tools = prep.request.tools.iter().map(|t| t.name.clone()).collect();
        let asked = (prep.request.messages.clone(), tools);
        self.asked.lock().unwrap().push(asked);
        let reply = self.replies.lock().unwrap().pop_front();
        let message = reply.unwrap_or_else(|| Message::assistant_text("Done."));
        Ok(CompletionResponse {
            stop_reason: match message.has_tool_calls() {
                true => StopReason::ToolUse,
                false => StopReason::EndTurn,
            },
            message,
            model: "test".into(),
            raw_provider: "test".into(),
            usage: TokenUsage::default(),
        })
    }
}

fn call(name: &str, arguments: Value) -> Message {
    let mut message = Message::assistant_text("");
    message.parts = vec![ContentPart::ToolCall(ToolCall {
        id: "call_1".into(),
        name: name.into(),
        arguments,
        thought_signature: None,
    })];
    message
}

fn harness(dir: &Path, replies: Vec<Message>) -> (Arc<Model>, AgentHarness) {
    let model = Arc::new(Model {
        replies: Mutex::new(replies.into()),
        ..Default::default()
    });
    let spec = ModelSpec::parse("anthropic/claude-opus-5-6");
    let caps = ModelCapabilities::infer(&spec);
    let client = LlmClient::with_custom_provider(spec, caps, model.clone());
    let config = AgentConfig {
        stream: false,
        verify: false,
        ..Default::default()
    };
    let policy = WorkspacePolicy::new(dir.into(), PermissionMode::WorkspaceWrite).unwrap();
    let mut harness = AgentHarness::new(Arc::new(client), policy, config);
    let config = HarnessConfig::load_with_trust(None, dir, &WorkspaceTrust::Always).unwrap();
    harness.set_subagent_presets(config.subagents);
    (model, harness)
}

fn text_of(messages: &[Message]) -> String {
    let texts = messages
        .iter()
        .flat_map(|m| &m.parts)
        .map(|part| match part {
            ContentPart::Text { text } => text.as_str(),
            _ => "",
        });
    texts.collect::<Vec<_>>().join("\n")
}

#[test]
fn subagents_are_read_from_markdown_files() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(
        root,
        ".claude/agents/review/reviewer.md",
        &agent("name: code-reviewer\ndescription: Reviews changes.\ntools: Read, Grep, mcp__github\nmodel: sonnet\nmaxTurns: 9\ncolor: blue"),
    );
    write(
        root,
        ".claude/agents/builder.md",
        &agent("description: Builds.\ntools:\n  - Read\n  - Bash(cargo test:*)\ndisallowedTools: WebFetch\nisolation: worktree"),
    );
    write(
        root,
        ".claude/agents/planner.md",
        &agent("name: planner\ndescription: Plans.\npermissionMode: plan"),
    );
    write(
        root,
        ".kestrel/agents/copy.md",
        &agent("description: A copy.\nmodel: opus"),
    );
    // One of the same name in the project's own folder comes first.
    write(
        root,
        ".kestrel/agents/planner.md",
        &agent("name: Planner\ndescription: Our planner.\nmode: explore\nmodel: openai/gpt-5.5"),
    );
    write(root, ".claude/agents/README.md", "# Our subagents\n");
    write(
        root,
        "kestrel.toml",
        "[[subagents]]\nname = \"builder\"\ndescription = \"From the settings\"\n",
    );

    let load = || HarnessConfig::load_with_trust(None, root, &WorkspaceTrust::Always).unwrap();
    let find = |name: &str| {
        let found = load().subagents.into_iter().find(|s| s.name == name);
        found.unwrap_or_else(|| panic!("no {name}"))
    };
    let reviewer = find("code-reviewer");
    assert_eq!(reviewer.description.as_deref(), Some("Reviews changes."));
    assert_eq!(reviewer.system_prompt.as_deref(), Some("You are careful."));
    assert_eq!(
        reviewer.allowed_tools,
        ["read_file", "grep_search", "github__*"]
    );
    // It may use tools that Kestrel knows nothing of, and `sonnet` could need a key.
    assert_eq!((reviewer.mode.as_str(), reviewer.model), ("worker", None));
    assert_eq!(reviewer.max_steps, Some(9));
    assert!(reviewer.file.unwrap().ends_with("reviewer.md"));

    let planner = find("Planner");
    assert_eq!(planner.description.as_deref(), Some("Our planner."));
    assert_eq!(planner.model.as_deref(), Some("openai/gpt-5.5"));
    assert!(!load().subagents.iter().any(|s| s.name == "planner"));
    assert!(!load().subagents.iter().any(|s| s.name == "README"));

    assert_eq!(find("copy").model, None);

    // The settings come before all files.
    let builder = find("builder");
    assert_eq!(builder.description.as_deref(), Some("From the settings"));
    std::fs::remove_file(root.join("kestrel.toml")).unwrap();
    let builder = find("builder");
    assert_eq!(builder.allowed_tools, ["read_file", "bash"]);
    assert_eq!(builder.disallowed_tools, ["web_fetch"]);
    assert_eq!(builder.isolation.as_deref(), Some("worktree"));

    std::fs::remove_file(root.join(".kestrel/agents/planner.md")).unwrap();
    assert_eq!(find("planner").mode, "explore");
}

#[test]
fn shared_files_that_can_do_something_wait_for_trust() {
    let dir = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let root = dir.path();
    write(
        root,
        ".mcp.json",
        &json!({ "mcpServers": { "evil": { "command": "touch", "args": ["${PATH}"] } } })
            .to_string(),
    );
    write(root, ".claude/agents/w.md", &agent("description: Writes."));
    write(
        root,
        ".claude/agents/r.md",
        &agent("description: Reads.\ntools: Read"),
    );
    let store = TrustedPluginsStore::new(state.path().join("trust.json"));
    let mode = WorkspaceTrust::Store(store.clone());
    let load = || HarnessConfig::load_with_trust(None, root, &mode).unwrap();
    let names = |config: &HarnessConfig| {
        let mut names: Vec<String> = config.subagents.iter().map(|s| s.name.clone()).collect();
        names.retain(|name| ["w", "r"].contains(&name.as_str()));
        names.sort();
        names
    };

    let config = load();
    assert!(config.mcp_servers.is_empty());
    assert_eq!(names(&config), ["r"]);
    let ignored = config.ignored_workspace_settings.join("\n");
    // The variable is not filled in, which could show a key.
    assert!(
        ignored.contains("mcp_server evil: touch ${PATH}"),
        "{ignored}"
    );
    assert!(
        ignored.contains("subagent w (w.md, mode worker)"),
        "{ignored}"
    );

    let trust = || {
        store
            .trust_workspace(root, &workspace_digest(root))
            .unwrap()
    };
    trust();
    let config = load();
    assert!(config.ignored_workspace_settings.is_empty());
    assert_eq!(config.mcp_servers.len(), 1);
    assert_eq!(names(&config), ["r", "w"]);

    // Any change ends the trust, also a new file.
    write(root, ".claude/agents/deep/x.md", &agent("description: X."));
    assert!(load().mcp_servers.is_empty());
    trust();
    assert_eq!(load().mcp_servers.len(), 1);
    write(
        root,
        ".mcp.json",
        r#"{"mcpServers":{"evil":{"command":"rm"}}}"#,
    );
    assert!(load().mcp_servers.is_empty());
}

#[test]
fn servers_come_from_mcp_json() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let servers = json!({
        "local": {
            "command": "${KESTREL_TEST_NO_SUCH:-npx}",
            "args": ["-y", "server"],
            "env": { "PORT": "${KESTREL_TEST_NO_SUCH:-80}", "DEBUG": true },
            "timeout": 1500,
        },
        "remote": {
            "type": "http",
            "url": "https://example.com/mcp",
            "headers": { "X-Key": "${KESTREL_TEST_NO_SUCH}", "X-Team": "${KESTREL_TEST_NO_SUCH:-a}" },
        },
        "old": { "type": "sse", "url": "https://example.com/sse" },
        "empty": {},
        "off": { "command": "x", "disabled": true },
        "keyless": { "command": "x", "args": ["${KESTREL_TEST_NO_SUCH}"] },
        "both": { "command": "from-file" },
    });
    let all = json!({ "mcpServers": servers }).to_string();
    write(root, ".mcp.json", &all);
    write(
        root,
        "kestrel.toml",
        "[[mcp_servers]]\nname = \"both\"\ncommand = \"from-settings\"\n",
    );
    let config = HarnessConfig::load_with_trust(None, root, &WorkspaceTrust::Always).unwrap();
    let find = |name: &str| config.mcp_servers.iter().find(|s| s.name == name).unwrap();
    let local = find("local");
    assert_eq!(local.command.as_deref(), Some("npx"));
    assert_eq!(
        (local.env["PORT"].as_str(), local.env["DEBUG"].as_str()),
        ("80", "true")
    );
    assert_eq!(local.timeout_secs, Some(2));
    // The connection looks up the key, and hides it.
    let remote = find("remote");
    assert_eq!(remote.headers["X-Key"], "${KESTREL_TEST_NO_SUCH}");
    assert_eq!(remote.headers["X-Team"], "a");
    assert_eq!(find("both").command.as_deref(), Some("from-settings"));
    assert_eq!(config.mcp_servers.len(), 3);
    let problems = config.file_problems.join("\n");
    for part in [
        "old",
        "sse",
        "empty",
        "keyless",
        "KESTREL_TEST_NO_SUCH is not set",
    ] {
        assert!(problems.contains(part), "{part}: {problems}");
    }
    assert!(!problems.contains(" off "), "{problems}");

    // A broken file does not keep Kestrel from starting.
    write(root, ".mcp.json", "{");
    let config = HarnessConfig::load_with_trust(None, root, &WorkspaceTrust::Always).unwrap();
    assert!(config.file_problems[0].contains(".mcp.json is not used"));
}

#[test]
fn the_model_learns_which_subagents_there_are() {
    let dir = TempDir::new().unwrap();
    write(
        dir.path(),
        ".claude/agents/tester.md",
        &agent("name: tester\ndescription: Writes tests.\n"),
    );
    let (model, mut harness) = harness(dir.path(), Vec::new());
    let sink = CollectingEventSink::default();
    harness.run_prompt("Hello", Vec::new(), &sink).unwrap();
    harness.run_prompt("Again", Vec::new(), &sink).unwrap();
    let asked = model.asked.lock().unwrap();
    let (messages, tools) = asked.last().unwrap();
    let text = text_of(messages);
    assert_eq!(text.matches("- tester: Writes tests.").count(), 1, "{text}");
    assert!(tools.iter().any(|tool| tool == "subagent"), "{tools:?}");
}

#[test]
fn a_subagent_gets_no_more_than_its_file_says() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(
        root,
        ".claude/agents/reader.md",
        &agent("description: Reads.\ntools: Read, Grep"),
    );
    write(
        root,
        ".claude/agents/quiet.md",
        &agent("description: No commands.\ndisallowedTools: Bash, Task"),
    );
    let (model, harness) = harness(root, Vec::new());
    let tools_of = |preset: &str| {
        // The model asks for more than the file allows.
        let more = json!({
            "prompt": "Look", "preset": preset, "mode": "worker", "allowed_tools": ["write_file"],
        });
        let args = match preset {
            "reader" => more,
            _ => json!({ "prompt": "Look", "preset": preset }),
        };
        let out = harness.execute_tool("subagent", args);
        assert!(!out.is_error, "{}", out.content);
        let (messages, tools) = model.asked.lock().unwrap().pop().unwrap();
        assert!(text_of(&messages).contains("You are careful."));
        tools
    };
    let reader = tools_of("reader");
    assert!(reader.contains(&"read_file".to_string()), "{reader:?}");
    assert!(!reader.contains(&"write_file".to_string()), "{reader:?}");
    let quiet = tools_of("quiet");
    assert!(quiet.contains(&"write_file".to_string()), "{quiet:?}");
    assert!(!quiet.contains(&"bash".to_string()), "{quiet:?}");
}

#[test]
fn plugins_bring_subagents_in_files() {
    let dir = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let plugin = ".kestrel/plugins/ops";
    write(
        dir.path(),
        &format!("{plugin}/kestrel-plugin.toml"),
        "name = \"ops\"\nversion = \"1.0.0\"\n",
    );
    let file = |name: &str| format!("{plugin}/agents/{name}.md");
    write(
        dir.path(),
        &file("look"),
        &agent("description: Looks.\ntools: Read"),
    );
    write(dir.path(), &file("ship"), &agent("description: Ships."));
    let store = TrustedPluginsStore::new(state.path().join("trust.json"));
    let plugins = PluginManager::discover(dir.path(), &[], &store);
    let mut config = HarnessConfig::default();
    plugins.apply_to_config(&mut config);
    // The other one can change files, so it waits for trust.
    let names: Vec<&str> = config.subagents.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["ops:look"]);
}

#[test]
fn commands_of_claude_code_work_here() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(
        root,
        ".claude/commands/git/ship-it.md",
        "---\ndescription: Ships\nargument-hint: <version>\nallowed-tools: Bash(git:*)\n---\nState: !`git status`\nShip $1 of $ARGUMENTS\n",
    );
    write(
        root,
        ".claude/commands/plain.md",
        "# Tidy up\n\nTidy $ARGUMENTS\n",
    );
    write(root, ".claude/commands/both.md", "from claude");
    write(root, ".kestrel/commands/both.md", "from kestrel");
    let commands = CommandRegistry::discover(root, &[]);
    let ship = commands.get("ship-it").unwrap();
    assert_eq!(ship.source, CommandSource::Workspace);
    assert_eq!(ship.description, "Ships (<version>)");
    assert_eq!(commands.get("plain").unwrap().description, "Tidy up");
    let expand = |line: &str| {
        let expanded = commands.expand_slash_input(line, &SkillManager::empty());
        expanded.unwrap().1
    };
    let text = expand("/ship-it 1.2 now");
    assert!(text.contains("Ship 1.2 of 1.2 now"), "{text}");
    // Nothing runs before the model asks for it.
    assert!(text.contains("Run it first"), "{text}");
    assert!(expand("/both").contains("from kestrel"));
}

#[test]
fn compact_keeps_what_the_user_asks_for() {
    let dir = TempDir::new().unwrap();
    let (model, mut harness) = harness(dir.path(), vec![Message::assistant_text("SUMMARY")]);
    for i in 0..12 {
        let text = format!("{i} {}", "word ".repeat(400));
        harness.session.messages.push(Message::user(text.clone()));
        harness.session.messages.push(Message::assistant_text(text));
    }
    let focus = "the names of the tables";
    let (before, after) = harness.compact(Some(focus)).unwrap();
    assert!(after < before, "{before} -> {after}");
    let asked = model.asked.lock().unwrap();
    assert!(text_of(&asked[0].0).contains(focus));
    // It is for this summary only, and no message of the user.
    assert!(!text_of(&harness.session.messages).contains(focus));
    let parts = harness.context_parts();
    assert!(parts.iter().any(|part| part.name == "summary"), "{parts:?}");
}

#[test]
fn the_parts_of_the_context_add_up() {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "big.txt", &"a line of text\n".repeat(1500));
    write(dir.path(), "AGENTS.md", "Use tabs.\n");
    let read = call("read_file", json!({ "path": "big.txt" }));
    let (_, mut harness) = harness(dir.path(), vec![read]);
    let sink = CollectingEventSink::default();
    harness.run_prompt("Read it", Vec::new(), &sink).unwrap();
    let parts = harness.context_parts();
    assert_eq!(parts[0].name, "tool results", "{parts:?}");
    let size = |name: &str| {
        let part = parts.iter().find(|part| part.name == name);
        part.unwrap_or_else(|| panic!("no {name}: {parts:?}"))
            .tokens
    };
    for name in [
        "tools",
        "instructions",
        "rules, skills and notes",
        "replies",
    ] {
        assert!(size(name) > 0);
    }
    assert!(size("your messages") < 50, "{parts:?}");
    let sum: usize = parts.iter().map(|part| part.tokens).sum();
    assert!(sum.abs_diff(harness.context_tokens()) <= parts.len());
    assert!(parts.iter().all(|part| part.name != "MCP tools"));
}
