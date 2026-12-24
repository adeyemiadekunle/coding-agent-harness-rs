use crate::project_changes::{Change, ProjectState, ProjectWatch};
use anyhow::{bail, Context, Result};
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

#[derive(Debug, Clone)]
pub struct FileSnapshot {
    pub path: PathBuf,
    /// `None` means the file did not exist before the turn (newly created).
    pub previous_bytes: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default)]
pub struct TurnCheckpoint {
    pub turn_index: usize,
    pub snapshots: BTreeMap<PathBuf, FileSnapshot>,
}

/// Tracks pre-write file snapshots per turn and nested transactional savepoints
/// so `/undo`, `/diff`, atomic Code Mode scripts, and `dry_run` previews work cleanly.
#[derive(Debug, Default)]
pub struct CheckpointManager {
    turns: Mutex<Vec<TurnCheckpoint>>,
    savepoints: Mutex<Vec<BTreeMap<PathBuf, FileSnapshot>>>,
    /// Files edited since the project was last checked.
    unchecked: Mutex<BTreeSet<PathBuf>>,
    edits: AtomicUsize,
    /// Writes that left the file as it was.
    idle_writes: AtomicUsize,
    /// Hash of each file as the model last read or wrote it, and when that was.
    seen: Mutex<HashMap<PathBuf, (u64, usize)>>,
    clock: AtomicUsize,
    watch: ProjectWatch,
}

fn content_hash(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

impl CheckpointManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Notes the content of a file that the model now knows.
    pub fn mark_seen(&self, path: &Path, bytes: &[u8]) {
        let now = self.clock.fetch_add(1, Ordering::Relaxed);
        let entry = (content_hash(bytes), now);
        self.seen.lock().unwrap().insert(path.to_path_buf(), entry);
    }

    /// Files the model read or wrote, the latest first.
    pub fn recent_files(&self) -> Vec<PathBuf> {
        let seen = self.seen.lock().unwrap();
        let mut files: Vec<_> = seen.iter().map(|(path, (_, at))| (*at, path)).collect();
        files.sort_unstable_by(|a, b| b.cmp(a));
        files.into_iter().map(|(_, path)| path.clone()).collect()
    }

    /// Whether something else changed the file since the model last read or wrote it.
    pub fn changed_since_seen(&self, path: &Path) -> bool {
        let Some((seen, _)) = self.seen.lock().unwrap().get(path).copied() else {
            return false;
        };
        std::fs::read(path).is_ok_and(|now| content_hash(&now) != seen)
    }

    /// Notes a finished edit, which now needs checking. `known` is the new content, unless the
    /// file held changes that the model has not seen.
    pub fn mark_edited(&self, path: &Path, known: Option<&[u8]>) {
        if let Some(bytes) = known {
            self.mark_seen(path, bytes);
        }
        self.unchecked.lock().unwrap().insert(path.to_path_buf());
        self.edits.fetch_add(1, Ordering::Relaxed);
    }

    pub fn mark_checked(&self) {
        self.unchecked.lock().unwrap().clear();
    }

    pub fn unchecked_files(&self) -> Vec<PathBuf> {
        self.unchecked.lock().unwrap().iter().cloned().collect()
    }

    /// Notes a write of exactly what the file already holds.
    pub fn mark_unchanged(&self, path: &Path, bytes: &[u8]) {
        self.mark_seen(path, bytes);
        self.idle_writes.fetch_add(1, Ordering::Relaxed);
    }

    pub fn idle_write_count(&self) -> usize {
        self.idle_writes.load(Ordering::Relaxed)
    }

    pub(crate) fn project_state(&self, root: &Path) -> Option<ProjectState> {
        self.watch.look(root)
    }

    /// Notes what a command changed since `before` as edits, and lists it. `None` if the project
    /// is too large to tell.
    pub(crate) fn mark_changed_since(
        &self,
        before: &ProjectState,
        root: &Path,
    ) -> Option<Vec<(PathBuf, Change)>> {
        let changes = self.project_state(root)?.changes_since(before);
        for (path, _) in &changes {
            self.mark_edited(path, None);
        }
        Some(changes)
    }

    /// Number of edits made in this session.
    pub fn edit_count(&self) -> usize {
        self.edits.load(Ordering::Relaxed)
    }

    pub fn begin_turn(&self) -> usize {
        let mut guard = self.turns.lock().unwrap();
        let idx = guard.len() + 1;
        guard.push(TurnCheckpoint {
            turn_index: idx,
            snapshots: BTreeMap::new(),
        });
        idx
    }

    /// Starts a nested transactional savepoint (used by `code_execute` atomic/dry-run).
    pub fn begin_savepoint(&self) -> usize {
        let mut sp_guard = self.savepoints.lock().unwrap();
        sp_guard.push(BTreeMap::new());
        sp_guard.len()
    }

    /// Commits the top savepoint into its parent savepoint or the active turn checkpoint.
    pub fn commit_savepoint(&self) -> Result<()> {
        let popped = {
            let mut sp_guard = self.savepoints.lock().unwrap();
            sp_guard.pop()
        };
        let Some(entries) = popped else {
            return Ok(());
        };
        let mut sp_guard = self.savepoints.lock().unwrap();
        if let Some(outer) = sp_guard.last_mut() {
            for (path, snap) in entries {
                outer.entry(path).or_insert(snap);
            }
            return Ok(());
        }
        drop(sp_guard);

        let mut turns_guard = self.turns.lock().unwrap();
        if turns_guard.is_empty() {
            turns_guard.push(TurnCheckpoint {
                turn_index: 1,
                snapshots: BTreeMap::new(),
            });
        }
        let current = turns_guard.last_mut().unwrap();
        for (path, snap) in entries {
            current.snapshots.entry(path).or_insert(snap);
        }
        Ok(())
    }

    /// Rolls back all file modifications recorded in the top savepoint.
    pub fn rollback_savepoint(&self) -> Result<Vec<PathBuf>> {
        let popped = {
            let mut sp_guard = self.savepoints.lock().unwrap();
            sp_guard.pop()
        };
        let Some(entries) = popped else {
            return Ok(Vec::new());
        };
        let restored = restore_snapshots(entries)?;
        // The model saw these before the script it just rolled back.
        for path in &restored {
            let known = self.seen.lock().unwrap().contains_key(path);
            match std::fs::read(path) {
                Ok(bytes) if known => self.mark_seen(path, &bytes),
                _ => {
                    self.seen.lock().unwrap().remove(path);
                }
            }
            if !self.is_recorded(path) {
                self.unchecked.lock().unwrap().remove(path);
            }
        }
        Ok(restored)
    }

    /// Shows the lines that the active savepoint changed.
    pub fn savepoint_changes(&self) -> Option<String> {
        const SHOWN_LINES: usize = 40;
        let sp_guard = self.savepoints.lock().unwrap();
        let mut shown = Vec::new();
        let mut files = 0;
        for (path, snap) in sp_guard.last()?.iter() {
            let now = std::fs::read(path).unwrap_or_default();
            let before = snap.previous_bytes.as_deref().unwrap_or_default();
            if now == before {
                continue;
            }
            files += 1;
            let name = path.file_name().unwrap_or(path.as_os_str());
            let (old, new) = (
                String::from_utf8_lossy(before),
                String::from_utf8_lossy(&now),
            );
            let (old, new): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
            let start = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
            let end = old[start..]
                .iter()
                .rev()
                .zip(new[start..].iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            shown.push(format!(
                "{}: {} -> {} lines",
                name.to_string_lossy(),
                old.len(),
                new.len()
            ));
            // The content of a new file is what the script just wrote.
            if snap.previous_bytes.is_none() || shown.len() > SHOWN_LINES {
                continue;
            }
            let line = |mark: &str, text: &str| {
                format!("{mark} {}", text.chars().take(160).collect::<String>())
            };
            let changed = &new[start..new.len() - end];
            shown.extend(changed.iter().take(8).map(|l| line("+", l)));
            if changed.len() > 8 {
                shown.push(format!("  ... {} more lines", changed.len() - 8));
            }
        }
        if files == 0 {
            return None;
        }
        let more = shown.len().saturating_sub(SHOWN_LINES);
        shown.truncate(SHOWN_LINES);
        if more > 0 {
            shown.push(format!("... {more} more lines"));
        }
        Some(format!("[{files} file(s) changed]\n{}", shown.join("\n")))
    }

    /// Returns `+`/`-`/`M` diff lines for the active savepoint before commit or rollback.
    pub fn savepoint_diff_preview(&self) -> Vec<String> {
        let sp_guard = self.savepoints.lock().unwrap();
        let Some(sp) = sp_guard.last() else {
            return Vec::new();
        };
        format_snapshot_diffs(sp)
    }

    /// Captures the first pre-modification state of `path` in the active savepoint or turn.
    pub fn record_before_write(&self, path: &Path) -> Result<()> {
        let mut sp_guard = self.savepoints.lock().unwrap();
        if let Some(top_sp) = sp_guard.last_mut() {
            if top_sp.contains_key(path) {
                return Ok(());
            }
            let snap = capture_snapshot(path)?;
            top_sp.insert(path.to_path_buf(), snap);
            return Ok(());
        }
        drop(sp_guard);

        let mut guard = self.turns.lock().unwrap();
        if guard.is_empty() {
            guard.push(TurnCheckpoint {
                turn_index: 1,
                snapshots: BTreeMap::new(),
            });
        }
        let current = guard.last_mut().unwrap();
        if current.snapshots.contains_key(path) {
            return Ok(());
        }
        let snap = capture_snapshot(path)?;
        current.snapshots.insert(path.to_path_buf(), snap);
        Ok(())
    }

    fn is_recorded(&self, path: &Path) -> bool {
        let in_savepoint = self
            .savepoints
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.contains_key(path));
        in_savepoint
            || self
                .turns
                .lock()
                .unwrap()
                .iter()
                .any(|t| t.snapshots.contains_key(path))
    }

    pub fn last_turn_summary(&self) -> Option<(usize, Vec<PathBuf>)> {
        let guard = self.turns.lock().unwrap();
        guard
            .iter()
            .rev()
            .find(|t| !t.snapshots.is_empty())
            .map(|t| (t.turn_index, t.snapshots.keys().cloned().collect()))
    }

    pub fn diff_current_vs_last_turn(&self) -> Vec<String> {
        let guard = self.turns.lock().unwrap();
        let Some(turn) = guard.iter().rev().find(|t| !t.snapshots.is_empty()) else {
            return Vec::new();
        };
        format_snapshot_diffs(&turn.snapshots)
    }

    /// Reverts the most recent turn that modified files, returning restored paths.
    pub fn undo_last_turn(&self) -> Result<Vec<PathBuf>> {
        let mut guard = self.turns.lock().unwrap();
        let pos = guard.iter().rposition(|t| !t.snapshots.is_empty());
        let Some(idx) = pos else {
            return Ok(Vec::new());
        };
        let turn = guard.remove(idx);
        let mut unchecked = self.unchecked.lock().unwrap();
        unchecked.retain(|path| !turn.snapshots.contains_key(path));
        drop(unchecked);
        restore_snapshots(turn.snapshots)
    }
}

fn capture_snapshot(path: &Path) -> Result<FileSnapshot> {
    let previous_bytes = if path.exists() {
        Some(
            std::fs::read(path)
                .with_context(|| format!("failed reading snapshot for {}", path.display()))?,
        )
    } else {
        None
    };
    Ok(FileSnapshot {
        path: path.to_path_buf(),
        previous_bytes,
    })
}

/// Restores every file it can, then reports the ones it could not.
fn restore_snapshots(snapshots: BTreeMap<PathBuf, FileSnapshot>) -> Result<Vec<PathBuf>> {
    let mut restored = Vec::new();
    let mut failures = Vec::new();
    for (path, snap) in snapshots {
        let result = match snap.previous_bytes {
            Some(bytes) => path
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::write(&path, bytes)),
            None if path.exists() => std::fs::remove_file(&path),
            None => Ok(()),
        };
        match result {
            Ok(()) => restored.push(path),
            Err(e) => failures.push(format!("{}: {e}", path.display())),
        }
    }
    if !failures.is_empty() {
        bail!(
            "restored {} file(s), but could not restore: {}",
            restored.len(),
            failures.join("; ")
        );
    }
    Ok(restored)
}

fn format_snapshot_diffs(snapshots: &BTreeMap<PathBuf, FileSnapshot>) -> Vec<String> {
    let mut diffs = Vec::new();
    for (path, snap) in snapshots {
        let now = std::fs::read(path).ok();
        match (&snap.previous_bytes, &now) {
            (None, Some(cur)) => {
                diffs.push(format!(
                    "+ {} (new file, {} bytes)",
                    path.display(),
                    cur.len()
                ));
            }
            (Some(prev), None) => {
                diffs.push(format!(
                    "- {} (deleted, was {} bytes)",
                    path.display(),
                    prev.len()
                ));
            }
            (Some(prev), Some(cur)) if prev != cur => {
                let prev_lines = String::from_utf8_lossy(prev).lines().count();
                let cur_lines = String::from_utf8_lossy(cur).lines().count();
                diffs.push(format!(
                    "M {} ({} -> {} lines, {} -> {} bytes)",
                    path.display(),
                    prev_lines,
                    cur_lines,
                    prev.len(),
                    cur.len()
                ));
            }
            _ => {}
        }
    }
    diffs
}
