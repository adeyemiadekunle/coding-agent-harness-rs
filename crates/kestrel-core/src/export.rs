//! A conversation as a Markdown document, for people to read.

use crate::types::{ContentPart, Message, Role};

/// The output of one call that is worth showing. The rest is left out.
const SHOWN_OUTPUT: usize = 4_000;

/// The document. `details` are lines such as the model, and `user` gives what the user wrote in a
/// message, or `None` if a program added it.
pub fn to_markdown(
    title: &str,
    details: &[(&str, String)],
    messages: &[Message],
    user: impl Fn(&Message) -> Option<String>,
) -> String {
    let mut out = format!("# {}\n", one_line(title));
    if !details.is_empty() {
        out.push('\n');
    }
    for (name, value) in details {
        out.push_str(&format!("- {name}: {}\n", one_line(value)));
    }
    let mut speaker = None;
    let mut say = |out: &mut String, who: &'static str, text: &str| {
        // One heading for a turn, however many messages the model needed for it.
        if speaker != Some(who) || who == "You" {
            out.push_str(&format!("\n## {who}\n"));
        }
        speaker = Some(who);
        out.push_str(&format!("\n{}\n", text.trim()));
    };
    for (at, message) in messages.iter().enumerate() {
        match message.role {
            Role::User => {
                let text = user(message).filter(|text| !text.trim().is_empty());
                if let Some(text) = text {
                    say(&mut out, "You", &text);
                }
            }
            Role::Assistant => {
                let text = message.text_content();
                if !text.trim().is_empty() {
                    say(&mut out, "Kestrel", &text);
                }
                for call in message.tool_calls() {
                    let results = messages[at + 1..]
                        .iter()
                        .take_while(|m| m.role == Role::Tool)
                        .flat_map(|m| &m.parts);
                    let result = results.filter_map(|part| match part {
                        ContentPart::ToolResult(result) if result.tool_call_id == call.id => {
                            Some(result)
                        }
                        _ => None,
                    });
                    let result = result.take(1).next();
                    let mut shown = fenced(&arguments(&call.arguments));
                    let mut mark = "";
                    if let Some(result) = result {
                        shown.push_str(&format!("\n{}", fenced(&shortened(&result.content))));
                        if result.is_error {
                            mark = " (failed)";
                        }
                    }
                    let about = about(&call.arguments);
                    let summary = escaped(&format!("{}{about}{mark}", call.name));
                    say(
                        &mut out,
                        "Kestrel",
                        &format!("<details><summary>{summary}</summary>\n\n{shown}\n</details>"),
                    );
                }
            }
            Role::System | Role::Tool => {}
        }
    }
    out
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn escaped(text: &str) -> String {
    let text = one_line(text);
    let text = text.replace('&', "&amp;").replace('<', "&lt;");
    text.replace('>', "&gt;")
}

/// The one argument that says what a call is about.
fn about(arguments: &serde_json::Value) -> String {
    let names = ["command", "path", "pattern", "query", "url", "name"];
    let found = names.iter().find_map(|name| arguments[*name].as_str());
    let Some(found) = found else {
        return String::new();
    };
    let line = found.lines().next().unwrap_or_default();
    let short: String = line.chars().take(100).collect();
    let more = if short.len() < found.len() { "…" } else { "" };
    format!(": {short}{more}")
}

/// Texts as they are, as JSON would put each on one line.
fn arguments(arguments: &serde_json::Value) -> String {
    let Some(all) = arguments.as_object() else {
        return arguments.to_string();
    };
    let lines = all.iter().map(|(name, value)| match value.as_str() {
        Some(text) if text.contains('\n') => format!("{name}:\n{text}"),
        Some(text) => format!("{name}: {text}"),
        None => format!("{name}: {value}"),
    });
    lines.collect::<Vec<_>>().join("\n")
}

fn shortened(text: &str) -> String {
    if text.len() <= SHOWN_OUTPUT {
        return text.to_string();
    }
    let end = text.floor_char_boundary(SHOWN_OUTPUT);
    let left = text.len() - end;
    format!("{}\n[... {left} more bytes]", &text[..end])
}

/// A block of code that nothing in the text can end.
fn fenced(text: &str) -> String {
    let runs = text.split(|c| c != '`').map(str::len);
    let fence = "`".repeat(runs.max().unwrap_or(0).max(2) + 1);
    format!("{fence}\n{}\n{fence}\n", text.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ToolCall;

    #[test]
    fn a_conversation_becomes_a_document() {
        let call = ToolCall {
            id: "1".into(),
            name: "bash".into(),
            arguments: serde_json::json!({ "command": "cat <a>\nls" }),
            ..Default::default()
        };
        let messages = [
            Message::system("secret rules"),
            Message::user("Look at\nthis"),
            Message {
                role: Role::Assistant,
                parts: vec![ContentPart::text("I look."), ContentPart::ToolCall(call)],
            },
            Message::tool_result("1", "bash", "```\nhi\n```", true),
            Message::user("[harness] more"),
            Message::assistant_text("Done."),
        ];
        let user = |m: &Message| {
            let text = m.text_content();
            (!text.starts_with("[harness")).then_some(text)
        };
        let details = [("Model", "some/model".to_string())];
        assert_eq!(
            to_markdown("Look at\nthis", &details, &messages, user),
            "# Look at this\n\n- Model: some/model\n\n## You\n\nLook at\nthis\n\n## Kestrel\n\n\
             I look.\n\n<details><summary>bash: cat &lt;a&gt;… (failed)</summary>\n\n\
             ```\ncommand:\ncat <a>\nls\n```\n\n````\n```\nhi\n```\n````\n\n</details>\n\nDone.\n"
        );
        let long = shortened(&"é".repeat(SHOWN_OUTPUT));
        assert!(long.ends_with("[... 4000 more bytes]"), "{long}");
    }
}
