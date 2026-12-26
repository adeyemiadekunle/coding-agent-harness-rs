//! Files that Kestrel keeps for itself in the project's data folder, such as logs and copies.
//!
//! Commands can write to that folder too. So nothing here goes through a link that one of them may
//! have left, which could lead out of the project.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Creates a folder that only the user can see into. Fails if anything has that name already.
pub(crate) fn new_dir(path: &Path) -> io::Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

/// Creates a file that only the user can read. Fails if anything has that name already.
pub(crate) fn new_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// What Kestrel puts into the data folder by itself. The rest, such as skills, may be shared.
const IGNORED: &str = "# Written by Kestrel, so that conversations and logs do not get into Git.
/.gitignore
/audit.jsonl
/memory.json*
/open/
/output/
/sessions/
/tasks/
/undone/
/worktrees/
";

fn real_dir(path: &Path) -> io::Result<()> {
    match path.symlink_metadata() {
        Ok(there) if there.is_dir() => Ok(()),
        Ok(_) => {
            let why = format!("{} is not a real folder", path.display());
            Err(io::Error::other(why))
        }
        Err(_) => match new_dir(path) {
            // Another Kestrel may have been faster.
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
            _ => Ok(()),
        },
    }
}

/// The data folder of the project, where Git is told what to ignore.
pub(crate) fn base(root: &Path) -> io::Result<PathBuf> {
    let base = crate::config::workspace_data_dir(root);
    real_dir(&base)?;
    if let Ok(mut rules) = new_file(&base.join(".gitignore")) {
        rules.write_all(IGNORED.as_bytes())?;
    }
    Ok(base)
}

/// The folder `name` in the data folder of the project, which Git is told to ignore.
pub(crate) fn dir(root: &Path, name: &str) -> io::Result<PathBuf> {
    let dir = base(root)?.join(name);
    real_dir(&dir)?;
    if let Ok(mut rules) = new_file(&dir.join(".gitignore")) {
        rules.write_all(b"*\n")?;
    }
    Ok(dir)
}

/// A name that sorts by time and that no other Kestrel uses.
pub(crate) fn fresh_name() -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let now = now.map_or(0, |t| t.as_secs());
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{now}-{}-{n:04}", std::process::id())
}

/// Deletes the oldest entries that `fresh_name` named, except for `keep` of them.
fn forget_old(dir: &Path, keep: usize) {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let is_ours = |name: &str| name.starts_with(|c: char| c.is_ascii_digit());
    let mut ours: Vec<PathBuf> = entries
        .filter(|e| e.file_name().to_str().is_some_and(is_ours))
        .map(|e| e.path())
        .collect();
    ours.sort();
    let old = ours.len().saturating_sub(keep);
    for path in &ours[..old] {
        let is_dir = path.symlink_metadata().is_ok_and(|m| m.is_dir());
        let _ = if is_dir {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_file(path)
        };
    }
}

/// Saves a text under a new name, and deletes all but the last `keep`.
pub(crate) fn save(root: &Path, folder: &str, text: &str, keep: usize) -> io::Result<PathBuf> {
    let dir = dir(root, folder)?;
    let path = dir.join(format!("{}.txt", fresh_name()));
    new_file(&path)?.write_all(text.as_bytes())?;
    forget_old(&dir, keep);
    Ok(path)
}

/// A folder for copies of project files.
#[derive(Debug)]
pub(crate) struct Copies {
    pub dir: PathBuf,
    root: PathBuf,
}

impl Copies {
    const KEPT: usize = 20;

    pub fn new(root: &Path) -> io::Result<Self> {
        let all = dir(root, "undone")?;
        let dir = all.join(fresh_name());
        new_dir(&dir)?;
        forget_old(&all, Self::KEPT);
        let root = root.to_path_buf();
        Ok(Self { dir, root })
    }

    pub fn add(&self, path: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
        let outside = || io::Error::other("it is no file of a folder");
        let copy = match path.strip_prefix(&self.root) {
            Ok(name) => self.dir.join(name),
            // From another folder that is worked in.
            Err(_) => {
                let parts = path.components();
                let names = parts.filter(|part| matches!(part, std::path::Component::Normal(_)));
                self.dir
                    .join("other-folders")
                    .join(names.collect::<PathBuf>())
            }
        };
        std::fs::create_dir_all(copy.parent().ok_or_else(outside)?)?;
        new_file(&copy)?.write_all(bytes)?;
        Ok(copy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_latest_are_kept() {
        let root = tempfile::TempDir::new().unwrap();
        for n in 0..5 {
            save(root.path(), "output", &n.to_string(), 2).unwrap();
        }
        let dir = dir(root.path(), "output").unwrap();
        let mut texts: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name() != ".gitignore")
            .map(|e| std::fs::read_to_string(e.path()).unwrap())
            .collect();
        texts.sort();
        assert_eq!(texts, ["3", "4"]);
        let rules = std::fs::read_to_string(dir.join(".gitignore")).unwrap();
        assert_eq!(rules, "*\n");
    }

    #[cfg(unix)]
    #[test]
    fn nothing_is_written_through_a_link() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let (root, outside) = (
            tempfile::TempDir::new().unwrap(),
            tempfile::TempDir::new().unwrap(),
        );
        std::fs::create_dir(root.path().join(".kestrel")).unwrap();
        symlink(outside.path(), root.path().join(".kestrel/output")).unwrap();
        assert!(save(root.path(), "output", "x", 2).is_err());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);

        let path = save(root.path(), "other", "x", 2).unwrap();
        let mode = std::fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
