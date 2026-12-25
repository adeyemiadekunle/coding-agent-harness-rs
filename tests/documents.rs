//! PDFs and Jupyter notebooks, as the file tools show and change them.

use kestrel::agent::{AgentConfig, AgentHarness};
use kestrel::llm::types::ContentPart;
use kestrel::llm::{ClientOptions, LlmClient};
use kestrel::policy::{ApprovalDecision, ApprovalHandler, PermissionMode, WorkspacePolicy};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

const NOTEBOOK: &str = r##"{
 "cells": [
  {
   "cell_type": "markdown",
   "id": "intro",
   "metadata": {},
   "source": [
    "# Sales"
   ]
  },
  {
   "cell_type": "code",
   "execution_count": 3,
   "id": "sum",
   "metadata": {},
   "outputs": [
    {
     "data": {
      "image/png": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
      "text/plain": [
       "<Figure size 640x480>"
      ]
     },
     "metadata": {},
     "output_type": "display_data"
    },
    {
     "name": "stdout",
     "output_type": "stream",
     "text": [
      "total 42\n"
     ]
    }
   ],
   "source": [
    "total = 42\n",
    "print('total', total)"
   ]
  },
  {
   "cell_type": "code",
   "execution_count": 4,
   "id": "last",
   "metadata": {},
   "outputs": [
    {
     "name": "stdout",
     "output_type": "stream",
     "text": [
      "kept\n"
     ]
    }
   ],
   "source": [
    "print('kept')"
   ]
  }
 ],
 "metadata": {
  "language_info": {
   "name": "python"
  }
 },
 "nbformat": 4,
 "nbformat_minor": 5
}
"##;

fn harness(dir: &Path) -> AgentHarness {
    let policy = WorkspacePolicy::new(dir.into(), PermissionMode::WorkspaceWrite).unwrap();
    let client = LlmClient::from_spec("mock://demo", ClientOptions::default());
    AgentHarness::new(client.into(), policy, AgentConfig::default())
}

fn with_notebook() -> (TempDir, AgentHarness) {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.ipynb"), NOTEBOOK).unwrap();
    let harness = harness(dir.path());
    (dir, harness)
}

/// The JSON after a change to the code of the second cell.
fn after_edit() -> String {
    let outputs = NOTEBOOK
        .find("\"outputs\": [\n    {\n     \"data\"")
        .unwrap();
    let end = outputs + NOTEBOOK[outputs..].find("\n   ],").unwrap() + "\n   ]".len();
    let cut = format!(
        "{}\"outputs\": []{}",
        &NOTEBOOK[..outputs],
        &NOTEBOOK[end..]
    );
    let cut = cut.replace("\"execution_count\": 3", "\"execution_count\": null");
    cut.replace("total = 42\\n", "total = 43\\n")
}

#[test]
fn a_notebook_is_read_as_cells_and_a_picture_when_asked_for() {
    let (_dir, h) = with_notebook();
    let out = h.execute_tool("read_file", json!({ "path": "a.ipynb" }));
    assert_eq!(
        out.content,
        "   1 | # %% cell 1 [markdown]
   2 | # Sales
   3 | # %% cell 2 [code]
   4 | total = 42
   5 | print('total', total)
   6 | # %% output of cell 2
   7 | [image/png: to see it, read only line 7, with start_line 7 and end_line 7]
   8 | total 42
   9 | # %% cell 3 [code]
  10 | print('kept')
  11 | # %% output of cell 3
  12 | kept
"
    );
    assert!(out.extra_parts.is_empty());
    let picture = json!({ "path": "a.ipynb", "start_line": 7, "end_line": 7 });
    let out = h.execute_tool("read_file", picture);
    assert!(
        matches!(&out.extra_parts[..], [ContentPart::Image { media_type, .. }] if media_type == "image/png")
    );

    // The lines are the same in a search, which does not find what is only in the JSON.
    let find = |pattern: &str| {
        let out = h.execute_tool("grep_search", json!({ "pattern": pattern }));
        out.content
    };
    assert_eq!(
        find("total"),
        "a.ipynb:4: total = 42\na.ipynb:5: print('total', total)\na.ipynb:8: total 42"
    );
    assert!(find("execution_count").starts_with("No matches"));

    // A script gets the file as it is.
    let script = "return JSON.parse(tools.read_file({path: 'a.ipynb'}).content).cells.length;";
    let out = h.execute_code(json!({ "code": script }));
    assert!(
        !out.is_error && out.content.contains('3'),
        "{}",
        out.content
    );
}

#[test]
fn an_edit_of_a_notebook_leaves_everything_else_as_it_was() {
    let edit =
        json!({ "path": "a.ipynb", "old_string": "total = 42\n", "new_string": "total = 43\n" });
    let patch = "*** Begin Patch\n*** Update File: a.ipynb\n@@\n # %% cell 2 [code]\n-total = 42\n+total = 43\n*** End Patch";
    let cells =
        "# %% cell 1 [markdown]\n# Sales\n# %% cell 2 [code]\ntotal = 43\nprint('total', total)\n\
                 # %% cell 3 [code]\nprint('kept')\n";
    for (tool, args) in [
        ("edit_file", edit),
        ("apply_patch", json!({ "patch": patch })),
        ("write_file", json!({ "path": "a.ipynb", "content": cells })),
    ] {
        let (dir, h) = with_notebook();
        h.execute_tool("read_file", json!({ "path": "a.ipynb" }));
        let out = h.execute_tool(tool, args);
        assert!(!out.is_error, "{tool}: {}", out.content);
        let file = dir.path().join("a.ipynb");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            after_edit(),
            "{tool}"
        );
        // The model knows the new content, so it may go on.
        let more = json!({ "path": "a.ipynb", "content": "# %% cell [code]\nx\n" });
        assert!(!h.execute_tool("write_file", more).is_error, "{tool}");
    }

    let (dir, h) = with_notebook();
    let edit = |old: &str, new: &str| {
        let args = json!({ "path": "a.ipynb", "old_string": old, "new_string": new });
        h.execute_tool("edit_file", args)
    };
    let out = edit("total 42", "total 43");
    assert!(
        out.is_error && out.content.contains("put out"),
        "{}",
        out.content
    );
    let out = edit("# %% cell 3 [code]", "# %% cell 2 [code]");
    assert!(
        out.is_error && out.content.contains("twice"),
        "{}",
        out.content
    );
    let file = dir.path().join("a.ipynb");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), NOTEBOOK);
    // The place can be named with what a cell put out, and a new cell can have the next number.
    let end = "# %% output of cell 3\nkept";
    assert!(!edit(end, &format!("{end}\n# %% cell 4 [markdown]\nBye")).is_error);
    let now = std::fs::read_to_string(&file).unwrap();
    let (before, _) = NOTEBOOK.split_once("\n  }\n ],").unwrap();
    assert!(now.starts_with(&format!("{before}\n  }},\n  {{\n")) && now.contains("\"Bye\""));
    std::fs::write(&file, NOTEBOOK).unwrap();
    // What is outside the cells can be changed as JSON.
    assert!(!edit("\"name\": \"python\"", "\"name\": \"julia\"").is_error);
    let now = std::fs::read_to_string(&file).unwrap();
    assert_eq!(
        now,
        NOTEBOOK.replace("\"name\": \"python\"", "\"name\": \"julia\"")
    );
}

#[test]
fn a_notebook_can_be_created_and_a_damaged_one_repaired() {
    let dir = TempDir::new().unwrap();
    let h = harness(dir.path());
    let file = dir.path().join("new.ipynb");
    let write = |content: &str| {
        h.execute_tool(
            "write_file",
            json!({ "path": "new.ipynb", "content": content }),
        )
    };
    assert!(!write("# %% cell [markdown]\n# Hi\n# %% cell [code]\nprint(1)\n").is_error);
    let made: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(made["nbformat"], 4);
    assert_eq!(made["cells"][1]["source"], json!(["print(1)"]));

    std::fs::write(&file, "{\"cells\": [,]}").unwrap();
    let out = h.execute_tool("read_file", json!({ "path": "new.ipynb" }));
    assert!(out.content.contains("[,]"), "{}", out.content);
    let fix = json!({ "path": "new.ipynb", "old_string": "[,]", "new_string": "[]" });
    assert!(!h.execute_tool("edit_file", fix).is_error);
}

struct Answers(Mutex<Vec<String>>);

impl ApprovalHandler for Answers {
    fn confirm(&self, question: &str) -> bool {
        self.0.lock().unwrap().push(question.into());
        true
    }
    fn decide(&self, _: &str) -> ApprovalDecision {
        ApprovalDecision::AllowOnce
    }
}

#[test]
fn the_user_sees_the_cells_that_change_or_else_the_json() {
    let ask = |old: &str, new: &str| {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.ipynb"), NOTEBOOK).unwrap();
        let mut h = harness(dir.path());
        let asked = Arc::new(Answers(Mutex::default()));
        h.policy.mode = PermissionMode::Interactive;
        h.policy.approval = asked.clone();
        let args = json!({ "path": "a.ipynb", "old_string": old, "new_string": new });
        let out = h.execute_tool("edit_file", args);
        assert!(!out.is_error, "{}", out.content);
        let asked = asked.0.lock().unwrap().join("\n");
        asked
    };
    let shown = ask("total = 42", "total = 43");
    assert!(shown.contains("- total = 42\n+ total = 43\n"), "{shown}");
    assert!(
        !shown.contains("iVBOR") && !shown.contains("outputs"),
        "{shown}"
    );
    let shown = ask("\"name\": \"python\"", "\"name\": \"julia\"");
    assert!(shown.contains("+    \"name\": \"julia\""), "{shown}");
}

/// A PDF with one page for each text.
fn pdf(pages: &[&str]) -> Vec<u8> {
    let kids: String = (0..pages.len())
        .map(|n| format!("{} 0 R ", 4 + n * 2))
        .collect();
    let mut objects = vec![
        "<</Type/Catalog/Pages 2 0 R>>".to_string(),
        format!("<</Type/Pages/Count {}/Kids[{kids}]>>", pages.len()),
        "<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>".to_string(),
    ];
    for (page, n) in pages.iter().zip((0..).step_by(2)) {
        objects.push(format!(
            "<</Type/Page/Parent 2 0 R/Resources<</Font<</F 3 0 R>>>>/Contents {} 0 R>>",
            n + 5
        ));
        let lines: String = page.lines().map(|line| format!("({line})Tj T* ")).collect();
        let paint = format!("BT /F 10 Tf 12 TL 50 700 Td {lines}ET");
        objects.push(format!(
            "<</Length {}>>stream\n{paint}\nendstream",
            paint.len()
        ));
    }
    let (mut file, mut places) = (String::from("%PDF-1.4\n"), String::new());
    for (object, n) in objects.iter().zip(1..) {
        places.push_str(&format!("{:010} 00000 n \n", file.len()));
        file.push_str(&format!("{n} 0 obj\n{object}\nendobj\n"));
    }
    let (start, size) = (file.len(), objects.len() + 1);
    file.push_str(&format!(
        "xref\n0 {size}\n0000000000 65535 f \n{places}trailer<</Size {size}/Root 1 0 R>>\nstartxref\n{start}\n%%EOF"
    ));
    file.into_bytes()
}

#[test]
fn a_pdf_is_read_as_text_and_found_when_asked_for() {
    let dir = TempDir::new().unwrap();
    let h = harness(dir.path());
    let file = pdf(&["The price is 5\nper unit", "Second page"]);
    // What counts is the content, not the name.
    for name in ["terms.pdf", "download"] {
        std::fs::write(dir.path().join(name), &file).unwrap();
        let out = h.execute_tool("read_file", json!({ "path": name }));
        assert_eq!(
            out.content,
            "   1 | # Page 1 of 2\n   2 | The price is 5\n   3 | per unit\n   4 | \n   5 | # Page 2 of 2\n   6 | Second page\n   7 | \n"
        );
    }
    let part = json!({ "path": "terms.pdf", "start_line": 3, "end_line": 3 });
    let out = h.execute_tool("read_file", part);
    assert_eq!(out.content, "   3 | per unit\n");

    let find = |args: Value| h.execute_tool("grep_search", args).content;
    let all = find(json!({ "pattern": "price" }));
    assert!(all.starts_with("No matches"), "{all}");
    for args in [
        json!({ "pattern": "price", "include": "*.pdf" }),
        json!({ "pattern": "price", "path": "terms.pdf" }),
    ] {
        assert_eq!(find(args), "terms.pdf:2: The price is 5");
    }

    let script = "return tools.read_file({path: 'terms.pdf'}).content.split('\\n')[1];";
    let out = h.execute_code(json!({ "code": script }));
    assert!(out.content.contains("The price is 5"), "{}", out.content);

    std::fs::write(dir.path().join("bad.pdf"), "%PDF-1.4\nnothing").unwrap();
    let out = h.execute_tool("read_file", json!({ "path": "bad.pdf" }));
    assert!(
        out.is_error && out.content.contains("cannot be read"),
        "{}",
        out.content
    );
}
