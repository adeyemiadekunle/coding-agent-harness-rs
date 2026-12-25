//! API keys saved with `kestrel auth login`.
//!
//! Keys go into the operating system's credential store. `credentials.json` in the user's config
//! directory records which keys exist, so nothing else has to open the store to find out, and holds
//! the key itself only when no store is available. Each key is tied to the endpoint it was saved
//! for and is never offered to another one.

use crate::llm::capabilities::ProviderKind;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const SERVICE: &str = "kestrel";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Location {
    Os,
    File,
}

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    location: Location,
    provider: String,
    base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Index {
    #[serde(default)]
    keys: BTreeMap<String, Record>,
}

/// A saved key, described without revealing it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SavedKey {
    pub provider: String,
    pub base_url: String,
    pub location: String,
}

/// The name a provider's key is saved under, or `None` if the provider uses no key. Both OpenAI
/// APIs take the same key.
pub fn account(provider: ProviderKind) -> Option<&'static str> {
    match provider {
        ProviderKind::Ollama | ProviderKind::Command | ProviderKind::Mock => None,
        ProviderKind::OpenAiResponses => Some(ProviderKind::OpenAi.as_str()),
        other => Some(other.as_str()),
    }
}

/// True if both kinds talk to the same company with the same key.
pub fn same_provider(a: ProviderKind, b: ProviderKind) -> bool {
    a == b || (account(a).is_some() && account(a) == account(b))
}

fn entry_name(account: &str, base_url: &str) -> String {
    format!("{account}@{}", base_url.trim_end_matches('/'))
}

pub fn index_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("kestrel").join("credentials.json"))
}

fn read_index(path: &Path) -> Result<Index> {
    match std::fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str(&raw)
            .with_context(|| format!("{} is damaged; fix or remove it", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Index::default()),
        Err(e) => Err(e).with_context(|| format!("failed reading {}", path.display())),
    }
}

fn write_index(path: &Path, index: &Index) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    write_private(path, &serde_json::to_string_pretty(index)?)
        .with_context(|| format!("failed writing {}", path.display()))
}

/// Replaces `path` in one step with a file only its owner can read.
fn write_private(path: &Path, data: &str) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts.open(&tmp)
        .and_then(|mut f| f.write_all(data.as_bytes()).and_then(|()| f.sync_all()))
        .and_then(|()| std::fs::rename(&tmp, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
}

/// Keys already read by this process, so the store is asked at most once for each.
fn cache() -> &'static Mutex<BTreeMap<String, String>> {
    static CACHE: OnceLock<Mutex<BTreeMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn cache_name(path: &Path, entry: &str) -> String {
    format!("{}\0{entry}", path.display())
}

fn needs_account(provider: ProviderKind) -> Result<&'static str> {
    account(provider).with_context(|| format!("provider '{provider}' does not use an API key"))
}

/// Saves a key for one provider endpoint and says where it went.
pub fn save(provider: ProviderKind, base_url: &str, key: &str) -> Result<SavedKey> {
    save_for(needs_account(provider)?, base_url, key)
}

/// Like [`save`], for something that is not a model provider.
pub(crate) fn save_for(account: &str, base_url: &str, key: &str) -> Result<SavedKey> {
    let path = index_path().context("no user config directory on this system")?;
    let _lock = lock_file(INDEX_LOCK)?;
    let mut index = read_index(&path)?;
    let entry = entry_name(account, base_url);
    // Only the real environment: a workspace `.env` must not decide where keys are written.
    let file_only = std::env::var("KESTREL_CREDENTIAL_STORE").is_ok_and(|v| v == "file");
    let location = if !file_only && os_store::set(&entry, key).is_ok() {
        Location::Os
    } else {
        Location::File
    };
    let record = Record {
        location,
        provider: account.to_string(),
        base_url: base_url.trim_end_matches('/').to_string(),
        key: (location == Location::File).then(|| key.to_string()),
    };
    let saved = describe(&record, &path);
    let previous = index.keys.insert(entry.clone(), record);
    write_index(&path, &index)?;
    if location == Location::File && previous.is_some_and(|r| r.location == Location::Os) {
        let _ = os_store::delete(&entry);
    }
    cache()
        .lock()
        .unwrap()
        .insert(cache_name(&path, &entry), key.to_string());
    Ok(saved)
}

/// Removes every key saved for a provider, or only the one for `base_url`.
pub fn remove(provider: ProviderKind, base_url: Option<&str>) -> Result<Vec<SavedKey>> {
    remove_for(needs_account(provider)?, base_url)
}

pub(crate) fn remove_for(account: &str, base_url: Option<&str>) -> Result<Vec<SavedKey>> {
    let path = index_path().context("no user config directory on this system")?;
    let _lock = lock_file(INDEX_LOCK)?;
    let mut index = read_index(&path)?;
    let doomed: Vec<String> = index
        .keys
        .iter()
        .filter(|(name, r)| {
            r.provider == account && base_url.is_none_or(|b| **name == entry_name(account, b))
        })
        .map(|(name, _)| name.clone())
        .collect();
    let mut removed = Vec::new();
    for name in doomed {
        let record = index.keys[&name].clone();
        if record.location == Location::Os {
            os_store::delete(&name)
                .with_context(|| format!("could not remove the key from {}", os_store::NAME))?;
        }
        index.keys.remove(&name);
        write_index(&path, &index)?;
        cache().lock().unwrap().remove(&cache_name(&path, &name));
        removed.push(describe(&record, &path));
    }
    Ok(removed)
}

fn describe(record: &Record, path: &Path) -> SavedKey {
    SavedKey {
        provider: record.provider.clone(),
        base_url: record.base_url.clone(),
        location: match record.location {
            Location::Os => os_store::NAME.to_string(),
            Location::File => path.display().to_string(),
        },
    }
}

/// Lists saved keys without opening the credential store.
pub fn list() -> Result<Vec<SavedKey>> {
    let Some(path) = index_path() else {
        return Ok(Vec::new());
    };
    Ok(read_index(&path)?
        .keys
        .values()
        .map(|r| describe(r, &path))
        .collect())
}

/// Says where the key for this endpoint is saved, without opening the credential store.
pub fn find(provider: ProviderKind, base_url: &str) -> Option<SavedKey> {
    find_for(account(provider)?, base_url)
}

pub(crate) fn find_for(account: &str, base_url: &str) -> Option<SavedKey> {
    let base_url = base_url.trim_end_matches('/');
    list()
        .ok()?
        .into_iter()
        .find(|k| k.provider == account && k.base_url == base_url)
}

/// Reads the key saved for this endpoint. `Ok(None)` means none was saved.
pub fn load(provider: ProviderKind, base_url: &str) -> Result<Option<String>> {
    account(provider).map_or(Ok(None), |account| load_for(account, base_url))
}

pub(crate) fn load_for(account: &str, base_url: &str) -> Result<Option<String>> {
    let Some(path) = index_path() else {
        return Ok(None);
    };
    let entry = entry_name(account, base_url);
    let index = read_index(&path)?;
    let Some(record) = index.keys.get(&entry) else {
        return Ok(None);
    };
    if record.location == Location::File {
        return Ok(record.key.clone());
    }
    let cached = cache_name(&path, &entry);
    if let Some(key) = cache().lock().unwrap().get(&cached) {
        return Ok(Some(key.clone()));
    }
    let key = os_store::get(&entry)
        .with_context(|| format!("could not read the saved key from {}", os_store::NAME))?;
    cache().lock().unwrap().insert(cached, key.clone());
    Ok(Some(key))
}

/// Like [`load_for`], but sees what another Kestrel saved since this one last looked.
pub(crate) fn reload_for(account: &str, base_url: &str) -> Result<Option<String>> {
    if let Some(path) = index_path() {
        let cached = cache_name(&path, &entry_name(account, base_url));
        cache().lock().unwrap().remove(&cached);
    }
    load_for(account, base_url)
}

/// Keeps other Kestrels from renewing the same saved key until the returned file is dropped.
pub(crate) fn lock_for(account: &str, base_url: &str) -> Result<std::fs::File> {
    let name = crate::plugins::sha256_hex(entry_name(account, base_url).as_bytes());
    lock_file(&name[..16])
}

/// Held while `credentials.json` is read and written again, or two that save at the same time
/// would lose one of the keys.
const INDEX_LOCK: &str = "index";

fn lock_file(name: &str) -> Result<std::fs::File> {
    let dir = index_path().context("no user config directory on this system")?;
    let dir = dir.with_file_name("locks");
    std::fs::create_dir_all(&dir)?;
    let file = std::fs::File::create(dir.join(name))?;
    file.lock()?;
    Ok(file)
}

/// Keeps values that are too long for one entry of the system's store in several.
#[cfg(any(windows, test))]
mod parts {
    use anyhow::{Context, Result};

    /// Windows takes 2560 bytes, and stores two for most characters.
    const MAX_UNITS: usize = 1200;
    const MARK: &str = "kestrel-parts:";

    pub trait Store {
        fn set(&self, entry: &str, value: &str) -> Result<()>;
        fn get(&self, entry: &str) -> Result<String>;
        fn delete(&self, entry: &str) -> Result<()>;
    }

    fn split(value: &str) -> Vec<String> {
        let mut parts = vec![String::new()];
        let mut units = 0;
        for c in value.chars() {
            if units + c.len_utf16() > MAX_UNITS {
                parts.push(String::new());
                units = 0;
            }
            units += c.len_utf16();
            parts.last_mut().unwrap().push(c);
        }
        parts
    }

    /// The entries that hold the parts, if this value only says where they are.
    fn names(entry: &str, value: &str) -> Option<Vec<String>> {
        let (id, count) = value.strip_prefix(MARK)?.split_once(':')?;
        let count: usize = count.parse().ok()?;
        Some((0..count).map(|i| format!("{entry}#{id}.{i}")).collect())
    }

    pub fn set(store: &dyn Store, entry: &str, value: &str) -> Result<()> {
        let old = store.get(entry).ok().and_then(|v| names(entry, &v));
        let parts = split(value);
        let mut new = Vec::new();
        if parts.len() == 1 {
            store.set(entry, value)?;
        } else {
            let id = crate::plugins::sha256_hex(value.as_bytes());
            let mark = format!("{MARK}{}:{}", &id[..8], parts.len());
            new = names(entry, &mark).unwrap_or_default();
            // The parts first, so that the entry never points at something that is not there.
            for (name, part) in new.iter().zip(&parts) {
                store.set(name, part)?;
            }
            store.set(entry, &mark)?;
        }
        for name in old.into_iter().flatten().filter(|n| !new.contains(n)) {
            let _ = store.delete(&name);
        }
        Ok(())
    }

    pub fn get(store: &dyn Store, entry: &str) -> Result<String> {
        let value = store.get(entry)?;
        match names(entry, &value) {
            None => Ok(value),
            Some(names) => names
                .iter()
                .map(|n| store.get(n).context("a part of the saved key is missing"))
                .collect(),
        }
    }

    pub fn delete(store: &dyn Store, entry: &str) -> Result<()> {
        let value = store.get(entry).unwrap_or_default();
        for name in names(entry, &value).into_iter().flatten() {
            store.delete(&name)?;
        }
        store.delete(entry)
    }
}

/// Trims a pasted key and refuses anything that cannot be sent in an HTTP header.
pub fn clean_key(raw: &str) -> Result<String> {
    let key = raw.trim();
    if key.is_empty() {
        bail!("no key was entered");
    }
    if !key.chars().all(|c| c.is_ascii_graphic()) {
        bail!("the key contains spaces or characters that no API key has; copy it again");
    }
    Ok(key.to_string())
}

#[cfg(target_os = "macos")]
mod os_store {
    use super::SERVICE;
    use anyhow::{bail, Result};
    use security_framework::base::Error;
    use security_framework::os::macos::keychain::{KeychainUserInteractionLock, SecKeychain};
    use security_framework::passwords::{
        delete_generic_password, get_generic_password, set_generic_password,
    };
    use std::io::IsTerminal;

    pub const NAME: &str = "macOS Keychain";
    const NOT_FOUND: i32 = -25300;
    const INTERACTION_NOT_ALLOWED: i32 = -25308;

    /// macOS may ask for permission in a window, for example after an upgrade. With nobody there
    /// to answer it, that would hang, so fail instead.
    fn no_prompt_when_unattended() -> Option<KeychainUserInteractionLock> {
        if std::io::stdin().is_terminal() || std::io::stderr().is_terminal() {
            return None;
        }
        SecKeychain::disable_user_interaction().ok()
    }

    fn explain(e: Error) -> anyhow::Error {
        if e.code() == INTERACTION_NOT_ALLOWED {
            anyhow::anyhow!(
                "macOS wants your permission first; run kestrel once in a terminal and choose Always Allow"
            )
        } else {
            e.into()
        }
    }

    pub fn set(entry: &str, key: &str) -> Result<()> {
        let _guard = no_prompt_when_unattended();
        set_generic_password(SERVICE, entry, key.as_bytes()).map_err(explain)
    }

    pub fn get(entry: &str) -> Result<String> {
        let _guard = no_prompt_when_unattended();
        match get_generic_password(SERVICE, entry) {
            Ok(bytes) => Ok(String::from_utf8(bytes)?),
            Err(e) if e.code() == NOT_FOUND => bail!("it is no longer there; log in again"),
            Err(e) => Err(explain(e)),
        }
    }

    pub fn delete(entry: &str) -> Result<()> {
        let _guard = no_prompt_when_unattended();
        match delete_generic_password(SERVICE, entry) {
            Err(e) if e.code() != NOT_FOUND => Err(explain(e)),
            _ => Ok(()),
        }
    }
}

#[cfg(windows)]
mod os_store {
    use super::{parts, SERVICE};
    use anyhow::Result;
    use keyring_core::{api::CredentialStoreApi, Entry, Error};

    pub const NAME: &str = "Windows Credential Manager";

    fn open(entry: &str) -> Result<Entry> {
        let store = windows_native_keyring_store::Store::new()?;
        Ok(store.build(SERVICE, entry, None)?)
    }

    struct Manager;

    impl parts::Store for Manager {
        fn set(&self, entry: &str, value: &str) -> Result<()> {
            Ok(open(entry)?.set_password(value)?)
        }

        fn get(&self, entry: &str) -> Result<String> {
            Ok(open(entry)?.get_password()?)
        }

        fn delete(&self, entry: &str) -> Result<()> {
            match open(entry)?.delete_credential() {
                Ok(()) | Err(Error::NoEntry) => Ok(()),
                Err(e) => Err(e.into()),
            }
        }
    }

    pub fn set(entry: &str, key: &str) -> Result<()> {
        parts::set(&Manager, entry, key)
    }

    pub fn get(entry: &str) -> Result<String> {
        parts::get(&Manager, entry)
    }

    pub fn delete(entry: &str) -> Result<()> {
        parts::delete(&Manager, entry)
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod os_store {
    use super::secret_tool;
    use anyhow::Result;

    pub const NAME: &str = "Secret Service keyring";
    const PROGRAM: &str = "secret-tool";

    pub fn set(entry: &str, key: &str) -> Result<()> {
        secret_tool::set(PROGRAM, entry, key)
    }

    pub fn get(entry: &str) -> Result<String> {
        secret_tool::get(PROGRAM, entry)
    }

    pub fn delete(entry: &str) -> Result<()> {
        secret_tool::delete(PROGRAM, entry)
    }
}

/// Secret Service access through libsecret's own command, which avoids a D-Bus stack of over a
/// hundred crates. The key travels over stdin, never in the arguments.
#[cfg(any(test, not(any(target_os = "macos", windows))))]
mod secret_tool {
    use super::SERVICE;
    use anyhow::{bail, Context, Result};
    use std::process::Command;
    use std::time::Duration;

    /// Long enough to type the password that unlocks a keyring.
    const TIMEOUT: Duration = Duration::from_secs(60);

    fn run(program: &str, args: &[&str], stdin: Option<&str>) -> Result<String> {
        let mut cmd = Command::new(program);
        cmd.args(args);
        let out = crate::process::run_captured(cmd, stdin.map(|s| s.as_bytes().to_vec()), TIMEOUT)
            .with_context(|| format!("{program} is not available"))?;
        if out.timed_out {
            bail!("{program} did not answer; is the keyring locked?");
        }
        if !out.success() {
            bail!("{program} failed: {}", out.stderr.trim());
        }
        Ok(out.stdout)
    }

    pub fn set(program: &str, entry: &str, key: &str) -> Result<()> {
        let label = format!("Kestrel API key ({entry})");
        let args = [
            "store", "--label", &label, "service", SERVICE, "account", entry,
        ];
        run(program, &args, Some(key))?;
        // Reports success even when the keyring refused the item on some systems.
        if get(program, entry)? != key {
            bail!("{program} did not keep the key");
        }
        Ok(())
    }

    pub fn get(program: &str, entry: &str) -> Result<String> {
        let out = run(
            program,
            &["lookup", "service", SERVICE, "account", entry],
            None,
        )?;
        let key = out.trim_end_matches('\n');
        if key.is_empty() {
            bail!("it is no longer there; log in again");
        }
        Ok(key.to_string())
    }

    pub fn delete(program: &str, entry: &str) -> Result<()> {
        // Exits with an error when there was nothing to remove.
        if get(program, entry).is_ok() {
            run(
                program,
                &["clear", "service", SERVICE, "account", entry],
                None,
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_cleaned_before_use() {
        assert_eq!(clean_key("  sk-abc\n").unwrap(), "sk-abc");
        assert!(clean_key(" \n").is_err());
        assert!(clean_key("sk-abc\r\nX-Evil: 1").is_err());
        assert!(clean_key("sk abc").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_keeps_a_key_and_forgets_it() {
        let entry = format!("test-{}", std::process::id());
        let key = "k".repeat(3000);
        os_store::set(&entry, &key).unwrap();
        let kept = os_store::get(&entry);
        os_store::delete(&entry).unwrap();
        assert_eq!(kept.unwrap(), key);
        assert!(os_store::get(&entry).is_err());
    }

    #[test]
    fn long_keys_are_kept_in_parts() {
        #[derive(Default)]
        struct Small(Mutex<BTreeMap<String, String>>);
        impl parts::Store for Small {
            fn set(&self, entry: &str, value: &str) -> Result<()> {
                anyhow::ensure!(value.encode_utf16().count() * 2 <= 2560, "too long");
                self.0.lock().unwrap().insert(entry.into(), value.into());
                Ok(())
            }
            fn get(&self, entry: &str) -> Result<String> {
                self.0.lock().unwrap().get(entry).cloned().context("none")
            }
            fn delete(&self, entry: &str) -> Result<()> {
                self.0.lock().unwrap().remove(entry);
                Ok(())
            }
        }
        let store = Small::default();
        let count = || store.0.lock().unwrap().len();
        for (value, entries) in [
            ("k".repeat(1200), 1),
            ("é𝄞k".repeat(1500), 6),
            ("j".into(), 1),
        ] {
            parts::set(&store, "a", &value).unwrap();
            assert_eq!(parts::get(&store, "a").unwrap(), value);
            assert_eq!(count(), entries);
        }
        parts::set(&store, "a", &"k".repeat(5000)).unwrap();
        parts::delete(&store, "a").unwrap();
        assert_eq!(count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn secret_tool_gets_the_key_over_stdin_only() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("secret-tool");
        let d = dir.path().display();
        std::fs::write(
            &tool,
            format!(
                "#!/bin/sh\necho \"$@\" >> '{d}/args'\ncase $1 in\nstore) cat > '{d}/item';;\nlookup) [ -f '{d}/item' ] && cat '{d}/item';;\nclear) rm '{d}/item';;\nesac\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A process that another test starts right now holds the new file open for a moment, and
        // Linux does not run a file that is open for writing.
        let busy = std::io::ErrorKind::ExecutableFileBusy;
        while matches!(Command::new(&tool).output(), Err(e) if e.kind() == busy) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let tool = tool.to_str().unwrap();

        secret_tool::set(tool, "openai@x", "sk-secret-1").unwrap();
        assert_eq!(secret_tool::get(tool, "openai@x").unwrap(), "sk-secret-1");
        secret_tool::delete(tool, "openai@x").unwrap();
        assert!(secret_tool::get(tool, "openai@x").is_err());
        secret_tool::delete(tool, "openai@x").unwrap();
        let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
        assert!(!args.contains("sk-secret-1"), "{args}");
    }

    /// Uses the real login Keychain under a throwaway name: `cargo test -- --ignored keychain`.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn keychain_round_trip() {
        let entry = format!("selftest-{}", std::process::id());
        let result = os_store::set(&entry, "first")
            .and_then(|()| os_store::set(&entry, "second"))
            .and_then(|()| os_store::get(&entry));
        os_store::delete(&entry).unwrap();
        assert_eq!(result.unwrap(), "second");
        assert!(os_store::get(&entry).is_err());
        os_store::delete(&entry).unwrap();
    }
}
