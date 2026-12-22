use coding_agent_harness::codemode::ExecutionMode;
use coding_agent_harness::config::HarnessConfig;
use coding_agent_harness::eval::{
    assert_eval_passed, builtin_real_repo_eval_tasks, format_eval_markdown, load_eval_suite,
    run_eval_suite_k,
};
use std::path::Path;
use tempfile::TempDir;

#[test]
fn real_repo_eval_pack_runs_hidden_grading_tests_and_exports_markdown() {
    let tasks = builtin_real_repo_eval_tasks();
    assert_eq!(tasks.len(), 4);
    assert!(tasks
        .iter()
        .all(|t| t.init_git && !t.hidden_files.is_empty()));

    let cfg = HarnessConfig::default();
    let report = run_eval_suite_k(
        &["mock://eval-solver".to_string()],
        &[ExecutionMode::Code, ExecutionMode::Classic],
        &tasks,
        &cfg,
        1,
    );
    assert_eval_passed(&report).unwrap();
    assert_eq!(report.rows.len(), 2);

    let code_row = &report.rows[0];
    let classic_row = &report.rows[1];
    assert_eq!(code_row.tasks_passed, 4);
    assert_eq!(classic_row.tasks_passed, 4);
    assert_eq!(code_row.task_outcomes.len(), 4);
    assert!(
        code_row.input_tokens < classic_row.input_tokens,
        "Code Mode ({}) should use fewer tokens than Classic ({})",
        code_row.input_tokens,
        classic_row.input_tokens
    );

    let md = format_eval_markdown(&report);
    assert!(md.contains("# Coding Agent Harness Eval Leaderboard"));
    assert!(md.contains("repo_rate_limiter_token_bucket"));
    assert!(md.contains("repo_semver_range_matcher"));
    assert!(md.contains("PASS"));
}

#[test]
fn load_eval_suite_supports_named_suites_and_swebench_jsonl() {
    let real_repo = load_eval_suite(Some(Path::new("real-repo"))).unwrap();
    assert_eq!(real_repo.len(), 4);
    let all = load_eval_suite(Some(Path::new("all"))).unwrap();
    assert_eq!(all.len(), 10);

    let tmp = TempDir::new().unwrap();
    let jsonl_path = tmp.path().join("swebench_sample.jsonl");
    std::fs::write(
        &jsonl_path,
        r#"{"instance_id":"demo__repo-1","problem_statement":"Fix greet() in lib.rs","files":{"lib.rs":"pub fn greet() -> &'static str { \"hi\" }\n"},"verify_cmd":"true"}"#,
    )
    .unwrap();
    let loaded = load_eval_suite(Some(&jsonl_path)).unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].id, "demo__repo-1");
    assert!(loaded[0].init_git);

    // Reject incomplete JSONL records missing verify_cmd or files (no silent bogus pass!)
    let bad_jsonl = tmp.path().join("bad_swebench.jsonl");
    std::fs::write(
        &bad_jsonl,
        r#"{"instance_id":"missing__verifier","problem_statement":"Fix something"}"#,
    )
    .unwrap();
    assert!(
        load_eval_suite(Some(&bad_jsonl)).is_err(),
        "JSONL record missing verify_cmd/files must be rejected"
    );
}
