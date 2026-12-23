//! JavaScript semantics and resource limits of the Code Mode interpreter.

use kestrel::agent::{AgentConfig, AgentHarness};
use kestrel::llm::{ClientOptions, LlmClient};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use kestrel::tools::ToolOutput;
use serde_json::{json, Value};
use tempfile::TempDir;

fn exec(code: &str) -> ToolOutput {
    let tmp = TempDir::new().unwrap();
    let policy =
        WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
    AgentHarness::new(
        LlmClient::from_spec("mock://demo", ClientOptions::default()).into(),
        policy,
        AgentConfig::default(),
    )
    .execute_code(json!({ "code": code }))
}

#[track_caller]
fn returns(code: &str, expected: Value) {
    let out = exec(code);
    assert!(!out.is_error, "{code}\n{}", out.content);
    let body = out.content.split("return:\n").nth(1).unwrap_or_default();
    let body = body.split("\n\n[codemode:").next().unwrap();
    let got: Value = serde_json::from_str(body).unwrap_or_else(|e| panic!("{e}: {body}"));
    assert_eq!(got, expected, "{code}");
}

#[track_caller]
fn fails(code: &str, message: &str) {
    let out = exec(code);
    assert!(out.is_error, "expected an error, got: {}", out.content);
    assert!(out.content.contains(message), "{}", out.content);
}

#[test]
fn compound_assignment_updates_elements_and_properties() {
    returns(
        "const c={a:1}; c['a'] += 5; const a=[1,2]; a[0] += 5; a[2]=9; c.a++; return [c.a,a];",
        json!([7, [6, 2, 9]]),
    );
}

#[test]
fn literals_escapes_and_templates_follow_javascript() {
    returns(
        r#"return ["A|A", 0x10, 1e3, 1_000, `echo \${HOME}`, `${["}"].join("")}`];"#,
        json!(["A|A", 16, 1000, 1000, "echo ${HOME}", "}"]),
    );
    returns(
        r#"return [parseInt("12px"), parseInt("7.9"), Number(""), "ab".replace(/(a)/, "$1x")];"#,
        json!([12, 7, 0, "axb"]),
    );
}

#[test]
fn finally_runs_and_keyword_property_names_work() {
    returns(
        "let n = 0; const f = () => { try { return 1; } finally { n = 5; } }; const r = f(); return [r, n];",
        json!([1, 5]),
    );
    returns(
        "const o = { type: 'x', default: 2 }; return [o.type, o.default];",
        json!(["x", 2]),
    );
}

#[test]
fn self_mutation_does_not_panic() {
    returns(
        "const o={n:0}; o.f = () => { o.n = 1; return 1; }; o.f(); return o.n;",
        json!(1),
    );
    returns(
        "const o={a:1}; Object.assign(o,o); return o;",
        json!({"a": 1}),
    );
}

#[test]
fn hostile_programs_fail_with_an_error_instead_of_crashing() {
    fails("const o={}; o.me=o; return o;", "circular");
    fails(
        &format!("return {}1{};", "(".repeat(20_000), ")".repeat(20_000)),
        "nested too deeply",
    );
    fails(&format!("return {}1;", "1+".repeat(40_000)), "too long");
    fails(
        "let s='x'; for (let i=0;i<40;i++) { s = s + s; } return s.length;",
        "exceeds",
    );
    fails("const f = () => f(); return f();", "");
}

#[test]
fn a_script_cannot_catch_its_own_resource_limit() {
    let out = exec("while (true) { try { while (true) {} } catch (e) {} }");
    assert!(out.is_error, "{}", out.content);
}
