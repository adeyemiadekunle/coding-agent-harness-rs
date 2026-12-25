use crate::llm::types::ToolDefinition;
use crate::policy::{visible, Question};
use crate::tools::{Tool, ToolContext, ToolOutput};
use serde_json::{json, Value};

pub(crate) const ASK_USER: &str = "ask_user";

/// Lets the user decide something during a turn. The agent only offers it if somebody can answer.
pub struct AskUserTool;

impl Tool for AskUserTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: ASK_USER.into(),
            description: "Ask the user to choose, and wait for the answer. Only for a decision that is theirs and changes what you do, such as which of two behaviours they want. Not for what you can find out yourself, for small choices with a usual answer, or for permission to go on.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "question": { "type": "string", "description": "One question that makes sense on its own" },
                    "options": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 2,
                        "maxItems": 6,
                        "description": "Short answers to choose from, the one you recommend first. The user may write another"
                    }
                },
                "required": ["question", "options"]
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn runs_alongside(&self, _args: &Value, _ctx: &ToolContext) -> bool {
        false
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        // What the user sees must not be able to change the terminal.
        let text = visible(args["question"].as_str().unwrap_or_default().trim());
        let mut options: Vec<String> = Vec::new();
        for option in args["options"].as_array().into_iter().flatten() {
            let words = option.as_str().unwrap_or_default().split_whitespace();
            let option = visible(&words.collect::<Vec<_>>().join(" "));
            if !option.is_empty() && !options.contains(&option) {
                options.push(option);
            }
        }
        if text.is_empty() || !(2..=6).contains(&options.len()) {
            return ToolOutput::err("ask_user needs a `question` and 2 to 6 different `options`");
        }
        let is_long = |text: &str, most| text.chars().count() > most;
        if is_long(&text, 1000) || options.iter().any(|option| is_long(option, 200)) {
            return ToolOutput::err(
                "too long: the question may have 1000 characters, and each option 200",
            );
        }
        let approval = &ctx.policy.approval;
        if !approval.can_answer() {
            return ToolOutput::err("there is nobody to ask here, so decide yourself");
        }
        match approval.ask(&Question::new(text, options)) {
            Some(answer) => ToolOutput::ok(format!("The user answered: {answer}")),
            None => ToolOutput::ok(
                "The user gave no answer. Do what is safest and easiest to undo, and say in your \
                 report what you decided.",
            ),
        }
    }
}
