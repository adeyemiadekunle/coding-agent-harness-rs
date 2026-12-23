use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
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
}

impl CheckpointManager {
    pub fn new() -> Self {
        Self::default()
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
        restore_snapshots(entries)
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
