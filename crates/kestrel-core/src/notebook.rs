//! Jupyter notebooks as text that a model can read and edit.
//!
//! Each cell starts with a line such as `# %% cell 3 [code]`. The number says which cell of the file
//! it is, and a line without one, `# %% cell [code]`, starts a new cell. What an edit does not touch
//! stays in the file exactly as it was, to the byte.

use crate::shown::{Picture, ShownFile};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{json, Value};
use std::collections::HashSet;

/// Most characters of one output that a model gets to see.
const MAX_OUTPUT: usize = 2_000;

const EMPTY: &str = r#"{
 "cells": [],
 "metadata": {
  "kernelspec": {
   "display_name": "Python 3",
   "language": "python",
   "name": "python3"
  },
  "language_info": {
   "name": "python"
  }
 },
 "nbformat": 4,
 "nbformat_minor": 5
}
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Code,
    Markdown,
    Raw,
}

impl Kind {
    fn parse(name: &str) -> Option<Self> {
        [Self::Code, Self::Markdown, Self::Raw]
            .into_iter()
            .find(|kind| kind.as_str() == name)
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Markdown => "markdown",
            Self::Raw => "raw",
        }
    }
}

#[derive(Deserialize)]
struct RawNotebook<'a> {
    #[serde(borrow)]
    cells: &'a RawValue,
    nbformat: u64,
    #[serde(default)]
    nbformat_minor: u64,
}

#[derive(Deserialize)]
struct RawCell<'a> {
    cell_type: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(borrow)]
    source: &'a RawValue,
    #[serde(borrow, default)]
    outputs: Option<&'a RawValue>,
    #[serde(borrow, default)]
    execution_count: Option<&'a RawValue>,
}

struct Cell<'a> {
    /// The cell as it is in the file.
    json: &'a str,
    kind: Kind,
    source: String,
    raw: RawCell<'a>,
}

/// A notebook in the format 4, which Jupyter has used since 2015.
pub struct Notebook<'a> {
    json: &'a str,
    cells_json: &'a str,
    cells: Vec<Cell<'a>>,
    has_ids: bool,
}

impl<'a> Notebook<'a> {
    /// A new notebook for Python, without cells.
    pub fn empty() -> Self {
        Notebook::parse(EMPTY).expect("it is valid")
    }

    pub fn parse(json: &'a str) -> Result<Self, String> {
        let all: RawNotebook = serde_json::from_str(json).map_err(|e| e.to_string())?;
        if all.nbformat != 4 {
            return Err(format!("the notebook format {} is not known", all.nbformat));
        }
        let cells: Vec<&'a RawValue> =
            serde_json::from_str(all.cells.get()).map_err(|e| e.to_string())?;
        let cells = cells.into_iter().map(|cell| Self::cell(cell.get()));
        let cells = cells.collect::<Result<Vec<_>, _>>()?;
        // Such a line would be taken for the start of another cell.
        let mut lines = cells.iter().flat_map(|cell| cell.source.lines());
        if lines.any(|line| Mark::parse(line).is_some()) {
            return Err("the text of a cell looks like the start of one".into());
        }
        Ok(Self {
            json,
            cells_json: all.cells.get(),
            cells,
            has_ids: all.nbformat_minor >= 5,
        })
    }

    fn cell(json: &'a str) -> Result<Cell<'a>, String> {
        let raw: RawCell = serde_json::from_str(json).map_err(|e| e.to_string())?;
        let kind = Kind::parse(&raw.cell_type);
        Ok(Cell {
            json,
            kind: kind.ok_or_else(|| format!("unknown kind of cell: {}", raw.cell_type))?,
            source: joined(&serde_json::from_str(raw.source.get()).unwrap_or_default()),
            raw,
        })
    }

    /// Whether this text has cells as [`Self::text`] writes them, and is not JSON.
    pub fn is_text(text: &str) -> bool {
        let first = text.lines().find(|line| !line.trim().is_empty());
        matches!(first.and_then(Mark::parse), Some(Mark::Cell(..)))
    }

    /// The cells without what they put out.
    pub fn text(&self) -> String {
        let cells = self.cells.iter().zip(1..);
        cells.map(|(cell, n)| cell.text(n)).collect()
    }

    /// The cells with what they put out. [`Self::with_text`] takes a changed version of the text.
    pub fn shown(&self) -> ShownFile {
        let mut shown = ShownFile::default();
        for (cell, n) in self.cells.iter().zip(1..) {
            shown.text.push_str(&cell.text(n));
            let outputs = cell.raw.outputs.map(|all| serde_json::from_str(all.get()));
            let outputs: Vec<Value> = outputs.and_then(Result::ok).unwrap_or_default();
            if !outputs.is_empty() {
                shown.text.push_str(&format!("# %% output of cell {n}\n"));
            }
            for output in &outputs {
                push_output(&mut shown, output);
            }
        }
        shown
    }

    /// The JSON of the notebook with other cells. Outputs in the text do not count. Cells that did not change stay as they are. One
    /// with new code loses its outputs, as they came from the old code.
    pub fn with_text(&self, text: &str) -> Result<String, String> {
        let mut cells: Vec<String> = Vec::new();
        let mut used = HashSet::new();
        let mut ids: HashSet<String> = self.cells.iter().flat_map(|c| c.raw.id.clone()).collect();
        for (number, kind, source) in split(text)? {
            // Models tend to give a new cell the next number.
            let old = |number: usize| Some((number, self.cells.get(number.checked_sub(1)?)?));
            let Some((number, old)) = number.and_then(old) else {
                cells.push(self.new_cell(kind, &source, self.new_id(&mut ids, &source)));
                continue;
            };
            if !used.insert(number) {
                return Err(format!(
                    "cell {number} is there twice; a new cell starts with `# %% cell [{}]`",
                    kind.as_str()
                ));
            }
            cells.push(if kind != old.kind {
                self.new_cell(kind, &source, old.raw.id.clone())
            } else if source == old.source {
                old.json.to_string()
            } else {
                self.changed_cell(old, &source)
            });
        }
        let list = match (cells.is_empty(), self.cell_indent()) {
            (true, _) => "[]".to_string(),
            (false, None) => format!("[{}]", cells.join(",")),
            (false, Some(indent)) => {
                let end = &indent[..indent.len() - self.unit().len().min(indent.len())];
                let between = format!(",\n{indent}");
                format!("[\n{indent}{}\n{end}]", cells.join(&between))
            }
        };
        Ok(replaced(self.json, &[(self.cells_json, list)]))
    }

    fn changed_cell(&self, old: &Cell, source: &str) -> String {
        // The key is one step further in than the cell.
        let depth = self.cell_indent().map(|indent| indent + self.unit());
        let was_list = old.raw.source.get().starts_with('[');
        let source = match was_list {
            true => json!(source.split_inclusive('\n').collect::<Vec<_>>()),
            false => json!(source),
        };
        let mut changes = vec![(old.raw.source.get(), self.pretty(&source, depth))];
        changes.extend(old.raw.outputs.map(|all| (all.get(), "[]".to_string())));
        let count = old.raw.execution_count;
        changes.extend(count.map(|count| (count.get(), "null".to_string())));
        replaced(old.json, &changes)
    }

    fn new_cell(&self, kind: Kind, source: &str, id: Option<String>) -> String {
        let source: Vec<_> = source.split_inclusive('\n').collect();
        let mut cell = json!({ "cell_type": kind.as_str(), "metadata": {}, "source": source });
        if let Some(id) = id {
            cell["id"] = json!(id);
        }
        if kind == Kind::Code {
            cell["execution_count"] = Value::Null;
            cell["outputs"] = json!([]);
        }
        self.pretty(&cell, self.cell_indent())
    }

    /// An id that no other cell has, where the format asks for one.
    fn new_id(&self, taken: &mut HashSet<String>, source: &str) -> Option<String> {
        if !self.has_ids {
            return None;
        }
        let mut hash: u32 = 0x811c_9dc5;
        for byte in source.bytes() {
            hash = (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
        }
        loop {
            let id = format!("{hash:08x}");
            if taken.insert(id.clone()) {
                return Some(id);
            }
            hash = hash.wrapping_add(1);
        }
    }

    /// What stands before each cell. `None` if the file is all on one line.
    fn cell_indent(&self) -> Option<String> {
        let inside = self.cells_json.strip_prefix('[').unwrap_or_default();
        let space = &inside[..inside.len() - inside.trim_start().len()];
        match space.rsplit_once('\n') {
            Some((_, indent)) if !self.cells.is_empty() => Some(indent.to_string()),
            _ if self.cells.is_empty() && self.json.trim().contains('\n') => {
                Some(self.unit().repeat(2))
            }
            _ => None,
        }
    }

    /// One step of indentation.
    fn unit(&self) -> &'a str {
        let inside = self.json.trim_start().strip_prefix('{').unwrap_or_default();
        let space = &inside[..inside.len() - inside.trim_start().len()];
        space.rsplit_once('\n').map_or("", |(_, indent)| indent)
    }

    /// Writes JSON like the rest of the file, for a place that is indented this far.
    fn pretty(&self, value: &Value, indent: Option<String>) -> String {
        let Some(indent) = indent else {
            return value.to_string();
        };
        let mut out = Vec::new();
        let format = serde_json::ser::PrettyFormatter::with_indent(self.unit().as_bytes());
        let mut writer = serde_json::Serializer::with_formatter(&mut out, format);
        serde::Serialize::serialize(value, &mut writer).expect("a value can be written");
        let text = String::from_utf8(out).expect("JSON is UTF-8");
        text.replace('\n', &format!("\n{indent}"))
    }
}

impl Cell<'_> {
    fn text(&self, number: usize) -> String {
        format!(
            "# %% cell {number} [{}]\n{}\n",
            self.kind.as_str(),
            self.source
        )
    }
}

/// Adds what a cell put out.
fn push_output(shown: &mut ShownFile, output: &Value) {
    let text = match output["output_type"].as_str() {
        Some("stream") => joined(&output["text"]),
        Some("error") => {
            let trace = output["traceback"].as_array().into_iter().flatten();
            let trace: Vec<_> = trace.filter_map(Value::as_str).collect();
            match trace.is_empty() {
                true => format!(
                    "{}: {}",
                    joined(&output["ename"]),
                    joined(&output["evalue"])
                ),
                false => trace.join("\n"),
            }
        }
        _ => {
            let kinds = output["data"].as_object();
            let kinds = kinds.into_iter().flatten();
            let is_picture = |kind: &str| {
                matches!(
                    kind,
                    "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                )
            };
            if let Some((kind, data)) = kinds.clone().find(|(kind, _)| is_picture(kind)) {
                let data = joined(data).split_whitespace().collect();
                let line = shown.text.lines().count() + 1;
                shown.pictures.push(Picture { line, data });
                shown.text.push_str(&format!(
                    "[{kind}: to see it, read only line {line}, with start_line {line} and end_line {line}]\n"
                ));
                return;
            }
            match output["data"].get("text/plain") {
                Some(plain) => joined(plain),
                None => {
                    let kinds: Vec<_> = kinds.map(|(kind, _)| kind.as_str()).collect();
                    format!("[{}, not shown]", kinds.join(", "))
                }
            }
        }
    };
    let text = shortened(&without_colors(&text));
    for line in text.trim_end_matches('\n').split('\n') {
        // It must not look like the start of a cell.
        shown.text.push_str(Mark::parse(line).map_or("", |_| " "));
        shown.text.push_str(line);
        shown.text.push('\n');
    }
}

/// A line that starts a cell or its output.
enum Mark {
    Cell(Option<usize>, Kind),
    Output,
}

impl Mark {
    fn parse(line: &str) -> Option<Self> {
        let rest = line.trim_end().strip_prefix("# %% ")?;
        if let Some(number) = rest.strip_prefix("output of cell ") {
            return number.parse::<usize>().ok().map(|_| Self::Output);
        }
        let (number, kind) = rest.strip_prefix("cell ")?.split_once('[')?;
        let kind = Kind::parse(kind.strip_suffix(']')?)?;
        match number.trim() {
            "" => Some(Self::Cell(None, kind)),
            number => Some(Self::Cell(Some(number.parse().ok()?), kind)),
        }
    }
}

/// The number, kind and source of each cell in a text. Leaves out what the cells put out.
fn split(text: &str) -> Result<Vec<(Option<usize>, Kind, String)>, String> {
    let mut cells: Vec<(Option<usize>, Kind, String)> = Vec::new();
    let mut in_output = false;
    for line in text.split_inclusive('\n') {
        match (Mark::parse(line), cells.last_mut()) {
            (Some(Mark::Cell(number, kind)), _) => {
                in_output = false;
                cells.push((number, kind, String::new()));
            }
            (Some(Mark::Output), _) => in_output = true,
            (None, _) if in_output => {}
            (None, Some((.., source))) => source.push_str(line),
            (None, None) if line.trim().is_empty() => {}
            (None, None) => {
                return Err(
                    "the first cell has to start with a line such as `# %% cell [code]`".into(),
                )
            }
        }
    }
    for (.., source) in &mut cells {
        if source.ends_with('\n') {
            source.pop();
        }
    }
    Ok(cells)
}

/// Text that notebooks store as one string or as a list of lines.
fn joined(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(lines) => lines.iter().filter_map(Value::as_str).collect(),
        _ => String::new(),
    }
}

/// Replaces parts of a text, which are given as slices of it.
fn replaced(text: &str, changes: &[(&str, String)]) -> String {
    let start = |part: &str| part.as_ptr() as usize - text.as_ptr() as usize;
    let mut changes: Vec<_> = changes.iter().collect();
    changes.sort_by_key(|(old, _)| start(old));
    let (mut out, mut at) = (String::with_capacity(text.len()), 0);
    for (old, new) in changes {
        out.push_str(&text[at..start(old)]);
        out.push_str(new);
        at = start(old) + old.len();
    }
    out + &text[at..]
}

fn shortened(text: &str) -> String {
    let count = text.chars().count();
    if count <= MAX_OUTPUT {
        return text.to_string();
    }
    let half = MAX_OUTPUT / 2;
    let head: String = text.chars().take(half).collect();
    let tail: String = text.chars().skip(count - half).collect();
    format!(
        "{head}\n[... {} characters are left out ...]\n{tail}",
        count - MAX_OUTPUT
    )
}

/// Leaves out the escape sequences that color text in a terminal.
fn without_colors(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
        } else if chars.next() == Some('[') {
            chars.by_ref().find(|c| ('\u{40}'..='\u{7e}').contains(c));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // As Colab writes it, with two spaces and its own order of keys.
    const FILE: &str = r##"{
  "nbformat": 4,
  "nbformat_minor": 5,
  "metadata": { "colab": {"x": 1e-05} },
  "cells": [
    {
      "cell_type": "markdown",
      "source": ["# Prices\n", "A test"],
      "metadata": {"id": "abc"},
      "id": "one"
    },
    {
      "cell_type": "code",
      "source": [
        "x = 1\n",
        "print(x)"
      ],
      "metadata": {},
      "id": "two",
      "execution_count": 7,
      "outputs": [
        {"output_type": "stream", "name": "stdout", "text": ["1\n"]},
        {"output_type": "display_data", "metadata": {}, "data": {"image/png": "iVBO\nRw==\n", "text/plain": ["<Figure>"]}},
        {"output_type": "error", "ename": "E", "evalue": "v", "traceback": ["\u001b[0;31mE\u001b[0m: v"]}
      ]
    },
    {
      "cell_type": "code", "source": "y = 2.50", "metadata": {}, "id": "three", "execution_count": null, "outputs": []
    }
  ]
}
"##;

    #[test]
    fn a_notebook_is_shown_with_its_outputs() {
        let shown = Notebook::parse(FILE).unwrap().shown();
        assert_eq!(
            shown.text,
            "# %% cell 1 [markdown]\n# Prices\nA test\n\
             # %% cell 2 [code]\nx = 1\nprint(x)\n\
             # %% output of cell 2\n1\n[image/png: to see it, read only line 9, with start_line 9 and end_line 9]\nE: v\n\
             # %% cell 3 [code]\ny = 2.50\n"
        );
        let image = Picture {
            line: 9,
            data: "iVBORw==".into(),
        };
        assert_eq!(shown.pictures, [image]);
    }

    #[test]
    fn an_edit_changes_only_its_cell() {
        let notebook = Notebook::parse(FILE).unwrap();
        let text = notebook.text();
        assert_eq!(notebook.with_text(&text).unwrap(), FILE);

        let changed = notebook
            .with_text(&text.replace("x = 1", "x = 10\n"))
            .unwrap();
        let expected = FILE
            .replace("\"x = 1\\n\",\n", "\"x = 10\\n\",\n        \"\\n\",\n")
            .replace("\"execution_count\": 7", "\"execution_count\": null");
        let outputs = expected
            .find("[\n        {\"output_type\": \"stream\"")
            .unwrap();
        let end = outputs + expected[outputs..].find("\n      ]").unwrap() + "\n      ]".len();
        let expected = format!("{}[]{}", &expected[..outputs], &expected[end..]);
        assert_eq!(changed, expected);

        // One that is a single string stays one.
        let changed = notebook
            .with_text(&text.replace("y = 2.50", "y = 3"))
            .unwrap();
        assert_eq!(changed, FILE.replace("y = 2.50", "y = 3"));
    }

    #[test]
    fn cells_can_be_added_moved_and_removed() {
        let notebook = Notebook::parse(FILE).unwrap();
        let text =
            "# %% cell 3 [code]\ny = 2.50\n# %% cell [markdown]\nNew\n# %% cell 1 [code]\nz\n";
        let changed = notebook.with_text(text).unwrap();
        let read = Notebook::parse(&changed).unwrap();
        assert_eq!(
            read.text(),
            "# %% cell 1 [code]\ny = 2.50\n# %% cell 2 [markdown]\nNew\n# %% cell 3 [code]\nz\n"
        );
        let all: Value = serde_json::from_str(&changed).unwrap();
        let ids: Vec<_> = all["cells"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| &c["id"])
            .collect();
        assert_eq!((ids[0], ids[2]), (&json!("three"), &json!("one")));
        assert!(ids[1].as_str().unwrap().len() == 8);
        assert!(all["cells"][1]["outputs"].is_null() && all["cells"][2]["outputs"].is_array());
        assert!(
            changed.contains("\n    {\n      \"cell_type\": \"markdown\",\n"),
            "{changed}"
        );
        assert!(changed.starts_with(&FILE[..FILE.find("    {").unwrap()]));

        let none = notebook.with_text("").unwrap();
        assert!(none.contains("\"cells\": []"));
        assert_eq!(Notebook::parse(&none).unwrap().text(), "");
        let one = Notebook::parse(&none)
            .unwrap()
            .with_text("# %% cell [raw]\na\n")
            .unwrap();
        assert!(
            one.contains("\"cells\": [\n    {\n      \"cell_type\": \"raw\""),
            "{one}"
        );

        let small = r#"{"cells":[{"cell_type":"raw","metadata":{},"source":"a"}],"nbformat":4,"nbformat_minor":2}"#;
        let more = Notebook::parse(small).unwrap();
        let more = more
            .with_text("# %% cell 1 [raw]\na\n# %% cell [raw]\nb\n")
            .unwrap();
        assert!(!more.contains('\n') && !more.contains("\"id\""), "{more}");
    }

    #[test]
    fn mistakes_are_explained() {
        let notebook = Notebook::parse(FILE).unwrap();
        for (text, why) in [
            ("x = 1\n", "first cell"),
            ("# %% cell 1 [code]\n# %% cell 1 [code]\n", "twice"),
        ] {
            let error = notebook.with_text(text).unwrap_err();
            assert!(error.contains(why), "{error}");
        }
        // The output is not part of it, and the next number is a new cell.
        let shown = notebook.shown().text;
        assert_eq!(notebook.with_text(&shown).unwrap(), FILE);
        let more = notebook.with_text(&(shown + "# %% cell 4 [raw]\nend\n"));
        let more = more.unwrap();
        let more = Notebook::parse(&more).unwrap().text();
        assert_eq!(more, notebook.text() + "# %% cell 4 [raw]\nend\n");
        let odd = FILE.replace("\"1\\n\"", "\"# %% cell 1 [code]\\n\"");
        let odd = Notebook::parse(&odd).unwrap();
        assert!(odd.shown().text.contains("\n # %% cell 1 [code]\n"));

        for bad in ["[]", "{}", r#"{"cells":[],"nbformat":3}"#] {
            assert!(Notebook::parse(bad).is_err());
        }
        let unclear = FILE.replace("A test", "# %% cell 2 [code]");
        assert!(Notebook::parse(&unclear).is_err());
        // The marks of other editors are part of a cell.
        let other = FILE.replace("A test", "# %% [markdown]");
        assert_eq!(Notebook::parse(&other).unwrap().cells.len(), 3);
    }

    #[test]
    fn a_new_notebook_can_be_written_as_text() {
        let text = "\n# %% cell 1 [markdown]\n# Hi\n# %% cell 2 [code]\nprint(1)\n";
        assert!(Notebook::is_text(text) && !Notebook::is_text(FILE));
        let made = Notebook::empty().with_text(text).unwrap();
        let read = Notebook::parse(&made).unwrap();
        assert_eq!(read.text(), text.trim_start());
        assert!(
            made.contains("\n  {\n   \"cell_type\": \"markdown\","),
            "{made}"
        );
    }

    #[test]
    fn long_outputs_keep_their_start_and_end() {
        let long = format!("start{}end", "é".repeat(5_000));
        let short = shortened(&long);
        assert!(short.starts_with("start") && short.ends_with("end"));
        assert!(short.contains("3008 characters") && short.chars().count() < 2_100);
    }
}
