use crate::llm::types::ToolDefinition;
use crate::tools::{Tool, ToolContext, ToolOutput};
use kestrel_core::schema;
use serde_json::{json, Value};
use std::sync::Mutex;

pub(crate) const FINAL_ANSWER: &str = "final_answer";

/// Ends a turn whose answer has to be JSON of a certain shape. The agent only offers it then.
pub struct AnswerTool {
    schema: Value,
    given: Mutex<Option<Value>>,
}

impl AnswerTool {
    /// Fails if the schema cannot be used.
    pub fn new(schema: &Value) -> anyhow::Result<Self> {
        schema::check_schema(schema)
            .map_err(|why| anyhow::anyhow!("the schema for the answer cannot be used: {why}"))?;
        Ok(Self {
            schema: schema.clone(),
            given: Mutex::new(None),
        })
    }

    /// The arguments of a tool are always an object, so other answers go into one.
    fn is_wrapped(&self) -> bool {
        self.schema["type"] != "object"
    }

    /// Takes an answer that fits, and says what is wrong with one that does not.
    pub fn give(&self, answer: &Value) -> Result<(), String> {
        schema::check(&self.schema, answer)?;
        *self.given.lock().unwrap() = Some(answer.clone());
        Ok(())
    }

    /// Takes an answer that the model wrote instead of calling the tool.
    pub fn read(&self, text: &str) -> bool {
        let text = text.trim();
        let inner = text.strip_prefix("```").and_then(|t| t.strip_suffix("```"));
        let inner = inner.and_then(|t| t.split_once('\n')).map(|(_, t)| t);
        let answer = serde_json::from_str(inner.unwrap_or(text));
        // A sentence is no answer, even if any text would fit.
        answer.is_ok_and(|answer| self.give(&answer).is_ok())
    }

    pub fn given(&self) -> Option<Value> {
        self.given.lock().unwrap().clone()
    }

    /// For when the model has to go on after all.
    pub fn take_back(&self) {
        *self.given.lock().unwrap() = None;
    }
}

impl Tool for AnswerTool {
    fn definition(&self) -> ToolDefinition {
        let parameters = match self.is_wrapped() {
            false => self.schema.clone(),
            true => {
                // Its `$ref`s start at the root.
                let mut inner = self.schema.clone();
                let mut outer = json!({ "type": "object", "required": ["answer"] });
                for name in ["$defs", "definitions"] {
                    if let Some(defs) = inner.as_object_mut().and_then(|map| map.remove(name)) {
                        outer[name] = defs;
                    }
                }
                outer["properties"] = json!({ "answer": inner });
                outer
            }
        };
        ToolDefinition {
            name: FINAL_ANSWER.into(),
            description: "Give your final answer, which ends this task. Call it once, on its own, when everything else is done. A program reads the arguments, so what you write outside of them is lost".into(),
            parameters,
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn runs_alongside(&self, _args: &Value, _ctx: &ToolContext) -> bool {
        false
    }

    fn execute(&self, args: Value, _ctx: &ToolContext) -> ToolOutput {
        let answer = match self.is_wrapped() {
            true => &args["answer"],
            false => &args,
        };
        match self.give(answer) {
            Ok(()) => ToolOutput::ok("Taken."),
            Err(why) => ToolOutput::err(format!(
                "This does not fit, so correct it and call {FINAL_ANSWER} again:\n{why}"
            )),
        }
    }
}
