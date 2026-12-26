//! Keeps what `/undo` and `/redo` need after Kestrel was closed.
//!
//! Not in the project, unlike the session itself: commands can write there, and whoever can change
//! these files decides what `/undo` writes, such as a hook that Git then runs.

use crate::checkpoint::{FileSnapshot, Held, NotUndone, TurnCheckpoint, UndoneTurn};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::Permissions;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

/// For each session.
const MAX_BYTES: usize = 20 * 1024 * 1024;
const MAX_TURNS: usize = 20;
/// For each project.
const MAX_SESSIONS: usize = 20;
const MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

const INDEX: &str = "index.json";

#[derive(Default, PartialEq, Serialize, Deserialize)]
struct Saved {
    turns: Vec<SavedTurn>,
    undone: Vec<SavedUndone>,
}

#[derive(PartialEq, Serialize, Deserialize)]
struct SavedTurn {
    turn_index: usize,
    files: Vec<SavedFile>,
    not_undone: Vec<(PathBuf, NotUndone)>,
    unwatched_command: bool,
    unwatched_ignored: bool,
    left_as: Vec<(PathBuf, Option<u64>)>,
    kept_once: Vec<(PathBuf, u64)>,
    during_commands: Vec<PathBuf>,
}

#[derive(PartialEq, Serialize, Deserialize)]
struct SavedFile {
    path: PathBuf,
    real_place: Option<PathBuf>,
    /// The name of the file with what it held. `None` if it did not exist.
    held: Option<String>,
    mode: Option<u32>,
}

#[derive(PartialEq, Serialize, Deserialize)]
struct SavedUndone {
    turn: SavedTurn,
    held: Vec<(PathBuf, SavedHeld, Option<u32>)>,
}

#[derive(PartialEq, Serialize, Deserialize)]
enum SavedHeld {
    Nothing,
    Bytes(String),
    Copy(PathBuf),
}

#[cfg(unix)]
fn mode_of(permissions: Option<&Permissions>) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    permissions.map(|p| p.mode() & 0o777)
}

#[cfg(not(unix))]
fn mode_of(_: Option<&Permissions>) -> Option<u32> {
    None
}

#[cfg(unix)]
fn permissions_of(mode: Option<u32>) -> Option<Permissions> {
    use std::os::unix::fs::PermissionsExt;
    mode.map(|mode| Permissions::from_mode(mode & 0o777))
}

#[cfg(not(unix))]
fn permissions_of(_: Option<u32>) -> Option<Permissions> {
    None
}

/// The folder for all of this. `None` if the user has no place for such files.
pub fn default_dir() -> Option<PathBuf> {
    Some(
        crate::config::local_data_dir()?
            .join("kestrel")
            .join("undo"),
    )
}

/// The folder for a session of a project.
pub(crate) fn place(base: &Path, root: &Path, session: &str) -> Option<PathBuf> {
    crate::session::Session::check_id(session).ok()?;
    let project = crate::plugins::sha256_hex(root.as_os_str().as_encoded_bytes());
    Some(base.join(&project[..16]).join(session))
}

fn private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

/// In one step, so that there is never half a file with that name.
fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    crate::own_files::new_file(&tmp)
        .and_then(|mut file| file.write_all(bytes))
        .and_then(|()| std::fs::rename(&tmp, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
}

/// Writes down turns, and the contents that they need, up to a total size.
struct Writer<'a> {
    dir: &'a Path,
    room: usize,
    used: BTreeSet<String>,
}

impl Writer<'_> {
    fn keep(&mut self, bytes: &[u8]) -> Result<String> {
        let name = crate::plugins::sha256_hex(bytes);
        if self.used.insert(name.clone()) {
            self.room = self.room.saturating_sub(bytes.len());
            let path = self.dir.join(&name);
            if !path.exists() {
                write(&path, bytes)?;
            }
        }
        Ok(name)
    }

    /// Files that do not fit are left out, and noted.
    fn turn(&mut self, turn: &TurnCheckpoint) -> Result<SavedTurn> {
        let mut files = Vec::new();
        let mut not_undone: Vec<_> = turn
            .not_undone
            .iter()
            .map(|(path, why)| (named(path), *why))
            .collect();
        let size = |snap: &FileSnapshot| snap.previous_bytes.as_ref().map_or(0, Vec::len);
        let mut smallest_first: Vec<_> = turn.snapshots.values().collect();
        smallest_first.sort_by_key(|snap| size(snap));
        for snap in smallest_first {
            let can_be_named = |path: &Path| path.to_str().is_some();
            let is_named =
                can_be_named(&snap.path) && snap.real_place.as_deref().is_none_or(can_be_named);
            if size(snap) > self.room || !is_named {
                not_undone.push((named(&snap.path), NotUndone::TooLarge));
                continue;
            }
            let held = snap.previous_bytes.as_ref();
            files.push(SavedFile {
                path: snap.path.clone(),
                real_place: snap.real_place.clone(),
                held: held.map(|bytes| self.keep(bytes)).transpose()?,
                mode: mode_of(snap.permissions.as_ref()),
            });
        }
        let hashes = |path: &PathBuf| turn.snapshots.contains_key(path) && path.to_str().is_some();
        Ok(SavedTurn {
            turn_index: turn.turn_index,
            files,
            not_undone,
            unwatched_command: turn.unwatched_command,
            unwatched_ignored: turn.unwatched_ignored,
            left_as: turn
                .left_as
                .iter()
                .filter(|(path, _)| hashes(path))
                .map(|(path, hash)| (path.clone(), *hash))
                .collect(),
            kept_once: turn
                .kept_once
                .iter()
                .filter(|(path, _)| hashes(path))
                .map(|(path, hash)| (path.clone(), *hash))
                .collect(),
            during_commands: turn
                .during_commands
                .iter()
                .filter(|path| hashes(path))
                .cloned()
                .collect(),
        })
    }

    fn undone(&mut self, undone: &UndoneTurn) -> Result<SavedUndone> {
        let mut held = Vec::new();
        for (path, (before, permissions)) in &undone.held {
            let before = match before {
                Held::Nothing => SavedHeld::Nothing,
                Held::Bytes(bytes) => SavedHeld::Bytes(self.keep(bytes)?),
                Held::Copy(copy) => SavedHeld::Copy(copy.clone()),
            };
            held.push((path.clone(), before, mode_of(permissions.as_ref())));
        }
        Ok(SavedUndone {
            turn: self.turn(&undone.turn)?,
            held,
        })
    }
}

/// A path as text. JSON has no way to hold others.
fn named(path: &Path) -> PathBuf {
    path.to_string_lossy().into_owned().into()
}

fn size_of(turn: &TurnCheckpoint) -> usize {
    let files = turn.snapshots.values();
    files
        .filter_map(|snap| Some(snap.previous_bytes.as_ref()?.len()))
        .sum()
}

/// Saves the latest turns that fit. Of the very last one, at least the files that fit.
pub(crate) fn save(dir: &Path, turns: &[TurnCheckpoint], undone: &[UndoneTurn]) -> Result<()> {
    let turns: Vec<_> = turns.iter().filter(|turn| turn.did_something()).collect();
    if turns.is_empty() && undone.is_empty() {
        if dir.exists() {
            std::fs::remove_dir_all(dir)?;
        }
        return Ok(());
    }
    private_dir(dir)?;
    let mut writer = Writer {
        dir,
        room: MAX_BYTES,
        used: BTreeSet::new(),
    };
    let mut saved = Saved::default();
    for turn in turns.iter().rev().take(MAX_TURNS) {
        if !saved.turns.is_empty() && size_of(turn) > writer.room {
            break;
        }
        saved.turns.push(writer.turn(turn)?);
    }
    saved.turns.reverse();
    for undone in undone.iter().rev().take(MAX_TURNS) {
        let held = undone.held.values().map(|(held, _)| match held {
            Held::Bytes(bytes) => bytes.len(),
            _ => 0,
        });
        let names = undone.held.keys().all(|path| path.to_str().is_some());
        if !names || held.sum::<usize>() + size_of(&undone.turn) > writer.room {
            break;
        }
        saved.undone.push(writer.undone(undone)?);
    }
    saved.undone.reverse();
    write(&dir.join(INDEX), &serde_json::to_vec(&saved)?)?;
    // Only now, as the old list needed them.
    for entry in std::fs::read_dir(dir)?.flatten() {
        let name = entry.file_name();
        let is_used = name == INDEX || name.to_str().is_some_and(|n| writer.used.contains(n));
        if !is_used {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}

/// What was saved for a session. Fails if anything about it is not as it was written.
pub(crate) fn load(dir: &Path, roots: &[&Path]) -> Result<(Vec<TurnCheckpoint>, Vec<UndoneTurn>)> {
    let index = match std::fs::read(dir.join(INDEX)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        index => index?,
    };
    let saved: Saved = serde_json::from_slice(&index).context("the list cannot be read")?;
    let bytes = |name: &String| -> Result<Vec<u8>> {
        let is_name = name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit());
        ensure!(is_name, "a name is not valid");
        let bytes = std::fs::read(dir.join(name))?;
        ensure!(
            crate::plugins::sha256_hex(&bytes) == *name,
            "a file is damaged"
        );
        Ok(bytes)
    };
    let inside = |path: &PathBuf| -> Result<()> {
        let is_plain = !path.components().any(|part| part == Component::ParentDir);
        ensure!(
            roots.iter().any(|root| path.starts_with(root)) && is_plain,
            "a file is neither in the project nor in a folder that was added to it"
        );
        Ok(())
    };
    let turn = |saved: SavedTurn| -> Result<TurnCheckpoint> {
        let mut turn = TurnCheckpoint {
            turn_index: saved.turn_index,
            not_undone: saved.not_undone.into_iter().collect(),
            unwatched_command: saved.unwatched_command,
            unwatched_ignored: saved.unwatched_ignored,
            left_as: saved.left_as.into_iter().collect(),
            kept_once: saved.kept_once.into_iter().collect(),
            during_commands: saved.during_commands.into_iter().collect(),
            ..Default::default()
        };
        for file in saved.files {
            inside(&file.path)?;
            let snap = FileSnapshot {
                path: file.path.clone(),
                previous_bytes: file.held.as_ref().map(bytes).transpose()?,
                permissions: permissions_of(file.mode),
                real_place: file.real_place,
            };
            turn.snapshots.insert(file.path, snap);
        }
        Ok(turn)
    };
    let mut undone = Vec::new();
    for saved in saved.undone {
        let mut held = std::collections::BTreeMap::new();
        for (path, before, mode) in saved.held {
            inside(&path)?;
            let before = match before {
                SavedHeld::Nothing => Held::Nothing,
                SavedHeld::Bytes(name) => Held::Bytes(bytes(&name)?),
                SavedHeld::Copy(copy) => {
                    inside(&copy)?;
                    Held::Copy(copy)
                }
            };
            held.insert(path, (before, permissions_of(mode)));
        }
        undone.push(UndoneTurn {
            turn: turn(saved.turn)?,
            held,
        });
    }
    let turns = saved.turns.into_iter().map(turn).collect::<Result<_>>()?;
    Ok((turns, undone))
}

/// Deletes what was saved for sessions that nobody went on with for long, given the folder of one.
pub(crate) fn forget_old(dir: &Path) {
    let folders = |dir: &Path| {
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        entries.map(|entry| entry.path()).collect::<Vec<_>>()
    };
    let Some(base) = dir.parent().and_then(Path::parent) else {
        return;
    };
    let now = SystemTime::now();
    for project in folders(base) {
        let mut sessions: Vec<(SystemTime, PathBuf)> = folders(&project)
            .into_iter()
            .filter_map(|session| {
                // Only what was made here.
                let time = session.join(INDEX).metadata().ok()?.modified().ok()?;
                Some((time, session))
            })
            .collect();
        sessions.sort();
        sessions.reverse();
        for (n, (time, session)) in sessions.iter().enumerate() {
            let is_old = now.duration_since(*time).is_ok_and(|age| age > MAX_AGE);
            if (is_old || n >= MAX_SESSIONS) && session != dir {
                let _ = std::fs::remove_dir_all(session);
            }
        }
        // Only if it is empty.
        let _ = std::fs::remove_dir(&project);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(root: &Path, files: &[(&str, usize)]) -> TurnCheckpoint {
        let mut turn = TurnCheckpoint::default();
        for (n, (name, size)) in files.iter().enumerate() {
            let path = root.join(name);
            let snap = FileSnapshot {
                path: path.clone(),
                previous_bytes: Some(vec![n as u8; *size]),
                permissions: None,
                real_place: Some(path.clone()),
            };
            turn.snapshots.insert(path, snap);
        }
        turn
    }

    #[test]
    fn only_what_fits_is_kept_and_damage_is_noticed() {
        let base = tempfile::TempDir::new().unwrap();
        let (root, dir) = (base.path().join("project"), base.path().join("a/b/s"));
        let half = MAX_BYTES / 2 + 1;
        // An older turn that does not fit any more is left out as a whole.
        let turns = [
            turn(&root, &[("old", half)]),
            turn(&root, &[("new", half), ("small", 3)]),
        ];
        save(&dir, &turns, &[]).unwrap();
        let (found, _) = load(&dir, &[&root]).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].snapshots.len(), 2);
        // Of the last one, what fits, and a note about the rest.
        save(
            &dir,
            &[turn(&root, &[("big", MAX_BYTES + 1), ("small", 3)])],
            &[],
        )
        .unwrap();
        let (found, _) = load(&dir, &[&root]).unwrap();
        assert!(found[0].snapshots.contains_key(&root.join("small")));
        assert_eq!(found[0].not_undone[&root.join("big")], NotUndone::TooLarge);
        // Contents that nothing needs any more are gone.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!((mode(&dir), mode(&dir.join(INDEX))), (0o700, 0o600));
        }
        assert!(load(&dir, &[&base.path().join("other")]).is_err());
        let content = std::fs::read_dir(&dir).unwrap().flatten();
        let content = content.map(|e| e.path()).find(|p| !p.ends_with(INDEX));
        std::fs::write(content.unwrap(), "forged").unwrap();
        assert!(load(&dir, &[&root]).is_err());

        save(&dir, &[], &[]).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn old_sessions_are_forgotten() {
        let base = tempfile::TempDir::new().unwrap();
        let (root, project) = (base.path().join("project"), base.path().join("undo/p"));
        let turns = [turn(&root, &[("a", 1)])];
        for n in 0..MAX_SESSIONS + 3 {
            save(&project.join(format!("s{n}")), &turns, &[]).unwrap();
        }
        let old = base.path().join("undo/q/s");
        save(&old, &turns, &[]).unwrap();
        let long_ago = SystemTime::now() - MAX_AGE * 2;
        let index = std::fs::File::options().write(true).open(old.join(INDEX));
        index.unwrap().set_modified(long_ago).unwrap();
        std::fs::create_dir_all(base.path().join("undo/not-ours/x")).unwrap();

        forget_old(&project.join("s0"));
        let left = std::fs::read_dir(&project).unwrap().count();
        assert!((MAX_SESSIONS..=MAX_SESSIONS + 1).contains(&left), "{left}");
        assert!(project.join("s0").exists());
        assert!(!base.path().join("undo/q").exists());
        assert!(base.path().join("undo/not-ours/x").exists());
    }
}
