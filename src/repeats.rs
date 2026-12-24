//! Notices a model that keeps making a call that gets it nowhere.

use crate::llm::types::ToolCall;
use crate::project_changes::ProjectState;
use regex::Regex;
use std::collections::hash_map::DefaultHasher;
use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::sync::OnceLock;

/// Recent calls to look through for one that keeps giving the same result.
const MEMORY: usize = 40;
/// Identical results after which the same call is not run any more.
const ENOUGH: usize = 4;

struct Past {
    /// Number of edits in the session once it had run.
    edits: usize,
    call: u64,
    result: u64,
    /// It may have changed something, even outside the project, and had not been seen before.
    progress: bool,
    /// What the project looked like, once the call has given the same result often enough.
    project: Option<ProjectState>,
}

#[derive(Default)]
pub struct Repeats {
    past: VecDeque<Past>,
}

fn call_hash(call: &ToolCall) -> u64 {
    let mut hasher = DefaultHasher::new();
    (&call.name, call.arguments.to_string()).hash(&mut hasher);
    hasher.finish()
}

/// Leaves out how long a script took.
fn result_hash(output: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    for line in output.lines().filter(|l| !l.starts_with("[codemode: ")) {
        line.hash(&mut hasher);
    }
    hasher.finish()
}

/// Whether the result depends only on the project. Commands that wait for something, or ask
/// another program how far it is, can give the same result many times and then a new one.
fn only_depends_on_project(call: &ToolCall) -> bool {
    static OTHERS: OnceLock<Regex> = OnceLock::new();
    let others = OTHERS.get_or_init(|| {
        Regex::new(
            r"\b(sleep|wait|watch|until|curl|wget|ping|nc|ssh|ps|pgrep|lsof|netstat|docker|podman|kubectl|gh|tools\.(task|web|subagent)\w*|git (fetch|pull|ls-remote))\b",
        )
        .expect("valid")
    });
    match call.name.as_str() {
        "read_file" | "list_dir" | "glob_files" | "grep_search" | "write_file" | "edit_file"
        | "apply_patch" => true,
        "bash" => {
            let command = call.arguments["command"].as_str().unwrap_or_default();
            !others.is_match(command)
        }
        "code_execute" => {
            let code = call.arguments["code"].as_str().unwrap_or_default();
            !others.is_match(code)
        }
        _ => false,
    }
}

impl Repeats {
    /// For when the model no longer has the earlier results.
    pub fn clear(&mut self) {
        self.past.clear();
    }

    /// Whether `call` gave the same result often enough, with no sign that it could differ now.
    pub fn is_pointless(
        &self,
        call: &ToolCall,
        edits: usize,
        project: impl FnOnce() -> Option<ProjectState>,
    ) -> bool {
        if !only_depends_on_project(call) {
            return false;
        }
        let hash = call_hash(call);
        let Some(last) = self.past.iter().rposition(|p| p.call == hash) else {
            return false;
        };
        let result = self.past[last].result;
        let same = |p: &&Past| p.call == hash && p.result == result && p.edits == edits;
        self.past.iter().filter(same).count() >= ENOUGH
            && !self.past.iter().skip(last + 1).any(|p| p.progress)
            // Someone else may have edited a file.
            && self.past[last].project == project()
    }

    /// Notes a call that ran, and returns how often it had given this result since the last edit.
    pub fn record(
        &mut self,
        call: &ToolCall,
        output: &str,
        edits: usize,
        read_only: bool,
        project: impl FnOnce() -> Option<ProjectState>,
    ) -> usize {
        let (call, result) = (call_hash(call), result_hash(output));
        let same = |p: &&Past| p.call == call && p.result == result && p.edits == edits;
        let earlier = self.past.iter().filter(same).count();
        self.past.push_back(Past {
            edits,
            call,
            result,
            progress: earlier == 0 && !read_only,
            project: if earlier + 1 >= ENOUGH {
                project()
            } else {
                None
            },
        });
        if self.past.len() > MEMORY {
            self.past.pop_front();
        }
        earlier
    }
}
