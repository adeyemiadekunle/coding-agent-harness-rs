use crate::llm::capabilities::ModelCapabilities;
use crate::llm::normalize::PreparedRequest;
use crate::llm::transport::LlmError;
use crate::llm::types::{
    CompletionResponse, ContentPart, Message, Role, StopReason, StreamEvent, TokenUsage, ToolCall,
};
use crate::llm::LlmProvider;
use crate::process::run_captured;
use serde_json::json;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Executes any local CLI binary or script (`cmd://<command>`) by piping the
/// normalized conversation prompt to stdin and reading the response from stdout.
#[non_exhaustive]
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
        let mut cmd = crate::process::shell().map_err(|e| LlmError::Transport(e.to_string()))?;
        cmd.arg("-c").arg(&self.command);
        let output = run_captured(cmd, Some(prompt.into_bytes()), COMMAND_TIMEOUT)
            .map_err(|e| LlmError::Transport(format!("cmd provider failed: {e}")))?;
        if output.timed_out {
            return Err(LlmError::Transport(format!(
                "cmd provider did not finish within {}s",
                COMMAND_TIMEOUT.as_secs()
            )));
        }
        if !output.success() {
            return Err(LlmError::Transport(format!(
                "cmd provider failed ({:?}): {}",
                output.status,
                output.stderr.trim()
            )));
        }

        let text = output.stdout;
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

        if self.mode == "unset" {
            return Err(LlmError::NoModel(crate::auth::no_model_message()));
        }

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
                    cache_write_tokens: 0,
                    cost_usd: None,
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
                        cb(StreamEvent::ThinkingDelta(
                            "Batching scan, edit, and test into one atomic Code Mode script."
                                .into(),
                        ));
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
                    let worked = prep.request.messages.iter().rev().find_map(|m| {
                        m.parts.iter().find_map(|part| match part {
                            ContentPart::ToolResult(result) => Some(!result.is_error),
                            _ => None,
                        })
                    });
                    let msg = if cur == 1 && worked == Some(true) {
                        "Fixed the off-by-one bug in `src/lib.rs` (`a + b + 1` -> `a + b`) and verified `cargo test --offline` passed in a single Code Mode turn. (This is the offline demo: a fixed script, not a model.)"
                    } else {
                        "This is the offline demo: a fixed script, not a model, so it cannot do what you ask, and nothing was changed. Choose a real model with `--model`, or press F2 in the terminal app."
                    };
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
                    cache_write_tokens: 0,
                    cost_usd: None,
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

    if prompt.contains("[EVAL:repo_rate_limiter_token_bucket]") {
        let old_s = "        let dt = elapsed_secs(self.last_ms, now_ms);\n        self.tokens += dt * self.refill_per_sec;\n        self.last_ms = now_ms;";
        let new_s = "        if now_ms > self.last_ms {\n            let dt = elapsed_secs(self.last_ms, now_ms);\n            self.tokens = (self.tokens + dt * self.refill_per_sec).min(self.capacity);\n            self.last_ms = now_ms;\n        }";
        if has_codemode {
            return match cur {
                0 => tc(
                    "r1",
                    "code_execute",
                    json!({"code": format!("tools.edit_file({{ path: \"src/bucket.rs\", old_string: {}, new_string: {} }}); return \"fixed\";", serde_json::to_string(old_s).unwrap(), serde_json::to_string(new_s).unwrap())}),
                ),
                _ => Message::assistant_text("Fixed TokenBucket clamping and clock rewind safety."),
            };
        }
        return match cur {
            0 => tc("c1", "read_file", json!({"path": "src/bucket.rs"})),
            1 => tc(
                "c2",
                "edit_file",
                json!({"path": "src/bucket.rs", "old_string": old_s, "new_string": new_s}),
            ),
            _ => Message::assistant_text("Fixed TokenBucket clamping and clock rewind safety."),
        };
    }

    if prompt.contains("[EVAL:repo_http_router_params]") {
        let old_s = "    pub fn match_path(&self, path: &str) -> Option<RouteMatch> {\n        for (pat, handler) in &self.routes {\n            if pat == path {\n                return Some(RouteMatch { handler: handler.clone(), params: BTreeMap::new() });\n            }\n        }\n        None\n    }";
        let new_s = "    pub fn match_path(&self, path: &str) -> Option<RouteMatch> {\n        fn norm(s: &str) -> Vec<&str> { s.trim_matches('/').split('/').filter(|x| !x.is_empty()).collect() }\n        let p_segs = norm(path);\n        for (pat, handler) in &self.routes {\n            let r_segs = norm(pat);\n            if r_segs.len() != p_segs.len() { continue; }\n            let mut params = BTreeMap::new();\n            let mut matched = true;\n            for (rs, ps) in r_segs.iter().zip(p_segs.iter()) {\n                if let Some(key) = rs.strip_prefix(':') {\n                    params.insert(key.to_string(), (*ps).to_string());\n                } else if rs != ps {\n                    matched = false;\n                    break;\n                }\n            }\n            if matched {\n                return Some(RouteMatch { handler: handler.clone(), params });\n            }\n        }\n        None\n    }";
        if has_codemode {
            return match cur {
                0 => tc(
                    "r2",
                    "code_execute",
                    json!({"code": format!("tools.edit_file({{ path: \"src/router.rs\", old_string: {}, new_string: {} }}); return \"fixed\";", serde_json::to_string(old_s).unwrap(), serde_json::to_string(new_s).unwrap())}),
                ),
                _ => Message::assistant_text(
                    "Implemented parameterized route matching with trailing slash normalization.",
                ),
            };
        }
        return match cur {
            0 => tc("c1", "read_file", json!({"path": "src/router.rs"})),
            1 => tc(
                "c2",
                "edit_file",
                json!({"path": "src/router.rs", "old_string": old_s, "new_string": new_s}),
            ),
            _ => Message::assistant_text(
                "Implemented parameterized route matching with trailing slash normalization.",
            ),
        };
    }

    if prompt.contains("[EVAL:repo_config_overlay_merge]") {
        let old_s = "pub fn merge_layers(base: &ConfigLayer, overlay: &ConfigLayer) -> ConfigLayer {\n    ConfigLayer {\n        model: overlay.model.clone(),\n        max_steps: overlay.max_steps,\n        env: overlay.env.clone(),\n    }\n}";
        let new_s = "pub fn merge_layers(base: &ConfigLayer, overlay: &ConfigLayer) -> ConfigLayer {\n    let mut env = base.env.clone();\n    for (k, v) in &overlay.env {\n        env.insert(k.clone(), v.clone());\n    }\n    ConfigLayer {\n        model: overlay.model.clone().or_else(|| base.model.clone()),\n        max_steps: overlay.max_steps.or(base.max_steps),\n        env,\n    }\n}";
        if has_codemode {
            return match cur {
                0 => tc(
                    "r3",
                    "code_execute",
                    json!({"code": format!("tools.edit_file({{ path: \"src/merge.rs\", old_string: {}, new_string: {} }}); return \"fixed\";", serde_json::to_string(old_s).unwrap(), serde_json::to_string(new_s).unwrap())}),
                ),
                _ => Message::assistant_text("Fixed layered config merge precedence."),
            };
        }
        return match cur {
            0 => tc("c1", "read_file", json!({"path": "src/merge.rs"})),
            1 => tc(
                "c2",
                "edit_file",
                json!({"path": "src/merge.rs", "old_string": old_s, "new_string": new_s}),
            ),
            _ => Message::assistant_text("Fixed layered config merge precedence."),
        };
    }

    if prompt.contains("[EVAL:repo_semver_range_matcher]") {
        let old_s = "pub fn matches_req(req: &str, v: Version) -> bool {\n    let trimmed = req.trim();\n    if let Some(rest) = trimmed.strip_prefix('^') {\n        return Version::parse(rest).is_some_and(|base| v >= base);\n    }\n    Version::parse(trimmed).is_some_and(|exact| v == exact)\n}";
        let new_s = "pub fn matches_req(req: &str, v: Version) -> bool {\n    let trimmed = req.trim();\n    if let Some(rest) = trimmed.strip_prefix('^') {\n        return Version::parse(rest).is_some_and(|b| {\n            let upper = if b.major > 0 {\n                Version { major: b.major + 1, minor: 0, patch: 0 }\n            } else if b.minor > 0 {\n                Version { major: 0, minor: b.minor + 1, patch: 0 }\n            } else {\n                Version { major: 0, minor: 0, patch: b.patch + 1 }\n            };\n            v >= b && v < upper\n        });\n    }\n    if let Some(rest) = trimmed.strip_prefix('~') {\n        return Version::parse(rest).is_some_and(|b| {\n            let upper = Version { major: b.major, minor: b.minor + 1, patch: 0 };\n            v >= b && v < upper\n        });\n    }\n    Version::parse(trimmed).is_some_and(|exact| v == exact)\n}";
        if has_codemode {
            return match cur {
                0 => tc(
                    "r4",
                    "code_execute",
                    json!({"code": format!("tools.edit_file({{ path: \"src/range.rs\", old_string: {}, new_string: {} }}); return \"fixed\";", serde_json::to_string(old_s).unwrap(), serde_json::to_string(new_s).unwrap())}),
                ),
                _ => Message::assistant_text("Implemented SemVer caret and tilde range bounds."),
            };
        }
        return match cur {
            0 => tc("c1", "read_file", json!({"path": "src/range.rs"})),
            1 => tc(
                "c2",
                "edit_file",
                json!({"path": "src/range.rs", "old_string": old_s, "new_string": new_s}),
            ),
            _ => Message::assistant_text("Implemented SemVer caret and tilde range bounds."),
        };
    }

    Message::assistant_text("Done.")
}
