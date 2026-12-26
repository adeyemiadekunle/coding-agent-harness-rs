//! Tells the user that there is a newer Kestrel. It never looks by itself unless they want it to.

use crate::llm::transport::HttpTransport;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const LATEST: &str = "https://github.com/adeyemiadekunle/kestrel/releases/latest";
const INSTALL: &str =
    "https://raw.githubusercontent.com/adeyemiadekunle/kestrel/main/scripts/install.sh";
const DAY: u64 = 24 * 60 * 60;

/// A version such as 0.10.0. One with more to it, such as `-rc.1`, is none of these.
fn numbers(version: &str) -> Option<[u64; 3]> {
    let mut parts = version.split('.').map(|part| {
        let is_number = !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
        part.parse().ok().filter(|_| is_number)
    });
    let found = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(found)
}

/// Whether `found` is newer than the version that runs.
fn is_newer(found: &str, own: &str) -> bool {
    let own = own.split(['-', '+']).next().unwrap_or_default();
    matches!((numbers(found), numbers(own)), (Some(found), Some(own)) if found > own)
}

/// Asks GitHub for the newest release. Its page for that only says where to go on, so nothing has
/// to be read, and no account or key is needed.
pub fn newest(transport: &dyn HttpTransport) -> Result<String> {
    let agent = concat!("kestrel/", env!("CARGO_PKG_VERSION"));
    let headers = [("User-Agent", agent)];
    let answer = transport
        .send_raw("GET", LATEST, &headers, None, 10)
        .context("GitHub could not be reached")?;
    let mut headers = answer.headers.iter();
    let target = headers.find(|(name, _)| name.eq_ignore_ascii_case("location"));
    let target = target
        .map(|(_, target)| target.as_str())
        .unwrap_or_default();
    let version = target
        .rsplit_once("/releases/tag/v")
        .map(|(_, version)| version);
    match version.filter(|version| numbers(version).is_some()) {
        Some(version) => Ok(version.to_string()),
        None => bail!(
            "GitHub did not say which version is the newest (HTTP {})",
            answer.status
        ),
    }
}

/// How this copy of Kestrel was installed, and so how to get the next one.
fn how_to_update(program: &Path) -> String {
    let path = program.to_string_lossy().replace('\\', "/");
    if path.contains("/Cellar/") || path.contains("/homebrew/") || path.contains("/linuxbrew/") {
        "brew update && brew upgrade kestrel".into()
    } else if path.contains("/.cargo/bin/") {
        "cargo install kestrel-code --locked".into()
    } else if cfg!(windows) {
        format!("download the .zip from {LATEST}")
    } else {
        format!("curl -fsSL {INSTALL} | sh")
    }
}

fn own_program() -> PathBuf {
    let program = std::env::current_exe().unwrap_or_default();
    program.canonicalize().unwrap_or(program)
}

/// What `kestrel update` says.
pub fn report(transport: &dyn HttpTransport) -> Result<String> {
    let own = env!("CARGO_PKG_VERSION");
    let found = newest(transport)?;
    if let Some(path) = state_path() {
        let _ = save(&path, &State::new(&found, true));
    }
    Ok(match is_newer(&found, own) {
        true => format!(
            "Kestrel {found} is out. You have {own}.\nWhat is new: {}\nTo update: {}",
            page(&found),
            how_to_update(&own_program())
        ),
        false => format!("You have Kestrel {own}. There is no newer version."),
    })
}

fn page(version: &str) -> String {
    LATEST.replace("latest", &format!("tag/v{version}"))
}

/// What the last look found, so that there is at most one each day.
#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    newest: String,
    /// In seconds since 1970.
    looked: u64,
    told: u64,
}

fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.unwrap_or_default().as_secs()
}

impl State {
    fn new(newest: &str, is_told: bool) -> Self {
        Self {
            newest: newest.into(),
            looked: now(),
            told: if is_told { now() } else { 0 },
        }
    }
}

fn state_path() -> Option<PathBuf> {
    Some(
        dirs::cache_dir()?
            .join("kestrel")
            .join("newest-version.json"),
    )
}

fn save(path: &Path, state: &State) -> Result<()> {
    std::fs::create_dir_all(path.parent().context("no folder")?)?;
    crate::session::write_atomically(path, &serde_json::to_string(state)?)?;
    Ok(())
}

/// Whether less than a day has gone by. A time that is still to come counts as none.
fn is_today(then: u64) -> bool {
    now().checked_sub(then).is_some_and(|gone| gone < DAY)
}

/// For a user who has set `update_check = true`: says once a day what the last look has found, and
/// looks again in the background, for the next time. So nobody waits for it.
pub fn note(transport: impl HttpTransport + 'static) -> Option<String> {
    let path = state_path()?;
    note_with(&path, transport).0
}

type Looking = Option<std::thread::JoinHandle<()>>;

fn note_with(path: &Path, transport: impl HttpTransport + 'static) -> (Option<String>, Looking) {
    let saved = std::fs::read_to_string(path).unwrap_or_default();
    let mut state: State = serde_json::from_str(&saved).unwrap_or_default();
    let own = env!("CARGO_PKG_VERSION");
    let is_news = is_newer(&state.newest, own) && !is_today(state.told);
    let note = is_news.then(|| {
        state.told = now();
        let _ = save(path, &state);
        format!(
            "Kestrel {} is out, and you have {own}. To update: {}",
            state.newest,
            how_to_update(&own_program())
        )
    });
    let looking = (!is_today(state.looked)).then(|| {
        let path = path.to_path_buf();
        std::thread::spawn(move || {
            // Without a network, it tries again at the next start.
            if let Ok(newest) = newest(&transport) {
                if newest != state.newest {
                    state.told = 0;
                }
                state.newest = newest;
                state.looked = now();
                let _ = save(&path, &state);
            }
        })
    });
    (note, looking)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::transport::LlmError;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// GitHub, which leads to this address.
    struct Leads(&'static str, Arc<AtomicUsize>);

    impl HttpTransport for Leads {
        fn send_stream(
            &self,
            method: &str,
            url: &str,
            headers: &[(&str, &str)],
            body: Option<&[u8]>,
            _timeout_secs: u64,
            _on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
        ) -> Result<(u16, Vec<(String, String)>), LlmError> {
            assert!(method == "GET" && url == LATEST && body.is_none() && headers.len() == 1);
            self.1.fetch_add(1, Ordering::SeqCst);
            match self.0 {
                "" => Err(LlmError::Transport("no network".into())),
                to => Ok((302, vec![("Location".into(), to.into())])),
            }
        }
    }

    const NEW: &str = "https://github.com/adeyemiadekunle/kestrel/releases/tag/v99.1.0";

    #[test]
    fn versions_are_compared_as_numbers() {
        assert!(is_newer("0.10.0", "0.9.2") && is_newer("1.0.0", "0.99.99"));
        assert!(!is_newer("0.9.2", "0.9.2") && !is_newer("0.9.2", "0.10.0"));
        for odd in [
            "",
            "1.0",
            "1.0.0.0",
            "1.0.0-rc.1",
            "+1.0.0",
            "a.b.c",
            "1.0.0;ls",
        ] {
            assert!(!is_newer(odd, "0.1.0"), "{odd}");
        }
        assert!(!is_newer("0.10.0", "0.10.0-dev"));
    }

    #[test]
    fn the_way_to_update_fits_the_way_it_was_installed() {
        let how = |path: &str| how_to_update(Path::new(path));
        assert!(how("/opt/homebrew/Cellar/kestrel/0.9.2/bin/kestrel").starts_with("brew"));
        assert!(how("/Users/a/.cargo/bin/kestrel").starts_with("cargo"));
        assert!(how("C:\\Users\\a\\.cargo\\bin\\kestrel.exe").starts_with("cargo"));
        assert!(how("/usr/local/bin/kestrel").contains("github"));
    }

    #[test]
    fn only_an_answer_that_is_a_version_counts() {
        let ask = |to| newest(&Leads(to, Arc::default()));
        assert_eq!(ask(NEW).unwrap(), "99.1.0");
        for other in [
            "",
            "https://github.com/login",
            "https://x/releases/tag/v1.0.0$(ls)",
        ] {
            assert!(ask(other).is_err(), "{other}");
        }
    }

    #[test]
    fn it_looks_and_tells_once_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kestrel/newest-version.json");
        let count = Arc::new(AtomicUsize::new(0));
        let start = |to: &'static str| {
            let (note, looking) = note_with(&path, Leads(to, count.clone()));
            if let Some(looking) = looking {
                looking.join().unwrap();
            }
            (note, count.load(Ordering::SeqCst))
        };
        // Without a network it tries again. The first time, nothing is known yet.
        assert_eq!(start(""), (None, 1));
        assert_eq!(start(NEW), (None, 2));
        let (note, looks) = start(NEW);
        assert!(note
            .unwrap()
            .starts_with("Kestrel 99.1.0 is out, and you have"));
        assert_eq!(looks, 2);
        assert_eq!(start(NEW), (None, 2));
        // A day later.
        let mut state: State =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        (state.looked, state.told) = (state.looked - DAY, state.told - DAY);
        save(&path, &state).unwrap();
        let (note, looks) = start(NEW);
        assert!(note.is_some() && looks == 3);
        assert_eq!(start(NEW), (None, 3));
    }
}
