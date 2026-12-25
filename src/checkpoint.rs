use crate::paths::PathExt;
use crate::project_changes::{Change, ProjectState, ProjectWatch};
use anyhow::{bail, Context, Result};
use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FileSnapshot {
    pub path: PathBuf,
    /// `None` means the file did not exist before the turn (newly created).
    pub previous_bytes: Option<Vec<u8>>,
    /// Given back to a file that was deleted.
    pub permissions: Option<std::fs::Permissions>,
    /// Where the file really was, without links in its folders. A command can put a link in their
    /// place, which must not lead the undo to another file.
    pub real_place: Option<PathBuf>,
}

/// Why a file that a command changed cannot be undone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum NotUndone {
    TooLarge,
    /// Git ignores it, so Kestrel keeps no copy.
    Ignored,
    /// It looks new, but was there before, so it is not deleted.
    WasThere,
}

#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct TurnCheckpoint {
    pub turn_index: usize,
    pub snapshots: BTreeMap<PathBuf, FileSnapshot>,
    /// Files that a command changed, and that cannot be undone.
    pub not_undone: BTreeMap<PathBuf, NotUndone>,
    /// A command ran whose changes are not known, because the project is too large to watch.
    pub unwatched_command: bool,
    /// The same, only for files that Git ignores.
    pub unwatched_ignored: bool,
    /// Hash of each file as this turn left it, or `None` if it deleted the file. Whatever differs
    /// from that was changed by someone else.
    pub left_as: BTreeMap<PathBuf, Option<u64>>,
    /// Files that were not undone because someone else changed them, by the hash of what they held.
    /// Undoing again puts them back too, unless they were changed once more.
    pub kept_once: BTreeMap<PathBuf, u64>,
}

impl TurnCheckpoint {
    /// The hash of what someone else wrote to the file after this turn, if undoing would lose it.
    fn changed_by_others(&self, snap: &FileSnapshot) -> Option<u64> {
        let left_as = self.left_as.get(&snap.path)?;
        let now = std::fs::read(&snap.path).ok()?;
        let hash = content_hash(&now);
        let is_known = Some(hash) == *left_as
            || Some(&now) == snap.previous_bytes.as_ref()
            || self.kept_once.get(&snap.path) == Some(&hash);
        (!is_known).then_some(hash)
    }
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
    told_unwatched: AtomicBool,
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
        self.note_left_as(path);
        self.unchecked.lock().unwrap().insert(path.to_path_buf());
        self.edits.fetch_add(1, Ordering::Relaxed);
    }

    /// Notes that what the file holds now is the work of this turn.
    fn note_left_as(&self, path: &Path) {
        let hash = std::fs::read(path).ok().map(|now| content_hash(&now));
        self.with_turn(|turn| turn.left_as.insert(path.into(), hash));
    }

    /// Runs something that writes files after it has announced each of them.
    pub(crate) fn recording<T>(&self, work: impl FnOnce(&dyn Fn(&Path) -> Result<()>) -> T) -> T {
        let written = RefCell::new(Vec::new());
        let out = work(&|path| {
            self.record_before_write(path)?;
            written.borrow_mut().push(path.to_path_buf());
            Ok(())
        });
        written
            .into_inner()
            .iter()
            .for_each(|p| self.note_left_as(p));
        out
    }

    /// Runs a program of the user, such as a hook that formats files. What it does to the files of
    /// this turn is a part of the turn.
    pub(crate) fn along_with_turn<T>(&self, work: impl FnOnce() -> T) -> T {
        let left_as = self.with_turn(|turn| turn.left_as.clone());
        let untouched = |(path, hash): &(PathBuf, Option<u64>)| {
            std::fs::read(path).ok().map(|now| content_hash(&now)) == *hash
        };
        let ours: Vec<_> = left_as.into_iter().filter(untouched).collect();
        let out = work();
        ours.iter().for_each(|(path, _)| self.note_left_as(path));
        out
    }

    pub fn mark_checked(&self) {
        self.unchecked.lock().unwrap().clear();
    }

    /// Notes that a check passed which looked at these files.
    pub(crate) fn mark_checked_if(&self, looked_at: impl Fn(&Path) -> bool) {
        let mut unchecked = self.unchecked.lock().unwrap();
        unchecked.retain(|path| !looked_at(path));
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
        let now = self.project_state(root)?;
        let changes = now.changes_since(before);
        let ignored = now.ignored_changes_since(before);
        let not_undone = |path: &Path, why| {
            if !self.is_recorded_now(path) {
                self.with_turn(|turn| {
                    turn.not_undone.entry(path.into()).or_insert(why);
                });
            }
        };
        match ignored {
            Some(paths) => paths
                .iter()
                .for_each(|path| not_undone(path, NotUndone::Ignored)),
            None => self.with_turn(|turn| turn.unwatched_ignored = true),
        }
        for (path, change) in &changes {
            let kept = before.content(path);
            if *change == Change::Created && before.was_there_unseen(path, &changes) {
                not_undone(path, NotUndone::WasThere);
            } else if *change != Change::Created && kept.is_none() {
                not_undone(path, NotUndone::TooLarge);
            } else {
                self.record(FileSnapshot {
                    path: path.clone(),
                    previous_bytes: kept.as_ref().map(|k| k.bytes.clone()),
                    permissions: kept.map(|k| k.permissions.clone()),
                    real_place: Some(before.real_place(path)),
                });
            }
            self.mark_edited(path, None);
        }
        Some(changes)
    }

    /// Notes that a command ran whose changes are not known.
    /// Notes that a command ran whose changes are not known.
    pub(crate) fn mark_unwatched_command(&self) {
        self.with_turn(|turn| turn.unwatched_command = true);
    }

    /// Says once that this project is too large to watch.
    pub(crate) fn remark_on_size(&self) -> Option<&'static str> {
        (!self.told_unwatched.swap(true, Ordering::Relaxed)).then_some(
            "[This project is too large to see which files a command changes. Undo takes back edits \
             made with the file tools, but not what commands do. Mention this to the user once.]",
        )
    }

    /// Works on the running turn.
    fn with_turn<T>(&self, work: impl FnOnce(&mut TurnCheckpoint) -> T) -> T {
        let mut turns = self.turns.lock().unwrap();
        if turns.is_empty() {
            turns.push(TurnCheckpoint {
                turn_index: 1,
                ..Default::default()
            });
        }
        work(turns.last_mut().expect("there is a turn"))
    }

    /// Whether undoing what runs now already covers this file.
    fn is_recorded_now(&self, path: &Path) -> bool {
        let savepoints = self.savepoints.lock().unwrap();
        let in_savepoint = savepoints.iter().any(|s| s.contains_key(path));
        drop(savepoints);
        in_savepoint || self.with_turn(|turn| turn.snapshots.contains_key(path))
    }

    /// Keeps the first snapshot of each file, in the active savepoint or turn.
    fn record(&self, snapshot: FileSnapshot) {
        let mut savepoints = self.savepoints.lock().unwrap();
        if let Some(top) = savepoints.last_mut() {
            top.entry(snapshot.path.clone()).or_insert(snapshot);
            return;
        }
        drop(savepoints);
        self.with_turn(|turn| {
            let path = snapshot.path.clone();
            turn.snapshots.entry(path).or_insert(snapshot);
        });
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
            ..Default::default()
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
                ..Default::default()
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
        let (restored, failed) = restore_snapshots(entries);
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
            self.note_left_as(path);
        }
        if !failed.is_empty() {
            let why = describe_failures(&failed);
            // `/undo` can still put them back.
            failed.into_iter().for_each(|(snap, _)| self.record(snap));
            bail!("restored {} file(s), but {why}", restored.len());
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
        let savepoints = self.savepoints.lock().unwrap();
        let recorded = savepoints.last().map(|top| top.contains_key(path));
        drop(savepoints);
        if recorded.unwrap_or_else(|| self.with_turn(|turn| turn.snapshots.contains_key(path))) {
            return Ok(());
        }
        self.record(capture_snapshot(path)?);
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

    /// What the last turn that changed files did to them, line by line.
    pub fn changes_of_last_turn(&self) -> Vec<String> {
        let guard = self.turns.lock().unwrap();
        let Some(turn) = guard.iter().rev().find(|t| !t.snapshots.is_empty()) else {
            return Vec::new();
        };
        let summaries = format_snapshot_diffs(&turn.snapshots).into_iter();
        let changed = turn.snapshots.iter().filter_map(|(path, snap)| {
            let old = snap.previous_bytes.as_deref();
            let now = std::fs::read(path).ok();
            (old != now.as_deref()).then(|| (old.unwrap_or_default().to_vec(), now))
        });
        summaries
            .zip(changed)
            .map(|(summary, (old, now))| {
                let now = now.unwrap_or_default();
                if old.contains(&0) || now.contains(&0) || now.is_empty() {
                    return summary;
                }
                let (old, now) = (String::from_utf8_lossy(&old), String::from_utf8_lossy(&now));
                format!("{summary}\n{}", crate::text_diff::between(&old, &now, 400))
            })
            .collect()
    }

    /// Reverts the most recent turn that modified files, returning restored paths. Fails, after
    /// restoring what it can, if a command in that turn changed more than what was kept, or if
    /// someone else has changed a file since. What could not be restored can be tried again.
    pub fn undo_last_turn(&self) -> Result<Vec<PathBuf>> {
        let mut guard = self.turns.lock().unwrap();
        let changed = |t: &TurnCheckpoint| {
            !t.snapshots.is_empty()
                || !t.not_undone.is_empty()
                || t.unwatched_command
                || t.unwatched_ignored
        };
        let Some(idx) = guard.iter().rposition(changed) else {
            return Ok(Vec::new());
        };
        let mut turn = guard.remove(idx);
        let mut to_restore = std::mem::take(&mut turn.snapshots);
        let mut again = TurnCheckpoint {
            turn_index: turn.turn_index,
            ..Default::default()
        };
        for (path, snap) in std::mem::take(&mut to_restore) {
            match turn.changed_by_others(&snap) {
                Some(hash) => {
                    again.kept_once.insert(path.clone(), hash);
                    again.snapshots.insert(path, snap);
                }
                None => {
                    to_restore.insert(path, snap);
                }
            }
        }
        let (restored, failed) = restore_snapshots(to_restore);
        let mut left = Vec::new();
        if !failed.is_empty() {
            left.push(describe_failures(&failed));
        }
        if !again.snapshots.is_empty() {
            left.push(format!(
                "these files were changed after this turn, so they were left as they are (undo \
                 again to put them back anyway, which loses those changes): {}",
                name_some(again.snapshots.keys())
            ));
        }
        for (snap, _) in failed {
            again.snapshots.insert(snap.path.clone(), snap);
        }
        if !again.snapshots.is_empty() {
            again.left_as = std::mem::take(&mut turn.left_as);
            guard.insert(idx, again);
        }
        drop(guard);
        let mut unchecked = self.unchecked.lock().unwrap();
        unchecked.retain(|path| !restored.contains(path));
        drop(unchecked);
        for (why, text) in [
            (
                NotUndone::TooLarge,
                "a command changed files that were too large to keep a copy of",
            ),
            (
                NotUndone::Ignored,
                "a command changed files that Git ignores, which are not kept",
            ),
            (
                NotUndone::WasThere,
                "these files were there before, so they were not deleted",
            ),
        ] {
            let mut all = turn
                .not_undone
                .iter()
                .filter(|(_, w)| **w == why)
                .peekable();
            if all.peek().is_some() {
                left.push(format!("{text}: {}", name_some(all.map(|(path, _)| path))));
            }
        }
        if turn.unwatched_ignored && !turn.unwatched_command {
            left.push(
                "a command ran, and there are too many files that Git ignores to see whether it changed those"
                    .into(),
            );
        }
        if turn.unwatched_command {
            left.push("a command ran, and this project is too large to see what it changed".into());
        }
        if !left.is_empty() {
            bail!(
                "restored {} file(s), but not everything in this turn can be undone: {}",
                restored.len(),
                left.join("; ")
            );
        }
        Ok(restored)
    }
}

/// The first few paths, and how many more there are.
fn name_some<'a>(paths: impl Iterator<Item = &'a PathBuf>) -> String {
    let names: Vec<_> = paths.map(|p| p.display().to_string()).collect();
    let more = match names.len().saturating_sub(5) {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    format!("{}{more}", names[..names.len().min(5)].join(", "))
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
        permissions: std::fs::metadata(path).ok().map(|m| m.permissions()),
        real_place: real_place(path),
    })
}

/// Where a path really is, also if it or its folders do not exist. A link at its very end is not
/// followed. `None` if a folder on the way is a link to nowhere.
fn real_place(path: &Path) -> Option<PathBuf> {
    let there = path
        .ancestors()
        .skip(1)
        .find(|dir| dir.symlink_metadata().is_ok())?;
    Some(there.canonical().ok()?.join(path.strip_prefix(there).ok()?))
}

/// Puts one file back, and never through a link.
fn restore(snap: &FileSnapshot) -> std::io::Result<()> {
    let path = &snap.path;
    let place = real_place(path);
    if place.is_none() || place != snap.real_place {
        return Err(std::io::Error::other(
            "a folder on the way to it is a link to another place now",
        ));
    }
    let now = path.symlink_metadata().ok();
    let is_link = now.as_ref().is_some_and(|m| m.file_type().is_symlink());
    let Some(bytes) = &snap.previous_bytes else {
        return match now {
            Some(_) => std::fs::remove_file(path),
            None => Ok(()),
        };
    };
    if is_link {
        std::fs::remove_file(path)?;
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if now.is_some() && !is_link {
        return std::fs::write(path, bytes);
    }
    // Fails if something, such as a link, has appeared there meanwhile.
    use std::io::Write;
    let mut file = std::fs::File::create_new(path)?;
    file.write_all(bytes)?;
    match &snap.permissions {
        Some(permissions) => file.set_permissions(permissions.clone()),
        None => Ok(()),
    }
}

type Failed = Vec<(FileSnapshot, std::io::Error)>;

/// Restores every file it can, and gives back the snapshots of the others.
fn restore_snapshots(snapshots: BTreeMap<PathBuf, FileSnapshot>) -> (Vec<PathBuf>, Failed) {
    let mut restored = Vec::new();
    let mut failed = Vec::new();
    for (path, snap) in snapshots {
        match restore(&snap) {
            Ok(()) => restored.push(path),
            Err(e) => failed.push((snap, e)),
        }
    }
    (restored, failed)
}

fn describe_failures(failed: &Failed) -> String {
    let each = failed
        .iter()
        .map(|(snap, e)| format!("{}: {e}", snap.path.display()));
    format!(
        "could not restore (undo again once that is solved): {}",
        each.collect::<Vec<_>>().join("; ")
    )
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
