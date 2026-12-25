use crate::agent::{AgentConfig, AgentHarness, CollectingEventSink, HarnessEvent};
use crate::bench::current_peak_rss_mb;
use crate::config::HarnessConfig;
use crate::context::estimate_messages_tokens;
use crate::llm::transport::LlmError;
use crate::llm::types::Role;
use crate::llm::LlmClient;
use crate::policy::{PermissionMode, WorkspacePolicy};
use crate::sandbox::build_sandboxed_command;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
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
            "GOCACHE=\"$PWD/.gocache\" go test ./...",
            ["go.mod", "pool.go", "pool_test.go", "retry.go"],
            ["hidden_test.go"]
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

/// Loads an evaluation suite by name (`default`, `real-repo`, `polyglot`, `all`), or from a `.toml`
/// or `.jsonl` file with `EvalTask` or SWE-bench records.
pub fn load_eval_suite(path: Option<&Path>) -> Result<Vec<EvalTask>> {
    match path {
        None => Ok(builtin_eval_tasks()),
        Some(p) => {
            if let Some(name) = p.to_str() {
                match name.trim().to_ascii_lowercase().as_str() {
                    "default" | "fast" => return Ok(builtin_eval_tasks()),
                    "real-repo" | "real_repo" | "repo" => return Ok(builtin_real_repo_eval_tasks()),
                    "polyglot" | "hard" => return Ok(builtin_polyglot_eval_tasks()),
                    "all" => {
                        let mut all = builtin_eval_tasks();
                        all.extend(builtin_real_repo_eval_tasks());
                        all.extend(builtin_polyglot_eval_tasks());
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
    progress: &dyn Fn(&str),
) -> EvalSuiteReport {
    let (attempts_k, repeated) = match runs {
        EvalRuns::UntilPassed(n) => (n.max(1), false),
        EvalRuns::Always(n) => (n.max(1), true),
    };
    let (tasks, skipped): (Vec<&EvalTask>, Vec<&EvalTask>) =
        tasks.iter().partition(|task| can_run(task));
    let skipped: Vec<String> = skipped.into_iter().map(|task| task.id.clone()).collect();
    let mut rows = Vec::new();

    for model_req in models {
        let mut passed = 0usize;
        let mut total_wall_ms = 0.0f64;
        let mut total_in = 0u64;
        let mut total_out = 0u64;
        let mut total_cost = 0.0f64;
        let mut ttfts = Vec::new();
        let mut outcomes = Vec::with_capacity(tasks.len());

        for task in &tasks {
            let mut task_passed = false;
            let mut attempts_used = 0usize;
            let mut task_wall_ms = 0.0f64;
            let mut task_steps = 0usize;
            let mut task_in_total = 0u64;
            let mut task_out_total = 0u64;
            let mut task_cost_total = 0.0f64;
            let mut checks_failed = 0usize;
            let mut error = None;
            let mut tries = Vec::new();

            for attempt in 1..=attempts_k {
                attempts_used = attempt;
                let dir = std::env::temp_dir().join(format!(
                    "harness-eval-{}-{}-a{}",
                    std::process::id(),
                    task.id,
                    attempt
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
                if task.init_git {
                    init_eval_git_repo(&dir);
                }

                let (resolved_spec, client_opts) =
                    config.resolve_model_and_options(model_req, None, None, None);
                let client = Arc::new(LlmClient::from_spec(&resolved_spec, client_opts));
                let Ok(policy) = WorkspacePolicy::new(dir.clone(), PermissionMode::WorkspaceWrite)
                else {
                    continue;
                };
                let cfg = AgentConfig {
                    stream: false,
                    max_steps: config.max_steps,
                    verify: config.verify,
                    verify_command: config.verify_command.clone(),
                    ..Default::default()
                };
                let mut harness = AgentHarness::new(client.clone(), policy.clone(), cfg);
                let sink = CollectingEventSink::default();

                let t0 = Instant::now();
                let run = harness.run_prompt(&task.prompt, Vec::new(), &sink);
                let run_ok = run.is_ok();
                let failure = run.err();
                let unavailable = failure.as_ref().is_some_and(|e| {
                    let mut causes = e.chain().filter_map(|c| c.downcast_ref::<LlmError>());
                    causes.any(LlmError::is_unavailable)
                });
                error = failure.map(|e| format!("{e:#}"));
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                task_wall_ms += elapsed_ms;

                // Measure effective input tokens if mock didn't populate usage.
                let mut task_in = harness.session.total_usage.input_tokens;
                if task_in == 0 {
                    let schema_tok =
                        crate::bench::estimate_tools_schema_tokens(&harness.tools.definitions());
                    let mut est = 0usize;
                    for idx in 0..harness.session.messages.len() {
                        if harness.session.messages[idx].role == Role::Assistant {
                            est += estimate_messages_tokens(&harness.session.messages[..idx])
                                + schema_tok;
                        }
                    }
                    task_in = est as u64;
                }
                let mut task_out = harness.session.total_usage.output_tokens;
                if task_out == 0 {
                    task_out = 60;
                }
                task_in_total += task_in;
                task_out_total += task_out;

                let mut usage_for_cost = harness.session.total_usage;
                usage_for_cost.input_tokens = task_in;
                usage_for_cost.output_tokens = task_out;
                // The session adds up its requests, some of which may have had another price.
                let attempt_cost = match harness.session.total_cost_usd {
                    cost if cost > 0.0 => cost,
                    _ => client.estimate_cost_usd(&usage_for_cost),
                };
                task_cost_total += attempt_cost;

                let step_count = sink
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|e| matches!(e, HarnessEvent::StepStarted { .. }))
                    .count()
                    .max(1);
                task_steps += step_count;
                checks_failed += sink
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|e| matches!(e, HarnessEvent::EditsChecked { passed: false, .. }))
                    .count();
                ttfts.push(elapsed_ms / step_count as f64);

                // Apply hidden post-run grading files ONLY AFTER the agent finishes!
                for (rel, content) in &task.hidden_files {
                    let full = dir.join(rel);
                    if let Some(parent) = full.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::write(&full, content);
                }

                let verify_cmd = task
                    .hidden_verify_cmd
                    .as_deref()
                    .unwrap_or(&task.verify_cmd);
                let verify_ok = if run_ok {
                    build_sandboxed_command(
                        verify_cmd,
                        &dir,
                        &dir,
                        policy.sandbox_mode,
                        &policy.sandbox_passthrough_env,
                    )
                    .and_then(|c| {
                        let limit = Duration::from_secs(300);
                        Ok(crate::process::run_captured(c, None, limit)?.success())
                    })
                    .unwrap_or(false)
                } else {
                    false
                };

                let _ = std::fs::remove_dir_all(&dir);
                progress(&format!(
                    "{model_req}, {}, run {attempt} of {attempts_k}: {} ({:.0}s)",
                    task.id,
                    match (verify_ok, unavailable) {
                        (true, _) => "passed",
                        (_, true) => "not counted, the provider was not available",
                        _ => "failed",
                    },
                    elapsed_ms / 1000.0
                ));
                tries.push(EvalTry {
                    passed: verify_ok,
                    unavailable,
                    wall_ms: elapsed_ms,
                    steps: step_count,
                    input_tokens: task_in,
                    output_tokens: task_out,
                    error: error.clone(),
                });
                if verify_ok && !repeated {
                    break;
                }
            }
            let mut counted = tries.iter().filter(|t| !t.unavailable).peekable();
            if repeated {
                // Reliable means every time.
                task_passed = counted.peek().is_some() && counted.all(|t| t.passed);
            } else {
                task_passed |= tries.iter().any(|t| t.passed);
            }

            if task_passed {
                passed += 1;
            }
            total_wall_ms += task_wall_ms;
            total_in += task_in_total;
            total_out += task_out_total;
            total_cost += task_cost_total;

            outcomes.push(EvalTaskOutcome {
                id: task.id.clone(),
                passed: task_passed,
                attempts_used,
                wall_ms: task_wall_ms,
                steps: task_steps,
                input_tokens: task_in_total,
                output_tokens: task_out_total,
                est_cost_usd: task_cost_total,
                checks_failed,
                error,
                tries,
                digest: digest(task),
            });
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
            tasks_passed: passed,
            tasks_total,
            pass_rate_pct: pass_rate(&outcomes, repeated),
            attempts_k,
            avg_ttft_ms,
            total_wall_ms,
            tokens_per_sec,
            input_tokens: total_in,
            output_tokens: total_out,
            est_cost_usd: total_cost,
            peak_rss_mb: current_peak_rss_mb(),
            steps: outcomes.iter().map(|o| o.steps).sum(),
            task_outcomes: outcomes,
            skipped: skipped.clone(),
            repeated,
        });
    }

    EvalSuiteReport { rows }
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
    out.push_str(&format!("{}\n", "=".repeat(110)));
    let k_label = report
        .rows
        .first()
        .map(|r| match r.repeated {
            true => "ALWAYS".into(),
            false => format!("PASS@{}", r.attempts_k),
        })
        .unwrap_or_else(|| "PASS@1".into());
    out.push_str(&format!(
        "{:<22} {:>7} {:>8} {:>9} {:>9} {:>10} {:>8} {:>9} {:>6} {:>8}\n",
        "MODEL",
        k_label,
        "RATE%",
        "WALL_MS",
        "TTFT_MS",
        "IN_TOK",
        "OUT_TOK",
        "COST_USD",
        "STEPS",
        "RSS_MB"
    ));
    out.push_str(&format!("{}\n", "-".repeat(110)));
    for r in &report.rows {
        out.push_str(&format!(
            "{:<22} {:>4}/{:<2} {:>7.1}% {:>9.1} {:>9.1} {:>10} {:>8} {:>9.4} {:>6} {:>8.2}\n",
            r.model,
            r.tasks_passed,
            r.tasks_total,
            r.pass_rate_pct,
            r.total_wall_ms,
            r.avg_ttft_ms,
            r.input_tokens,
            r.output_tokens,
            r.est_cost_usd,
            r.steps,
            r.peak_rss_mb
        ));
    }
    for r in report.rows.iter().filter(|r| r.repeated) {
        out.push_str(&format!(
            "{} passed, of {} runs each:\n",
            r.model, r.attempts_k
        ));
        for t in &r.task_outcomes {
            let passed = t.tries.iter().filter(|t| t.passed).count();
            let unavailable = t.tries.iter().filter(|t| t.unavailable).count();
            out.push_str(&format!("  {:<28} {passed}", t.id));
            if unavailable > 0 {
                out.push_str(&format!(
                    " ({unavailable} not counted, the provider was not available)"
                ));
            }
            out.push('\n');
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
    out.push_str("| Model | Pass | Rate | Wall (ms) | Avg TTFT (ms) | Input Tok | Output Tok | Est. Cost (USD) | Peak RSS (MiB) |\n");
    out.push_str("| :--- | :---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");
    for r in &report.rows {
        out.push_str(&format!(
            "| `{}` | {}/{} (k={}) | {:.1}% | {:.1} | {:.1} | {} | {} | ${:.4} | {:.2} |\n",
            r.model,
            r.tasks_passed,
            r.tasks_total,
            r.attempts_k,
            r.pass_rate_pct,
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
