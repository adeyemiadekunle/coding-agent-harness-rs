//! Writes files of the project so that a full disk or a crash cannot leave half of one behind.

use crate::paths::PathExt;
use std::io::{Error, Result, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Writes a file whose place was checked before, as by `WorkspacePolicy::resolve_workspace_path`.
/// Fails if a link has appeared on the way to it since then, for example while the user was asked.
pub(crate) fn write_checked(path: &Path, bytes: &[u8]) -> Result<()> {
    let is_there = |p: &&Path| p.symlink_metadata().is_ok();
    let there = path.ancestors().find(is_there);
    if there.is_none_or(|p| p.canonical().ok().as_deref() != Some(p)) {
        return Err(Error::other(
            "a link to another place has appeared on the way to it, so nothing was written",
        ));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    replace(path, bytes)
}

/// Replaces the content of a file in one step where that keeps all else about it, such as its
/// owner and other names it has. Otherwise writes into the file itself.
pub(crate) fn replace(path: &Path, bytes: &[u8]) -> Result<()> {
    let Some(mut new) = beside(path) else {
        return std::fs::write(path, bytes);
    };
    // An error here, such as a full disk, leaves the old content as it is.
    new.file.write_all(bytes)?;
    if std::fs::rename(&new.place, path).is_ok() {
        new.is_used = true;
        return Ok(());
    }
    drop(new);
    std::fs::write(path, bytes)
}

/// A file that is deleted again unless it is used.
struct NewFile {
    file: std::fs::File,
    place: PathBuf,
    is_used: bool,
}

impl Drop for NewFile {
    fn drop(&mut self) {
        if !self.is_used {
            let _ = std::fs::remove_file(&self.place);
        }
    }
}

/// An empty file next to `path` that can take its place. `None` if the two would differ.
fn beside(path: &Path) -> Option<NewFile> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let old = path.symlink_metadata().ok();
    if old
        .as_ref()
        .is_some_and(|old| !old.is_file() || old.permissions().readonly())
    {
        return None;
    }
    let name = format!(".kestrel-{}-{n}.tmp", std::process::id());
    let place = path.with_file_name(name);
    let file = std::fs::File::create_new(&place).ok()?;
    let new = NewFile {
        file,
        place,
        is_used: false,
    };
    if let Some(old) = old {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let own = new.file.metadata().ok()?;
            if old.nlink() > 1 || (own.uid(), own.gid()) != (old.uid(), old.gid()) {
                return None;
            }
        }
        new.file.set_permissions(old.permissions()).ok()?;
    }
    Some(new)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_file_keeps_its_permissions_and_other_names() {
        use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (one, other) = (root.join("run.sh"), root.join("same.sh"));
        std::fs::write(&one, "old").unwrap();
        std::fs::set_permissions(&one, PermissionsExt::from_mode(0o750)).unwrap();
        let inode = |p: &Path| p.metadata().unwrap().ino();
        let before = inode(&one);
        write_checked(&one, b"new").unwrap();
        assert_ne!(inode(&one), before, "it was replaced, not overwritten");
        assert_eq!(one.metadata().unwrap().mode() & 0o777, 0o750);

        // SAFETY: `dup` only takes a number, and the new one is closed again.
        let next_free = || unsafe {
            let free = libc::dup(0);
            libc::close(free);
            free
        };
        let free = next_free();
        for _ in 0..300 {
            write_checked(&one, b"new").unwrap();
        }
        assert!(next_free() < free + 200, "files stay open");

        std::fs::hard_link(&one, &other).unwrap();
        write_checked(&one, b"newer").unwrap();
        assert_eq!(std::fs::read(&other).unwrap(), b"newer");

        write_checked(&root.join("a/b.txt"), b"x").unwrap();
        // A folder that turns into a link while the user is asked.
        let outside = tempfile::TempDir::new().unwrap();
        symlink(outside.path(), root.join("c")).unwrap();
        assert!(write_checked(&root.join("c/d.txt"), b"x").is_err());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
        assert_eq!(
            std::fs::read_dir(&root).unwrap().count(),
            4,
            "nothing extra"
        );
    }
}
