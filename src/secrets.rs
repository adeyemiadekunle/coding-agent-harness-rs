//! Keeps API keys and other credentials out of what the model sees.
//!
//! Tool output has every known credential value replaced, and tools that read files hide the
//! values in `.env` files. This stops accidental exposure. It cannot stop a command that encodes a
//! key before printing it, which is what the sandbox and approvals are for.

use crate::paths::PathExt;
use crate::sandbox::is_secret_env_var;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use walkdir::WalkDir;

/// Shown to the model in place of a credential.
pub const HIDDEN: &str = "[hidden by kestrel]";

/// Credentials this process has loaded or used, by value.
fn known() -> &'static Mutex<BTreeSet<String>> {
    static KNOWN: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();
    KNOWN.get_or_init(Default::default)
}

/// Marks a value as a credential for the rest of the process.
pub fn register(value: &str) {
    known()
        .lock()
        .unwrap()
        .extend(distinctive_parts(value).map(str::to_string));
}

/// Splits multi-line values into lines and drops parts so ordinary that hiding them would garble
/// unrelated output, such as the password `postgres` or a URL without a login.
fn distinctive_parts(value: &str) -> impl Iterator<Item = &str> {
    value.lines().map(str::trim).filter(|v| {
        let mixed =
            v.chars().any(|c| c.is_ascii_digit()) && v.chars().any(|c| c.is_ascii_alphabetic());
        let plain_url = v.contains("://") && !v.contains('@');
        !plain_url && !v.starts_with("-----") && (v.len() >= 20 || (v.len() >= 8 && mixed))
    })
}

/// True for `.env`, `.env.local`, `prod.env`, `.envrc` and the like, but not for templates that
/// are meant to be shared.
pub fn is_env_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    let template = ["example", "sample", "template", "dist", "defaults"]
        .iter()
        .any(|t| name.split(['.', '-', '_']).any(|part| part == *t));
    !template
        && (name == ".env"
            || name == ".envrc"
            || name.starts_with(".env.")
            || name.ends_with(".env"))
}

/// Finds the byte range of each credential value in the text of a `.env` file.
fn credentials_in(text: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut offset = 0;
    while offset < text.len() {
        let line_end = text[offset..].find('\n').map_or(text.len(), |i| offset + i);
        let line = &text[offset..line_end];
        let next = line_end + 1;
        // Commented-out keys are often still valid.
        let body = line.trim_start_matches(|c: char| c.is_whitespace() || c == '#');
        let Some((name, raw_value)) = body.split_once('=') else {
            offset = next;
            continue;
        };
        let name = name.trim().trim_start_matches("export ").trim();
        let value = raw_value.trim_start();
        let start = line_end - value.len();
        let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''));
        // A quoted value may span lines, as private keys do.
        let end = match quote {
            Some(q) if !value[1..].contains(q) => text[start + 1..]
                .find(q)
                .map_or(line_end, |i| start + 1 + i + 1),
            _ => line_end,
        };
        let inner = text[start..end]
            .trim()
            .trim_matches(|c| c == '"' || c == '\'');
        let looks_random = inner.len() >= 20
            && !inner.contains(' ')
            && !(inner.contains("://") && !inner.contains('@'))
            && inner.chars().any(|c| c.is_ascii_digit())
            && inner.chars().any(|c| c.is_ascii_alphabetic());
        if !inner.is_empty() && (is_secret_env_var(name) || looks_random) {
            found.push(start..end);
        }
        offset = text[end..].find('\n').map_or(text.len(), |i| end + i + 1);
    }
    found
}

/// Replaces credential values in the text of a `.env` file, keeping names, comments, other
/// settings and the number of lines.
pub fn mask_env_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for value in credentials_in(text) {
        out.push_str(&text[copied..value.start]);
        let lines = text[value.clone()].matches('\n').count();
        out.push_str(HIDDEN);
        for _ in 0..lines {
            out.push('\n');
            out.push_str(HIDDEN);
        }
        copied = value.end;
    }
    out.push_str(&text[copied..]);
    out
}

/// The text of a workspace file as the model may see it.
pub fn visible_text(path: &Path, text: String) -> String {
    if is_env_file(path) {
        mask_env_text(&text)
    } else {
        text
    }
}

/// Refuses to overwrite a file with text in which its credentials were hidden, which would destroy
/// them. Files that already contain the marker, such as this one, are left alone.
pub fn check_overwrite(path: &Path, new_text: &str) -> Result<(), String> {
    if !new_text.contains(HIDDEN)
        || std::fs::read_to_string(path).map_or(true, |old| old.contains(HIDDEN))
    {
        return Ok(());
    }
    Err(format!(
        "this would replace a credential in {} with the text \"{HIDDEN}\". Change only the lines you need with edit_file.",
        path.display()
    ))
}

type Listing = BTreeMap<PathBuf, (Instant, Vec<PathBuf>)>;

/// Other folders whose keys are kept out of what the model sees of a project.
static ALSO: Mutex<BTreeSet<(PathBuf, PathBuf)>> = Mutex::new(BTreeSet::new());

pub(crate) fn look_in_too(root: &Path, folder: &Path) {
    let mut also = ALSO.lock().unwrap();
    also.insert((root.to_path_buf(), folder.to_path_buf()));
}

fn also_in(root: &Path) -> Vec<PathBuf> {
    let also = ALSO.lock().unwrap();
    if also.is_empty() {
        return Vec::new();
    }
    let root = root.canonical().unwrap_or_else(|_| root.to_path_buf());
    let of_this = also.iter().filter(|(project, _)| *project == root);
    of_this.map(|(_, folder)| folder.clone()).collect()
}

fn listings() -> std::sync::MutexGuard<'static, Listing> {
    static LISTINGS: OnceLock<Mutex<Listing>> = OnceLock::new();
    LISTINGS.get_or_init(Default::default).lock().unwrap()
}

/// Makes the next look at a workspace search it for `.env` files again, as something may have
/// written one.
pub(crate) fn look_again() {
    listings().clear();
}

/// Finds the `.env` files of a workspace. The list is kept for a while because this runs after
/// every tool call.
fn env_files(root: &Path) -> Vec<PathBuf> {
    if let Some((at, files)) = listings().get(root) {
        if at.elapsed() < Duration::from_secs(60) {
            return files.clone();
        }
    }
    let files: Vec<PathBuf> = WalkDir::new(root)
        .max_depth(5)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            e.depth() == 0
                || !e.file_type().is_dir()
                || !matches!(
                    name.as_ref(),
                    "node_modules" | "target" | ".git" | ".venv" | "venv" | "dist" | "build"
                )
        })
        .flatten()
        .filter(|e| !e.file_type().is_dir() && is_env_file(e.path()))
        .map(|e| e.into_path())
        .take(100)
        .collect();
    listings().insert(root.to_path_buf(), (Instant::now(), files.clone()));
    files
}

/// Replaces every known credential value in tool output.
pub fn redact(text: &str, workspace_root: &Path) -> Option<String> {
    let mut values: Vec<String> = known().lock().unwrap().iter().cloned().collect();
    let mut paths = Vec::new();
    for root in std::iter::once(workspace_root.to_path_buf()).chain(also_in(workspace_root)) {
        paths.extend(env_files(&root));
        // Always look at the usual place, which may have been written a moment ago.
        paths.push(root.join(".env"));
    }
    for path in paths {
        let small = std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() < 256 * 1024);
        let Some(contents) = small.then(|| std::fs::read(&path).ok()).flatten() else {
            continue;
        };
        let contents = String::from_utf8_lossy(&contents);
        for range in credentials_in(&contents) {
            let value = contents[range].trim();
            let value = match value.chars().next() {
                Some('"' | '\'') => value.trim_matches(|c| c == '"' || c == '\''),
                // An unquoted value may be followed by a comment.
                _ => value.split(" #").next().unwrap_or(value).trim(),
            };
            values.extend(distinctive_parts(value).map(str::to_string));
        }
    }
    values.retain(|v| text.contains(v.as_str()));
    if values.is_empty() {
        return None;
    }
    // Longest first, so a value that contains another is replaced whole.
    values.sort_by_key(|v| std::cmp::Reverse(v.len()));
    let mut out = text.to_string();
    for v in &values {
        out = out.replace(v.as_str(), HIDDEN);
    }
    Some(out)
}

/// Whether a text holds a credential: a known one, or something that looks like one.
pub(crate) fn holds_secret(text: &str, workspace_root: &Path) -> bool {
    const STARTS: [&str; 14] = [
        "sk-",
        "sk_live_",
        "ghp_",
        "gho_",
        "ghs_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "AKIA",
        "AIza",
        "nvapi-",
        "npm_",
        "eyJ",
    ];
    let mut words = text.split(|c: char| c.is_whitespace() || "\"'`=:,;()<>".contains(c));
    let looks_like_one = words.any(|word| {
        let has_digit = word.chars().any(|c| c.is_ascii_digit());
        word.len() >= 20 && has_digit && STARTS.iter().any(|start| word.starts_with(start))
    });
    looks_like_one
        || text.contains(HIDDEN)
        || text.contains("PRIVATE KEY-----")
        || !credentials_in(text).is_empty()
        || redact(text, workspace_root).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_file_names() {
        for yes in [
            ".env",
            ".env.local",
            "a/prod.env",
            ".envrc",
            ".ENV.production",
        ] {
            assert!(is_env_file(Path::new(yes)), "{yes}");
        }
        for no in [
            ".env.example",
            ".env.sample",
            "example.env",
            "env.rs",
            "environment",
        ] {
            assert!(!is_env_file(Path::new(no)), "{no}");
        }
    }

    #[test]
    fn masking_keeps_names_settings_and_line_count() {
        let text = "# note\nPORT=3000\nexport OPENAI_API_KEY=\"sk-1\"\nPEM_PRIVATE_KEY=\"-----BEGIN\nabc\n-----END\"\n#OLD_TOKEN=zzz\nSTRIPE=sk_live_0123456789abcdef\nURL=https://example.com/a/long/path1\nSHORT_SECRET=é\n";
        let masked = mask_env_text(text);
        for gone in ["sk-1", "BEGIN", "abc\n", "zzz", "sk_live", "é"] {
            assert!(!masked.contains(gone), "{gone} in {masked}");
        }
        for kept in [
            "# note",
            "PORT=3000",
            "export OPENAI_API_KEY=[hidden",
            "https://example.com/a/long/path1",
        ] {
            assert!(masked.contains(kept), "{kept} not in {masked}");
        }
        assert_eq!(masked.lines().count(), text.lines().count());
    }

    #[test]
    fn unfinished_quotes_do_not_panic_or_leak() {
        for text in [
            "A_KEY=",
            "X_TOKEN=\"",
            "X_TOKEN=\"abc",
            "=\n=",
            "X_TOKEN='é",
        ] {
            let masked = mask_env_text(text);
            assert!(!masked.contains("abc") && !masked.contains('é'), "{masked}");
        }
    }

    #[test]
    fn redaction_spares_ordinary_words() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("apps/api")).unwrap();
        std::fs::write(
            dir.path().join(".env"),
            // Split so that secret scanners do not report this made-up value.
            format!(
                "{}=postgres\nMY_API_KEY=abcd1234efgh # prod\n",
                "DB_PASSWORD"
            ),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("apps/api/.env.local"),
            "OTHER_TOKEN='tok-99-nested'\n",
        )
        .unwrap();
        let out = redact("postgres abcd1234efgh tok-99-nested", dir.path()).unwrap();
        assert_eq!(out, format!("postgres {HIDDEN} {HIDDEN}"));
        assert!(redact("nothing here", dir.path()).is_none());
    }
}
