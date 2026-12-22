use crate::llm::capabilities::ModelCapabilities;
use crate::llm::normalize::PreparedRequest;
use crate::llm::transport::LlmError;
use crate::llm::types::{
    CompletionResponse, ContentPart, Message, Role, StopReason, StreamEvent, TokenUsage, ToolCall,
};
use crate::llm::LlmProvider;
use serde_json::json;
use std::collections::VecDeque;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::Mutex;

/// Executes any local CLI binary or script (`cmd://<command>`) by piping the
/// normalized conversation prompt to stdin and reading the response from stdout.
pub struct CommandProvider {
    pub command: String,
}

impl CommandProvider {
    pub fn new(command: String) -> Self {
        Self { command }
    }

    fn format_prompt(prep: &PreparedRequest) -> String {
        let mut out = String::new();
        if let Some(sys) = &prep.system_prompt {
            out.push_str(&format!("[SYSTEM]\n{sys}\n\n"));
        }
        for msg in &prep.request.messages {
            let role_tag = match msg.role {
                Role::System => "SYSTEM",
                Role::User => "USER",
                Role::Assistant => "ASSISTANT",
                Role::Tool => "TOOL",
            };
            let txt = msg.text_content();
            if !txt.is_empty() {
                out.push_str(&format!("[{role_tag}]\n{txt}\n\n"));
            }
        }
        out.push_str("[ASSISTANT]\n");
        out
    }
}

impl LlmProvider for CommandProvider {
    fn complete(
        &self,
        prep: &PreparedRequest,
        _caps: &ModelCapabilities,
        mut on_event: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError> {
        let prompt = Self::format_prompt(prep);
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(&self.command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| LlmError::Transport(format!("failed spawning cmd provider: {e}")))?;

        if let Some(mut stdin) = child.stdin.take() {
            if let Err(e) = stdin.write_all(prompt.as_bytes()) {
                if e.kind() != std::io::ErrorKind::BrokenPipe {
                    return Err(LlmError::Transport(format!(
                        "failed writing stdin to cmd: {e}"
                    )));
                }
            }
        }

        let output = child
            .wait_with_output()
            .map_err(|e| LlmError::Transport(format!("cmd provider wait failed: {e}")))?;

        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            return Err(LlmError::Transport(format!(
                "cmd provider exited with {}: {}",
                output.status, err
            )));
        }

        let text = String::from_utf8_lossy(&output.stdout).to_string();
        if let Some(ref mut cb) = on_event {
            cb(StreamEvent::TextDelta(text.clone()));
        }

        Ok(CompletionResponse {
            message: Message::assistant_text(text),
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
            model: prep.request.model.clone(),
            raw_provider: "cmd".to_string(),
        })
    }
}

/// Built-in offline mock provider supporting `mock://demo` (deterministic coding
/// agent repair loop) and `mock://echo` for offline testing and demos.
pub struct MockProvider {
    pub mode: String,
    step: Mutex<usize>,
}

impl MockProvider {
    pub fn new(mode: String) -> Self {
        Self {
            mode,
            step: Mutex::new(0),
        }
    }
}

impl LlmProvider for MockProvider {
    fn complete(
        &self,
        prep: &PreparedRequest,
        _caps: &ModelCapabilities,
        mut on_event: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError> {
        let mut step_guard = self.step.lock().unwrap();
        let cur = *step_guard;
        *step_guard += 1;

        if self.mode == "eval-solver" {
            let prompt_txt = prep
                .request
                .messages
                .iter()
                .find(|m| m.role == Role::User)
                .map(|m| m.text_content())
                .unwrap_or_default();
            let has_codemode = prep.request.tools.iter().any(|t| t.name == "code_execute");
            let msg = solve_eval_step(&prompt_txt, cur, has_codemode);
            let stop_reason = if msg.has_tool_calls() {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            };
            return Ok(CompletionResponse {
                message: msg,
                stop_reason,
                usage: TokenUsage {
                    input_tokens: 0,
                    output_tokens: 45,
                    reasoning_tokens: 0,
                    cached_tokens: 0,
                },
                model: prep.request.model.clone(),
                raw_provider: "mock".to_string(),
            });
        }

        if self.mode == "demo" {
            let resp = match cur {
                0 => {
                    let msg = "Running in Code Mode: I'll inspect the workspace, fix the bug in `src/lib.rs`, and run `cargo test --offline` in a single atomic `code_execute` script.";
                    let script = r#"
let files = tools.glob_files({ pattern: "**/*.rs" }).lines();
let src = tools.read_file({ path: "src/lib.rs" });
assert(src.includes("a + b + 1"), "expected bug pattern");
tools.edit_file({ path: "src/lib.rs", old_string: "a + b + 1", new_string: "a + b" });
let test_res = tools.bash({ command: "cargo test --offline" });
assert(test_res.ok, "cargo test failed");
return { files_scanned: files.length, test_passed: test_res.ok };
"#;
                    if let Some(ref mut cb) = on_event {
                        cb(StreamEvent::ThinkingDelta("Batching scan, edit, and test into one atomic Code Mode script.".into()));
                        cb(StreamEvent::TextDelta(msg.into()));
                    }
                    Message {
                        role: Role::Assistant,
                        parts: vec![
                            ContentPart::Thinking {
                                text: "Batching scan, edit, and test into one atomic Code Mode script.".into(),
                                signature: None,
                            },
                            ContentPart::text(msg),
                            ContentPart::ToolCall(ToolCall {
                                id: "demo_codemode_1".into(),
                                name: "code_execute".into(),
                                arguments: json!({"code": script, "atomic": true}),
                                thought_signature: None,
                            }),
                        ],
                    }
                }
                _ => {
                    let msg = "Fixed the off-by-one bug in `src/lib.rs` (`a + b + 1` -> `a + b`) and verified `cargo test --offline` passed in a single Code Mode turn.";
                    if let Some(ref mut cb) = on_event {
                        cb(StreamEvent::TextDelta(msg.into()));
                    }
                    Message::assistant_text(msg)
                }
            };
            let stop_reason = if resp.has_tool_calls() {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            };
            return Ok(CompletionResponse {
                message: resp,
                stop_reason,
                usage: TokenUsage {
                    input_tokens: 120,
                    output_tokens: 45,
                    reasoning_tokens: 10,
                    cached_tokens: 0,
                },
                model: prep.request.model.clone(),
                raw_provider: "mock".to_string(),
            });
        }

        let last_user = prep
            .request
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .map(|m| m.text_content())
            .unwrap_or_else(|| "ok".into());
        let reply = format!("[mock://{}] Echo: {}", self.mode, last_user);
        if let Some(ref mut cb) = on_event {
            cb(StreamEvent::TextDelta(reply.clone()));
        }
        Ok(CompletionResponse {
            message: Message::assistant_text(reply),
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
            model: prep.request.model.clone(),
            raw_provider: "mock".to_string(),
        })
    }
}

/// Deterministic scripted provider for unit/integration tests.
pub struct ScriptedProvider {
    queue: Mutex<VecDeque<CompletionResponse>>,
}

impl ScriptedProvider {
    pub fn new(responses: Vec<CompletionResponse>) -> Self {
        Self {
            queue: Mutex::new(responses.into_iter().collect()),
        }
    }
}

impl LlmProvider for ScriptedProvider {
    fn complete(
        &self,
        _prep: &PreparedRequest,
        _caps: &ModelCapabilities,
        mut on_event: Option<&mut dyn FnMut(StreamEvent)>,
    ) -> Result<CompletionResponse, LlmError> {
        let resp = self
            .queue
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| LlmError::Transport("ScriptedProvider queue exhausted".into()))?;
        if let Some(ref mut cb) = on_event {
            let text = resp.message.text_content();
            if !text.is_empty() {
                cb(StreamEvent::TextDelta(text));
            }
        }
        Ok(resp)
    }
}

fn solve_eval_step(prompt: &str, cur: usize, has_codemode: bool) -> Message {
    let tc = |id: &str, name: &str, args: serde_json::Value| Message {
        role: Role::Assistant,
        parts: vec![ContentPart::ToolCall(ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: args,
            thought_signature: None,
        })],
    };

    if prompt.contains("[EVAL:rust_off_by_one]") {
        if has_codemode {
            return match cur {
                0 => tc(
                    "e1",
                    "code_execute",
                    json!({
                        "code": "tools.edit_file({ path: 'lib.rs', old_string: 'if v >= 100 { 99 }', new_string: 'if v >= 100 { 100 }' }); return 'fixed';"
                    }),
                ),
                _ => Message::assistant_text("Fixed clamp_score."),
            };
        }
        return match cur {
            0 => tc("c1", "read_file", json!({"path": "lib.rs"})),
            1 => tc(
                "c2",
                "edit_file",
                json!({"path": "lib.rs", "old_string": "if v >= 100 { 99 }", "new_string": "if v >= 100 { 100 }"}),
            ),
            _ => Message::assistant_text("Fixed clamp_score."),
        };
    }

    if prompt.contains("[EVAL:multi_module_api_v2]") {
        if has_codemode {
            return match cur {
                0 => tc(
                    "e2",
                    "code_execute",
                    json!({
                        "code": r#"
for (let f of ["client.rs", "main.rs"]) {
  let s = tools.read_file({ path: f }).content;
  let m = s.match(/Token::v1\("([^"]+)"\)/);
  if (m) {
    tools.edit_file({ path: f, old_string: m[0], new_string: `Token::v2("${m[1]}", 3600)` });
  }
}
return "migrated";
"#
                    }),
                ),
                _ => Message::assistant_text("Migrated Token::v1 to Token::v2."),
            };
        }
        return match cur {
            0 => tc("c1", "read_file", json!({"path": "client.rs"})),
            1 => tc(
                "c2",
                "edit_file",
                json!({"path": "client.rs", "old_string": "Token::v1(\"cli\")", "new_string": "Token::v2(\"cli\", 3600)"}),
            ),
            2 => tc("c3", "read_file", json!({"path": "main.rs"})),
            3 => tc(
                "c4",
                "edit_file",
                json!({"path": "main.rs", "old_string": "Token::v1(\"boot\")", "new_string": "Token::v2(\"boot\", 3600)"}),
            ),
            _ => Message::assistant_text("Migrated Token::v1 to Token::v2."),
        };
    }

    if prompt.contains("[EVAL:kv_parser_escape_bug]") {
        if has_codemode {
            return match cur {
                0 => tc(
                    "e3",
                    "code_execute",
                    json!({
                        "code": r#"tools.edit_file({ path: "parser.rs", old_string: "v.trim().to_string()", new_string: "v.trim().trim_matches('\"').to_string()" }); return "fixed";"#
                    }),
                ),
                _ => Message::assistant_text("Fixed parse_kv quote stripping."),
            };
        }
        return match cur {
            0 => tc("c1", "read_file", json!({"path": "parser.rs"})),
            1 => tc(
                "c2",
                "edit_file",
                json!({"path": "parser.rs", "old_string": "v.trim().to_string()", "new_string": "v.trim().trim_matches('\"').to_string()"}),
            ),
            _ => Message::assistant_text("Fixed parse_kv quote stripping."),
        };
    }

    if prompt.contains("[EVAL:incident_json_rollup]") {
        if has_codemode {
            return match cur {
                0 => tc(
                    "e4",
                    "code_execute",
                    json!({
                        "code": r#"
let files = tools.glob_files({ pattern: "logs/*.log" }).lines();
let counts = {};
for (let f of files) {
  for (let l of tools.read_file({ path: f }).lines()) {
    let m = l.match(/ERROR\s+(\w+)/);
    if (m) { counts[m[1]] = (counts[m[1]] ?? 0) + 1; }
  }
}
tools.write_file({ path: "rollup.json", content: JSON.stringify(counts, null, 2) });
return counts;
"#
                    }),
                ),
                _ => Message::assistant_text("Wrote rollup.json."),
            };
        }
        return match cur {
            0 => tc("c1", "read_file", json!({"path": "logs/a.log"})),
            1 => tc("c2", "read_file", json!({"path": "logs/b.log"})),
            2 => tc("c3", "read_file", json!({"path": "logs/c.log"})),
            3 => tc(
                "c4",
                "write_file",
                json!({"path": "rollup.json", "content": "{\n  \"auth\": 2,\n  \"cache\": 1,\n  \"db\": 2\n}"}),
            ),
            _ => Message::assistant_text("Wrote rollup.json."),
        };
    }

    if prompt.contains("[EVAL:dag_cycle_detector]") {
        let fixed_fn = "pub fn has_cycle(n: usize, edges: &[(usize, usize)]) -> bool {\n    let mut adj = vec![Vec::new(); n];\n    let mut indeg = vec![0usize; n];\n    for &(u, v) in edges {\n        if u < n && v < n {\n            adj[u].push(v);\n            indeg[v] += 1;\n        }\n    }\n    let mut q = std::collections::VecDeque::new();\n    for (i, &d) in indeg.iter().enumerate() {\n        if d == 0 { q.push_back(i); }\n    }\n    let mut seen = 0usize;\n    while let Some(u) = q.pop_front() {\n        seen += 1;\n        for &v in &adj[u] {\n            indeg[v] -= 1;\n            if indeg[v] == 0 { q.push_back(v); }\n        }\n    }\n    seen != n\n}";
        let old_fn = "pub fn has_cycle(n: usize, edges: &[(usize, usize)]) -> bool {\n    let _ = (n, edges);\n    false\n}";
        if has_codemode {
            return match cur {
                0 => tc(
                    "e5",
                    "code_execute",
                    json!({
                        "code": format!("tools.edit_file({{ path: \"graph.rs\", old_string: {}, new_string: {} }}); return \"fixed\";", serde_json::to_string(old_fn).unwrap(), serde_json::to_string(fixed_fn).unwrap())
                    }),
                ),
                _ => Message::assistant_text("Implemented has_cycle in graph.rs."),
            };
        }
        return match cur {
            0 => tc("c1", "read_file", json!({"path": "graph.rs"})),
            1 => tc(
                "c2",
                "edit_file",
                json!({"path": "graph.rs", "old_string": old_fn, "new_string": fixed_fn}),
            ),
            _ => Message::assistant_text("Implemented has_cycle in graph.rs."),
        };
    }

    if prompt.contains("[EVAL:env_template_expander]") {
        let fixed_fn = "pub fn expand_env(input: &str, vars: &BTreeMap<String, String>) -> String {\n    let mut out = String::with_capacity(input.len());\n    let mut rest = input;\n    while let Some(start) = rest.find(\"${\") {\n        out.push_str(&rest[..start]);\n        let after = &rest[start + 2..];\n        if let Some(end) = after.find('}') {\n            let key = &after[..end];\n            if let Some(val) = vars.get(key) {\n                out.push_str(val);\n            } else {\n                out.push_str(\"${\");\n                out.push_str(key);\n                out.push('}');\n            }\n            rest = &after[end + 1..];\n        } else {\n            out.push_str(\"${\");\n            rest = after;\n        }\n    }\n    out.push_str(rest);\n    out\n}";
        let old_fn = "pub fn expand_env(input: &str, vars: &BTreeMap<String, String>) -> String {\n    let _ = vars;\n    input.to_string()\n}";
        if has_codemode {
            return match cur {
                0 => tc(
                    "e6",
                    "code_execute",
                    json!({
                        "code": format!("tools.edit_file({{ path: \"tmpl.rs\", old_string: {}, new_string: {} }}); return \"fixed\";", serde_json::to_string(old_fn).unwrap(), serde_json::to_string(fixed_fn).unwrap())
                    }),
                ),
                _ => Message::assistant_text("Implemented expand_env in tmpl.rs."),
            };
        }
        return match cur {
            0 => tc("c1", "read_file", json!({"path": "tmpl.rs"})),
            1 => tc(
                "c2",
                "edit_file",
                json!({"path": "tmpl.rs", "old_string": old_fn, "new_string": fixed_fn}),
            ),
            _ => Message::assistant_text("Implemented expand_env in tmpl.rs."),
        };
    }

    Message::assistant_text("Done.")
}
