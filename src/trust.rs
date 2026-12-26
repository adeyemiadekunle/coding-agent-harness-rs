//! Trust gate for repository-supplied configuration.
//!
//! `kestrel.toml`, `harness.toml`, `.mcp.json`, subagents in Markdown files and `.env` inside a
//! workspace arrive with whatever repository the user cloned. Settings that can run programs, loosen permissions, or redirect API traffic are
//! ignored until the user runs `kestrel trust`, which pins a digest of those settings. Any later
//! change to them drops the workspace back to untrusted.

use crate::plugins::{sha256_hex, TrustedPluginsStore};
use crate::sandbox::names_a_credential;
use anyhow::Result;
use std::path::Path;

/// Set to `1` in the process environment to trust workspace config without a stored digest (CI).
/// Deliberately never read from `.env`.
pub const TRUST_ENV_VAR: &str = "KESTREL_TRUST_WORKSPACE";

const CONFIG_FILES: [&str; 2] = ["harness.toml", "kestrel.toml"];

/// How workspace-supplied settings are vetted while loading configuration.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum WorkspaceTrust {
    /// Consult the user's trust store.
    Store(TrustedPluginsStore),
    /// Accept everything (the embedding application or user vouches for the workspace).
    Always,
}

impl Default for WorkspaceTrust {
    fn default() -> Self {
        let forced =
            std::env::var(TRUST_ENV_VAR).is_ok_and(|v| matches!(v.trim(), "1" | "true" | "yes"));
        if forced {
            Self::Always
        } else {
            Self::Store(TrustedPluginsStore::new(TrustedPluginsStore::default_path()))
        }
    }
}

impl WorkspaceTrust {
    pub fn is_trusted(&self, workspace_root: &Path) -> bool {
        match self {
            Self::Always => true,
            Self::Store(store) => {
                store.is_workspace_trusted(workspace_root, &workspace_digest(workspace_root))
            }
        }
    }
}

/// `.env` entries that hold credentials are safe to read from an untrusted workspace; anything
/// else (base URLs, model selection) could redirect traffic or launch a `cmd://` model.
pub fn dotenv_key_is_credential(key: &str) -> bool {
    names_a_credential(key)
}

/// Digest over every workspace setting that trust covers. Credential values are excluded so that
/// rotating a key does not revoke trust.
pub fn workspace_digest(workspace_root: &Path) -> String {
    let mut buf = Vec::new();
    for name in CONFIG_FILES {
        if let Ok(bytes) = std::fs::read(workspace_root.join(name)) {
            buf.extend_from_slice(name.as_bytes());
            buf.push(0);
            buf.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
            buf.extend_from_slice(&bytes);
        }
    }
    for (name, bytes) in crate::shared_files::vetted(workspace_root) {
        buf.extend_from_slice(format!("{name}\0{}\0", bytes.len()).as_bytes());
        buf.extend_from_slice(&bytes);
    }
    if let Ok(raw) = std::fs::read_to_string(workspace_root.join(".env")) {
        for (k, v) in crate::llm::parse_dotenv(&raw) {
            if !dotenv_key_is_credential(&k) {
                buf.extend_from_slice(format!(".env\0{k}\0{v}\0").as_bytes());
            }
        }
    }
    sha256_hex(&buf)
}

/// Runs `edit`, a change the user made to workspace config through Kestrel itself, and keeps the
/// workspace trusted if nothing was being ignored beforehand. Without this,
/// `kestrel tools add --local` would immediately distrust the tool the user just added.
pub fn preserving_trust<T>(workspace_root: &Path, edit: impl FnOnce() -> Result<T>) -> Result<T> {
    let mode = WorkspaceTrust::default();
    let WorkspaceTrust::Store(store) = &mode else {
        return edit();
    };
    let ignored = |mode: &WorkspaceTrust| {
        crate::config::HarnessConfig::load_with_trust(None, workspace_root, mode)
            .map(|c| c.ignored_workspace_settings.len())
    };
    let clean_before = ignored(&mode).is_ok_and(|n| n == 0);
    let out = edit()?;
    if clean_before && ignored(&mode).is_ok_and(|n| n > 0) {
        store.trust_workspace(workspace_root, &workspace_digest(workspace_root))?;
    }
    Ok(out)
}
