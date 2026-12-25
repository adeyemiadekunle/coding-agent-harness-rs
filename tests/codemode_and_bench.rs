use kestrel::bench::{assert_slo_budgets, format_benchmark_report, run_benchmark_suite};
use kestrel::checkpoint::CheckpointManager;
use kestrel::codemode::tool::CodeExecuteTool;
use kestrel::codemode::tool_search::ToolCatalog;
use kestrel::codemode::vm::{CodeModeVm, VmLimits};
use kestrel::llm::types::ToolDefinition;
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use kestrel::tools::{Tool, ToolContext, ToolOutput, ToolRegistry};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

struct DummyTool(String, String);
impl Tool for DummyTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.0.clone(),
            description: self.1.clone(),
            parameters: json!({"type": "object", "properties": {"id": {"type": "string"}}}),
        }
    }
    fn execute(&self, _args: Value, _ctx: &ToolContext) -> ToolOutput {
        ToolOutput::ok("ok")
    }
}

fn make_ctx(dir: &TempDir) -> ToolContext {
    let policy =
        WorkspacePolicy::new(dir.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    let (_, catalog) = ToolRegistry::with_catalog(false, false, Vec::new());
    ToolContext {
        policy,
        checkpoints: Arc::new(CheckpointManager::new()),
        plan: Arc::new(Mutex::new(Vec::new())),
        subagent_runner: None,
        catalog: Some(catalog),
        vm_state: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
        memory: Arc::new(kestrel::memory::MemoryStore::new(dir.path())),
        lsp: Arc::new(kestrel::intel::lsp::LspManager::new(
            dir.path().to_path_buf(),
            Vec::new(),
        )),
        tasks: Arc::new(kestrel::tasks::BackgroundTaskManager::new(
            dir.path().to_path_buf(),
        )),
        browser: Default::default(),
        model: None,
        skills: Arc::new(kestrel::skills::SkillManager::empty()),
        depth: 0,
        max_depth: 1,
        line_numbers: Default::default(),
        folders: Default::default(),
        gate: Default::default(),
    }
}

#[test]
fn codemode_vm_language_features_and_parallel_tools() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("a.txt"), "line1\nERROR foo\nline3\n").unwrap();
    std::fs::write(tmp.path().join("b.txt"), "ok\nERROR bar\n").unwrap();
    let ctx = make_ctx(&tmp);

    let script = r#"
let files = await tools.glob_files({ pattern: "*.txt" });
let list = files.lines();
assert(list.length == 2, "expected 2 files");

let results = parallel([
  { tool: "read_file", args: { path: "a.txt" } },
  { tool: "read_file", args: { path: "b.txt" } }
]);

let errors = [];
for (let r of results) {
  for (let line of r.lines()) {
    if (line.includes("ERROR")) {
      errors.push(line.trim());
    }
  }
}

let msg = `found=${errors.length}`;
console.log(msg);
return { count: errors.length, msg: msg, first_ok: results[0].ok };
"#;

    let report = CodeModeVm::execute(script, &ctx, VmLimits::default()).unwrap();
    assert_eq!(report.tool_calls_executed, 3);
    assert_eq!(report.return_value["count"], 2);
    assert_eq!(report.return_value["msg"], "found=2");
    assert_eq!(report.return_value["first_ok"], true);
    assert_eq!(report.logs, vec!["found=2"]);
}

#[test]
fn codemode_vm_enforces_fuel_limit_on_infinite_loop() {
    let tmp = TempDir::new().unwrap();
    let ctx = make_ctx(&tmp);
    let limits = VmLimits {
        max_steps: 500,
        ..Default::default()
    };
    let err = CodeModeVm::execute("while (true) {}", &ctx, limits).unwrap_err();
    assert!(err.to_string().contains("fuel exhausted"));
}

#[test]
fn codemode_tool_atomic_rollback_and_dry_run_preview() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("keep.txt"), "original\n").unwrap();
    let ctx = make_ctx(&tmp);
    let tool = CodeExecuteTool;

    // 1. Atomic rollback when script throws after writing/creating files.
    let failing_script = r#"
tools.write_file({ path: "keep.txt", content: "mutated\n" });
tools.write_file({ path: "temp_created.txt", content: "should be deleted\n" });
assert(false, "abort mid-script");
"#;
    let err_out = tool.execute(json!({ "code": failing_script, "atomic": true }), &ctx);
    assert!(err_out.is_error);
    assert!(err_out
        .content
        .contains("atomic rollback: reverted 2 file(s)"));
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("keep.txt")).unwrap(),
        "original\n"
    );
    assert!(!tmp.path().join("temp_created.txt").exists());

    // 2. Dry-run previews diff and rolls back without polluting turn diff.
    let dry_script = r#"
tools.write_file({ path: "keep.txt", content: "updated\n" });
return "previewed";
"#;
    let dry_out = tool.execute(json!({ "code": dry_script, "dry_run": true }), &ctx);
    assert!(!dry_out.is_error);
    assert!(dry_out
        .content
        .contains("[dry_run: rolled back 1 file change(s)]"));
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("keep.txt")).unwrap(),
        "original\n"
    );
    assert!(ctx.checkpoints.diff_current_vs_last_turn().is_empty());
}

#[test]
fn tool_catalog_bm25_and_regex_discovery() {
    let mut tools: Vec<(Arc<dyn Tool>, bool)> = Vec::new();
    for i in 0..500 {
        let name = if i == 333 {
            "postgres_query_rows".to_string()
        } else {
            format!("service_action_{i}")
        };
        let desc = if i == 333 {
            "Execute SQL SELECT query against PostgreSQL database".to_string()
        } else {
            "Generic cloud service helper".to_string()
        };
        tools.push((Arc::new(DummyTool(name, desc)), true));
    }
    let catalog = ToolCatalog::build(tools);

    let bm25_hits = catalog.search("postgresql sql query", 3);
    assert_eq!(bm25_hits[0].name, "postgres_query_rows");

    let re_hits = catalog.search("regex:^postgres_.*", 3);
    assert_eq!(re_hits.len(), 1);
    assert_eq!(re_hits[0].name, "postgres_query_rows");
}

#[test]
fn benchmark_suite_meets_all_slo_budgets() {
    let report = run_benchmark_suite(20, 350, 85);
    let rendered = format_benchmark_report(&report);
    assert!(rendered.contains("multi_file_audit_20"));
    assert!(rendered.contains("log_triage_120kb"));
    assert!(rendered.contains("enterprise_250_mcp"));
    assert_slo_budgets(&report).unwrap();
}

#[test]
fn codemode_vm_v04_optional_chaining_for_of_destructuring_regex_and_builtins() {
    let tmp = TempDir::new().unwrap();
    let ctx = make_ctx(&tmp);

    let script = r#"
let data = { nested: { value: 21 }, missing: null };
let ok = data?.nested?.value;
let nope = data?.missing?.deep ?? 99;
let nopeIdx = data?.missing?.[0];
let nopeCall = data?.missing?.run();

let obj = { alpha: 10, beta: 20 };
let sum = 0;
let keys = [];
for (const [k, v] of Object.entries(obj)) {
  keys.push(k);
  sum += v;
}

let items = [{ id: "a", score: 2 }, { id: "b", score: 3 }];
let totalScore = 1;
for (const { score } of items) {
  totalScore *= score;
}
totalScore /= 2;

let dbl = function(x) { return x * 2; };
let mapped = [1, 2].map(dbl).concat([6, 8]);
let seen = [];
mapped.forEach((v, i) => { seen.push(`${i}:${v}`); });

let matches = "ERR-101 ok err-202".match(/err-\d+/gi);
let rebuilt = Object.fromEntries([["x", 1], ["y", 2]]);
let hex = parseInt("ff", 16);
let flt = parseFloat("3.25");
let bad = isNaN(parseInt("xyz", 10));

return {
  ok, nope, nopeIdx, nopeCall,
  sum, keys, totalScore,
  seen, matches, rebuilt,
  hex, flt, bad
};
"#;
    let rep = CodeModeVm::execute(script, &ctx, VmLimits::default()).unwrap();
    assert_eq!(rep.return_value["ok"], 21);
    assert_eq!(rep.return_value["nope"], 99);
    assert_eq!(rep.return_value["nopeIdx"], Value::Null);
    assert_eq!(rep.return_value["nopeCall"], Value::Null);
    assert_eq!(rep.return_value["sum"], 30);
    assert_eq!(rep.return_value["keys"], json!(["alpha", "beta"]));
    assert_eq!(rep.return_value["totalScore"], 3);
    assert_eq!(
        rep.return_value["seen"],
        json!(["0:2", "1:4", "2:6", "3:8"])
    );
    assert_eq!(rep.return_value["matches"], json!(["ERR-101", "err-202"]));
    assert_eq!(rep.return_value["rebuilt"], json!({"x": 1, "y": 2}));
    assert_eq!(rep.return_value["hex"], 255);
    assert_eq!(rep.return_value["flt"], 3.25);
    assert_eq!(rep.return_value["bad"], true);
}
