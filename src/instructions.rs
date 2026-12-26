//! Files with instructions for the model, such as `AGENTS.md`: those of the project, the files they
//! link to with `@path`, and those of the folders it works in.

use crate::paths::PathExt;
use crate::policy::{inside, WorkspacePolicy};
use std::path::{Component, Path, PathBuf};

const FILES: [&str; 5] = [
    "AGENTS.md",
    "KESTREL.md",
    "CLAUDE.md",
    ".kestrel/instructions.md",
    ".harness/instructions.md",
];

/// How much of one instruction file the model gets, and how much of all that it links to.
const MAX_BYTES: usize = 32_000;

/// How many links in a row count, as in Claude Code.
const MAX_HOPS: usize = 4;

/// The folders whose instruction files count for a project: the top of its Git repository, and all
/// between that and the project itself.
fn folders(root: &Path) -> Vec<&Path> {
    // On a shared computer, others can put a repository into a folder such as /tmp.
    #[cfg(unix)]
    let is_ours = |dir: &Path| {
        use std::os::unix::fs::MetadataExt;
        let owner = |path: &Path| path.metadata().map(|m| m.uid()).ok();
        owner(dir) == owner(root)
    };
    #[cfg(not(unix))]
    let is_ours = |_: &Path| true;
    let top = crate::git_dirs::top_of(root).unwrap_or(root);
    let mut folders: Vec<&Path> = root
        .ancestors()
        .take_while(|dir| dir.starts_with(top))
        .take_while(|dir| *dir == root || is_ours(dir))
        .collect();
    folders.reverse();
    folders
}

pub(crate) struct Instructions {
    pub file: String,
    text: String,
}

fn opening(file: &str) -> String {
    format!("<project_instructions file=\"{file}\">")
}

impl Instructions {
    pub fn block(&self) -> String {
        let Self { file, text } = self;
        format!("\n{}\n{text}\n</project_instructions>\n", opening(file))
    }
}

/// Whether a text has the instructions of this file.
pub(crate) fn has(text: &str, file: &str) -> bool {
    text.contains(&opening(file))
}

/// Collects instructions, and what the user should know about them.
struct Reader<'a> {
    root: &'a Path,
    /// Links count for what is in here.
    top: &'a Path,
    /// Whether the model has the instructions of this file already.
    is_known: &'a dyn Fn(&str) -> bool,
    found: Vec<Instructions>,
    notes: Vec<String>,
    read: Vec<PathBuf>,
    /// Whether `root` is not the project, whose files have short names.
    is_other: bool,
}

impl<'a> Reader<'a> {
    fn new(root: &'a Path, is_known: &'a dyn Fn(&str) -> bool) -> Self {
        Self {
            root,
            top: folders(root).first().copied().unwrap_or(root),
            is_known,
            found: Vec::new(),
            notes: Vec::new(),
            read: Vec::new(),
            is_other: false,
        }
    }

    /// What a file is called: as the tools take it, if it is in the project.
    fn name(&self, path: &Path) -> String {
        match path.strip_prefix(self.root) {
            Ok(inner) if !self.is_other => inner.to_string_lossy().replace('\\', "/"),
            _ => path.display().to_string(),
        }
    }

    /// Reads one of the usual files of a folder. `limit` is where it may be, if it is a link.
    fn add(&mut self, folder: &Path, name: &str, limit: &Path) {
        let path = folder.join(name);
        if path.symlink_metadata().is_err() {
            return;
        }
        let file = self.name(&path);
        if (self.is_known)(&file) {
            return;
        }
        // A link to a file elsewhere, such as one with keys, would send that file to the model.
        let Some(real) = inside(limit, &path) else {
            self.notes.push(format!(
                "{file} is not used: it is a link to a file outside of this project"
            ));
            return;
        };
        let Ok(text) = std::fs::read_to_string(&real) else {
            return;
        };
        let mut left = MAX_BYTES;
        self.push(file, &text, &mut left);
        self.read.push(real);
        let mut left = MAX_BYTES;
        self.follow(&text, &path, 1, &mut left);
    }

    /// Keeps as much of a file as fits.
    fn push(&mut self, file: String, text: &str, left: &mut usize) {
        let mut text = crate::secrets::redact(text, self.root).unwrap_or(text.to_string());
        if text.len() > *left {
            let end = crate::tools::floor_char_boundary(&text, *left);
            let (all, line) = (text.len(), text[..end].lines().count().max(1));
            text.truncate(end);
            let how = if Path::new(&file).is_relative() {
                text.push_str(&format!(
                    "\n[There is more. Read `{file}` from line {line} with `read_file` before you \
                     change anything.]"
                ));
                "The model is told to read the rest"
            } else {
                text.push_str("\n[The rest of this file is left out.]");
                "The rest is left out"
            };
            self.notes.push(format!(
                "{file} is long: the model gets the first {} of its {} KB. {how}.",
                *left / 1000,
                all.div_ceil(1000)
            ));
        }
        *left = left.saturating_sub(text.len());
        // Often one of the files is a link to another, or a copy of it.
        if !text.trim().is_empty() && self.found.iter().all(|other| other.text != text) {
            self.found.push(Instructions { file, text });
        }
    }

    /// Reads the files that a text links to with `@path`.
    fn follow(&mut self, text: &str, from: &Path, hop: usize, left: &mut usize) {
        for link in links(text) {
            let by = self.name(from);
            let home = link.strip_prefix("~/").and_then(|rest| {
                let home = dirs::home_dir()?;
                Some(home.join(rest))
            });
            let path = match home {
                Some(path) => path,
                None => from.parent().unwrap_or(self.root).join(&link),
            };
            if !path.is_file() {
                // Many things start with an `@`, such as the names of packages.
                if link.ends_with(".md") {
                    self.notes
                        .push(format!("{by} links to @{link}, which is not there"));
                }
                continue;
            }
            let real = inside(self.top, &path).filter(|real| {
                let is_git = |part: Component| part.as_os_str().eq_ignore_ascii_case(".git");
                !real.components().any(is_git)
            });
            let Some(real) = real else {
                self.notes.push(format!(
                    "{by} links to @{link}, which is not used: it is outside of this project"
                ));
                continue;
            };
            let file = self.name(&real);
            if self.read.contains(&real) || (self.is_known)(&file) {
                continue;
            }
            self.read.push(real.clone());
            let Ok(text) = std::fs::read_to_string(&real) else {
                self.notes.push(format!(
                    "{by} links to @{link}, which is not used: it is not a text"
                ));
                continue;
            };
            self.push(file, &text, left);
            if hop < MAX_HOPS {
                self.follow(&text, &real, hop + 1, left);
            }
        }
    }
}

/// The `@path`s in a text, except for those in code, where an `@` mostly means something else.
fn links(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut fence: Option<&str> = None;
    for line in text.lines() {
        let start = line.trim_start();
        let mark = ["```", "~~~"].into_iter().find(|m| start.starts_with(m));
        if let Some(mark) = mark.filter(|mark| fence.is_none_or(|open| open == *mark)) {
            fence = if fence.is_some() { None } else { Some(mark) };
            continue;
        }
        if fence.is_some() {
            continue;
        }
        // Every second part is between backticks, unless the last one has no end.
        let parts: Vec<&str> = line.split('`').collect();
        for (n, part) in parts.iter().enumerate() {
            if n % 2 == 1 && n + 1 < parts.len() {
                continue;
            }
            for word in part.split_whitespace() {
                let word = word.trim_start_matches(['(', '[', '"', '\'', '*', '_']);
                let Some(path) = word.strip_prefix('@') else {
                    continue;
                };
                let end = ['.', ',', ';', ':', '!', '?', ')', ']', '"', '\'', '*', '_'];
                let path = path.trim_end_matches(end);
                if !path.is_empty() && !found.iter().any(|other| other == path) {
                    found.push(path.to_string());
                }
            }
        }
    }
    found
}

/// The instructions for a project, from the most general to the most specific, and what the user
/// should know about them.
pub(crate) fn of_project(root: &Path) -> (Vec<Instructions>, Vec<String>) {
    let root = &root.canonical().unwrap_or(root.to_path_buf());
    let mut reader = Reader::new(root, &|_| false);
    for folder in folders(root) {
        for name in FILES {
            reader.add(folder, name, folder);
        }
    }
    (reader.found, reader.notes)
}

/// The instructions of the folders between the project and one in it. Not those that the model has
/// already, and not of what others wrote, such as the packages in `node_modules`.
pub(crate) fn of_folder(
    policy: &WorkspacePolicy,
    dir: &Path,
    is_known: &dyn Fn(&str) -> bool,
) -> (Vec<Instructions>, Vec<String>) {
    let project = policy.canonical_root.as_path();
    let root = policy.root_of(dir).unwrap_or(project);
    let mut reader = Reader::new(root, is_known);
    let mut between: Vec<&Path> = dir.ancestors().take_while(|dir| *dir != root).collect();
    if root != project {
        // Those of the project itself are known from the start, but not those of another folder.
        between.push(root);
        reader.is_other = true;
    }
    between.reverse();
    for folder in between.into_iter().filter(|dir| dir.starts_with(root)) {
        for name in FILES {
            if folder.join(name).symlink_metadata().is_ok() && !is_foreign(root, folder) {
                reader.add(folder, name, root);
            }
        }
    }
    (reader.found, reader.notes)
}

/// Whether a folder is not part of the user's own work, as far as Git knows.
fn is_foreign(root: &Path, dir: &Path) -> bool {
    let inner = dir.strip_prefix(root).unwrap_or(dir);
    let is_named = |part: Component| {
        let name = part.as_os_str();
        name == "node_modules" || name.eq_ignore_ascii_case(".git")
    };
    inner.components().any(is_named)
        || dir
            .ancestors()
            .skip(1)
            .take_while(|above| above.starts_with(root))
            .any(|above| {
                let (rules, _) = ignore::gitignore::Gitignore::new(above.join(".gitignore"));
                rules.matched_path_or_any_parents(dir, true).is_ignore()
            })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, path: &str, text: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn files(found: &[Instructions]) -> Vec<&str> {
        found.iter().map(|one| one.file.as_str()).collect()
    }

    #[test]
    fn links_are_found_in_prose_only() {
        let text = "See @docs/a.md, (@b.md) and **@c.md**. Write to me@example.com.\n\
                    Not `@d.md` or:\n```\n@e.md\n~~~\n```\n- @~/f.md @types/node\nan ` alone @g.md";
        let wanted = ["docs/a.md", "b.md", "c.md", "~/f.md", "types/node", "g.md"];
        assert_eq!(links(text), wanted);
    }

    #[test]
    fn linked_files_are_read_but_only_from_the_project() {
        let place = tempfile::TempDir::new().unwrap();
        let root = &place.path().join("project");
        write(place.path(), "secret.md", "SECRET");
        write(
            root,
            "CLAUDE.md",
            "@docs/one.md @../secret.md @gone.md @x/y",
        );
        // Relative to the file itself. A circle has an end.
        write(root, "docs/one.md", "ONE @two.md @../CLAUDE.md");
        write(root, "docs/two.md", "TWO");
        let (found, notes) = of_project(root);
        assert_eq!(files(&found), ["CLAUDE.md", "docs/one.md", "docs/two.md"]);
        assert!(!found.iter().any(|one| one.text.contains("SECRET")));
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[0].contains("outside of this project"), "{notes:?}");
        assert!(
            notes[1].contains("gone.md, which is not there"),
            "{notes:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_of_the_file_system_leads_nowhere_else_either() {
        let place = tempfile::TempDir::new().unwrap();
        let root = &place.path().join("project");
        write(place.path(), "secret.md", "SECRET");
        write(root, "CLAUDE.md", "@inner.md");
        std::os::unix::fs::symlink("../secret.md", root.join("inner.md")).unwrap();
        let (found, notes) = of_project(root);
        assert_eq!(files(&found), ["CLAUDE.md"]);
        assert!(notes[0].contains("outside of this project"), "{notes:?}");
    }

    #[test]
    fn long_links_are_cut_and_a_chain_ends() {
        let place = tempfile::TempDir::new().unwrap();
        let root = place.path();
        write(root, "CLAUDE.md", "@big.md @1.md");
        write(root, "big.md", &"a line\n".repeat(4_000));
        for n in 1..=6 {
            write(root, &format!("{n}.md"), &format!("N{n} @{}.md", n + 1));
        }
        let (found, _) = of_project(root);
        let wanted = ["CLAUDE.md", "big.md", "1.md", "2.md", "3.md", "4.md"];
        assert_eq!(files(&found), wanted);
        write(root, "big.md", &"a line\n".repeat(9_000));
        let (found, notes) = of_project(root);
        assert!(found[1]
            .text
            .contains("Read `big.md` from line 4572 with `read_file`"));
        assert!(notes[0].starts_with("big.md is long"), "{notes:?}");
    }

    #[test]
    fn a_folder_has_its_own_rules() {
        let place = tempfile::TempDir::new().unwrap();
        let root = &place.path().canonical().unwrap();
        for (path, text) in [
            ("AGENTS.md", "TOP"),
            ("web/AGENTS.md", "WEB @style.md"),
            ("web/style.md", "STYLE"),
            ("web/api/CLAUDE.md", "API"),
            ("web/node_modules/x/AGENTS.md", "PACKAGE"),
            ("web/build/AGENTS.md", "BUILT"),
            ("web/.gitignore", "build/"),
            ("other/AGENTS.md", "OTHER"),
        ] {
            write(root, path, text);
        }
        let none = |_: &str| false;
        let policy =
            WorkspacePolicy::new(root.clone(), crate::policy::PermissionMode::ReadOnly).unwrap();
        let of = |dir: &str| of_folder(&policy, &root.join(dir), &none).0;
        let web = ["web/AGENTS.md", "web/style.md"];
        assert_eq!(
            files(&of("web/api")),
            [&web[..], &["web/api/CLAUDE.md"]].concat()
        );
        assert_eq!(files(&of("web/node_modules/x")), web);
        assert_eq!(files(&of("web/build")), web);
        assert!(of("").is_empty());
        let known = |file: &str| file.starts_with("web/A") || file.ends_with("style.md");
        let (rest, _) = of_folder(&policy, &root.join("web/api"), &known);
        assert_eq!(files(&rest), ["web/api/CLAUDE.md"]);
        assert!(has(&rest[0].block(), "web/api/CLAUDE.md"));
    }
}
