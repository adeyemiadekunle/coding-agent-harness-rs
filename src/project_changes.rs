//! Notices which project files changed, whoever changed them.

use crate::tools::search_tools::walk_files;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

const MAX_FILES: usize = 20_000;
/// Looking has to stay quick next to the command itself.
const MAX_TIME: Duration = Duration::from_millis(400);
/// After this many looks that took too long, the project is too large to bother.
const MAX_SLOW_LOOKS: usize = 3;
/// Larger files are compared by size and time only.
const MAX_READ: u64 = 1024 * 1024;

type Stamp = (Option<SystemTime>, u64);

/// A hash of every file in the project that Git does not ignore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectState(BTreeMap<PathBuf, u64>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Created,
    Edited,
    Deleted,
}

/// Remembers the hashes of files, so that only files that were written since are read again.
#[derive(Debug, Default)]
pub struct ProjectWatch {
    known: Mutex<HashMap<PathBuf, (Stamp, u64)>>,
    slow_looks: AtomicUsize,
}

fn hash_of(value: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// Files that tools write for themselves, which not every project tells Git to ignore.
fn is_cache(path: &Path) -> bool {
    path.components().any(|part| {
        matches!(
            part.as_os_str().to_str(),
            Some(
                "__pycache__"
                    | ".pytest_cache"
                    | ".mypy_cache"
                    | ".ruff_cache"
                    | ".venv"
                    | "venv"
                    | ".DS_Store"
            )
        )
    })
}

impl ProjectWatch {
    /// `None` if the project is too large to look at quickly.
    pub fn look(&self, root: &Path) -> Option<ProjectState> {
        if self.slow_looks.load(Ordering::Relaxed) >= MAX_SLOW_LOOKS {
            return None;
        }
        let start = Instant::now();
        let mut state = BTreeMap::new();
        for entry in walk_files(root, true, false) {
            if state.len() >= MAX_FILES || start.elapsed() > MAX_TIME {
                // What was read so far is remembered, so the next look gets further.
                self.slow_looks.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            let path = entry.path();
            if is_cache(path.strip_prefix(root).unwrap_or(path)) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let stamp = (meta.modified().ok(), meta.len());
            let known = self.known.lock().unwrap().get(path).copied();
            let hash = match known {
                Some((then, hash)) if then == stamp && stamp.0.is_some() => hash,
                _ => {
                    let bytes = (meta.len() <= MAX_READ).then(|| std::fs::read(path).ok());
                    let hash = match bytes.flatten() {
                        Some(bytes) => hash_of(bytes),
                        None => hash_of(stamp),
                    };
                    let entry = (stamp, hash);
                    self.known.lock().unwrap().insert(path.to_path_buf(), entry);
                    hash
                }
            };
            state.insert(path.to_path_buf(), hash);
        }
        Some(ProjectState(state))
    }
}

impl ProjectState {
    pub fn changes_since(&self, before: &Self) -> Vec<(PathBuf, Change)> {
        let mut changes = Vec::new();
        for (path, hash) in &self.0 {
            match before.0.get(path) {
                None => changes.push((path.clone(), Change::Created)),
                Some(old) if old != hash => changes.push((path.clone(), Change::Edited)),
                Some(_) => {}
            }
        }
        let gone = before.0.keys().filter(|path| !self.0.contains_key(*path));
        changes.extend(gone.map(|path| (path.clone(), Change::Deleted)));
        changes.sort_by(|a, b| a.0.cmp(&b.0));
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_changes_to_files_git_would_track_count() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let write = |name: &str, text: &str| std::fs::write(root.join(name), text).unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::create_dir(root.join("__pycache__")).unwrap();
        write(".gitignore", "*.log\n");
        for name in ["edited", "same", "gone", "ignored.log"] {
            write(name, "one");
        }
        let watch = ProjectWatch::default();
        let before = watch.look(root).unwrap();
        assert_eq!(watch.look(root).unwrap(), before);

        std::thread::sleep(Duration::from_millis(20));
        write("same", "one");
        write("ignored.log", "two");
        write("__pycache__/a.pyc", "two");
        assert!(watch.look(root).unwrap().changes_since(&before).is_empty());

        write("edited", "two");
        write("new", "");
        std::fs::remove_file(root.join("gone")).unwrap();
        assert_eq!(
            watch.look(root).unwrap().changes_since(&before),
            [
                (root.join("edited"), Change::Edited),
                (root.join("gone"), Change::Deleted),
                (root.join("new"), Change::Created),
            ]
        );
    }
}
