//! Lets the file tools work on the cells of a Jupyter notebook instead of its JSON.

pub(crate) use kestrel_core::notebook::Notebook;
use std::path::Path;

pub(crate) fn is_named_like_one(path: &Path) -> bool {
    let kind = path.extension().and_then(|kind| kind.to_str());
    kind.is_some_and(|kind| kind.eq_ignore_ascii_case("ipynb"))
}

/// The notebook in a file. `None` for other files, and for one that is damaged, which can be
/// repaired only as JSON.
pub(crate) fn parse<'a>(path: &Path, json: &'a str) -> Option<Notebook<'a>> {
    is_named_like_one(path)
        .then(|| Notebook::parse(json).ok())
        .flatten()
}

/// The JSON for a file that a model wrote as cells. `None` if it wrote something else.
pub(crate) fn written_as_cells(path: &Path, text: &str) -> Option<Result<String, String>> {
    if !is_named_like_one(path) || !Notebook::is_text(text) {
        return None;
    }
    let old = std::fs::read_to_string(path).unwrap_or_default();
    let notebook = parse(path, &old).unwrap_or_else(Notebook::empty);
    Some(notebook.with_text(text))
}

/// The cells before and after a change, if nothing else changes than what follows from them.
pub(crate) fn change_of_cells(path: &Path, old: &str, new: &str) -> Option<(String, String)> {
    let before = parse(path, old).unwrap_or_else(Notebook::empty);
    let after = parse(path, new)?.text();
    // The numbers say where a cell is now, not where it was, so cells must have kept their places.
    let same = before.with_text(&after).is_ok_and(|json| json == new);
    (same && before.text() != after).then(|| (before.text(), after))
}
