//! Paths in the form other programs, and the model, can use.

use std::io;
use std::path::{Path, PathBuf};

pub trait PathExt {
    /// [`Path::canonicalize`] without the `\\?\` prefix it adds on Windows, which `sh`, Git and
    /// language servers do not understand. Use this everywhere, so that paths can be compared.
    fn canonical(&self) -> io::Result<PathBuf>;

    /// The path with `/` between its parts on every platform.
    fn slashed(&self) -> String;
}

impl PathExt for Path {
    fn canonical(&self) -> io::Result<PathBuf> {
        let path = self.canonicalize()?;
        Ok(if cfg!(windows) {
            without_verbatim_prefix(path)
        } else {
            path
        })
    }

    fn slashed(&self) -> String {
        let text = self.display().to_string();
        if cfg!(windows) {
            text.replace('\\', "/")
        } else {
            text
        }
    }
}

/// Only drive paths (`\\?\C:\`) have a plain form with the same meaning.
fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|p| p.strip_prefix(r"\\?\")) {
        Some(plain) if plain.as_bytes().get(1) == Some(&b':') => PathBuf::from(plain),
        _ => path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_drive_paths_lose_the_prefix() {
        for (path, expected) in [
            (r"\\?\C:\Users\a b", r"C:\Users\a b"),
            (r"\\?\UNC\server\share", r"\\?\UNC\server\share"),
            (r"C:\x", r"C:\x"),
            ("/tmp/x", "/tmp/x"),
        ] {
            assert_eq!(
                without_verbatim_prefix(path.into()),
                PathBuf::from(expected)
            );
        }
    }
}
