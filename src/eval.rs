use crate::agent::{AgentConfig, AgentHarness, CollectingEventSink, HarnessEvent};
use crate::bench::current_peak_rss_mb;
use crate::codemode::ExecutionMode;
use crate::config::HarnessConfig;
use crate::context::estimate_messages_tokens;
use crate::llm::capabilities::estimate_cost_usd;
use crate::llm::types::Role;
use crate::llm::LlmClient;
use crate::policy::{PermissionMode, WorkspacePolicy};
use crate::sandbox::build_sandboxed_command;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalTask {
    pub id: String,
    pub title: String,
    pub files: BTreeMap<String, String>,
    pub prompt: String,
    pub verify_cmd: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct EvalRunRow {
    pub model: String,
    pub mode: String,
    pub tasks_passed: usize,
    pub tasks_total: usize,
    pub pass_rate_pct: f64,
    pub avg_ttft_ms: f64,
    pub total_wall_ms: f64,
    pub tokens_per_sec: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub est_cost_usd: f64,
    pub peak_rss_mb: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct EvalSuiteReport {
    pub rows: Vec<EvalRunRow>,
}

pub fn builtin_eval_tasks() -> Vec<EvalTask> {
    vec![
        EvalTask {
            id: "rust_off_by_one".into(),
            title: "Fix clamp_score upper bound in lib.rs".into(),
            files: BTreeMap::from([(
                "lib.rs".into(),
                "pub fn clamp_score(v: i32) -> i32 {\n    if v < 0 { 0 } else if v >= 100 { 99 } else { v }\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn test_clamp() {\n        assert_eq!(clamp_score(-5), 0);\n        assert_eq!(clamp_score(50), 50);\n        assert_eq!(clamp_score(100), 100);\n        assert_eq!(clamp_score(120), 100);\n    }\n}\n".into(),
            )]),
            prompt: "[EVAL:rust_off_by_one] Fix the clamp_score bug in lib.rs so values >= 100 return 100, and verify with rustc --edition 2021 --test lib.rs.".into(),
            verify_cmd: "rustc --edition 2021 --test lib.rs -o eval_t && ./eval_t".into(),
        },
        EvalTask {
            id: "multi_module_api_v2".into(),
            title: "Migrate Token::v1 to Token::v2 across auth.rs, client.rs, main.rs".into(),
            files: BTreeMap::from([
                (
                    "auth.rs".into(),
                    "#[derive(Debug, PartialEq)]\npub struct Token { pub raw: String, pub ttl: u64 }\nimpl Token {\n    pub fn v2(raw: &str, ttl: u64) -> Self { Self { raw: raw.to_string(), ttl } }\n}\n".into(),
                ),
                (
                    "client.rs".into(),
                    "use crate::auth::Token;\npub fn make_client_token() -> Token {\n    Token::v1(\"cli\")\n}\n".into(),
                ),
                (
                    "main.rs".into(),
                    "mod auth;\nmod client;\nuse auth::Token;\npub fn boot_token() -> Token { Token::v1(\"boot\") }\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn test_tokens() {\n        assert_eq!(client::make_client_token().ttl, 3600);\n        assert_eq!(boot_token().ttl, 3600);\n    }\n}\n".into(),
                ),
            ]),
            prompt: "[EVAL:multi_module_api_v2] Migrate all Token::v1(x) calls in client.rs and main.rs to Token::v2(x, 3600) and verify with rustc --edition 2021 --test main.rs.".into(),
            verify_cmd: "rustc --edition 2021 --test main.rs -o eval_t && ./eval_t".into(),
        },
        EvalTask {
            id: "kv_parser_escape_bug".into(),
            title: "Strip surrounding quotes in parse_kv in parser.rs".into(),
            files: BTreeMap::from([(
                "parser.rs".into(),
                "pub fn parse_kv(line: &str) -> Option<(String, String)> {\n    let (k, v) = line.split_once('=')?;\n    Some((k.trim().to_string(), v.trim().to_string()))\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn test_parse_kv() {\n        assert_eq!(parse_kv(\"host=localhost\"), Some((\"host\".into(), \"localhost\".into())));\n        assert_eq!(parse_kv(\"name=\\\"alpha\\\"\"), Some((\"name\".into(), \"alpha\".into())));\n    }\n}\n".into(),
            )]),
            prompt: "[EVAL:kv_parser_escape_bug] Update parse_kv in parser.rs to strip surrounding double quotes from the value, then verify with rustc --edition 2021 --test parser.rs.".into(),
            verify_cmd: "rustc --edition 2021 --test parser.rs -o eval_t && ./eval_t".into(),
        },
        EvalTask {
            id: "incident_json_rollup".into(),
            title: "Aggregate incident log counts into sorted rollup.json".into(),
            files: BTreeMap::from([
                ("logs/a.log".into(), "INFO ok\nERROR auth\nERROR db\n".into()),
                ("logs/b.log".into(), "ERROR auth\nWARN slow\n".into()),
                ("logs/c.log".into(), "ERROR cache\nERROR db\n".into()),
            ]),
            prompt: "[EVAL:incident_json_rollup] Count ERROR <kind> lines across logs/*.log and write rollup.json with counts for auth, cache, db.".into(),
            verify_cmd: "test -f rollup.json && grep -q '\"auth\": 2' rollup.json && grep -q '\"db\": 2' rollup.json && grep -q '\"cache\": 1' rollup.json".into(),
        },
        EvalTask {
            id: "dag_cycle_detector".into(),
            title: "Implement directed cycle detection in graph.rs".into(),
            files: BTreeMap::from([(
                "graph.rs".into(),
                "pub fn has_cycle(n: usize, edges: &[(usize, usize)]) -> bool {\n    let _ = (n, edges);\n    false\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn test_dag_and_cycle() {\n        assert!(!has_cycle(4, &[(0, 1), (1, 2), (0, 2), (2, 3)]));\n        assert!(has_cycle(3, &[(0, 1), (1, 2), (2, 0)]));\n        assert!(has_cycle(2, &[(0, 0)]));\n    }\n}\n".into(),
            )]),
            prompt: "[EVAL:dag_cycle_detector] Implement has_cycle(n, edges) in graph.rs to detect directed cycles, then verify with rustc --edition 2021 --test graph.rs.".into(),
            verify_cmd: "rustc --edition 2021 --test graph.rs -o eval_t && ./eval_t".into(),
        },
        EvalTask {
            id: "env_template_expander".into(),
            title: "Implement ${VAR} template expansion in tmpl.rs".into(),
            files: BTreeMap::from([(
                "tmpl.rs".into(),
                "use std::collections::BTreeMap;\n\npub fn expand_env(input: &str, vars: &BTreeMap<String, String>) -> String {\n    let _ = vars;\n    input.to_string()\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn test_expand_env() {\n        let vars = BTreeMap::from([(\"HOST\".into(), \"localhost\".into()), (\"PORT\".into(), \"8080\".into())]);\n        assert_eq!(expand_env(\"http://${HOST}:${PORT}/api\", &vars), \"http://localhost:8080/api\");\n        assert_eq!(expand_env(\"keep ${MISSING} intact\", &vars), \"keep ${MISSING} intact\");\n    }\n}\n".into(),
            )]),
            prompt: "[EVAL:env_template_expander] Implement expand_env in tmpl.rs to replace ${KEY} placeholders from vars (leaving unknown keys intact), then verify with rustc --edition 2021 --test tmpl.rs.".into(),
            verify_cmd: "rustc --edition 2021 --test tmpl.rs -o eval_t && ./eval_t".into(),
        },
    ]
}

pub fn load_eval_suite(path: Option<&Path>) -> Result<Vec<EvalTask>> {
    match path {
        Some(p) => {
            #[derive(Deserialize)]
            struct SuiteFile {
                tasks: Vec<EvalTask>,
            }
            let raw = std::fs::read_to_string(p)?;
            let parsed: SuiteFile = toml::from_str(&raw)?;
            Ok(parsed.tasks)
        }
        None => Ok(builtin_eval_tasks()),
    }
}

pub fn run_eval_suite(
    models: &[String],
    modes: &[ExecutionMode],
    tasks: &[EvalTask],
    config: &HarnessConfig,
) -> EvalSuiteReport {
    let mut rows = Vec::new();

    for model_req in models {
        for &exec_mode in modes {
            let mut passed = 0usize;
            let mut total_wall_ms = 0.0f64;
            let mut total_in = 0u64;
            let mut total_out = 0u64;
            let mut total_cost = 0.0f64;
            let mut ttfts = Vec::new();

            for task in tasks {
                let dir = std::env::temp_dir().join(format!(
                    "harness-eval-{}-{}-{}",
                    std::process::id(),
                    task.id,
                    exec_mode.as_str()
                ));
                let _ = std::fs::remove_dir_all(&dir);
                let _ = std::fs::create_dir_all(&dir);
                for (rel, content) in &task.files {
                    let full = dir.join(rel);
                    if let Some(parent) = full.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::write(&full, content);
                }

                let (resolved_spec, client_opts) =
                    config.resolve_model_and_options(model_req, None, None, None);
                let client = Arc::new(LlmClient::from_spec(&resolved_spec, client_opts));
                let Ok(policy) = WorkspacePolicy::new(dir.clone(), PermissionMode::WorkspaceWrite) else {
                    continue;
                };
                let cfg = AgentConfig {
                    stream: false,
                    execution_mode: exec_mode,
                    ..Default::default()
                };
                let mut harness = AgentHarness::new(client.clone(), policy.clone(), cfg);
                let sink = CollectingEventSink::default();

                let t0 = Instant::now();
                let run_ok = harness.run_prompt(&task.prompt, Vec::new(), &sink).is_ok();
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                total_wall_ms += elapsed_ms;

                // Measure effective input tokens if mock didn't populate usage.
                let mut task_in = harness.session.total_usage.input_tokens;
                if task_in == 0 {
                    let schema_tok = crate::bench::estimate_tools_schema_tokens(&harness.tools.definitions());
                    let mut est = 0usize;
                    for idx in 0..harness.session.messages.len() {
                        if harness.session.messages[idx].role == Role::Assistant {
                            est += estimate_messages_tokens(&harness.session.messages[..idx]) + schema_tok;
                        }
                    }
                    task_in = est as u64;
                }
                let mut task_out = harness.session.total_usage.output_tokens;
                if task_out == 0 {
                    task_out = 60;
                }
                total_in += task_in;
                total_out += task_out;

                let mut usage_for_cost = harness.session.total_usage;
                usage_for_cost.input_tokens = task_in;
                usage_for_cost.output_tokens = task_out;
                total_cost += estimate_cost_usd(&client.spec, &usage_for_cost);

                let step_count = sink
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|e| matches!(e, HarnessEvent::StepStarted { .. }))
                    .count()
                    .max(1);
                ttfts.push(elapsed_ms / step_count as f64);

                let verify_ok = if run_ok {
                    build_sandboxed_command(
                        &task.verify_cmd,
                        &dir,
                        &dir,
                        policy.sandbox_mode,
                        &policy.sandbox_passthrough_env,
                    )
                    .and_then(|mut c| Ok(c.output()?.status.success()))
                    .unwrap_or(false)
                } else {
                    false
                };

                if verify_ok {
                    passed += 1;
                }
                let _ = std::fs::remove_dir_all(&dir);
            }

            let tasks_total = tasks.len().max(1);
            let avg_ttft_ms = if ttfts.is_empty() {
                0.0
            } else {
                ttfts.iter().sum::<f64>() / ttfts.len() as f64
            };
            let tokens_per_sec = if total_wall_ms > 0.0 {
                (total_out as f64) / (total_wall_ms / 1000.0)
            } else {
                0.0
            };

            rows.push(EvalRunRow {
                model: model_req.clone(),
                mode: exec_mode.as_str().to_string(),
                tasks_passed: passed,
                tasks_total,
                pass_rate_pct: (passed as f64 / tasks_total as f64) * 100.0,
                avg_ttft_ms,
                total_wall_ms,
                tokens_per_sec,
                input_tokens: total_in,
                output_tokens: total_out,
                est_cost_usd: total_cost,
                peak_rss_mb: current_peak_rss_mb(),
            });
        }
    }

    EvalSuiteReport { rows }
}

pub fn format_eval_report(report: &EvalSuiteReport) -> String {
    let mut out = String::from("Multi-Model Executable Coding Eval Leaderboard\n");
    out.push_str(&format!("{}\n", "=".repeat(112)));
    out.push_str(&format!(
        "{:<22} {:<8} {:>7} {:>8} {:>9} {:>9} {:>10} {:>8} {:>9} {:>8}\n",
        "MODEL", "MODE", "PASS@1", "RATE%", "WALL_MS", "TTFT_MS", "IN_TOK", "OUT_TOK", "COST_USD", "RSS_MB"
    ));
    out.push_str(&format!("{}\n", "-".repeat(112)));
    for r in &report.rows {
        out.push_str(&format!(
            "{:<22} {:<8} {:>4}/{:<2} {:>7.1}% {:>9.1} {:>9.1} {:>10} {:>8} {:>9.4} {:>8.2}\n",
            r.model,
            r.mode,
            r.tasks_passed,
            r.tasks_total,
            r.pass_rate_pct,
            r.total_wall_ms,
            r.avg_ttft_ms,
            r.input_tokens,
            r.output_tokens,
            r.est_cost_usd,
            r.peak_rss_mb
        ));
    }
    out
}

pub fn assert_eval_passed(report: &EvalSuiteReport) -> Result<()> {
    for r in &report.rows {
        if r.tasks_passed < r.tasks_total {
            bail!(
                "eval failed for {} ({}): {}/{} passed",
                r.model,
                r.mode,
                r.tasks_passed,
                r.tasks_total
            );
        }
    }
    Ok(())
}
