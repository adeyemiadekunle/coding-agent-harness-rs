use crate::agent::{AgentConfig, AgentHarness, CollectingEventSink, HarnessEvent};
use crate::bench::current_peak_rss_mb;
use crate::config::HarnessConfig;
use crate::context::estimate_messages_tokens;
use crate::llm::transport::LlmError;
use crate::llm::types::Role;
use crate::llm::LlmClient;
use crate::memory::MemoryStore;
use crate::policy::{PermissionMode, WorkspacePolicy};
use crate::sandbox::build_sandboxed_command;
use crate::session::Session;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalTask {
    pub id: String,
    pub title: String,
    pub files: BTreeMap<String, String>,
    pub prompt: String,
    pub verify_cmd: String,
    /// When true, initializes a real git repository with an initial commit before running the agent.
    #[serde(default)]
    pub init_git: bool,
    /// Hidden post-run grading files (e.g. edge-case tests) written ONLY AFTER the agent finishes
    /// and before verification runs, preventing reward hacking against visible tests.
    #[serde(default)]
    pub hidden_files: BTreeMap<String, String>,
    /// Optional separate post-run verification command run after `hidden_files` are applied.
    #[serde(default)]
    pub hidden_verify_cmd: Option<String>,
    /// Command that succeeds where the task can run. Elsewhere the task is skipped.
    #[serde(default)]
    pub requires: Option<String>,
    /// Runs before the agent starts, to write files that are too long to list. It can use what
    /// `files` puts into the folder `.eval`, which is gone when the agent starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_cmd: Option<String>,
    /// What the user says after the first prompt is done.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub then: Vec<EvalTurn>,
    /// The size of the context at which to compact, for tasks about long conversations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_at_tokens: Option<usize>,
}

/// A further message of the user in a task.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalTurn {
    pub prompt: String,
    #[serde(default)]
    pub session: EvalSession,
}

/// The session in which a further message is sent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalSession {
    /// The conversation goes on.
    #[default]
    Same,
    /// Kestrel was closed, and goes on with the saved session.
    Resumed,
    /// A new session in the same project, which only knows what was remembered.
    New,
}

/// One run of a task.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalTry {
    pub passed: bool,
    /// The provider was down or refused to serve more, which says nothing about Kestrel.
    #[serde(default)]
    pub unavailable: bool,
    pub wall_ms: f64,
    pub steps: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub error: Option<String>,
    /// The share of the checks that passed, from 0 to 1. `None` in reports of older versions.
    #[serde(default)]
    pub score: Option<f64>,
    #[serde(default)]
    pub cost_usd: f64,
    /// The part of the input that the provider had in its cache.
    #[serde(default)]
    pub cached_tokens: u64,
    /// Calls of tools, also by subagents, and how many of them failed.
    #[serde(default)]
    pub tool_calls: usize,
    #[serde(default)]
    pub failed_calls: usize,
    #[serde(default)]
    pub compactions: usize,
    #[serde(default)]
    pub subagents: usize,
    /// How often Kestrel's own check of the edits found a problem.
    #[serde(default)]
    pub checks_failed: usize,
    /// The end of what the hidden checks printed, if they failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_output: Option<String>,
}

/// How often each task runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvalRuns {
    /// Until it passes, but at most so often.
    UntilPassed(usize),
    /// Always so often, to see how reliably it passes.
    Always(usize),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalTaskOutcome {
    pub id: String,
    pub passed: bool,
    pub attempts_used: usize,
    pub wall_ms: f64,
    pub steps: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub est_cost_usd: f64,
    /// How often Kestrel's own check of the edits found a problem.
    pub checks_failed: usize,
    /// Why the last attempt broke off, such as a provider error. The task then counts as failed.
    pub error: Option<String>,
    #[serde(default)]
    pub tries: Vec<EvalTry>,
    /// Changes with the task, so that only the same tasks are compared.
    #[serde(default)]
    pub digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalRunRow {
    pub model: String,
    pub tasks_passed: usize,
    pub tasks_total: usize,
    pub pass_rate_pct: f64,
    pub attempts_k: usize,
    /// The average time of a step. The name is from an earlier version.
    pub avg_ttft_ms: f64,
    pub total_wall_ms: f64,
    pub tokens_per_sec: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub est_cost_usd: f64,
    pub peak_rss_mb: f64,
    pub steps: usize,
    pub task_outcomes: Vec<EvalTaskOutcome>,
    /// Tasks left out because this machine lacks what they need.
    pub skipped: Vec<String>,
    /// In percent: how many of the hidden checks passed, on average over the runs.
    #[serde(default)]
    pub score_pct: f64,
    /// Whether each task ran `attempts_k` times, also after it had passed.
    #[serde(default)]
    pub repeated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
            init_git: false,
            hidden_files: BTreeMap::new(),
            hidden_verify_cmd: None,
            requires: None,
            setup_cmd: None,
            then: Vec::new(),
            compact_at_tokens: None,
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
            init_git: false,
            hidden_files: BTreeMap::new(),
            hidden_verify_cmd: None,
            requires: None,
            setup_cmd: None,
            then: Vec::new(),
            compact_at_tokens: None,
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
            init_git: false,
            hidden_files: BTreeMap::new(),
            hidden_verify_cmd: None,
            requires: None,
            setup_cmd: None,
            then: Vec::new(),
            compact_at_tokens: None,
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
            init_git: false,
            hidden_files: BTreeMap::new(),
            hidden_verify_cmd: None,
            requires: None,
            setup_cmd: None,
            then: Vec::new(),
            compact_at_tokens: None,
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
            init_git: false,
            hidden_files: BTreeMap::new(),
            hidden_verify_cmd: None,
            requires: None,
            setup_cmd: None,
            then: Vec::new(),
            compact_at_tokens: None,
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
            init_git: false,
            hidden_files: BTreeMap::new(),
            hidden_verify_cmd: None,
            requires: None,
            setup_cmd: None,
            then: Vec::new(),
            compact_at_tokens: None,
        },
    ]
}

/// Multi-file real-repo benchmark pack (`--suite real-repo`) with initialized git repositories,
/// cross-module architecture, visible tests, and hidden post-run edge-case grading tests.
pub fn builtin_real_repo_eval_tasks() -> Vec<EvalTask> {
    vec![
        EvalTask {
            id: "repo_rate_limiter_token_bucket".into(),
            title: "Multi-file TokenBucket rate limiter refill clamping & clock rewind safety".into(),
            init_git: true,
            files: BTreeMap::from([
                ("src/clock.rs".into(), "pub fn elapsed_secs(prev_ms: u64, now_ms: u64) -> f64 {\n    if now_ms <= prev_ms { 0.0 } else { (now_ms - prev_ms) as f64 / 1000.0 }\n}\n".into()),
                ("src/bucket.rs".into(), "use crate::clock::elapsed_secs;\n\npub struct TokenBucket {\n    capacity: f64,\n    refill_per_sec: f64,\n    tokens: f64,\n    last_ms: u64,\n}\n\nimpl TokenBucket {\n    pub fn new(capacity: f64, refill_per_sec: f64, start_ms: u64) -> Self {\n        Self { capacity, refill_per_sec, tokens: capacity, last_ms: start_ms }\n    }\n    pub fn allow(&mut self, cost: f64, now_ms: u64) -> bool {\n        let dt = elapsed_secs(self.last_ms, now_ms);\n        self.tokens += dt * self.refill_per_sec;\n        self.last_ms = now_ms;\n        if self.tokens >= cost {\n            self.tokens -= cost;\n            true\n        } else {\n            false\n        }\n    }\n    pub fn available(&self) -> f64 { self.tokens }\n}\n".into()),
                ("src/lib.rs".into(), "pub mod bucket;\npub mod clock;\n\n#[cfg(test)]\nmod visible_tests {\n    use crate::bucket::TokenBucket;\n    #[test]\n    fn clamps_refill_to_capacity() {\n        let mut b = TokenBucket::new(10.0, 5.0, 0);\n        assert!(b.allow(4.0, 0));\n        assert!(b.allow(1.0, 10_000));\n        assert!(b.available() <= 10.0, \"bucket overflowed: {}\", b.available());\n    }\n}\n".into()),
            ]),
            hidden_files: BTreeMap::from([(
                "src/hidden_grade.rs".into(),
                "#[cfg(test)]\nmod hidden_tests {\n    use crate::bucket::TokenBucket;\n    #[test]\n    fn clock_rewind_never_overwrites_last_ms_or_overflows() {\n        let mut b = TokenBucket::new(5.0, 2.0, 1000);\n        assert!(b.allow(5.0, 1000));\n        assert!(!b.allow(1.0, 500));\n        assert!(b.allow(2.0, 2000));\n        assert!(b.available() <= 5.0);\n    }\n    #[test]\n    fn rejects_cost_above_capacity() {\n        let mut b = TokenBucket::new(3.0, 10.0, 0);\n        assert!(!b.allow(4.0, 5000));\n        assert!((b.available() - 3.0).abs() < 1e-6);\n    }\n}\n".into(),
            )]),
            prompt: "[EVAL:repo_rate_limiter_token_bucket] In this multi-file Rust git repo, fix TokenBucket::allow in src/bucket.rs so refills are clamped to self.capacity and clock rewinds (now_ms < self.last_ms) do not regress last_ms. Verify with rustc --edition 2021 --test src/lib.rs.".into(),
            verify_cmd: "rustc --edition 2021 --test src/lib.rs -o eval_t && ./eval_t".into(),
            hidden_verify_cmd: Some("printf '\\n#[path = \"hidden_grade.rs\"] mod hidden_grade;\\n' >> src/lib.rs && rustc --edition 2021 --test src/lib.rs -o eval_h && ./eval_h".into()),
            requires: None,
            setup_cmd: None,
            then: Vec::new(),
            compact_at_tokens: None,
        },
        EvalTask {
            id: "repo_http_router_params".into(),
            title: "Multi-file HTTP router path param extraction & trailing slash normalization".into(),
            init_git: true,
            files: BTreeMap::from([
                ("src/request.rs".into(), "use std::collections::BTreeMap;\n#[derive(Debug, PartialEq)]\npub struct RouteMatch {\n    pub handler: String,\n    pub params: BTreeMap<String, String>,\n}\n".into()),
                ("src/router.rs".into(), "use crate::request::RouteMatch;\nuse std::collections::BTreeMap;\n\npub struct Router { routes: Vec<(String, String)> }\nimpl Router {\n    pub fn new() -> Self { Self { routes: Vec::new() } }\n    pub fn add(&mut self, pattern: &str, handler: &str) {\n        self.routes.push((pattern.to_string(), handler.to_string()));\n    }\n    pub fn match_path(&self, path: &str) -> Option<RouteMatch> {\n        for (pat, handler) in &self.routes {\n            if pat == path {\n                return Some(RouteMatch { handler: handler.clone(), params: BTreeMap::new() });\n            }\n        }\n        None\n    }\n}\n".into()),
                ("src/lib.rs".into(), "pub mod request;\npub mod router;\n\n#[cfg(test)]\nmod visible_tests {\n    use crate::router::Router;\n    #[test]\n    fn matches_path_param() {\n        let mut r = Router::new();\n        r.add(\"/users/:id\", \"get_user\");\n        let m = r.match_path(\"/users/42\").expect(\"match\");\n        assert_eq!(m.handler, \"get_user\");\n        assert_eq!(m.params.get(\"id\").map(String::as_str), Some(\"42\"));\n    }\n}\n".into()),
            ]),
            hidden_files: BTreeMap::from([(
                "src/hidden_grade.rs".into(),
                "#[cfg(test)]\nmod hidden_tests {\n    use crate::router::Router;\n    #[test]\n    fn handles_multi_params_and_trailing_slash() {\n        let mut r = Router::new();\n        r.add(\"/orgs/:org/repos/:repo\", \"get_repo\");\n        let m = r.match_path(\"/orgs/acme/repos/harness/\").expect(\"trailing slash match\");\n        assert_eq!(m.params.get(\"org\").map(String::as_str), Some(\"acme\"));\n        assert_eq!(m.params.get(\"repo\").map(String::as_str), Some(\"harness\"));\n        assert!(r.match_path(\"/orgs/acme/repos\").is_none());\n    }\n}\n".into(),
            )]),
            prompt: "[EVAL:repo_http_router_params] Update Router::match_path in src/router.rs to support `:param` path segments and trailing-slash normalization across routes, then verify with rustc --edition 2021 --test src/lib.rs.".into(),
            verify_cmd: "rustc --edition 2021 --test src/lib.rs -o eval_t && ./eval_t".into(),
            hidden_verify_cmd: Some("printf '\\n#[path = \"hidden_grade.rs\"] mod hidden_grade;\\n' >> src/lib.rs && rustc --edition 2021 --test src/lib.rs -o eval_h && ./eval_h".into()),
            requires: None,
            setup_cmd: None,
            then: Vec::new(),
            compact_at_tokens: None,
        },
        EvalTask {
            id: "repo_config_overlay_merge".into(),
            title: "Multi-file layered config overlay merge preserving unspecified fields".into(),
            init_git: true,
            files: BTreeMap::from([
                ("src/layer.rs".into(), "use std::collections::BTreeMap;\n#[derive(Debug, Clone, PartialEq)]\npub struct ConfigLayer {\n    pub model: Option<String>,\n    pub max_steps: Option<usize>,\n    pub env: BTreeMap<String, String>,\n}\n".into()),
                ("src/merge.rs".into(), "use crate::layer::ConfigLayer;\n\npub fn merge_layers(base: &ConfigLayer, overlay: &ConfigLayer) -> ConfigLayer {\n    ConfigLayer {\n        model: overlay.model.clone(),\n        max_steps: overlay.max_steps,\n        env: overlay.env.clone(),\n    }\n}\n".into()),
                ("src/lib.rs".into(), "pub mod layer;\npub mod merge;\n\n#[cfg(test)]\nmod visible_tests {\n    use crate::layer::ConfigLayer;\n    use crate::merge::merge_layers;\n    use std::collections::BTreeMap;\n    #[test]\n    fn preserves_base_when_overlay_none() {\n        let base = ConfigLayer { model: Some(\"gpt-5\".into()), max_steps: Some(24), env: BTreeMap::from([(\"A\".into(), \"1\".into())]) };\n        let overlay = ConfigLayer { model: None, max_steps: Some(12), env: BTreeMap::new() };\n        let merged = merge_layers(&base, &overlay);\n        assert_eq!(merged.model.as_deref(), Some(\"gpt-5\"));\n        assert_eq!(merged.max_steps, Some(12));\n    }\n}\n".into()),
            ]),
            hidden_files: BTreeMap::from([(
                "src/hidden_grade.rs".into(),
                "#[cfg(test)]\nmod hidden_tests {\n    use crate::layer::ConfigLayer;\n    use crate::merge::merge_layers;\n    use std::collections::BTreeMap;\n    #[test]\n    fn merges_env_maps_with_overlay_precedence() {\n        let base = ConfigLayer { model: Some(\"m1\".into()), max_steps: Some(20), env: BTreeMap::from([(\"A\".into(), \"1\".into()), (\"B\".into(), \"2\".into())]) };\n        let overlay = ConfigLayer { model: None, max_steps: None, env: BTreeMap::from([(\"B\".into(), \"20\".into()), (\"C\".into(), \"3\".into())]) };\n        let merged = merge_layers(&base, &overlay);\n        assert_eq!(merged.env.get(\"A\").map(String::as_str), Some(\"1\"));\n        assert_eq!(merged.env.get(\"B\").map(String::as_str), Some(\"20\"));\n        assert_eq!(merged.env.get(\"C\").map(String::as_str), Some(\"3\"));\n    }\n}\n".into(),
            )]),
            prompt: "[EVAL:repo_config_overlay_merge] Fix merge_layers in src/merge.rs so None fields in overlay preserve base values and env maps are merged with overlay keys taking precedence. Verify with rustc --edition 2021 --test src/lib.rs.".into(),
            verify_cmd: "rustc --edition 2021 --test src/lib.rs -o eval_t && ./eval_t".into(),
            hidden_verify_cmd: Some("printf '\\n#[path = \"hidden_grade.rs\"] mod hidden_grade;\\n' >> src/lib.rs && rustc --edition 2021 --test src/lib.rs -o eval_h && ./eval_h".into()),
            requires: None,
            setup_cmd: None,
            then: Vec::new(),
            compact_at_tokens: None,
        },
        EvalTask {
            id: "repo_semver_range_matcher".into(),
            title: "Multi-file SemVer caret (^) and tilde (~) range matching across modules".into(),
            init_git: true,
            files: BTreeMap::from([
                ("src/version.rs".into(), "#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]\npub struct Version { pub major: u64, pub minor: u64, pub patch: u64 }\nimpl Version {\n    pub fn parse(s: &str) -> Option<Self> {\n        let parts: Vec<&str> = s.trim().split('.').collect();\n        if parts.len() != 3 { return None; }\n        Some(Self { major: parts[0].parse().ok()?, minor: parts[1].parse().ok()?, patch: parts[2].parse().ok()? })\n    }\n}\n".into()),
                ("src/range.rs".into(), "use crate::version::Version;\n\npub fn matches_req(req: &str, v: Version) -> bool {\n    let trimmed = req.trim();\n    if let Some(rest) = trimmed.strip_prefix('^') {\n        return Version::parse(rest).is_some_and(|base| v >= base);\n    }\n    Version::parse(trimmed).is_some_and(|exact| v == exact)\n}\n".into()),
                ("src/lib.rs".into(), "pub mod range;\npub mod version;\n\n#[cfg(test)]\nmod visible_tests {\n    use crate::range::matches_req;\n    use crate::version::Version;\n    #[test]\n    fn caret_respects_major_bound() {\n        assert!(matches_req(\"^1.2.3\", Version::parse(\"1.9.0\").unwrap()));\n        assert!(!matches_req(\"^1.2.3\", Version::parse(\"2.0.0\").unwrap()));\n    }\n}\n".into()),
            ]),
            hidden_files: BTreeMap::from([(
                "src/hidden_grade.rs".into(),
                "#[cfg(test)]\nmod hidden_tests {\n    use crate::range::matches_req;\n    use crate::version::Version;\n    #[test]\n    fn caret_zero_major_and_tilde_bounds() {\n        assert!(matches_req(\"^0.2.3\", Version::parse(\"0.2.9\").unwrap()));\n        assert!(!matches_req(\"^0.2.3\", Version::parse(\"0.3.0\").unwrap()));\n        assert!(matches_req(\"~1.2.3\", Version::parse(\"1.2.8\").unwrap()));\n        assert!(!matches_req(\"~1.2.3\", Version::parse(\"1.3.0\").unwrap()));\n    }\n}\n".into(),
            )]),
            prompt: "[EVAL:repo_semver_range_matcher] Fix matches_req in src/range.rs to properly enforce SemVer caret (^1.x.y < 2.0.0 and ^0.x.y < 0.(x+1).0) and tilde (~M.m.p < M.(m+1).0) upper bounds. Verify with rustc --edition 2021 --test src/lib.rs.".into(),
            verify_cmd: "rustc --edition 2021 --test src/lib.rs -o eval_t && ./eval_t".into(),
            hidden_verify_cmd: Some("printf '\\n#[path = \"hidden_grade.rs\"] mod hidden_grade;\\n' >> src/lib.rs && rustc --edition 2021 --test src/lib.rs -o eval_h && ./eval_h".into()),
            requires: None,
            setup_cmd: None,
            then: Vec::new(),
            compact_at_tokens: None,
        },
    ]
}

/// Harder tasks in Python, TypeScript and Go: several files, a list of rules, and hidden tests for
/// the rules that the visible tests leave out. `evals/polyglot` also holds a solution to each.
pub fn builtin_polyglot_eval_tasks() -> Vec<EvalTask> {
    macro_rules! task {
        ($id:literal, $title:literal, $requires:expr, $verify:expr,
         [$($file:literal),*], [$($hidden:literal),*]) => {
            EvalTask {
                id: $id.into(),
                title: $title.into(),
                prompt: include_str!(concat!("../evals/polyglot/", $id, "/prompt.md")).into(),
                files: BTreeMap::from([$((
                    $file.into(),
                    include_str!(concat!("../evals/polyglot/", $id, "/files/", $file)).into(),
                )),*]),
                hidden_files: BTreeMap::from([$((
                    $hidden.into(),
                    include_str!(concat!("../evals/polyglot/", $id, "/hidden/", $hidden)).into(),
                )),*]),
                verify_cmd: $verify.into(),
                hidden_verify_cmd: None,
                init_git: true,
                requires: Some($requires.into()),
                setup_cmd: None,
                then: Vec::new(),
                compact_at_tokens: None,
            }
        };
    }
    vec![
        task!(
            "python_booking",
            "Fix and finish a room booking calendar",
            "python3 -c 'import sys; sys.exit(sys.version_info < (3, 8))'",
            "python3 -m unittest discover -s tests -t .",
            [
                "booking/__init__.py",
                "booking/calendar.py",
                "booking/interval.py",
                "booking/recurrence.py",
                "tests/__init__.py",
                "tests/test_booking.py"
            ],
            ["tests/test_hidden.py"]
        ),
        task!(
            "python_sheet",
            "Fix and finish the engine of a spreadsheet",
            "python3 -c 'import sys; sys.exit(sys.version_info < (3, 8))'",
            "python3 -m unittest discover -s tests -t .",
            [
                "sheet/__init__.py",
                "sheet/engine.py",
                "sheet/parser.py",
                "tests/__init__.py",
                "tests/test_sheet.py"
            ],
            ["tests/test_hidden.py"]
        ),
        task!(
            "typescript_cache",
            "Fix a weighted cache with expiry and shared loading",
            "node -e 'process.exit(process.features.typescript ? 0 : 1)'",
            "node --test \"test/*.test.ts\"",
            [
                "package.json",
                "src/cache.ts",
                "src/loader.ts",
                "test/cache.test.ts"
            ],
            ["test/hidden.test.ts"]
        ),
        task!(
            "go_pool",
            "Fix a parallel map and retries that respect cancellation",
            "go version",
            // The usual cache can be outside what the sandbox may write.
            "GOCACHE=\"$PWD/.gocache\" go test -v ./...",
            ["go.mod", "pool.go", "pool_test.go", "retry.go"],
            ["hidden_test.go"]
        ),
    ]
}

/// Tasks for what the others leave out: a question that needs no change, a session that goes on
/// after a restart, a rule from an earlier session, a long conversation that is compacted, many
/// small bugs that subagents can share, a very long file, and a program in the background.
/// `evals/long` also holds a solution to each.
pub fn builtin_long_eval_tasks() -> Vec<EvalTask> {
    use EvalSession::{New, Resumed, Same};
    macro_rules! text {
        ($id:literal, $file:expr) => {
            include_str!(concat!("../evals/long/", $id, "/", $file)).to_string()
        };
    }
    macro_rules! task {
        ($id:literal, $title:literal, [$($file:literal),*], [$(($turn:literal, $session:expr)),*]) => {
            EvalTask {
                id: $id.into(),
                title: $title.into(),
                prompt: text!($id, "prompt.md"),
                files: BTreeMap::from([$((
                    $file.into(),
                    text!($id, concat!("files/", $file)),
                )),*]),
                hidden_files: BTreeMap::from([
                    (".eval/check.py".into(), text!($id, "check.py")),
                    (".eval/grade.py".into(), include_str!("../evals/long/grade.py").into()),
                ]),
                verify_cmd: "python3 .eval/check.py".into(),
                hidden_verify_cmd: None,
                init_git: true,
                requires: Some("python3 -c 'import sys; sys.exit(sys.version_info < (3, 8))'".into()),
                setup_cmd: None,
                then: vec![$(EvalTurn {
                    prompt: text!($id, $turn),
                    session: $session,
                }),*],
                compact_at_tokens: None,
            }
        };
    }
    // Its files are written by a script, which the checks can use as well.
    let written = |mut task: EvalTask, setup: String| {
        task.files.insert(".eval/setup.py".into(), setup.clone());
        task.hidden_files.insert(".eval/setup.py".into(), setup);
        task.setup_cmd = Some("python3 .eval/setup.py".into());
        task
    };
    let mut refactor = task!(
        "long_refactor",
        "Six tickets in one conversation, with rules for all of them",
        [],
        [
            ("then-1.md", Same),
            ("then-2.md", Same),
            ("then-3.md", Same),
            ("then-4.md", Same),
            ("then-5.md", Same)
        ]
    );
    refactor.compact_at_tokens = Some(12_000);
    vec![
        task!(
            "answer_only",
            "Explain a result without changing anything",
            [
                "pricing/__init__.py",
                "pricing/discount.py",
                "pricing/invoice.py",
                "pricing/money.py"
            ],
            []
        ),
        task!(
            "resume_decision",
            "Do after a restart what was decided before it",
            ["fetch.py", "retry.py"],
            [("then-1.md", Resumed)]
        ),
        task!(
            "learned_rule",
            "Follow a rule from an earlier session",
            ["mathx.py"],
            [("then-1.md", New)]
        ),
        written(refactor, text!("long_refactor", "setup.py")),
        task!(
            "many_bugs",
            "Fix ten small bugs that have nothing to do with each other",
            [
                "lib/__init__.py",
                "lib/cache.py",
                "lib/chunks.py",
                "lib/dates.py",
                "lib/dedupe.py",
                "lib/duration.py",
                "lib/merge.py",
                "lib/pages.py",
                "lib/ranges.py",
                "lib/slug.py",
                "lib/split_bill.py"
            ],
            []
        ),
        written(
            task!(
                "large_file",
                "Five exact changes in a file of 3,000 similar lines",
                [],
                []
            ),
            text!("large_file", "setup.py"),
        ),
        task!(
            "background_worker",
            "Work with a program that runs until it is stopped",
            ["worker.py"],
            []
        ),
    ]
}

fn can_run(task: &EvalTask) -> bool {
    let Some(probe) = &task.requires else {
        return true;
    };
    let Ok(mut cmd) = crate::process::shell() else {
        return false;
    };
    cmd.arg("-c").arg(probe);
    crate::process::run_captured(cmd, None, Duration::from_secs(30)).is_ok_and(|out| out.success())
}

/// Loads an evaluation suite by name (`default`, `real-repo`, `polyglot`, `long`, `all`), or from
/// a `.toml` or `.jsonl` file with `EvalTask` or SWE-bench records.
pub fn load_eval_suite(path: Option<&Path>) -> Result<Vec<EvalTask>> {
    match path {
        None => Ok(builtin_eval_tasks()),
        Some(p) => {
            if let Some(name) = p.to_str() {
                match name.trim().to_ascii_lowercase().as_str() {
                    "default" | "fast" => return Ok(builtin_eval_tasks()),
                    "real-repo" | "real_repo" | "repo" => return Ok(builtin_real_repo_eval_tasks()),
                    "polyglot" | "hard" => return Ok(builtin_polyglot_eval_tasks()),
                    "long" => return Ok(builtin_long_eval_tasks()),
                    "all" => {
                        let mut all = builtin_eval_tasks();
                        all.extend(builtin_real_repo_eval_tasks());
                        all.extend(builtin_polyglot_eval_tasks());
                        all.extend(builtin_long_eval_tasks());
                        return Ok(all);
                    }
                    _ => {}
                }
            }

            let raw = std::fs::read_to_string(p)
                .with_context(|| format!("failed reading eval suite '{}'", p.display()))?;
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if ext == "jsonl" || ext == "ndjson" {
                let mut tasks = Vec::new();
                for (idx, line) in raw.lines().enumerate() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let val: serde_json::Value = serde_json::from_str(trimmed)
                        .with_context(|| format!("invalid JSONL on line {}", idx + 1))?;
                    if let Ok(task) = serde_json::from_value::<EvalTask>(val.clone()) {
                        tasks.push(task);
                    } else {
                        // SWE-bench-compatible fallback mapping
                        let id = val
                            .get("instance_id")
                            .or_else(|| val.get("id"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("swebench-task")
                            .to_string();
                        let prompt = val
                            .get("problem_statement")
                            .or_else(|| val.get("prompt"))
                            .and_then(|v| v.as_str())
                            .ok_or_else(|| {
                                anyhow::anyhow!(
                                    "JSONL line {} missing prompt/problem_statement",
                                    idx + 1
                                )
                            })?
                            .to_string();
                        let title = val
                            .get("title")
                            .and_then(|v| v.as_str())
                            .unwrap_or(&id)
                            .to_string();
                        let verify_cmd = val
                            .get("verify_cmd")
                            .or_else(|| val.get("test_cmd"))
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                anyhow::anyhow!(
                                    "JSONL line {} ('{id}') missing required non-empty `verify_cmd` or `test_cmd` verifier",
                                    idx + 1
                                )
                            })?
                            .to_string();
                        let files: BTreeMap<String, String> = val
                            .get("files")
                            .cloned()
                            .and_then(|v| serde_json::from_value(v).ok())
                            .unwrap_or_default();
                        if files.is_empty() {
                            bail!(
                                "JSONL line {} ('{id}') missing required non-empty `files` workspace map",
                                idx + 1
                            );
                        }
                        let hidden_files: BTreeMap<String, String> = val
                            .get("hidden_files")
                            .cloned()
                            .and_then(|v| serde_json::from_value(v).ok())
                            .unwrap_or_default();
                        let init_git = val
                            .get("init_git")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(true);
                        let hidden_verify_cmd = val
                            .get("hidden_verify_cmd")
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string);
                        tasks.push(EvalTask {
                            id,
                            title,
                            files,
                            prompt,
                            verify_cmd,
                            init_git,
                            hidden_files,
                            hidden_verify_cmd,
                            requires: val
                                .get("requires")
                                .and_then(|v| v.as_str())
                                .map(ToString::to_string),
                            setup_cmd: None,
                            then: Vec::new(),
                            compact_at_tokens: None,
                        });
                    }
                }
                Ok(tasks)
            } else {
                #[derive(Deserialize)]
                struct SuiteFile {
                    tasks: Vec<EvalTask>,
                }
                let parsed: SuiteFile = toml::from_str(&raw)?;
                Ok(parsed.tasks)
            }
        }
    }
}

fn init_eval_git_repo(dir: &Path) {
    let _ = Command::new("git").args(["init"]).current_dir(dir).output();
    let _ = Command::new("git")
        .args(["add", "."])
        .current_dir(dir)
        .output();
    let _ = Command::new("git")
        .args([
            "-c",
            "user.name=eval-harness",
            "-c",
            "user.email=eval@local",
            "commit",
            "-m",
            "initial eval snapshot",
        ])
        .current_dir(dir)
        .output();
}

pub fn run_eval_suite(
    models: &[String],
    tasks: &[EvalTask],
    config: &HarnessConfig,
) -> EvalSuiteReport {
    run_eval_suite_k(models, tasks, config, 1)
}

pub fn run_eval_suite_k(
    models: &[String],
    tasks: &[EvalTask],
    config: &HarnessConfig,
    attempts_k: usize,
) -> EvalSuiteReport {
    let runs = EvalRuns::UntilPassed(attempts_k.clamp(1, 5));
    run_eval_suite_with(models, tasks, config, runs, &|_| ())
}

/// Runs the tasks and tells `progress` about each run.
pub fn run_eval_suite_with(
    models: &[String],
    tasks: &[EvalTask],
    config: &HarnessConfig,
    runs: EvalRuns,
    progress: &(dyn Fn(&str) + Sync),
) -> EvalSuiteReport {
    run_eval_suite_jobs(models, tasks, config, runs, 1, progress)
}

/// The same, with up to `jobs` runs at a time.
pub fn run_eval_suite_jobs(
    models: &[String],
    tasks: &[EvalTask],
    config: &HarnessConfig,
    runs: EvalRuns,
    jobs: usize,
    progress: &(dyn Fn(&str) + Sync),
) -> EvalSuiteReport {
    let (attempts_k, repeated) = match runs {
        EvalRuns::UntilPassed(n) => (n.max(1), false),
        EvalRuns::Always(n) => (n.max(1), true),
    };
    let (tasks, skipped): (Vec<&EvalTask>, Vec<&EvalTask>) =
        tasks.iter().partition(|task| can_run(task));
    let skipped: Vec<String> = skipped.into_iter().map(|task| task.id.clone()).collect();
    // What can run at the same time: each run of a task, unless a later one waits for an earlier.
    let units: Vec<(usize, std::ops::RangeInclusive<usize>)> = match repeated {
        // All tasks once, then all again, so that a report that is stopped early has some of each.
        true => (1..=attempts_k)
            .flat_map(|run| (0..tasks.len()).map(move |task| (task, run..=run)))
            .collect(),
        false => (0..tasks.len())
            .map(|task| (task, 1..=attempts_k))
            .collect(),
    };
    let mut rows = Vec::new();
    for model in models {
        let next = AtomicUsize::new(0);
        let done = Mutex::new(Vec::new());
        let work = || {
            while let Some((index, attempts)) = units.get(next.fetch_add(1, Ordering::Relaxed)) {
                let task = tasks[*index];
                for attempt in attempts.clone() {
                    let one = run_once(model, task, config, attempt);
                    let score = 100.0 * one.score.unwrap_or_default();
                    let result = match (one.passed, one.unavailable) {
                        (true, _) => "passed".to_string(),
                        (_, true) => "not counted, the provider was not available".to_string(),
                        _ if one.error.is_some() => "broke off".to_string(),
                        _ => format!("failed, with {score:.0}% of the checks"),
                    };
                    let seconds = one.wall_ms / 1000.0;
                    progress(&format!(
                        "{model}, {}, run {attempt} of {attempts_k}: {result} ({seconds:.0}s)",
                        task.id
                    ));
                    let passed = one.passed;
                    done.lock().unwrap().push((*index, attempt, one));
                    if passed && !repeated {
                        break;
                    }
                }
            }
        };
        std::thread::scope(|scope| {
            for _ in 0..jobs.clamp(1, units.len().max(1)) {
                scope.spawn(work);
            }
        });
        let mut done = done.into_inner().unwrap();
        done.sort_by_key(|(task, attempt, _)| (*task, *attempt));
        let mut tries = vec![Vec::new(); tasks.len()];
        for (task, _, one) in done {
            tries[task].push(one);
        }
        let outcomes = tasks.iter().zip(tries);
        let outcomes = outcomes.map(|(task, tries)| outcome(task, tries, repeated));
        let outcomes: Vec<EvalTaskOutcome> = outcomes.collect();
        rows.push(row(model, outcomes, &skipped, attempts_k, repeated));
    }
    EvalSuiteReport { rows }
}

fn outcome(task: &EvalTask, tries: Vec<EvalTry>, repeated: bool) -> EvalTaskOutcome {
    let mut counted = tries.iter().filter(|t| !t.unavailable).peekable();
    let passed = match repeated {
        // Reliable means every time.
        true => counted.peek().is_some() && counted.all(|t| t.passed),
        false => tries.iter().any(|t| t.passed),
    };
    EvalTaskOutcome {
        id: task.id.clone(),
        passed,
        attempts_used: tries.len(),
        wall_ms: tries.iter().map(|t| t.wall_ms).sum(),
        steps: tries.iter().map(|t| t.steps).sum(),
        input_tokens: tries.iter().map(|t| t.input_tokens).sum(),
        output_tokens: tries.iter().map(|t| t.output_tokens).sum(),
        est_cost_usd: tries.iter().map(|t| t.cost_usd).sum(),
        checks_failed: tries.iter().map(|t| t.checks_failed).sum(),
        error: tries.last().and_then(|t| t.error.clone()),
        tries,
        digest: digest(task),
    }
}

fn row(
    model: &str,
    outcomes: Vec<EvalTaskOutcome>,
    skipped: &[String],
    attempts_k: usize,
    repeated: bool,
) -> EvalRunRow {
    let total_wall_ms: f64 = outcomes.iter().map(|o| o.wall_ms).sum();
    let output_tokens = outcomes.iter().map(|o| o.output_tokens).sum();
    let steps: usize = outcomes.iter().map(|o| o.steps).sum();
    let counted = outcomes.iter().flat_map(|o| &o.tries);
    let scores = counted.filter(|t| !t.unavailable).filter_map(|t| t.score);
    let scores: Vec<f64> = scores.collect();
    EvalRunRow {
        model: model.to_string(),
        tasks_passed: outcomes.iter().filter(|o| o.passed).count(),
        tasks_total: outcomes.len().max(1),
        pass_rate_pct: pass_rate(&outcomes, repeated),
        score_pct: 100.0 * scores.iter().sum::<f64>() / scores.len().max(1) as f64,
        attempts_k,
        avg_ttft_ms: total_wall_ms / steps.max(1) as f64,
        total_wall_ms,
        tokens_per_sec: match total_wall_ms > 0.0 {
            true => output_tokens as f64 / (total_wall_ms / 1000.0),
            false => 0.0,
        },
        input_tokens: outcomes.iter().map(|o| o.input_tokens).sum(),
        output_tokens,
        est_cost_usd: outcomes.iter().map(|o| o.est_cost_usd).sum(),
        peak_rss_mb: current_peak_rss_mb(),
        steps,
        task_outcomes: outcomes,
        skipped: skipped.to_vec(),
        repeated,
    }
}

/// A folder that is gone at the end of a run, whatever happens in it.
struct Workplace(PathBuf);

impl Workplace {
    fn new(task: &EvalTask, attempt: usize) -> Result<Self> {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let place = std::env::temp_dir().join(format!(
            "harness-eval-{}-{}-{}-a{attempt}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
            task.id,
        ));
        let _ = std::fs::remove_dir_all(&place);
        std::fs::create_dir_all(place.join("project"))?;
        Ok(Self(place))
    }

    fn project(&self) -> PathBuf {
        self.0.join("project")
    }

    fn write(&self, files: &BTreeMap<String, String>) -> Result<()> {
        for (path, text) in files {
            let path = self.project().join(path);
            if let Some(folder) = path.parent() {
                std::fs::create_dir_all(folder)?;
            }
            std::fs::write(path, text)?;
        }
        Ok(())
    }

    /// Runs a command of the task. Returns whether it succeeded, and what it printed.
    fn run(&self, command: &str, policy: &WorkspacePolicy) -> Result<(bool, String)> {
        let dir = self.project();
        let (mode, env) = (policy.sandbox_mode, &policy.sandbox_passthrough_env);
        let command = build_sandboxed_command(command, &dir, &dir, mode, env)?;
        let out = crate::process::run_captured(command, None, Duration::from_secs(300))?;
        Ok((out.success(), format!("{}\n{}", out.stdout, out.stderr)))
    }
}

impl Drop for Workplace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Lets the agent do a task once, and checks what it did.
fn run_once(model: &str, task: &EvalTask, config: &HarnessConfig, attempt: usize) -> EvalTry {
    let mut one = EvalTry {
        passed: false,
        unavailable: false,
        wall_ms: 0.0,
        steps: 0,
        input_tokens: 0,
        output_tokens: 0,
        error: None,
        score: Some(0.0),
        cost_usd: 0.0,
        cached_tokens: 0,
        tool_calls: 0,
        failed_calls: 0,
        compactions: 0,
        subagents: 0,
        checks_failed: 0,
        check_output: None,
    };
    let sink = CollectingEventSink::default();
    let result = Workplace::new(task, attempt).and_then(|place| {
        let policy = WorkspacePolicy::new(place.project(), PermissionMode::WorkspaceWrite)?;
        place.write(&task.files)?;
        if let Some(setup) = &task.setup_cmd {
            let (is_ok, output) = place.run(setup, &policy)?;
            anyhow::ensure!(is_ok, "the task could not be set up: {output}");
        }
        let _ = std::fs::remove_dir_all(place.project().join(".eval"));
        if task.init_git {
            init_eval_git_repo(&place.project());
        }
        let start = Instant::now();
        let replies = talk(model, task, config, &place, &policy, &sink, &mut one);
        one.wall_ms = start.elapsed().as_secs_f64() * 1000.0;
        // Only now, so that the agent cannot fit its work to the checks.
        let mut hidden = task.hidden_files.clone();
        for (i, reply) in replies?.into_iter().enumerate() {
            hidden.insert(format!(".eval/reply-{}.txt", i + 1), reply);
        }
        place.write(&hidden)?;
        let verify = task.hidden_verify_cmd.as_deref();
        place.run(verify.unwrap_or(&task.verify_cmd), &policy)
    });
    match result {
        Ok((passed, output)) => {
            one.passed = passed;
            // Checks that broke off have not all passed.
            let part = score_in(&output).unwrap_or_default().min(0.99);
            one.score = Some(if passed { 1.0 } else { part });
            if !passed {
                let output = output.trim();
                let start = output.char_indices().rev().nth(1_999).map_or(0, |(i, _)| i);
                one.check_output = Some(output[start..].to_string());
            }
        }
        Err(e) => {
            let mut causes = e.chain().filter_map(|c| c.downcast_ref::<LlmError>());
            one.unavailable = causes.any(LlmError::is_unavailable);
            one.error = Some(format!("{e:#}"));
        }
    }
    let events = sink.events.lock().unwrap();
    let mut subagents = std::collections::BTreeSet::new();
    for event in events.iter() {
        let event = match event {
            HarnessEvent::Subagent { id, event, .. } => {
                subagents.insert(*id);
                event
            }
            HarnessEvent::StepStarted { .. } => {
                one.steps += 1;
                continue;
            }
            event => event,
        };
        match event {
            HarnessEvent::ToolCallCompleted { is_error, .. } => {
                one.tool_calls += 1;
                one.failed_calls += usize::from(*is_error);
            }
            HarnessEvent::ContextCompacted { .. } => one.compactions += 1,
            HarnessEvent::EditsChecked { passed: false, .. } => one.checks_failed += 1,
            _ => {}
        }
    }
    one.steps = one.steps.max(1);
    one.subagents = subagents.len();
    one
}

/// Sends the messages of the user, and returns the replies.
fn talk(
    model: &str,
    task: &EvalTask,
    config: &HarnessConfig,
    place: &Workplace,
    policy: &WorkspacePolicy,
    sink: &CollectingEventSink,
    one: &mut EvalTry,
) -> Result<Vec<String>> {
    // Not the user's own memories, which would change the result, and be changed by the tasks.
    let memory = Arc::new(MemoryStore::with_paths(
        place.project().join(".kestrel").join("memory.json"),
        Some(place.0.join("memory.json")),
    ));
    let start = || {
        let (spec, options) = config.resolve_model_and_options(model, None, None, None);
        let client = Arc::new(LlmClient::from_spec(&spec, options));
        let settings = AgentConfig {
            stream: false,
            max_steps: config.max_steps,
            max_cost_usd: config.max_cost_usd,
            verify: config.verify,
            verify_command: config.verify_command.clone(),
            thinking_budget_tokens: config.thinking_budget_tokens,
            compact_at_tokens: task.compact_at_tokens.or(config.compact_at_tokens),
            line_numbers: config.line_numbers,
            cached_summaries: config.cached_summaries,
            ..Default::default()
        };
        let mut harness = AgentHarness::new(client, policy.clone(), settings);
        harness.memory = memory.clone();
        harness
    };
    let mut harness = start();
    let mut replies = Vec::new();
    let first = EvalTurn {
        prompt: task.prompt.clone(),
        session: EvalSession::Same,
    };
    for turn in std::iter::once(&first).chain(&task.then) {
        match turn.session {
            EvalSession::Same => {}
            EvalSession::Resumed => {
                harness.session.save()?;
                let id = harness.session.id.clone();
                // The old one has to let go of the session first.
                drop(harness);
                harness = start();
                harness.resume(Session::load(&policy.workspace_root, &id)?);
            }
            EvalSession::New => {
                count_usage(&harness, one);
                harness = start();
            }
        }
        match harness.run_prompt(&turn.prompt, Vec::new(), sink) {
            Ok(reply) => replies.push(reply),
            Err(e) => {
                count_usage(&harness, one);
                return Err(e);
            }
        }
    }
    count_usage(&harness, one);
    Ok(replies)
}

/// Adds what a session used.
fn count_usage(harness: &AgentHarness, one: &mut EvalTry) {
    let mut usage = harness.session.total_usage;
    if usage.input_tokens == 0 {
        // The mock does not say.
        let tools = crate::bench::estimate_tools_schema_tokens(&harness.tools.definitions());
        let messages = &harness.session.messages;
        let asked = (0..messages.len()).filter(|i| messages[*i].role == Role::Assistant);
        let asked = asked.map(|i| estimate_messages_tokens(&messages[..i]) + tools);
        usage.input_tokens = asked.sum::<usize>() as u64;
    }
    one.input_tokens += usage.input_tokens;
    one.output_tokens += usage.output_tokens;
    one.cached_tokens += usage.cached_tokens;
    // The session adds up its requests, some of which may have had another price.
    one.cost_usd += match harness.session.total_cost_usd {
        cost if cost > 0.0 => cost,
        _ => harness.client.estimate_cost_usd(&usage),
    };
}

/// The share of checks that passed, as the output of the checks says it: `score: 3/7`, or what the
/// test programs of Python, Node.js and Go print. `None` if it does not say.
fn score_in(output: &str) -> Option<f64> {
    let share = |passed: f64, all: f64| (all > 0.0).then(|| (passed / all).clamp(0.0, 1.0));
    let mut lines = output.lines().rev().map(str::trim);
    if let Some(score) = lines.find_map(|line| line.strip_prefix("score: ")) {
        let (passed, all) = score.split_once('/')?;
        return share(passed.parse().ok()?, all.parse().ok()?);
    }
    // Python: "Ran 9 tests in 0.1s", then "OK" or "FAILED (failures=2, errors=1)".
    let ran = output.lines().find_map(|line| {
        let count = line.strip_prefix("Ran ")?.split_once(" test")?.0;
        count.parse::<f64>().ok()
    });
    if let Some(all) = ran {
        let failed = output
            .lines()
            .find_map(|line| line.strip_prefix("FAILED ("));
        let counts = failed.unwrap_or_default().trim_end_matches(')').split(", ");
        let counts = counts.filter_map(|part| {
            let (what, count) = part.split_once('=')?;
            let is_bad = matches!(what, "failures" | "errors");
            is_bad.then(|| count.parse::<f64>().ok()).flatten()
        });
        return share(all - counts.sum::<f64>(), all);
    }
    // Node.js: "# pass 5" and "# fail 2", or the same with another mark.
    let node = |what: &str| {
        let mut counts = output.lines().filter_map(|line| {
            let line = line.strip_prefix(['#', 'ℹ'])?.trim();
            line.strip_prefix(what)?.trim().parse::<f64>().ok()
        });
        counts.next()
    };
    if let (Some(all), Some(passed)) = (node("tests "), node("pass ")) {
        return share(passed, all);
    }
    // Go with -v: "=== RUN   TestName" and "--- PASS: TestName (0.00s)". Parts have a slash.
    let go = |start: &str| {
        let lines = output.lines().filter_map(|line| line.strip_prefix(start));
        lines.filter(|name| !name.contains('/')).count() as f64
    };
    share(go("--- PASS: "), go("=== RUN "))
}

/// In percent: of the tasks, or of the runs if each task ran several times.
fn pass_rate(outcomes: &[EvalTaskOutcome], repeated: bool) -> f64 {
    let passed: Vec<bool> = match repeated {
        true => outcomes
            .iter()
            .flat_map(|o| o.tries.iter().filter(|t| !t.unavailable).map(|t| t.passed))
            .collect(),
        false => outcomes.iter().map(|o| o.passed).collect(),
    };
    100.0 * passed.iter().filter(|p| **p).count() as f64 / passed.len().max(1) as f64
}

fn digest(task: &EvalTask) -> String {
    let text = serde_json::to_vec(task).unwrap_or_default();
    crate::plugins::sha256_hex(&text)[..16].to_string()
}

pub fn format_eval_report(report: &EvalSuiteReport) -> String {
    let mut out = String::from("Multi-Model Executable Coding Eval Leaderboard\n");
    out.push_str(&format!("{}\n", "=".repeat(118)));
    let k_label = report
        .rows
        .first()
        .map(|r| match r.repeated {
            true => "ALWAYS".into(),
            false => format!("PASS@{}", r.attempts_k),
        })
        .unwrap_or_else(|| "PASS@1".into());
    out.push_str(&format!(
        "{:<22} {:>7} {:>8} {:>7} {:>9} {:>9} {:>10} {:>8} {:>9} {:>6} {:>8}\n",
        "MODEL",
        k_label,
        "RATE%",
        "SCORE%",
        "WALL_MS",
        "STEP_MS",
        "IN_TOK",
        "OUT_TOK",
        "COST_USD",
        "STEPS",
        "RSS_MB"
    ));
    out.push_str(&format!("{}\n", "-".repeat(118)));
    for r in &report.rows {
        out.push_str(&format!(
            "{:<22} {:>4}/{:<2} {:>7.1}% {:>6.1}% {:>9.1} {:>9.1} {:>10} {:>8} {:>9.4} {:>6} {:>8.2}\n",
            r.model,
            r.tasks_passed,
            r.tasks_total,
            r.pass_rate_pct,
            r.score_pct,
            r.total_wall_ms,
            r.avg_ttft_ms,
            r.input_tokens,
            r.output_tokens,
            r.est_cost_usd,
            r.steps,
            r.peak_rss_mb
        ));
    }
    for r in &report.rows {
        out.push_str(&format!("{}, by task:\n", r.model));
        for t in &r.task_outcomes {
            let counted: Vec<&EvalTry> = t.tries.iter().filter(|t| !t.unavailable).collect();
            let passed = counted.iter().filter(|t| t.passed).count();
            let scores: f64 = counted.iter().filter_map(|t| t.score).sum();
            let sum = |of: fn(&EvalTry) -> usize| t.tries.iter().map(of).sum::<usize>();
            let mut notes = Vec::new();
            for (count, what) in [
                (sum(|t| t.failed_calls), "failed calls"),
                (sum(|t| t.compactions), "compactions"),
                (sum(|t| t.subagents), "subagents"),
                (t.checks_failed, "failed checks of edits"),
            ] {
                if count > 0 {
                    notes.push(format!("{count} {what}"));
                }
            }
            let left_out = t.tries.len() - counted.len();
            if left_out > 0 {
                notes.push(format!(
                    "{left_out} not counted, the provider was not available"
                ));
            }
            out.push_str(&format!(
                "  {:<28} passed {passed}/{}, score {:>3.0}%, {} steps, {} calls{}{}\n",
                t.id,
                counted.len(),
                100.0 * scores / counted.len().max(1) as f64,
                t.steps,
                sum(|t| t.tool_calls),
                if notes.is_empty() { "" } else { ", " },
                notes.join(", ")
            ));
        }
    }
    for r in &report.rows {
        for t in &r.task_outcomes {
            if let Some(error) = &t.error {
                out.push_str(&format!("{} on {} broke off: {error}\n", r.model, t.id));
            }
        }
    }
    if let Some(row) = report.rows.first().filter(|r| !r.skipped.is_empty()) {
        out.push_str(&format!(
            "Skipped, because this machine cannot run them: {}\n",
            row.skipped.join(", ")
        ));
    }
    out
}

/// Renders the eval leaderboard + per-task breakdown as GitHub-Flavored Markdown (`--report-md`).
pub fn format_eval_markdown(report: &EvalSuiteReport) -> String {
    let mut out = String::from("# Coding Agent Harness Eval Leaderboard\n\n");
    out.push_str("| Model | Pass | Rate | Score | Wall (ms) | Avg Step (ms) | Input Tok | Output Tok | Est. Cost (USD) | Peak RSS (MiB) |\n");
    out.push_str("| :--- | :---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");
    for r in &report.rows {
        out.push_str(&format!(
            "| `{}` | {}/{} (k={}) | {:.1}% | {:.1}% | {:.1} | {:.1} | {} | {} | ${:.4} | {:.2} |\n",
            r.model,
            r.tasks_passed,
            r.tasks_total,
            r.attempts_k,
            r.pass_rate_pct,
            r.score_pct,
            r.total_wall_ms,
            r.avg_ttft_ms,
            r.input_tokens,
            r.output_tokens,
            r.est_cost_usd,
            r.peak_rss_mb
        ));
    }
    out.push_str("\n## Per-Task Outcomes\n\n");
    for r in &report.rows {
        out.push_str(&format!("### `{}`\n\n", r.model));
        out.push_str("| Task | Status | Attempts | Steps | Wall (ms) | Input Tok | Output Tok | Cost (USD) |\n");
        out.push_str("| :--- | :---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");
        for id in &r.skipped {
            out.push_str(&format!("| `{id}` | SKIPPED | | | | | | |\n"));
        }
        for t in &r.task_outcomes {
            let status = if t.passed { "PASS" } else { "FAIL" };
            out.push_str(&format!(
                "| `{}` | {} | {} | {} | {:.1} | {} | {} | ${:.4} |\n",
                t.id,
                status,
                t.attempts_used,
                t.steps,
                t.wall_ms,
                t.input_tokens,
                t.output_tokens,
                t.est_cost_usd
            ));
        }
        out.push('\n');
    }
    out
}

pub fn assert_eval_passed(report: &EvalSuiteReport) -> Result<()> {
    for r in &report.rows {
        if r.task_outcomes.is_empty() {
            bail!("eval ran no tasks for {}", r.model);
        }
        if r.tasks_passed < r.tasks_total {
            bail!(
                "eval failed for {}: {}/{} passed",
                r.model,
                r.tasks_passed,
                r.tasks_total
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scores_are_read_from_what_tests_print() {
        for (output, score) in [
            ("a: wrong\nscore: 3/4\n", Some(0.75)),
            ("score: 0/0", None),
            ("Ran 8 tests in 0.1s\n\nFAILED (failures=1, errors=1, skipped=3)", Some(0.75)),
            ("Ran 1 test in 0.1s\n\nOK", Some(1.0)),
            ("ℹ tests 5\nℹ suites 0\nℹ pass 4\nℹ fail 1", Some(0.8)),
            ("# tests 5\n# pass 0\n# fail 5", Some(0.0)),
            (
                "=== RUN   TestA\n=== RUN   TestA/one\n--- PASS: TestA (0.00s)\n=== RUN   TestB\npanic: x",
                Some(0.5),
            ),
            ("syntax error", None),
            ("", None),
        ] {
            assert_eq!(score_in(output), score, "{output}");
        }
    }
}
