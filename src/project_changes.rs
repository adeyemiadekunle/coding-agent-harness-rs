//! Notices which project files changed, whoever changed them.

use crate::paths::PathExt;
use crate::tools::search_tools::{walk, walk_files};
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

const MAX_FILES: usize = 50_000;
/// Looking has to stay quick next to the command itself.
const MAX_TIME: Duration = Duration::from_millis(400);
/// After this many looks that took too long, the project is too large to bother.
const MAX_SLOW_LOOKS: usize = 3;
/// Larger files are compared by size and time only.
const MAX_READ: u64 = 1024 * 1024;

/// Content kept so that what a command changes can be undone. The rest is only compared.
const MAX_KEPT: u64 = 64 * 1024 * 1024;

/// For files that Git ignores, which are only compared by size and time.
const MAX_IGNORED: usize = 10_000;
const MAX_IGNORED_TIME: Duration = Duration::from_millis(150);

type Stamp = (Option<SystemTime>, u64);

/// What a file held, unless there was no room to keep it.
type Content = Option<Arc<Kept>>;

#[derive(Debug)]
pub struct Kept {
    pub bytes: Vec<u8>,
    pub permissions: std::fs::Permissions,
}

/// What the project looked like at one moment.
#[derive(Debug, Clone)]
pub struct ProjectState {
    /// Every file that Git does not ignore, by hash, with its content.
    files: BTreeMap<PathBuf, (u64, Content)>,
    /// The files that Git ignores, without build output and dependencies. `None` if there are too
    /// many to look at quickly.
    ignored: Option<BTreeMap<PathBuf, Stamp>>,
    /// The folders that were looked at, and where each really is, without links.
    roots: Vec<(PathBuf, PathBuf)>,
    taken: SystemTime,
}

impl PartialEq for ProjectState {
    fn eq(&self, other: &Self) -> bool {
        let hashes = |s: &Self| {
            s.files
                .iter()
                .map(|(p, (h, _))| (p.clone(), *h))
                .collect::<Vec<_>>()
        };
        hashes(self) == hashes(other)
    }
}

impl Eq for ProjectState {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Created,
    Edited,
    Deleted,
}

/// Remembers the hashes of files, so that only files that were written since are read again.
#[derive(Debug, Default)]
pub struct ProjectWatch {
    known: Mutex<HashMap<PathBuf, (Stamp, u64, Content)>>,
    slow_looks: AtomicUsize,
    slow_looks_at_ignored: AtomicUsize,
}

fn stamp_of(meta: &std::fs::Metadata) -> Stamp {
    (meta.modified().ok(), meta.len())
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
    /// Looks at a project, and at other folders that are worked in. `None` if that is too much to look
    /// at quickly.
    pub fn look(&self, root: &Path, folders: &[PathBuf]) -> Option<ProjectState> {
        if self.slow_looks.load(Ordering::Relaxed) >= MAX_SLOW_LOOKS {
            return None;
        }
        let start = Instant::now();
        let mut state = BTreeMap::new();
        let mut kept = 0;
        let roots = || std::iter::once(root).chain(folders.iter().map(PathBuf::as_path));
        let entries =
            roots().flat_map(|root| walk_files(root, true, false).map(move |e| (root, e)));
        for (root, entry) in entries {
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
            let stamp = stamp_of(&meta);
            let known = self.known.lock().unwrap().get(path).cloned();
            let (hash, content) = match known {
                Some((then, hash, content)) if then == stamp && stamp.0.is_some() => {
                    (hash, content)
                }
                _ => {
                    let bytes = (meta.len() <= MAX_READ).then(|| std::fs::read(path).ok());
                    let (hash, content) = match bytes.flatten() {
                        Some(bytes) => {
                            let fits = kept + bytes.len() as u64 <= MAX_KEPT;
                            (
                                hash_of(&bytes),
                                fits.then(|| {
                                    let permissions = meta.permissions();
                                    Arc::new(Kept { bytes, permissions })
                                }),
                            )
                        }
                        None => (hash_of(stamp), None),
                    };
                    let entry = (stamp, hash, content.clone());
                    self.known.lock().unwrap().insert(path.to_path_buf(), entry);
                    (hash, content)
                }
            };
            kept += content.as_ref().map_or(0, |c| c.bytes.len() as u64);
            state.insert(path.to_path_buf(), (hash, content));
        }
        Some(ProjectState {
            ignored: self.look_at_ignored(roots(), &state),
            files: state,
            roots: roots()
                .map(|root| {
                    (
                        root.into(),
                        root.canonical().unwrap_or_else(|_| root.into()),
                    )
                })
                .collect(),
            taken: SystemTime::now(),
        })
    }

    fn look_at_ignored<'a>(
        &self,
        roots: impl Iterator<Item = &'a Path>,
        files: &BTreeMap<PathBuf, (u64, Content)>,
    ) -> Option<BTreeMap<PathBuf, Stamp>> {
        if self.slow_looks_at_ignored.load(Ordering::Relaxed) >= MAX_SLOW_LOOKS {
            return None;
        }
        let start = Instant::now();
        let mut found = BTreeMap::new();
        let everything = |root: &Path| {
            let mut everything = walk(root, true, true);
            everything.filter_entry(|e| {
                let name = Path::new(e.file_name());
                let skipped = [".git", ".kestrel", ".harness", "target", "node_modules"];
                e.depth() == 0 || !(skipped.iter().any(|s| name == Path::new(s)) || is_cache(name))
            });
            everything.build().flatten()
        };
        for entry in roots.flat_map(everything) {
            if found.len() >= MAX_IGNORED || start.elapsed() > MAX_IGNORED_TIME {
                self.slow_looks_at_ignored.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            let is_file = entry.file_type().is_some_and(|t| t.is_file());
            if !is_file || files.contains_key(entry.path()) {
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                found.insert(entry.into_path(), stamp_of(&meta));
            }
        }
        Some(found)
    }
}

impl ProjectState {
    /// What the file held, if that was kept.
    pub fn content(&self, path: &Path) -> Content {
        self.files.get(path)?.1.clone()
    }

    /// Where a file of the project really was at this moment, also if a folder on the way to it is a
    /// link now.
    pub fn real_place(&self, path: &Path) -> PathBuf {
        let mut places = self.roots.iter().filter_map(|(root, real)| {
            let rel = path.strip_prefix(root).ok()?;
            Some(real.join(rel))
        });
        places.next().unwrap_or_else(|| path.to_path_buf())
    }

    /// Whether a file that is new in `changes` was there before after all: Git ignored it then, or it
    /// was moved here from a place that is not watched. When in doubt it was, as undoing would
    /// delete it.
    pub fn was_there_unseen(&self, path: &Path, changes: &[(PathBuf, Change)]) -> bool {
        let Ok(meta) = path.symlink_metadata() else {
            return false;
        };
        // File systems can be a little behind the clock.
        let start = self.taken - Duration::from_millis(15);
        if self.ignored.as_ref().is_some_and(|i| i.contains_key(path)) {
            return true;
        }
        match (meta.created(), meta.modified()) {
            (Ok(created), _) => created < start,
            (_, Ok(modified)) => {
                let rules = [".gitignore", ".ignore"];
                modified < start
                    || changes
                        .iter()
                        .any(|(p, _)| rules.iter().any(|r| p.ends_with(r)))
            }
            _ => true,
        }
    }

    /// The files that Git ignored before and that were changed or deleted since. `None` if that is not
    /// known.
    pub fn ignored_changes_since(&self, before: &Self) -> Option<Vec<PathBuf>> {
        let now = self.ignored.as_ref()?;
        let changed = |path: &Path, then: &Stamp| {
            let on_disk = || path.symlink_metadata().ok().map(|m| stamp_of(&m));
            now.get(path).copied().or_else(on_disk).as_ref() != Some(then)
        };
        let earlier = before.ignored.as_ref()?.iter();
        Some(
            earlier
                .filter(|(path, then)| changed(path, then))
                .map(|(path, _)| path.clone())
                .collect(),
        )
    }

    pub fn changes_since(&self, before: &Self) -> Vec<(PathBuf, Change)> {
        let mut changes = Vec::new();
        for (path, (hash, _)) in &self.files {
            match before.files.get(path).map(|(hash, _)| hash) {
                None => changes.push((path.clone(), Change::Created)),
                Some(old) if old != hash => changes.push((path.clone(), Change::Edited)),
                Some(_) => {}
            }
        }
        let gone = before
            .files
            .keys()
            .filter(|path| !self.files.contains_key(*path));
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
        let before = watch.look(root, &[]).unwrap();
        assert_eq!(watch.look(root, &[]).unwrap(), before);

        std::thread::sleep(Duration::from_millis(20));
        write("same", "one");
        write("ignored.log", "two");
        write("__pycache__/a.pyc", "two");
        assert!(watch
            .look(root, &[])
            .unwrap()
            .changes_since(&before)
            .is_empty());

        write("edited", "two");
        write("new", "");
        std::fs::remove_file(root.join("gone")).unwrap();
        assert_eq!(
            watch.look(root, &[]).unwrap().changes_since(&before),
            [
                (root.join("edited"), Change::Edited),
                (root.join("gone"), Change::Deleted),
                (root.join("new"), Change::Created),
            ]
        );
    }
}
