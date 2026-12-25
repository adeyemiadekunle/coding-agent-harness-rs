//! What other programs rely on: the methods, addresses and events that the website describes.

use kestrel::agent::{HarnessEvent, TurnOutcome};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::process::Command;

const PAGE: &str = include_str!("../examples/wasm-vite/site/api.md");
const SERVER: &str = include_str!("../src/server.rs");

/// All parts of `text` between two marks that `is_wanted`.
fn between<'a>(
    text: &'a str,
    start: &str,
    end: char,
    is_wanted: impl Fn(&str) -> bool,
) -> BTreeSet<&'a str> {
    let parts = text.split(start).skip(1);
    let parts = parts.filter_map(|part| part.split(end).next());
    parts.filter(|part| is_wanted(part)).collect()
}

fn is_method(name: &str) -> bool {
    let of =
        |part: &str| !part.is_empty() && part.chars().all(|c| c.is_ascii_lowercase() || c == '_');
    matches!(name.split_once('.'), Some((group, name)) if of(group) && of(name))
}

#[test]
fn the_page_describes_every_method_and_address() {
    let code = SERVER.split("\n#[cfg(test)]").next().unwrap();
    let methods = between(code, "\"", '"', is_method);
    assert!(methods.len() > 28, "{methods:?}");
    let described = between(PAGE, "`", '`', is_method);
    assert_eq!(methods, described);

    let is_address = |name: &str| name.starts_with("/v1/") || name == "/health";
    let addresses = between(code, "\"", '"', is_address);
    let described = between(PAGE, "| `", '`', |name| name.contains(" /"));
    let described = described.iter().map(|name| name.split_once(' ').unwrap().1);
    assert_eq!(addresses, described.collect());
}

/// `kestrel run --json-events` and `harness/event` write these.
#[test]
fn events_keep_their_names_and_are_described() {
    let output = Command::new(env!("CARGO_BIN_EXE_kestrel"))
        .args(["run", "hello", "--model", "mock/echo", "--json-events"])
        .env("KESTREL_CREDENTIAL_STORE", "file")
        .current_dir(tempfile::TempDir::new().unwrap().keep())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let said = String::from_utf8(output.stdout).unwrap();
    let events: Vec<Value> = said
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}")))
        .collect();
    let last = events.last().unwrap();
    assert_eq!(last["type"], "turn_finished");
    assert_eq!(last["outcome"], "finished");
    for field in ["steps", "usage", "cost_usd", "session_id"] {
        assert!(!last[field].is_null(), "{field}: {last}");
    }
    assert!(events.iter().any(|e| e["type"] == "text_delta"));
    for event in &events {
        let kind = event["type"].as_str().unwrap();
        assert!(PAGE.contains(&format!("`{kind}`")), "{kind}");
    }

    let event = HarnessEvent::ReplyDiscarded;
    assert_eq!(json!(event), json!({ "type": "reply_discarded" }));
    assert_eq!(json!(TurnOutcome::StepLimit), json!("step_limit"));
}
