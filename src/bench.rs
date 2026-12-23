use crate::agent::{AgentConfig, AgentHarness, CollectingEventSink};
use crate::checkpoint::CheckpointManager;
use crate::codemode::tool_search::ToolCatalog;
use crate::codemode::vm::{CodeModeVm, VmLimits};
use crate::codemode::ExecutionMode;
use crate::context::estimate_messages_tokens;
use crate::intel::repo_map::build_repo_map;
use crate::llm::capabilities::{ModelCapabilities, ModelSpec};
use crate::llm::providers::subproc::ScriptedProvider;
use crate::llm::react_xml::extract_thinking_and_tool_calls;
use crate::llm::transport::SseReader;
use crate::llm::types::{
    CompletionResponse, ContentPart, Message, Role, StopReason, TokenUsage, ToolCall,
    ToolDefinition,
};
use crate::llm::LlmClient;
use crate::policy::{PermissionMode, WorkspacePolicy};
use crate::tools::{Tool, ToolContext, ToolOutput, ToolRegistry};
use anyhow::{bail, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

struct BenchTempDir {
    path: PathBuf,
}

impl BenchTempDir {
    fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("harness-bench-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create bench temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for BenchTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LatencyStats {
    pub name: String,
    pub iterations: usize,
    pub min_us: u128,
    pub p50_us: u128,
    pub p95_us: u128,
    pub p99_us: u128,
    pub mean_us: f64,
    pub ops_per_sec: f64,
    pub notes: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ParadigmMetrics {
    pub workload: String,
    pub mode: String,
    pub schema_tokens_per_turn: usize,
    pub total_input_tokens: usize,
    pub total_output_tokens: usize,
    pub llm_round_trips: usize,
    pub tool_calls_executed: usize,
    pub harness_cpu_us: u128,
    pub projected_e2e_ms: f64,
    pub passed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct BenchmarkSuiteReport {
    pub sim_ttft_ms: u64,
    pub sim_tps: u64,
    pub peak_rss_mb: f64,
    pub cold_harness_init_us: u128,
    pub paradigm_results: Vec<ParadigmMetrics>,
    pub micro_benchmarks: Vec<LatencyStats>,
    pub aggregate_input_token_reduction_pct: f64,
    pub aggregate_speedup_factor: f64,
}

/// Returns process peak resident set size (RSS) in MiB via `libc::getrusage`.
pub fn current_peak_rss_mb() -> f64 {
    #[cfg(unix)]
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &mut usage) == 0 {
            #[cfg(target_os = "macos")]
            {
                return usage.ru_maxrss as f64 / (1024.0 * 1024.0);
            }
            #[cfg(not(target_os = "macos"))]
            {
                return usage.ru_maxrss as f64 / 1024.0;
            }
        }
        0.0
    }
    #[cfg(not(unix))]
    {
        0.0
    }
}

struct SyntheticMcpTool {
    name: String,
    description: String,
}

impl Tool for SyntheticMcpTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Resource identifier" },
                    "query": { "type": "string", "description": "Filter or SQL query" },
                    "limit": { "type": "integer", "description": "Max rows" }
                },
                "required": ["target"]
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, _ctx: &ToolContext) -> ToolOutput {
        ToolOutput::ok(format!("mcp_ok:{}:{}", self.name, args))
    }
}

fn synthetic_mcp_tools(count: usize) -> Vec<Arc<dyn Tool>> {
    let domains = [
        ("github", "issues, pull requests, repositories, workflows"),
        ("jira", "tickets, sprints, backlogs, transitions"),
        ("postgres", "SQL database tables, queries, explain plans"),
        ("k8s", "pods, deployments, logs, namespaces"),
        ("aws", "s3 buckets, lambda functions, cloudwatch metrics"),
        ("stripe", "customers, invoices, subscriptions, charges"),
        ("slack", "channels, messages, threads, reactions"),
        (
            "cloudflare",
            "workers, dns records, kv namespaces, firewall rules",
        ),
    ];
    (0..count)
        .map(|i| {
            let (dom, desc) = domains[i % domains.len()];
            Arc::new(SyntheticMcpTool {
                name: format!("{dom}_op_{i}"),
                description: format!("Execute {dom} operation #{i} for {desc}"),
            }) as Arc<dyn Tool>
        })
        .collect()
}

pub fn estimate_tools_schema_tokens(defs: &[ToolDefinition]) -> usize {
    if defs.is_empty() {
        return 0;
    }
    let s = serde_json::to_string(defs).unwrap_or_default();
    (s.len() / 4).max(1)
}

fn mk_resp(parts: Vec<ContentPart>, out_tokens: u64) -> CompletionResponse {
    let has_tc = parts.iter().any(|p| matches!(p, ContentPart::ToolCall(_)));
    CompletionResponse {
        message: Message {
            role: Role::Assistant,
            parts,
        },
        stop_reason: if has_tc {
            StopReason::ToolUse
        } else {
            StopReason::EndTurn
        },
        usage: TokenUsage {
            input_tokens: 0,
            output_tokens: out_tokens,
            reasoning_tokens: 0,
            cached_tokens: 0,
        },
        model: "bench-sim".into(),
        raw_provider: "mock".into(),
    }
}

fn compute_stats(name: &str, mut samples_us: Vec<u128>, notes: String) -> LatencyStats {
    samples_us.sort_unstable();
    let n = samples_us.len().max(1);
    let min_us = samples_us[0];
    let p50_us = samples_us[n / 2];
    let p95_us = samples_us[((n as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(n - 1)];
    let p99_us = samples_us[((n as f64 * 0.99).ceil() as usize)
        .saturating_sub(1)
        .min(n - 1)];
    let sum_us: u128 = samples_us.iter().sum();
    let mean_us = sum_us as f64 / n as f64;
    let ops_per_sec = if mean_us > 0.0 {
        1_000_000.0 / mean_us
    } else {
        0.0
    };
    LatencyStats {
        name: name.to_string(),
        iterations: n,
        min_us,
        p50_us,
        p95_us,
        p99_us,
        mean_us,
        ops_per_sec,
        notes,
    }
}

struct HarnessBenchSpec<'a> {
    workload: &'a str,
    mode_label: &'a str,
    exec_mode: ExecutionMode,
    workspace: &'a Path,
    responses: Vec<CompletionResponse>,
    prompt: &'a str,
    extra_tools: Vec<Arc<dyn Tool>>,
    expose_extra_in_classic: bool,
    sim_ttft_ms: u64,
    sim_tps: u64,
}

fn run_harness_bench(spec: HarnessBenchSpec<'_>) -> ParadigmMetrics {
    let model_spec = ModelSpec::parse("mock://bench");
    let caps = ModelCapabilities::infer(&model_spec);
    let provider = Arc::new(ScriptedProvider::new(spec.responses));
    let client = Arc::new(LlmClient::with_custom_provider(model_spec, caps, provider));
    let policy =
        WorkspacePolicy::new(spec.workspace.to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    let cfg = AgentConfig {
        stream: false,
        execution_mode: spec.exec_mode,
        ..Default::default()
    };

    let mut harness = AgentHarness::new(client, policy, cfg);
    if !spec.extra_tools.is_empty() {
        let (mut reg, cat) =
            ToolRegistry::for_mode(spec.exec_mode, false, true, spec.extra_tools.clone());
        if spec.expose_extra_in_classic && spec.exec_mode == ExecutionMode::Classic {
            for t in spec.extra_tools {
                reg.register(t);
            }
        }
        harness.tools = reg;
        harness.catalog = cat;
    }

    let schema_tokens = estimate_tools_schema_tokens(&harness.tools.definitions());
    let sink = CollectingEventSink::default();
    let t0 = Instant::now();
    let res = harness.run_prompt(spec.prompt, Vec::new(), &sink);
    let cpu_us = t0.elapsed().as_micros();

    let events = sink.events.lock().unwrap();
    let mut llm_round_trips = 0usize;
    let mut tool_calls_executed = 0usize;
    for ev in events.iter() {
        match ev {
            crate::agent::HarnessEvent::StepStarted { .. } => llm_round_trips += 1,
            crate::agent::HarnessEvent::ToolCallCompleted { .. } => tool_calls_executed += 1,
            _ => {}
        }
    }

    // Sum input tokens across every LLM round-trip (system + messages + tool schemas).
    let mut total_input_tokens = 0usize;
    for idx in 0..harness.session.messages.len() {
        if harness.session.messages[idx].role == Role::Assistant {
            total_input_tokens +=
                estimate_messages_tokens(&harness.session.messages[..idx]) + schema_tokens;
        }
    }
    let total_output_tokens = harness.session.total_usage.output_tokens as usize;
    // Projected E2E latency = round_trips * TTFT + input_prefill (5,000 tok/s) + output_gen + Rust CPU
    let projected_e2e_ms = (llm_round_trips as f64) * (spec.sim_ttft_ms as f64)
        + (total_input_tokens as f64 * 0.2)
        + (total_output_tokens as f64 / (spec.sim_tps as f64 / 1000.0))
        + (cpu_us as f64 / 1000.0);

    ParadigmMetrics {
        workload: spec.workload.to_string(),
        mode: spec.mode_label.to_string(),
        schema_tokens_per_turn: schema_tokens,
        total_input_tokens,
        total_output_tokens,
        llm_round_trips,
        tool_calls_executed,
        harness_cpu_us: cpu_us,
        projected_e2e_ms,
        passed: res.is_ok(),
    }
}

fn bench_multi_file_audit(sim_ttft_ms: u64, sim_tps: u64) -> Vec<ParadigmMetrics> {
    let make_ws = || {
        let dir = BenchTempDir::new();
        std::fs::create_dir_all(dir.path().join("src/mod_a")).unwrap();
        std::fs::create_dir_all(dir.path().join("src/mod_b")).unwrap();
        for i in 0..20 {
            let sub = if i % 2 == 0 { "src/mod_a" } else { "src/mod_b" };
            let body = if i < 5 {
                format!("pub fn svc_{i}() {{ let _ = legacy_connect(\"db_{i}\"); }}\n")
            } else {
                format!("pub fn svc_{i}() {{ let _ = connect_v2(\"db_{i}\"); }}\n")
            };
            std::fs::write(dir.path().join(format!("{sub}/f_{i}.rs")), body).unwrap();
        }
        dir
    };

    // Classic: glob -> grep -> 5x edit -> grep verify -> final (8 round-trips)
    let ws_classic = make_ws();
    let mut classic_resps = vec![
        mk_resp(
            vec![ContentPart::ToolCall(ToolCall {
                id: "1".into(),
                name: "glob_files".into(),
                arguments: json!({"pattern": "**/*.rs"}),
                thought_signature: None,
            })],
            18,
        ),
        mk_resp(
            vec![ContentPart::ToolCall(ToolCall {
                id: "2".into(),
                name: "grep_search".into(),
                arguments: json!({"pattern": "legacy_connect\\("}),
                thought_signature: None,
            })],
            20,
        ),
    ];
    for i in 0..5 {
        let sub = if i % 2 == 0 { "src/mod_a" } else { "src/mod_b" };
        classic_resps.push(mk_resp(
            vec![ContentPart::ToolCall(ToolCall {
                id: format!("e{i}"),
                name: "edit_file".into(),
                arguments: json!({
                    "path": format!("{sub}/f_{i}.rs"),
                    "old_string": "legacy_connect(",
                    "new_string": "connect_v2("
                }),
                thought_signature: None,
            })],
            28,
        ));
    }
    classic_resps.push(mk_resp(
        vec![ContentPart::ToolCall(ToolCall {
            id: "v".into(),
            name: "grep_search".into(),
            arguments: json!({"pattern": "legacy_connect\\("}),
            thought_signature: None,
        })],
        18,
    ));
    classic_resps.push(mk_resp(vec![ContentPart::text("Migrated 5 files.")], 14));
    let m_classic = run_harness_bench(HarnessBenchSpec {
        workload: "multi_file_audit_20",
        mode_label: "classic",
        exec_mode: ExecutionMode::Classic,
        workspace: ws_classic.path(),
        responses: classic_resps,
        prompt: "Migrate legacy_connect( to connect_v2(",
        extra_tools: Vec::new(),
        expose_extra_in_classic: false,
        sim_ttft_ms,
        sim_tps,
    });

    // Code Mode: 1 script + final confirmation (2 round-trips)
    let ws_code = make_ws();
    let code_script = r#"
let files = tools.glob_files({ pattern: "**/*.rs" }).lines();
let updated = 0;
for (let f of files) {
  let content = tools.read_file({ path: f });
  if (content.includes("legacy_connect(")) {
    let r = tools.edit_file({ path: f, old_string: "legacy_connect(", new_string: "connect_v2(" });
    assert(r.ok, "edit failed");
    updated += 1;
  }
}
let verify = tools.grep_search({ pattern: "legacy_connect\\(" });
assert(verify.includes("No matches"), "remaining matches");
return { scanned: files.length, updated: updated };
"#;
    let m_code = run_harness_bench(HarnessBenchSpec {
        workload: "multi_file_audit_20",
        mode_label: "code",
        exec_mode: ExecutionMode::Code,
        workspace: ws_code.path(),
        responses: vec![
            mk_resp(
                vec![ContentPart::ToolCall(ToolCall {
                    id: "cm1".into(),
                    name: "code_execute".into(),
                    arguments: json!({"code": code_script}),
                    thought_signature: None,
                })],
                85,
            ),
            mk_resp(
                vec![ContentPart::text("Migrated 5 files in 1 Code Mode script.")],
                16,
            ),
        ],
        prompt: "Migrate legacy_connect( to connect_v2(",
        extra_tools: Vec::new(),
        expose_extra_in_classic: false,
        sim_ttft_ms,
        sim_tps,
    });

    // Hybrid Mode: 1 code_execute + 1 read_file verify + final (3 round-trips)
    let ws_hybrid = make_ws();
    let hybrid_script = r#"
let files = tools.glob_files({ pattern: "**/*.rs" }).lines();
for (let f of files) {
  let content = tools.read_file({ path: f });
  if (content.includes("legacy_connect(")) {
    tools.edit_file({ path: f, old_string: "legacy_connect(", new_string: "connect_v2(" });
  }
}
return { updated: 5 };
"#;
    let m_hybrid = run_harness_bench(HarnessBenchSpec {
        workload: "multi_file_audit_20",
        mode_label: "hybrid",
        exec_mode: ExecutionMode::Hybrid,
        workspace: ws_hybrid.path(),
        responses: vec![
            mk_resp(
                vec![ContentPart::ToolCall(ToolCall {
                    id: "hy1".into(),
                    name: "code_execute".into(),
                    arguments: json!({"code": hybrid_script}),
                    thought_signature: None,
                })],
                65,
            ),
            mk_resp(
                vec![ContentPart::ToolCall(ToolCall {
                    id: "hy2".into(),
                    name: "read_file".into(),
                    arguments: json!({"path": "src/mod_a/f_0.rs"}),
                    thought_signature: None,
                })],
                18,
            ),
            mk_resp(
                vec![ContentPart::text("Migrated 5 files in Hybrid mode.")],
                14,
            ),
        ],
        prompt: "Migrate legacy_connect( to connect_v2(",
        extra_tools: Vec::new(),
        expose_extra_in_classic: false,
        sim_ttft_ms,
        sim_tps,
    });

    let hy_sample = std::fs::read_to_string(ws_hybrid.path().join("src/mod_a/f_0.rs"))
        .expect("hybrid migrated file missing");
    assert!(
        hy_sample.contains("connect_v2(") && !hy_sample.contains("legacy_connect("),
        "hybrid multi_file_audit_20 did not migrate src/mod_a/f_0.rs"
    );

    vec![m_classic, m_hybrid, m_code]
}

fn bench_large_log_triage(sim_ttft_ms: u64, sim_tps: u64) -> Vec<ParadigmMetrics> {
    let make_ws = || {
        let dir = BenchTempDir::new();
        std::fs::create_dir_all(dir.path().join("logs")).unwrap();
        for i in 0..15 {
            let mut log = String::new();
            for line_no in 0..120 {
                if line_no % 17 == 0 {
                    let code = (line_no % 3) + 1;
                    log.push_str(&format!("2026-12-21T18:00:{line_no:02}Z ERROR [E-10{code}] service_{i} connection timeout\n"));
                } else {
                    log.push_str(&format!("2026-12-21T18:00:{line_no:02}Z INFO service_{i} heartbeat ok payload=00000000000000000000\n"));
                }
            }
            std::fs::write(dir.path().join(format!("logs/svc_{i}.log")), log).unwrap();
        }
        dir
    };

    // Classic: reads 15 files sequentially into LLM context, then writes triage.json
    let ws_classic = make_ws();
    let mut classic_resps = Vec::new();
    for i in 0..15 {
        classic_resps.push(mk_resp(
            vec![ContentPart::ToolCall(ToolCall {
                id: format!("r{i}"),
                name: "read_file".into(),
                arguments: json!({"path": format!("logs/svc_{i}.log")}),
                thought_signature: None,
            })],
            16,
        ));
    }
    classic_resps.push(mk_resp(
        vec![ContentPart::ToolCall(ToolCall {
            id: "w".into(),
            name: "write_file".into(),
            arguments: json!({"path": "triage.json", "content": "{\"E-101\":45}"}),
            thought_signature: None,
        })],
        24,
    ));
    classic_resps.push(mk_resp(vec![ContentPart::text("Triage complete.")], 14));
    let m_classic = run_harness_bench(HarnessBenchSpec {
        workload: "log_triage_120kb",
        mode_label: "classic",
        exec_mode: ExecutionMode::Classic,
        workspace: ws_classic.path(),
        responses: classic_resps,
        prompt: "Aggregate ERROR codes across logs/*.log into triage.json",
        extra_tools: Vec::new(),
        expose_extra_in_classic: false,
        sim_ttft_ms,
        sim_tps,
    });

    // Code Mode: aggregates all 15 files inside CodeModeVm memory
    let ws_code = make_ws();
    let script = r#"
let files = tools.glob_files({ pattern: "logs/*.log" }).lines();
let counts = {};
for (let f of files) {
  let lines = tools.read_file({ path: f }).lines();
  for (let l of lines) {
    let m = l.match("ERROR \\[(E-\\d+)\\]");
    if (m) {
      let code = m[1];
      counts[code] = (counts[code] ?? 0) + 1;
    }
  }
}
tools.write_file({ path: "triage.json", content: JSON.stringify(counts, null, 2) });
return counts;
"#;
    let m_code = run_harness_bench(HarnessBenchSpec {
        workload: "log_triage_120kb",
        mode_label: "code",
        exec_mode: ExecutionMode::Code,
        workspace: ws_code.path(),
        responses: vec![
            mk_resp(
                vec![ContentPart::ToolCall(ToolCall {
                    id: "cm_log".into(),
                    name: "code_execute".into(),
                    arguments: json!({"code": script}),
                    thought_signature: None,
                })],
                90,
            ),
            mk_resp(
                vec![ContentPart::text("Aggregated logs into triage.json.")],
                14,
            ),
        ],
        prompt: "Aggregate ERROR codes across logs/*.log into triage.json",
        extra_tools: Vec::new(),
        expose_extra_in_classic: false,
        sim_ttft_ms,
        sim_tps,
    });

    // Hybrid Mode: 1 code_execute + 1 read_file verify + final (3 round-trips)
    let ws_hybrid = make_ws();
    let m_hybrid = run_harness_bench(HarnessBenchSpec {
        workload: "log_triage_120kb",
        mode_label: "hybrid",
        exec_mode: ExecutionMode::Hybrid,
        workspace: ws_hybrid.path(),
        responses: vec![
            mk_resp(
                vec![ContentPart::ToolCall(ToolCall {
                    id: "hy_log1".into(),
                    name: "code_execute".into(),
                    arguments: json!({"code": script}),
                    thought_signature: None,
                })],
                90,
            ),
            mk_resp(
                vec![ContentPart::ToolCall(ToolCall {
                    id: "hy_log2".into(),
                    name: "read_file".into(),
                    arguments: json!({"path": "triage.json"}),
                    thought_signature: None,
                })],
                18,
            ),
            mk_resp(
                vec![ContentPart::text("Aggregated and verified triage.json.")],
                14,
            ),
        ],
        prompt: "Aggregate ERROR codes across logs/*.log into triage.json",
        extra_tools: Vec::new(),
        expose_extra_in_classic: false,
        sim_ttft_ms,
        sim_tps,
    });

    for (label, ws) in [("code", &ws_code), ("hybrid", &ws_hybrid)] {
        let triage = std::fs::read_to_string(ws.path().join("triage.json"))
            .unwrap_or_else(|_| panic!("{label} triage.json missing"));
        assert!(
            triage.contains("E-101") && triage.contains("E-102") && triage.contains("E-103"),
            "{label} triage.json missing expected error codes: {triage}"
        );
    }

    vec![m_classic, m_hybrid, m_code]
}

fn bench_250_mcp_tools(sim_ttft_ms: u64, sim_tps: u64) -> Vec<ParadigmMetrics> {
    let dir = BenchTempDir::new();
    let extra = synthetic_mcp_tools(250);

    // Classic: all 260 schemas sent on every turn
    let m_classic = run_harness_bench(HarnessBenchSpec {
        workload: "enterprise_250_mcp",
        mode_label: "classic",
        exec_mode: ExecutionMode::Classic,
        workspace: dir.path(),
        responses: vec![
            mk_resp(
                vec![ContentPart::ToolCall(ToolCall {
                    id: "p1".into(),
                    name: "postgres_op_2".into(),
                    arguments: json!({"target": "users", "query": "SELECT count(*)"}),
                    thought_signature: None,
                })],
                22,
            ),
            mk_resp(vec![ContentPart::text("Queried postgres_op_2.")], 12),
        ],
        prompt: "Query postgres users count",
        extra_tools: extra.clone(),
        expose_extra_in_classic: true,
        sim_ttft_ms,
        sim_tps,
    });

    // Code Mode: 250 deferred tools indexed in ToolCatalog, only tool_search + code_execute exposed
    let script = r#"
let found = search_tools("postgres query", 3);
assert(found.length > 0, "expected postgres tool");
let res = call(found[0].name, { target: "users", query: "SELECT count(*)" });
return { tool: found[0].name, result: res.content };
"#;
    let m_code = run_harness_bench(HarnessBenchSpec {
        workload: "enterprise_250_mcp",
        mode_label: "code",
        exec_mode: ExecutionMode::Code,
        workspace: dir.path(),
        responses: vec![
            mk_resp(
                vec![ContentPart::ToolCall(ToolCall {
                    id: "cm_mcp".into(),
                    name: "code_execute".into(),
                    arguments: json!({"code": script}),
                    thought_signature: None,
                })],
                55,
            ),
            mk_resp(vec![ContentPart::text("Queried via Code Mode.")], 12),
        ],
        prompt: "Query postgres users count",
        extra_tools: extra.clone(),
        expose_extra_in_classic: false,
        sim_ttft_ms,
        sim_tps,
    });

    let m_hybrid = run_harness_bench(HarnessBenchSpec {
        workload: "enterprise_250_mcp",
        mode_label: "hybrid",
        exec_mode: ExecutionMode::Hybrid,
        workspace: dir.path(),
        responses: vec![
            mk_resp(
                vec![ContentPart::ToolCall(ToolCall {
                    id: "hy_mcp".into(),
                    name: "code_execute".into(),
                    arguments: json!({"code": script}),
                    thought_signature: None,
                })],
                55,
            ),
            mk_resp(vec![ContentPart::text("Queried via Hybrid Mode.")], 12),
        ],
        prompt: "Query postgres users count",
        extra_tools: extra,
        expose_extra_in_classic: false,
        sim_ttft_ms,
        sim_tps,
    });

    vec![m_classic, m_hybrid, m_code]
}

fn run_micro_benchmarks(iterations: usize) -> Vec<LatencyStats> {
    let iterations = iterations.max(5);
    let mut stats = Vec::new();

    // 1. CodeModeVm parse + execute
    let dir = BenchTempDir::new();
    let policy =
        WorkspacePolicy::new(dir.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    let (_, catalog) = ToolRegistry::for_mode(ExecutionMode::Code, false, false, Vec::new());
    let ctx = ToolContext {
        policy: policy.clone(),
        checkpoints: Arc::new(CheckpointManager::new()),
        plan: Arc::new(Mutex::new(Vec::new())),
        subagent_runner: None,
        catalog: Some(catalog),
        vm_state: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
        memory: Arc::new(crate::memory::MemoryStore::new(dir.path())),
        lsp: Arc::new(crate::intel::lsp::LspManager::new(
            dir.path().to_path_buf(),
            Vec::new(),
        )),
        tasks: Arc::new(crate::tasks::BackgroundTaskManager::new(
            dir.path().to_path_buf(),
        )),
        skills: Arc::new(crate::skills::SkillManager::empty()),
        depth: 0,
        max_depth: 1,
        gate: Default::default(),
    };
    let vm_script = r#"
let nums = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
let evens = nums.filter(x => x % 2 == 0).map(x => x * x);
let sum = 0;
for (let v of evens) { sum += v; }
return `sum=${sum}`;
"#;
    let mut vm_samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let t0 = Instant::now();
        let rep = CodeModeVm::execute(vm_script, &ctx, VmLimits::default()).unwrap();
        assert_eq!(rep.return_value, json!("sum=220"));
        vm_samples.push(t0.elapsed().as_micros());
    }
    stats.push(compute_stats(
        "codemode_vm_parse_and_exec",
        vm_samples,
        "25-token script w/ closures & loop".into(),
    ));

    // 2. BM25 ToolSearch over 1,000 tools
    let tools_1000: Vec<(Arc<dyn Tool>, bool)> = synthetic_mcp_tools(1000)
        .into_iter()
        .map(|t| (t, true))
        .collect();
    let cat_1000 = ToolCatalog::build(tools_1000);
    let mut bm25_samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let t0 = Instant::now();
        let hits = cat_1000.search("postgres database query", 5);
        assert!(!hits.is_empty());
        bm25_samples.push(t0.elapsed().as_micros());
    }
    stats.push(compute_stats(
        "tool_search_bm25_1000_tools",
        bm25_samples,
        "Okapi BM25 top-5 over 1,000 tools".into(),
    ));

    // 3. SSE stream parser (1,000 events split into 64B chunks)
    let mut sse_blob = String::new();
    for i in 0..1000 {
        sse_blob.push_str(&format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"tok_{i}\"}}}}]}}\n\n"
        ));
    }
    let sse_bytes = sse_blob.into_bytes();
    let mut sse_samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let t0 = Instant::now();
        let mut reader = SseReader::default();
        let mut count = 0usize;
        for ch in sse_bytes.chunks(64) {
            count += reader.feed(ch).len();
        }
        count += reader.finish().len();
        assert_eq!(count, 1000);
        sse_samples.push(t0.elapsed().as_micros());
    }
    stats.push(compute_stats(
        "sse_stream_parser_1000_ev",
        sse_samples,
        "1,000 SSE events in 64-byte chunks".into(),
    ));

    // 4. ReAct XML / CodeMode extractor
    let raw_xml = "<think>Planning refactor</think>\n<code_mode>\nreturn tools.list_dir({ path: '.' });\n</code_mode>";
    let known = BTreeSet::from(["code_execute".to_string()]);
    let mut xml_samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let t0 = Instant::now();
        let ex = extract_thinking_and_tool_calls(raw_xml, Some(&known), true);
        assert_eq!(ex.tool_calls.len(), 1);
        xml_samples.push(t0.elapsed().as_micros());
    }
    stats.push(compute_stats(
        "react_xml_codemode_extract",
        xml_samples,
        "Extract <think> + <code_mode>".into(),
    ));

    // 5. Parallel vs Sequential grep_search across 40 files
    let grep_dir = BenchTempDir::new();
    for i in 0..40 {
        std::fs::write(
            grep_dir.path().join(format!("mod_{i}.rs")),
            format!("pub fn f_{i}() {{ /* target_token_{} */ }}\n", i % 4),
        )
        .unwrap();
    }
    let grep_policy =
        WorkspacePolicy::new(grep_dir.path().to_path_buf(), PermissionMode::ReadOnly).unwrap();
    let (_, grep_cat) = ToolRegistry::for_mode(ExecutionMode::Code, true, false, Vec::new());
    let grep_ctx = ToolContext {
        policy: grep_policy,
        checkpoints: Arc::new(CheckpointManager::new()),
        plan: Arc::new(Mutex::new(Vec::new())),
        subagent_runner: None,
        catalog: Some(grep_cat),
        vm_state: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
        memory: Arc::new(crate::memory::MemoryStore::new(grep_dir.path())),
        lsp: Arc::new(crate::intel::lsp::LspManager::new(
            grep_dir.path().to_path_buf(),
            Vec::new(),
        )),
        tasks: Arc::new(crate::tasks::BackgroundTaskManager::new(
            grep_dir.path().to_path_buf(),
        )),
        skills: Arc::new(crate::skills::SkillManager::empty()),
        depth: 0,
        max_depth: 1,
        gate: Default::default(),
    };
    let par_script = r#"
return parallel([
  { tool: "grep_search", args: { pattern: "target_token_0" } },
  { tool: "grep_search", args: { pattern: "target_token_1" } },
  { tool: "grep_search", args: { pattern: "target_token_2" } },
  { tool: "grep_search", args: { pattern: "target_token_3" } }
]).length;
"#;
    let mut par_samples = Vec::with_capacity(10);
    for _ in 0..10 {
        let t0 = Instant::now();
        let rep = CodeModeVm::execute(par_script, &grep_ctx, VmLimits::default()).unwrap();
        assert_eq!(rep.return_value, json!(4));
        par_samples.push(t0.elapsed().as_micros());
    }
    stats.push(compute_stats(
        "parallel_4x_grep_40_files",
        par_samples,
        "4 concurrent grep_search via std::thread::scope".into(),
    ));

    // 6. RepoMap multi-language symbol indexer over 50 files
    let map_dir = BenchTempDir::new();
    for i in 0..50 {
        let content = match i % 3 {
            0 => format!("pub struct Service{i} {{ id: u64 }}\npub fn handle_{i}(s: Service0) -> u64 {{ s.id }}\n"),
            1 => format!("export interface Config{i} {{ port: number }}\nexport function boot_{i}(): void {{}}\n"),
            _ => format!("class Worker{i}:\n    pass\ndef run_{i}():\n    return 1\n"),
        };
        let ext = match i % 3 {
            0 => "rs",
            1 => "ts",
            _ => "py",
        };
        std::fs::write(map_dir.path().join(format!("file_{i}.{ext}")), content).unwrap();
    }
    let mut map_samples = Vec::with_capacity(iterations.min(25));
    for _ in 0..iterations.min(25) {
        let t0 = Instant::now();
        let out = build_repo_map(map_dir.path(), Some("Service0"), 512);
        assert!(out.contains("Service0"));
        map_samples.push(t0.elapsed().as_micros());
    }
    stats.push(compute_stats(
        "repo_map_index_50_files",
        map_samples,
        "Multi-lang symbol index & rank (50 files)".into(),
    ));

    // 7. TS-tolerant CodeModeVm (interface, type annotations, destructuring, spread, regex, reduce)
    let ts_script = r#"
interface Metric { name: string; val: number; }
const base: Record<string, number> = { offset: 10 };
const { offset } = base;
const arr: number[] = [1, 2, 3, 4];
const combined = [...arr, 5];
const total: number = combined.reduce((acc: number, x: number): number => acc + x, offset);
const re = /total=\d+/i;
const label = `total=${total}`;
assert(re.test(label), "regex mismatch");
return total as number;
"#;
    let mut ts_samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let t0 = Instant::now();
        let rep = CodeModeVm::execute(ts_script, &ctx, VmLimits::default()).unwrap();
        assert_eq!(rep.return_value, json!(25));
        ts_samples.push(t0.elapsed().as_micros());
    }
    stats.push(compute_stats(
        "ts_codemode_vm_typed_script",
        ts_samples,
        "TS types + destructuring + spread + regex + reduce".into(),
    ));

    stats
}

pub fn run_benchmark_suite(
    iterations: usize,
    sim_ttft_ms: u64,
    sim_tps: u64,
) -> BenchmarkSuiteReport {
    let init_dir = BenchTempDir::new();
    let t_init = Instant::now();
    let spec = ModelSpec::parse("mock://init");
    let client = Arc::new(LlmClient::from_spec(
        &spec.canonical_id(),
        Default::default(),
    ));
    let policy = WorkspacePolicy::new(
        init_dir.path().to_path_buf(),
        PermissionMode::WorkspaceWrite,
    )
    .unwrap();
    let _h = AgentHarness::new(client, policy, AgentConfig::default());
    let cold_harness_init_us = t_init.elapsed().as_micros();

    let mut paradigm_results = Vec::new();
    paradigm_results.extend(bench_multi_file_audit(sim_ttft_ms, sim_tps));
    paradigm_results.extend(bench_large_log_triage(sim_ttft_ms, sim_tps));
    paradigm_results.extend(bench_250_mcp_tools(sim_ttft_ms, sim_tps));

    let classic_input: usize = paradigm_results
        .iter()
        .filter(|m| m.mode == "classic")
        .map(|m| m.total_input_tokens)
        .sum();
    let code_input: usize = paradigm_results
        .iter()
        .filter(|m| m.mode == "code")
        .map(|m| m.total_input_tokens)
        .sum();
    let classic_ms: f64 = paradigm_results
        .iter()
        .filter(|m| m.mode == "classic")
        .map(|m| m.projected_e2e_ms)
        .sum();
    let code_ms: f64 = paradigm_results
        .iter()
        .filter(|m| m.mode == "code")
        .map(|m| m.projected_e2e_ms)
        .sum();

    let aggregate_input_token_reduction_pct = if classic_input > 0 {
        (1.0 - (code_input as f64 / classic_input as f64)) * 100.0
    } else {
        0.0
    };
    let aggregate_speedup_factor = if code_ms > 0.0 {
        classic_ms / code_ms
    } else {
        1.0
    };

    let micro_benchmarks = run_micro_benchmarks(iterations);
    let peak_rss_mb = current_peak_rss_mb();

    BenchmarkSuiteReport {
        sim_ttft_ms,
        sim_tps,
        peak_rss_mb,
        cold_harness_init_us,
        paradigm_results,
        micro_benchmarks,
        aggregate_input_token_reduction_pct,
        aggregate_speedup_factor,
    }
}

pub fn format_benchmark_report(report: &BenchmarkSuiteReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Code Mode vs Classic Paradigm Benchmark (TTFT={}ms, TPS={}, ColdInit={}us, PeakRSS={:.2} MiB)\n",
        report.sim_ttft_ms, report.sim_tps, report.cold_harness_init_us, report.peak_rss_mb
    ));
    out.push_str(&format!("{}\n", "=".repeat(108)));
    out.push_str(&format!(
        "{:<22} {:<8} {:>10} {:>11} {:>7} {:>7} {:>9} {:>11}\n",
        "WORKLOAD", "MODE", "SCHEMA_TOK", "TOTAL_IN", "TRIPS", "TOOLS", "CPU_MS", "PROJ_E2E_MS"
    ));
    out.push_str(&format!("{}\n", "-".repeat(108)));
    for m in &report.paradigm_results {
        out.push_str(&format!(
            "{:<22} {:<8} {:>10} {:>11} {:>7} {:>7} {:>9.2} {:>11.1}\n",
            m.workload,
            m.mode,
            m.schema_tokens_per_turn,
            m.total_input_tokens,
            m.llm_round_trips,
            m.tool_calls_executed,
            m.harness_cpu_us as f64 / 1000.0,
            m.projected_e2e_ms
        ));
    }
    out.push_str(&format!(
        "\nAggregate Code Mode vs Classic: {:.1}% input token reduction | {:.2}x projected E2E speedup\n\n",
        report.aggregate_input_token_reduction_pct, report.aggregate_speedup_factor
    ));

    out.push_str("Rust Engine Speed Micro-Benchmarks\n");
    out.push_str(&format!("{}\n", "=".repeat(108)));
    out.push_str(&format!(
        "{:<30} {:>6} {:>9} {:>9} {:>9} {:>12}  {}\n",
        "BENCHMARK", "ITERS", "P50(us)", "P95(us)", "P99(us)", "OPS/SEC", "NOTES"
    ));
    out.push_str(&format!("{}\n", "-".repeat(108)));
    for s in &report.micro_benchmarks {
        out.push_str(&format!(
            "{:<30} {:>6} {:>9} {:>9} {:>9} {:>12.0}  {}\n",
            s.name, s.iterations, s.p50_us, s.p95_us, s.p99_us, s.ops_per_sec, s.notes
        ));
    }
    out
}

pub fn assert_slo_budgets(report: &BenchmarkSuiteReport) -> Result<()> {
    for m in &report.paradigm_results {
        if !m.passed {
            bail!("workload '{}' ({}) failed", m.workload, m.mode);
        }
    }
    if report.aggregate_input_token_reduction_pct < 65.0 {
        bail!(
            "Code Mode input token reduction {:.1}% is below 65.0% SLO",
            report.aggregate_input_token_reduction_pct
        );
    }
    if report.aggregate_speedup_factor < 3.0 {
        bail!(
            "Code Mode projected speedup {:.2}x is below 3.0x SLO",
            report.aggregate_speedup_factor
        );
    }
    let micro_p95_budget_us: u128 = if cfg!(debug_assertions) {
        20_000
    } else {
        5_000
    };
    for name in ["codemode_vm_parse_and_exec", "tool_search_bm25_1000_tools"] {
        if let Some(s) = report.micro_benchmarks.iter().find(|b| b.name == name) {
            if s.p95_us > micro_p95_budget_us {
                bail!(
                    "{} p95 {}us exceeded {}us SLO",
                    name,
                    s.p95_us,
                    micro_p95_budget_us
                );
            }
        }
    }
    Ok(())
}
