//! What a script can rely on: exact files, visible failures, fair time limits, useful errors.

use kestrel::agent::{AgentConfig, AgentHarness};
use kestrel::codemode::tool_search::ToolCatalog;
use kestrel::codemode::vm::{CodeModeVm, VmLimits};
use kestrel::llm::types::{ContentPart, ToolDefinition};
use kestrel::llm::{ClientOptions, LlmClient};
use kestrel::policy::{PermissionMode, WorkspacePolicy};
use kestrel::tools::{Tool, ToolContext, ToolOutput};
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

fn harness(dir: &Path) -> AgentHarness {
    let policy = WorkspacePolicy::new(dir.into(), PermissionMode::WorkspaceWrite).unwrap();
    let client = LlmClient::from_spec("mock://demo", ClientOptions::default());
    AgentHarness::new(client.into(), policy, AgentConfig::default())
}

fn exec(dir: &Path, code: &str) -> ToolOutput {
    harness(dir).execute_code(json!({ "code": code }))
}

#[test]
fn a_file_read_and_written_back_stays_the_same() {
    let dir = TempDir::new().unwrap();
    let long: String = (0..2_000).map(|n| format!("row {n}\n")).collect();
    for text in [
        long.as_str(),
        "a\r\nb\r\n",
        "no newline at the end",
        "",
        "é\n\n",
    ] {
        std::fs::write(dir.path().join("a.txt"), text).unwrap();
        for read in [
            "tools.read_file({path: 'a.txt'})",
            "parallel([{tool: 'read_file', args: {path: 'a.txt'}}])[0]",
        ] {
            let script = format!(
                "const r = {read}; tools.write_file({{path: 'b.txt', content: r.content}});"
            );
            let out = exec(dir.path(), &script);
            assert!(!out.is_error, "{}", out.content);
            let copy = std::fs::read_to_string(dir.path().join("b.txt")).unwrap();
            assert!(
                copy == text,
                "{read} changed {:?}",
                &text[..text.len().min(20)]
            );
        }
    }

    std::fs::write(dir.path().join("a.txt"), "1\r\n2\r\n3\r\n4").unwrap();
    let part = "return tools.read_file({path: 'a.txt', start_line: 2, end_line: 3}).content;";
    let out = exec(dir.path(), part);
    assert!(out.content.contains(r#""2\r\n3\r\n""#), "{}", out.content);

    std::fs::write(dir.path().join("a.txt"), "x".repeat(9_000_000)).unwrap();
    let out = exec(dir.path(), "return tools.read_file({path: 'a.txt'}).ok;");
    assert!(
        out.content.contains("more than a script can hold"),
        "{}",
        out.content
    );

    // Text that cannot be given exactly is refused, so that it cannot be written back changed.
    std::fs::write(dir.path().join("a.txt"), b"caf\xe9\n").unwrap();
    let out = exec(dir.path(), "return tools.read_file({path: 'a.txt'}).ok;");
    assert!(out.content.contains("not UTF-8"), "{}", out.content);

    // Outside a script the model still sees line numbers.
    std::fs::write(dir.path().join("a.txt"), "x\n").unwrap();
    let out = harness(dir.path()).execute_tool("read_file", json!({ "path": "a.txt" }));
    assert_eq!(out.content, "   1 | x\n");
}

#[test]
fn failed_tool_calls_are_always_reported() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x\n").unwrap();
    let out = exec(
        dir.path(),
        "tools.edit_file({path: 'a.txt', old_string: 'missing', new_string: 'y'});
         parallel([{tool: 'read_file', args: {path: 'nope.txt'}}]);
         console.log('all edits done');",
    );
    let text = &out.content;
    assert!(text.contains("2 tool call(s) failed"), "{text}");
    assert!(text.contains("edit_file: old_string not found"), "{text}");
    assert!(
        text.contains("read_file: ") && text.contains("nope.txt"),
        "{text}"
    );
    let out = exec(dir.path(), "return tools.read_file({path: 'a.txt'}).ok;");
    assert!(!out.content.contains("failed"), "{}", out.content);
}

#[test]
fn time_spent_in_tools_does_not_use_up_the_script_limit() {
    let dir = TempDir::new().unwrap();
    let ctx = harness(dir.path()).make_tool_context();
    let limits = VmLimits {
        timeout: Duration::from_millis(700),
        ..VmLimits::default()
    };
    let script = "const r = tools.bash({command: 'sleep 1; echo built'});
                  let n = 0; for (let i = 0; i < 300; i++) { n += i } return r.content;";
    let report = CodeModeVm::execute(script, &ctx, limits.clone()).unwrap();
    assert!(report.return_value.to_string().contains("built"));

    let limits = VmLimits {
        max_steps: usize::MAX,
        ..limits
    };
    let err = CodeModeVm::execute("while (true) {}", &ctx, limits).unwrap_err();
    assert!(err.to_string().contains("timed out"), "{err}");
}

#[test]
fn errors_name_the_line_and_keep_the_logs() {
    let dir = TempDir::new().unwrap();
    let script = "const f = (x) => {\n  return x + 1;\n};\nconsole.log('found 3 files');\n\
                  tools.read_file({path: 'nope.txt'});\nconst a = f(1) + missing;\nreturn a;";
    let out = exec(dir.path(), script);
    assert!(out.is_error);
    for part in [
        "line 6: missing is not defined",
        "found 3 files",
        "nope.txt",
    ] {
        assert!(out.content.contains(part), "{part}: {}", out.content);
    }
    // A caught error is only its own message.
    let script = "\ntry { throw new Error('boom') } catch (e) { return [e.message, `${e}`] }";
    let out = exec(dir.path(), script);
    assert!(!out.content.contains("line"), "{}", out.content);
}

#[test]
fn a_wrong_field_of_a_tool_result_is_an_error() {
    let dir = TempDir::new().unwrap();
    let out = exec(dir.path(), "return tools.list_dir({}).stdout;");
    assert!(
        out.is_error && out.content.contains(".content"),
        "{}",
        out.content
    );
    let script = "const r = tools.read_file({path: 'x'}); return [r.error == r.content, r?.ok];";
    let out = exec(dir.path(), script);
    assert!(out.content.contains("true,\n  false"), "{}", out.content);
}

#[test]
fn images_read_by_a_script_reach_the_model() {
    let dir = TempDir::new().unwrap();
    let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0....\0\0\0\0IEND\xaeB`\x82";
    std::fs::write(dir.path().join("p.png"), png).unwrap();
    for script in [
        "tools.read_file({path: 'p.png'});",
        "parallel([{tool: 'read_file', args: {path: 'p.png'}}]);",
    ] {
        let out = exec(dir.path(), script);
        assert!(!out.is_error, "{}", out.content);
        assert!(
            matches!(out.extra_parts[..], [ContentPart::Image { .. }]),
            "{script}"
        );
    }
}

#[test]
fn a_replacement_for_read_file_is_used_by_scripts() {
    struct Remote;
    impl Tool for Remote {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "read_file".into(),
                description: "Reads from elsewhere".into(),
                parameters: json!({ "type": "object" }),
            }
        }
        fn execute(&self, _: serde_json::Value, _: &ToolContext) -> ToolOutput {
            ToolOutput::ok("remote text")
        }
    }
    let dir = TempDir::new().unwrap();
    let mut ctx = harness(dir.path()).make_tool_context();
    ctx.catalog = Some(Arc::new(ToolCatalog::build(vec![(
        Arc::new(Remote),
        false,
    )])));
    let script = "return tools.read_file({path: 'a'}).content;";
    let report = CodeModeVm::execute(script, &ctx, VmLimits::default()).unwrap();
    assert_eq!(report.return_value, "remote text");
}

#[test]
fn numbers_and_booleans_sent_as_text_are_understood() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("a.txt");
    std::fs::write(&file, "x\nx\n5\n").unwrap();
    let h = harness(dir.path());
    let edit = |new: &str, all: &str| {
        let args =
            json!({ "path": "a.txt", "old_string": "x", "new_string": new, "replace_all": all });
        h.execute_tool("edit_file", args)
    };
    assert!(edit("y", "false").is_error);
    let out = edit("true", "True");
    assert!(!out.is_error, "{}", out.content);
    // Text stays text, even when it looks like something else.
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "true\ntrue\n5\n");
    let args = json!({ "path": "a.txt", "start_line": "3", "end_line": "3" });
    assert_eq!(h.execute_tool("read_file", args).content, "   3 | 5\n");
}

#[test]
fn arguments_written_the_python_way_work_or_say_what_to_do() {
    let dir = TempDir::new().unwrap();
    let out = exec(
        dir.path(),
        "const text = 'b = 1'; let path = 'keep';
         const r = tools.write_file(path='a.txt', content=text + '!');
         return [r.ok, path, tools.read_file(path='a.txt').content];",
    );
    assert!(out.content.contains("true"), "{}", out.content);
    assert!(out.content.contains("\"keep\""), "{}", out.content);
    assert!(out.content.contains("b = 1!"), "{}", out.content);

    for call in [
        "tools.write_file('b.txt', 'x')",
        "tools.write_file(['b.txt', 'x'])",
        "parallel([{tool: 'write_file', args: 'b.txt'}])[0]",
    ] {
        let out = exec(dir.path(), &format!("return {call}.content;"));
        let hint = "write_file({path: ..., content: ...})";
        assert!(out.content.contains(hint), "{call}: {}", out.content);
        assert!(!dir.path().join("b.txt").exists());
    }

    // Without arguments a tool still runs, and assigning is still allowed elsewhere.
    let out = exec(dir.path(), "return tools.list_dir().ok;");
    assert!(out.content.contains("true"), "{}", out.content);
    let out = exec(dir.path(), "let a, n = 0; const make = () => { n += 1; return [1]; }; make().includes(a = 5); return 'n' + n + 'a' + a;");
    assert!(out.content.contains("n1a5"), "{}", out.content);

    // A whole script in Python gets told, one in JavaScript that merely contains some does not.
    let python = "import os\nfor root, dirs in os.walk('.'):\n    print(root)";
    let out = exec(dir.path(), python);
    assert!(
        out.content.contains("scripts are JavaScript"),
        "{}",
        out.content
    );
    let out = exec(dir.path(), "const x = {a: 1};\nif (x.a) { nope(); }");
    assert!(
        out.is_error && !out.content.contains("Python"),
        "{}",
        out.content
    );
}
