//! Where the Git repositories of a project keep their data, which sandboxed commands need to write
//! to, and their settings, which these commands must not change: settings and hooks can name
//! programs, which the user's next Git command would start outside of the sandbox.

use crate::paths::PathExt;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// What a sandboxed command may and may not do with the repositories of a project.
#[derive(Debug, Default)]
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", windows)),
    allow(dead_code)
)]
pub(crate) struct GitDirs {
    /// Data folders outside of the project.
    pub writable: Vec<PathBuf>,
    /// Data folders whose settings and hooks stay as they are.
    pub protected: Vec<PathBuf>,
    /// The `.git` files, which say where the data is.
    pub links: Vec<PathBuf>,
}

/// The names in a data folder that hold settings. `commondir` names another folder with settings.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", windows)),
    allow(dead_code)
)]
pub(crate) const SETTINGS: [&str; 4] = ["config", "config.worktree", "commondir", "hooks"];

fn is_real_dir(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.is_dir())
}

fn is_real_file(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.is_file())
}

/// Reads a small file that names a path, relative to `base`.
fn path_in(file: &Path, prefix: &str, base: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(file).ok()?;
    let path = text.strip_prefix(prefix)?.trim();
    (!path.is_empty()).then(|| base.join(path).canonical().ok())?
}

/// The work folder that the settings of a submodule name.
fn work_folder(data: &Path) -> Option<PathBuf> {
    let config = std::fs::read_to_string(data.join("config")).ok()?;
    let named = config.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key.trim().eq_ignore_ascii_case("worktree")).then(|| value.trim().trim_matches('"'))
    })?;
    data.join(named).canonical().ok()
}

/// Where the repository with the work folder `top` keeps its data: its own folder, and the one that
/// it shares with other worktrees. A project from a stranger can name any folder in its `.git` file,
/// so this only follows one to a folder that names the project too.
fn data_of(top: &Path) -> Option<(PathBuf, PathBuf)> {
    let git = top.join(".git");
    if is_real_dir(&git) {
        return Some((git.clone(), git));
    }
    if !is_real_file(&git) {
        return None;
    }
    let own = path_in(&git, "gitdir:", top)?;
    // What the project holds itself may be made up.
    if own.starts_with(top) || !own.join("HEAD").is_file() {
        return None;
    }
    if !own.join("commondir").exists() {
        let is_ours = work_folder(&own).is_some_and(|folder| folder == top);
        return is_ours.then(|| (own.clone(), own));
    }
    let named = path_in(&own.join("gitdir"), "", &own)?;
    let common = path_in(&own.join("commondir"), "", &own)?;
    let is_ours = named == git.canonical().ok()?
        && own.parent() == Some(&common.join("worktrees"))
        && common.join("HEAD").is_file()
        && !top.starts_with(&common);
    is_ours.then_some((own, common))
}

/// The folder in or above `root` that is the work folder of its repository.
pub(crate) fn top_of(root: &Path) -> Option<&Path> {
    root.ancestors().find(|dir| {
        let git = dir.join(".git");
        is_real_file(&git) || is_real_dir(&git) && (*dir == root || git.join("HEAD").is_file())
    })
}

/// The data of submodules in `modules`. Their names may contain slashes.
fn add_modules(modules: &Path, depth: usize, found: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(modules).into_iter().flatten().flatten();
    for dir in entries.map(|e| e.path()).filter(|path| is_real_dir(path)) {
        if dir.join("HEAD").is_file() {
            add_modules(&dir.join("modules"), depth + 1, found);
            found.push(dir);
        } else if depth < 8 {
            add_modules(&dir, depth + 1, found);
        }
    }
}

/// Repositories inside of the project, and the data that `common` holds for others. Looked up once
/// for each project, before its first command. So all of these are the user's, and what commands
/// make themselves can be removed again.
fn others(root: &Path, common: Option<&Path>) -> Arc<GitDirs> {
    type Known = Mutex<HashMap<(PathBuf, Option<PathBuf>), Arc<GitDirs>>>;
    static KNOWN: OnceLock<Known> = OnceLock::new();
    let key = (root.to_path_buf(), common.map(Path::to_path_buf));
    let mut known = KNOWN.get_or_init(Default::default).lock().unwrap();
    if let Some(found) = known.get(&key) {
        return Arc::clone(found);
    }
    let mut found = GitDirs::default();
    if let Some(common) = common {
        add_modules(&common.join("modules"), 0, &mut found.protected);
        let worktrees = std::fs::read_dir(common.join("worktrees"));
        let worktrees = worktrees.into_iter().flatten().flatten();
        let worktrees = worktrees.map(|e| e.path()).filter(|path| is_real_dir(path));
        found.protected.extend(worktrees);
    }
    // Not in what Git ignores, such as downloads that a build may have to replace.
    let walk = ignore::WalkBuilder::new(root)
        .hidden(false)
        .max_depth(Some(6))
        .filter_entry(|e| e.file_name() != ".git" && e.file_name() != ".kestrel")
        .build();
    for dir in walk.flatten().filter(|e| e.depth() > 0) {
        if !dir.file_type().is_some_and(|kind| kind.is_dir()) {
            continue;
        }
        let git = dir.path().join(".git");
        if is_real_dir(&git) {
            add_modules(&git.join("modules"), 0, &mut found.protected);
            found.protected.push(git);
        } else if is_real_file(&git) {
            found.links.push(git);
        }
    }
    let found = Arc::new(found);
    known.insert(key, Arc::clone(&found));
    found
}

/// `root` must be canonical.
pub(crate) fn find(root: &Path) -> GitDirs {
    let mut dirs = GitDirs::default();
    let top = top_of(root);
    let data = top.and_then(data_of);
    if let Some((own, common)) = &data {
        if !common.starts_with(root) {
            dirs.writable.push(common.clone());
        }
        dirs.protected.push(common.clone());
        if own != common {
            dirs.protected.push(own.clone());
        }
    }
    let git = root.join(".git");
    if git.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
        dirs.links.push(git);
    }
    let others = others(root, data.as_ref().map(|(_, common)| common.as_path()));
    let mut seen: HashSet<PathBuf> = dirs.protected.iter().cloned().collect();
    for dir in &others.protected {
        if is_real_dir(dir) && seen.insert(dir.clone()) {
            dirs.protected.push(dir.clone());
        }
    }
    let links = others.links.iter().filter(|link| is_real_file(link));
    dirs.links.extend(links.cloned());
    dirs
}

/// The same for a project and other folders that are worked in.
pub(crate) fn find_all(root: &Path, folders: &[PathBuf]) -> GitDirs {
    let mut all = find(root);
    for folder in folders {
        let more = find(folder);
        for (all, more) in [
            (&mut all.writable, more.writable),
            (&mut all.protected, more.protected),
            (&mut all.links, more.links),
        ] {
            let new: Vec<PathBuf> = more.into_iter().filter(|dir| !all.contains(dir)).collect();
            all.extend(new);
        }
    }
    all
}

/// Whether the project is only a part of its repository, whose other files commands cannot change.
pub(crate) fn is_part(root: &Path) -> bool {
    top_of(root).is_some_and(|top| top != root)
}

/// Removes files that only separate worktrees of Git have. A command could write one, so that the
/// user's next Git command takes its settings from elsewhere. macOS prevents that by itself.
pub(crate) fn remove_redirects(root: &Path) -> bool {
    let is_worktree = |dir: &Path| dir.parent().is_some_and(|p| p.ends_with("worktrees"));
    let mut removed = false;
    for dir in find(root).protected {
        let file = dir.join("commondir");
        if !is_worktree(&dir) && file.symlink_metadata().is_ok() {
            removed |= std::fs::remove_file(&file).is_ok();
        }
    }
    removed
}
