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

#[test]
fn async_code_and_promises_work() {
    returns(
        "async function f(p) { return p + 1 }
         const g = async (p) => { return await f(p) };
         const h = async p => p * 2;
         const k = async function () { return 7 };
         const all = await Promise.all([1, 2].map(async (n) => await g(n)));
         const settled = await Promise.allSettled([f(1)]);
         return [all, await h(4), await k(), settled[0].value, await Promise.resolve(3)];",
        json!([[2, 3], 8, 7, 2, 3]),
    );
    returns("const async = 2; return async * 2;", json!(4));
}

#[test]
fn errors_sets_and_maps_work() {
    returns(
        "try { throw new TypeError('bad') } catch (e) { return [e.message, 'got: ' + e, e.includes('a')] }",
        json!(["bad", "got: bad", true]),
    );
    returns(
        "const s = new Set([1, 1, 2]); s.add(3).add(3); s.delete(1);
         const seen = []; for (const x of s) { seen.push(x) }
         return [s.size, s.has(2), s.has('2'), [...s], seen, Array.from(s).length, s];",
        json!([2, true, false, [2, 3], [2, 3], 2, [2, 3]]),
    );
    returns(
        "const m = new Map([['a', 1]]); m.set('b', 2).set('a', 5);
         const out = []; for (const [k, v] of m) { out.push(k + v) }
         m.forEach((v, k) => { out.push(k) });
         return [m.size, m.get('a'), m.get('zz') ?? null, out, [...m.keys()], [...m.values()], m];",
        json!([2, 5, null, ["a5", "b2", "a", "b"], ["a", "b"], [5, 2], {"a": 5, "b": 2}]),
    );
    fails("const s = new Set(); s.add(s); return s;", "circular");
    fails("return new Foo();", "Foo");
}

#[test]
fn switch_falls_through_like_javascript() {
    let script = |v: &str| {
        format!(
            "const out = []; for (const x of [{v}]) {{
               switch (x) {{
                 case 1: out.push('one'); break;
                 case 2: out.push('two');
                 case 3: {{ out.push('three'); break; }}
                 default: out.push('other'); continue;
                 case 'last': return 'returned';
               }}
               out.push('after');
             }} return out;"
        )
    };
    returns(
        &script("1, 2"),
        json!(["one", "after", "two", "three", "after"]),
    );
    returns(&script("9"), json!(["other"]));
    returns(&script("'last'"), json!("returned"));
    returns("const o = { case: 1 }; return o.case;", json!(1));
}

#[test]
fn parameters_take_defaults_patterns_and_rest() {
    returns(
        "function f(a, b = a + 1, ...rest) { return [a, b, rest] }
         const g = ({ x, y = 5, z: { q } = { q: 6 } }, [first, , third] = [1, 2, 3]) => [x, y, q, first, third];
         const { a, ...others } = { a: 1, b: 2, c: 3 };
         const [head, ...tail] = [1, 2, 3];
         return [f(1), f(1, 2, 3, 4), g({ x: 4 }), others, tail,
                 [{ n: 1 }].map(({ n }) => n), [1].map((v, i) => i), ((x: number = 2): number => x)()];",
        json!([[1, 2, []], [1, 2, [3, 4]], [4, 5, 6, 1, 3], {"b": 2, "c": 3}, [2, 3], [1], [0], 2]),
    );
    returns("const a = 1; return a ? (a) : 2;", json!(1));
    // Neither may take exponential time to parse.
    let nested = |open: &str, close: &str| format!("{}1{};", open.repeat(100), close.repeat(100));
    let _ = exec(&nested("(a = ", ")"));
    let _ = exec(&nested("(a = ", ") => 1"));
}

#[test]
fn common_array_and_math_methods_work() {
    returns(
        "const out = []; for (const [i, v] of ['a', 'b'].entries()) { out.push(i + v) }
         const a = [1, 2, 3, 4]; const cut = a.splice(1, 2, 9);
         return [out, a, cut, a.at(-1), a.shift(), a.unshift(7), a, [1, 2].flatMap((x) => [x, x]),
                 [5, 6].findIndex((x) => x > 5), Math.round(2.5), Math.trunc(-1.5), Math.pow(2, 3),
                 Array.from({ length: 3 }, (_, i) => i)];",
        json!([
            ["0a", "1b"],
            [7, 9, 4],
            [2, 3],
            4,
            1,
            3,
            [7, 9, 4],
            [1, 1, 2, 2],
            1,
            3,
            -1,
            8,
            [0, 1, 2]
        ]),
    );
}

#[test]
fn missing_features_say_what_to_use_instead() {
    for code in [
        "const fs = require('fs');",
        "import fs from 'fs';",
        "fetch('https://example.com');",
        "process.exit(1);",
    ] {
        fails(code, "tools.");
    }
}

#[test]
fn several_declarations_and_loops_without_braces_work() {
    returns(
        "let a, b = 2, {c, d = 4} = {c: 3}, e = b + d;
         const rows = [];
         for (let i = 0, n = 3; i < n; i++) rows.push(i);
         for (const r of [7, 8]) if (r > 7) rows.push(r); else continue;
         while (rows.length < 5) rows.push(9);
         return [a, b, c, d, e, rows];",
        json!([null, 2, 3, 4, 6, [0, 1, 2, 8, 9]]),
    );
}
