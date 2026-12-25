use crate::config::HarnessConfig;
use crate::hooks::HookConfig;
use crate::intel::lsp::LspServerConfig;
use crate::llm::capabilities::{ModelSpec, ProviderKind};
use crate::mcp::McpServerConfig;
use crate::paths::PathExt;
use crate::skills::SkillSource;
use crate::tools::custom_tools::{resolve_plugin_command_template, CustomToolConfig};
use crate::tools::subagent_tool::SubagentPreset;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// Pure-Rust streaming FIPS 180-4 SHA-256 hasher (zero external crypto dependencies).
struct Sha256Hasher {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha256Hasher {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, word) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *state;
        for (&ki, &wi) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(ki)
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(hh);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }
        let (chunks, rem) = data.as_chunks::<64>();
        for chunk in chunks {
            Self::compress(&mut self.state, chunk);
        }
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    fn finalize_bytes(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            Self::compress(&mut self.state, &block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.state, &block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn finalize_hex(self) -> String {
        let mut out = String::with_capacity(64);
        for b in self.finalize_bytes() {
            out.push_str(&format!("{b:02x}"));
        }
        out
    }
}

/// Pure-Rust FIPS 180-4 SHA-256 digest returning raw 32 bytes.
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256Hasher::new();
    h.update(data);
    h.finalize_bytes()
}

/// Pure-Rust FIPS 180-4 SHA-256 digest returning a 64-character lowercase hex string.
/// Zero external crypto dependencies; identical across Linux, macOS, and Windows.
pub fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256Hasher::new();
    h.update(data);
    h.finalize_hex()
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Whether a subagent only adds a prompt. A `cmd://` model runs a local command, so it needs trust
/// even for a read-only agent.
fn subagent_is_prompt_only(preset: &SubagentPreset) -> bool {
    let runs_command = preset
        .model
        .as_deref()
        .is_some_and(|m| ModelSpec::parse(m).provider == ProviderKind::Command);
    preset.mode.eq_ignore_ascii_case("explore") && !runs_command
}

/// Computes a deterministic SHA-256 digest over the entire confined plugin bundle
/// (`kestrel-plugin.toml` plus every regular file under `root_canon`, sorted by normalized
/// relative path). Any edit to a bundled script, hook, or server binary invalidates trust.
pub fn compute_plugin_bundle_sha256(root_canon: &Path) -> Result<String> {
    let root_c = root_canon
        .canonical()
        .unwrap_or_else(|_| root_canon.to_path_buf());
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    let mut visited = HashSet::new();
    visited.insert(root_c.clone());
    collect_bundle_files(&root_c, &root_c, &mut visited, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = Sha256Hasher::new();
    let mut buf = [0u8; 8192];
    for (rel, path) in files {
        let meta = std::fs::metadata(&path)?;
        hasher.update(rel.as_bytes());
        hasher.update(&[0u8]);
        hasher.update(&meta.len().to_be_bytes());
        hasher.update(&[0u8]);
        let mut f = std::fs::File::open(&path)?;
        loop {
            let n = std::io::Read::read(&mut f, &mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        hasher.update(&[0u8]);
    }
    Ok(hasher.finalize_hex())
}

fn collect_bundle_files(
    root_c: &Path,
    dir: &Path,
    visited: &mut HashSet<PathBuf>,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            let Ok(target_c) = path.canonical() else {
                continue;
            };
            let Ok(rel) = path.strip_prefix(root_c) else {
                continue;
            };
            let rel = rel.to_string_lossy().replace('\\', "/");
            // The scripts of a plugin used in place can sit behind links that leave it. Their
            // content cannot be left out of what the user trusts.
            if target_c.is_file() {
                out.push((rel, target_c));
            } else if target_c.is_dir() && !target_c.starts_with(root_c) {
                bail!(
                    "plugin directory link '{rel}' points outside the plugin ({}); \
                     copy the files into the plugin instead",
                    target_c.display()
                );
            }
            continue;
        }
        if meta.is_dir() {
            if let Ok(dir_c) = path.canonical() {
                if dir_c.starts_with(root_c) && visited.insert(dir_c.clone()) {
                    collect_bundle_files(root_c, &dir_c, visited, out)?;
                }
            }
        } else if meta.is_file() {
            if let Ok(file_c) = path.canonical() {
                if file_c.starts_with(root_c) {
                    if let Ok(rel) = file_c.strip_prefix(root_c) {
                        out.push((rel.to_string_lossy().replace('\\', "/"), file_c));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Declarative `kestrel-plugin.toml` manifest schema.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PluginManifest {
    pub name: String,
    #[serde(default = "default_plugin_version")]
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub min_kestrel_version: Option<String>,
    #[serde(default = "default_skills_dir")]
    pub skills_dir: String,
    #[serde(default = "default_commands_dir")]
    pub commands_dir: String,
    #[serde(default)]
    pub custom_tools: Vec<CustomToolConfig>,
    #[serde(default)]
    pub hooks: Vec<HookConfig>,
    #[serde(default)]
    pub subagents: Vec<SubagentPreset>,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    #[serde(default)]
    pub lsp_servers: Vec<LspServerConfig>,
}

fn default_plugin_version() -> String {
    "0.1.0".to_string()
}

fn default_skills_dir() -> String {
    "skills".to_string()
}

fn default_commands_dir() -> String {
    "commands".to_string()
}

impl PluginManifest {
    /// Returns `true` if the plugin declares any executable capabilities that require
    /// explicit SHA-256 manifest trust before activation.
    pub fn has_executable_capabilities(&self) -> bool {
        !self.custom_tools.is_empty()
            || !self.hooks.is_empty()
            || !self.mcp_servers.is_empty()
            || !self.lsp_servers.is_empty()
            || self.subagents.iter().any(|s| !subagent_is_prompt_only(s))
    }

    pub fn capability_labels(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.custom_tools.is_empty() {
            out.push(format!("tools:{}", self.custom_tools.len()));
        }
        if !self.hooks.is_empty() {
            out.push(format!("hooks:{}", self.hooks.len()));
        }
        if !self.mcp_servers.is_empty() {
            out.push(format!("mcp:{}", self.mcp_servers.len()));
        }
        if !self.lsp_servers.is_empty() {
            out.push(format!("lsp:{}", self.lsp_servers.len()));
        }
        if !self.subagents.is_empty() {
            out.push(format!("subagents:{}", self.subagents.len()));
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PluginScope {
    Workspace,
    User,
    Extra,
}

impl PluginScope {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::User => "user",
            Self::Extra => "extra",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PluginTrustStatus {
    /// Prompt-only plugin (skills, commands, subagent presets only) — auto-trusted.
    PromptOnly,
    /// Executable plugin whose current `kestrel-plugin.toml` SHA-256 matches the trust store.
    Trusted,
    /// Executable plugin that has not been explicitly trusted yet.
    Untrusted,
    /// Executable plugin whose manifest SHA-256 changed since it was last trusted.
    Modified,
}

impl PluginTrustStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::PromptOnly => "prompt-only",
            Self::Trusted => "trusted",
            Self::Untrusted => "UNTRUSTED",
            Self::Modified => "MODIFIED",
        }
    }

    pub fn allows_executable(&self) -> bool {
        matches!(self, Self::Trusted)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PluginRecord {
    pub manifest: PluginManifest,
    pub root_dir: PathBuf,
    pub manifest_path: PathBuf,
    pub manifest_sha256: String,
    pub scope: PluginScope,
    pub enabled: bool,
    pub trust: PluginTrustStatus,
    pub skills_path: Option<PathBuf>,
    pub commands_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct TrustFile {
    #[serde(default)]
    trusted: BTreeMap<String, TrustEntry>,
    /// Workspace root -> digest of its vetted `kestrel.toml` / `.env` settings (`kestrel trust`).
    #[serde(default)]
    workspaces: BTreeMap<String, TrustEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TrustEntry {
    sha256: String,
    trusted_at: u64,
    plugin_name: String,
}

/// Persistent SHA-256 trust store (`~/.config/kestrel/trusted-plugins.json`).
#[derive(Debug, Clone)]
pub struct TrustedPluginsStore {
    path: PathBuf,
}

impl TrustedPluginsStore {
    pub fn default_path() -> PathBuf {
        if let Ok(override_path) = std::env::var("KESTREL_TRUST_STORE") {
            let trimmed = override_path.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("kestrel")
            .join("trusted-plugins.json")
    }

    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load(&self) -> TrustFile {
        let Ok(raw) = std::fs::read_to_string(&self.path) else {
            return TrustFile::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    fn save(&self, file: &TrustFile) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        crate::session::write_atomically(&self.path, &serde_json::to_string_pretty(file)?)
            .with_context(|| format!("failed writing trust store {}", self.path.display()))
    }

    fn key_for_manifest(manifest_path: &Path) -> String {
        manifest_path
            .canonical()
            .unwrap_or_else(|_| manifest_path.to_path_buf())
            .to_string_lossy()
            .to_string()
    }

    pub fn evaluate(
        &self,
        manifest: &PluginManifest,
        manifest_path: &Path,
        sha256: &str,
    ) -> PluginTrustStatus {
        if !manifest.has_executable_capabilities() {
            return PluginTrustStatus::PromptOnly;
        }
        let store = self.load();
        let key = Self::key_for_manifest(manifest_path);
        match store.trusted.get(&key) {
            None => PluginTrustStatus::Untrusted,
            Some(entry) if entry.sha256 == sha256 => PluginTrustStatus::Trusted,
            Some(_) => PluginTrustStatus::Modified,
        }
    }

    pub fn trust(&self, plugin_name: &str, manifest_path: &Path, sha256: &str) -> Result<()> {
        let mut store = self.load();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let key = Self::key_for_manifest(manifest_path);
        store.trusted.insert(
            key,
            TrustEntry {
                sha256: sha256.to_string(),
                trusted_at: now,
                plugin_name: plugin_name.to_string(),
            },
        );
        self.save(&store)
    }

    pub fn is_workspace_trusted(&self, workspace_root: &Path, digest: &str) -> bool {
        self.load()
            .workspaces
            .get(&Self::key_for_manifest(workspace_root))
            .is_some_and(|e| e.sha256 == digest)
    }

    pub fn trust_workspace(&self, workspace_root: &Path, digest: &str) -> Result<()> {
        let mut store = self.load();
        store.workspaces.insert(
            Self::key_for_manifest(workspace_root),
            TrustEntry {
                sha256: digest.to_string(),
                trusted_at: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
                plugin_name: String::new(),
            },
        );
        self.save(&store)
    }

    pub fn untrust_workspace(&self, workspace_root: &Path) -> Result<bool> {
        let mut store = self.load();
        let removed = store
            .workspaces
            .remove(&Self::key_for_manifest(workspace_root))
            .is_some();
        if removed {
            self.save(&store)?;
        }
        Ok(removed)
    }

    pub fn untrust(&self, manifest_path: &Path) -> Result<bool> {
        let mut store = self.load();
        let key = Self::key_for_manifest(manifest_path);
        let removed = store.trusted.remove(&key).is_some();
        if removed {
            self.save(&store)?;
        }
        Ok(removed)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PluginStateFile {
    #[serde(default)]
    disabled: BTreeSet<String>,
}

/// Enable/disable state persisted in `<root>/plugins-state.json`.
#[derive(Debug, Clone)]
pub struct PluginStateStore {
    path: PathBuf,
}

impl PluginStateStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn load(&self) -> PluginStateFile {
        let Ok(raw) = std::fs::read_to_string(&self.path) else {
            return PluginStateFile::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    fn save(&self, file: &PluginStateFile) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&self.path, serde_json::to_string_pretty(file)?)
            .with_context(|| format!("failed writing plugin state {}", self.path.display()))?;
        Ok(())
    }

    pub fn is_disabled(&self, name: &str) -> bool {
        self.load()
            .disabled
            .contains(&name.trim().to_ascii_lowercase())
    }

    pub fn set_enabled(&self, name: &str, enabled: bool) -> Result<()> {
        let mut state = self.load();
        let key = name.trim().to_ascii_lowercase();
        if enabled {
            state.disabled.remove(&key);
        } else {
            state.disabled.insert(key);
        }
        self.save(&state)
    }
}

/// Lockfile entry pinned on `kestrel plugin install` (`plugins-lock.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PluginLockEntry {
    pub name: String,
    pub version: String,
    pub source_kind: String,
    pub source: String,
    #[serde(default)]
    pub git_ref: Option<String>,
    #[serde(default)]
    pub subdir: Option<String>,
    #[serde(default)]
    pub commit_sha: Option<String>,
    pub manifest_sha256: String,
    pub installed_at: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PluginLockfile {
    #[serde(default)]
    pub plugins: BTreeMap<String, PluginLockEntry>,
}

impl PluginLockfile {
    pub fn load(path: &Path) -> Self {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, serde_json::to_string_pretty(self)?)
            .with_context(|| format!("failed writing plugin lockfile {}", path.display()))?;
        Ok(())
    }
}

/// Static marketplace catalog entry (JSON or TOML) for `kestrel plugin search`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PluginCatalogEntry {
    pub name: String,
    pub description: String,
    pub source: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub author: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PluginCatalogFile {
    #[serde(default)]
    plugins: Vec<PluginCatalogEntry>,
}

/// Unified Kestrel plugin discovery, trust enforcement, namespaced config merging, and installer.
#[derive(Debug, Clone, Default)]
pub struct PluginManager {
    plugins: BTreeMap<String, PluginRecord>,
}

impl PluginManager {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn workspace_plugins_dir(workspace_root: &Path) -> PathBuf {
        workspace_root.join(".kestrel").join("plugins")
    }

    pub fn user_plugins_dir() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("kestrel")
            .join("plugins")
    }

    pub fn discover(
        workspace_root: &Path,
        extra_dirs: &[PathBuf],
        trust_store: &TrustedPluginsStore,
    ) -> Self {
        let ws_state =
            PluginStateStore::new(workspace_root.join(".kestrel").join("plugins-state.json"));
        let user_state = PluginStateStore::new(
            dirs::config_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("kestrel")
                .join("plugins-state.json"),
        );

        let mut roots: Vec<(PathBuf, PluginScope, &PluginStateStore)> = vec![(
            Self::workspace_plugins_dir(workspace_root),
            PluginScope::Workspace,
            &ws_state,
        )];
        for extra in extra_dirs {
            roots.push((extra.clone(), PluginScope::Extra, &ws_state));
        }
        roots.push((Self::user_plugins_dir(), PluginScope::User, &user_state));

        Self::discover_from_roots(&roots, trust_store)
    }

    pub fn discover_from_roots(
        roots: &[(PathBuf, PluginScope, &PluginStateStore)],
        trust_store: &TrustedPluginsStore,
    ) -> Self {
        let mut plugins: BTreeMap<String, PluginRecord> = BTreeMap::new();
        for (root, scope, state_store) in roots {
            if !root.is_dir() {
                continue;
            }
            let Ok(root_canon) = root.canonical() else {
                continue;
            };
            // Support pointing an extra_dir directly at a single plugin directory containing kestrel-plugin.toml.
            let candidate_dirs: Vec<PathBuf> = if root_canon.join("kestrel-plugin.toml").is_file() {
                vec![root_canon.clone()]
            } else {
                let Ok(entries) = std::fs::read_dir(&root_canon) else {
                    continue;
                };
                let mut dirs: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect();
                dirs.sort();
                dirs
            };

            for dir in candidate_dirs {
                let Ok(dir_canon) = dir.canonical() else {
                    continue;
                };
                if !dir_canon.starts_with(&root_canon) {
                    continue;
                }
                let manifest_path = dir_canon.join("kestrel-plugin.toml");
                if !manifest_path.is_file() {
                    continue;
                }
                let Ok(manifest_canon) = manifest_path.canonical() else {
                    continue;
                };
                if !manifest_canon.starts_with(&dir_canon) {
                    continue;
                }
                let Ok(raw_bytes) = std::fs::read(&manifest_canon) else {
                    continue;
                };
                let Ok(raw_str) = std::str::from_utf8(&raw_bytes) else {
                    continue;
                };
                let Ok(manifest) = toml::from_str::<PluginManifest>(raw_str) else {
                    continue;
                };
                if !is_valid_plugin_name(&manifest.name) {
                    continue;
                }
                if let Some(ref min_ver) = manifest.min_kestrel_version {
                    if !version_satisfies_min(env!("CARGO_PKG_VERSION"), min_ver) {
                        continue;
                    }
                }
                let key = manifest.name.to_ascii_lowercase();
                if plugins.contains_key(&key) {
                    continue;
                }
                let Ok(sha256) = compute_plugin_bundle_sha256(&dir_canon) else {
                    continue;
                };
                let trust = trust_store.evaluate(&manifest, &manifest_canon, &sha256);
                let enabled = !state_store.is_disabled(&key);

                let skills_path = confined_subdir(&dir_canon, &manifest.skills_dir);
                let commands_path = confined_subdir(&dir_canon, &manifest.commands_dir);

                plugins.insert(
                    key,
                    PluginRecord {
                        manifest,
                        root_dir: dir_canon,
                        manifest_path: manifest_canon,
                        manifest_sha256: sha256,
                        scope: *scope,
                        enabled,
                        trust,
                        skills_path,
                        commands_path,
                    },
                );
            }
        }
        Self { plugins }
    }

    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    pub fn len(&self) -> usize {
        self.plugins.len()
    }

    pub fn list(&self) -> Vec<&PluginRecord> {
        self.plugins.values().collect()
    }

    pub fn get(&self, name: &str) -> Option<&PluginRecord> {
        self.plugins.get(&name.trim().to_ascii_lowercase())
    }

    /// Returns skill directories from all enabled plugins (prompt-only skills auto-load).
    pub fn enabled_skill_dirs(&self) -> Vec<(PathBuf, SkillSource)> {
        self.plugins
            .values()
            .filter(|p| p.enabled)
            .filter_map(|p| {
                p.skills_path
                    .as_ref()
                    .map(|dir| (dir.clone(), SkillSource::Plugin(p.manifest.name.clone())))
            })
            .collect()
    }

    /// Returns command directories from all enabled plugins (for `/command` loading).
    pub fn enabled_command_dirs(&self) -> Vec<(PathBuf, String)> {
        self.plugins
            .values()
            .filter(|p| p.enabled)
            .filter_map(|p| {
                p.commands_path
                    .as_ref()
                    .map(|dir| (dir.clone(), p.manifest.name.clone()))
            })
            .collect()
    }

    /// Resolves and expands an enabled plugin's Markdown slash command (`/<plugin>:<cmd>` or
    /// `/<cmd>`) from `enabled_command_dirs()`. Returns `(canonical_name, expanded_prompt)`.
    pub fn expand_plugin_command(&self, slash_input: &str) -> Option<(String, String)> {
        let trimmed = slash_input.trim();
        let rest = trimmed.strip_prefix('/')?;
        let mut parts = rest.splitn(2, char::is_whitespace);
        let raw_name = parts.next()?.trim().to_ascii_lowercase();
        if raw_name.is_empty() {
            return None;
        }
        let args = parts.next().unwrap_or("").trim();

        let mut stem_matches: Vec<(String, PathBuf, String)> = Vec::new();
        for (dir, plugin_name) in self.enabled_command_dirs() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut files: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.is_file()
                        && p.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                })
                .collect();
            files.sort();
            for path in files {
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if stem.is_empty() {
                    continue;
                }
                let namespaced = format!("{}:{}", plugin_name.to_ascii_lowercase(), stem);
                if raw_name == namespaced {
                    let Ok(raw) = std::fs::read_to_string(&path) else {
                        continue;
                    };
                    let parsed = kestrel_core::skills::parse_skill_markdown(&raw, &stem);
                    let expanded = expand_command_placeholders(&parsed.body, args);
                    return Some((namespaced, expanded));
                }
                if raw_name == stem {
                    stem_matches.push((namespaced, path, stem));
                }
            }
        }
        // Only resolve unqualified `/<cmd>` when unique across enabled plugins; ambiguous
        // commands require explicit `/<plugin>:<cmd>`.
        if stem_matches.len() == 1 {
            let (namespaced, path, stem) = &stem_matches[0];
            if let Ok(raw) = std::fs::read_to_string(path) {
                let parsed = kestrel_core::skills::parse_skill_markdown(&raw, stem);
                let expanded = expand_command_placeholders(&parsed.body, args);
                return Some((namespaced.clone(), expanded));
            }
        }
        None
    }

    /// Merges enabled plugins into `HarnessConfig` with strict `<plugin>:<name>` namespacing.
    ///
    /// - Prompt-only `[[subagents]]` presets in `explore` mode merge for all enabled plugins.
    /// - Executable components (`[[custom_tools]]`, `[[hooks]]`, `[[mcp_servers]]`,
    ///   `[[lsp_servers]]`, and write-capable `[[subagents]]` presets) ONLY merge when the
    ///   plugin is `enabled` AND `PluginTrustStatus::Trusted` (SHA-256 verified).
    pub fn apply_to_config(&self, cfg: &mut HarnessConfig) {
        for plugin in self.plugins.values() {
            if !plugin.enabled {
                continue;
            }
            let prefix = &plugin.manifest.name;
            let exec_allowed = plugin.trust.allows_executable();
            let plugin_root = plugin
                .root_dir
                .canonical()
                .unwrap_or_else(|_| plugin.root_dir.clone());
            let plugin_tool_names: HashSet<String> = plugin
                .manifest
                .custom_tools
                .iter()
                .map(|ct| ct.name.trim().to_ascii_lowercase())
                .collect();

            for sa in &plugin.manifest.subagents {
                if !subagent_is_prompt_only(sa) && !exec_allowed {
                    continue;
                }
                let mut namespaced = sa.clone();
                namespaced.name = namespace_identifier(prefix, &sa.name);
                namespaced.allowed_tools = sa
                    .allowed_tools
                    .iter()
                    .map(|tool_name| {
                        let key = tool_name.trim().to_ascii_lowercase();
                        if !tool_name.contains(':') && plugin_tool_names.contains(&key) {
                            namespace_identifier(prefix, tool_name)
                        } else {
                            tool_name.clone()
                        }
                    })
                    .collect();
                cfg.subagents.retain(|e| e.name != namespaced.name);
                cfg.subagents.push(namespaced);
            }

            if !exec_allowed {
                continue;
            }

            for ct in &plugin.manifest.custom_tools {
                let mut namespaced = ct.clone();
                namespaced.name = namespace_identifier(prefix, &ct.name);
                namespaced.plugin_root = Some(plugin_root.clone());
                cfg.custom_tools.retain(|e| e.name != namespaced.name);
                cfg.custom_tools.push(namespaced);
            }

            for hook in &plugin.manifest.hooks {
                let mut resolved_hook = hook.clone();
                resolved_hook.command =
                    resolve_plugin_command_template(&hook.command, &plugin_root);
                let already_present = cfg.hooks.iter().any(|h| {
                    h.event == resolved_hook.event
                        && h.matcher == resolved_hook.matcher
                        && h.command == resolved_hook.command
                });
                if !already_present {
                    cfg.hooks.push(resolved_hook);
                }
            }

            for mcp in &plugin.manifest.mcp_servers {
                let mut namespaced = mcp.clone();
                namespaced.name = namespace_identifier(prefix, &mcp.name);
                namespaced.command = mcp
                    .command
                    .as_deref()
                    .map(|c| resolve_plugin_arg_path(c, &plugin_root));
                namespaced.args = mcp
                    .args
                    .iter()
                    .map(|a| resolve_plugin_arg_path(a, &plugin_root))
                    .collect();
                cfg.mcp_servers.retain(|e| e.name != namespaced.name);
                cfg.mcp_servers.push(namespaced);
            }

            for lsp in &plugin.manifest.lsp_servers {
                let mut resolved_lsp = lsp.clone();
                resolved_lsp.command = resolve_plugin_arg_path(&lsp.command, &plugin_root);
                resolved_lsp.args = lsp
                    .args
                    .iter()
                    .map(|a| resolve_plugin_arg_path(a, &plugin_root))
                    .collect();
                cfg.lsp_servers
                    .retain(|e| !e.language.eq_ignore_ascii_case(&resolved_lsp.language));
                cfg.lsp_servers.push(resolved_lsp);
            }
        }
    }

    /// Installs a plugin from a local directory or Git URL (supporting `@<ref>` and `#<subdir>`)
    /// into `plugins_root`, writes `plugins-lock.json`, and optionally records SHA-256 trust.
    pub fn install(
        plugins_root: &Path,
        lockfile_path: &Path,
        source: &str,
        trust_store: &TrustedPluginsStore,
        trust_flag: bool,
    ) -> Result<PluginRecord> {
        let trimmed = source.trim();
        if trimmed.is_empty() {
            bail!("plugin source cannot be empty");
        }

        let is_git = trimmed.starts_with("https://")
            || trimmed.starts_with("http://")
            || trimmed.starts_with("ssh://")
            || trimmed.starts_with("git@")
            || trimmed.starts_with("file://")
            || trimmed.ends_with(".git");

        let (stage_dir, _temp_guard, source_kind, clean_source, git_ref, subdir, commit_sha) =
            if is_git {
                let (repo_url, git_ref, subdir) = parse_git_source_spec(trimmed);
                let tmp = std::env::temp_dir().join(format!(
                    "kestrel-plugin-clone-{}-{}",
                    std::process::id(),
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_nanos()
                ));
                std::fs::create_dir_all(&tmp)?;
                let guard = RemoveOnDrop(tmp.clone());
                let mut args = vec!["clone", "--depth", "1"];
                if let Some(ref r) = git_ref {
                    args.push("--branch");
                    args.push(r.as_str());
                }
                args.push("--"); // the URL must not be read as an option
                args.push(repo_url.as_str());
                let tmp_str = tmp.to_string_lossy().to_string();
                args.push(tmp_str.as_str());

                let out = Command::new("git")
                    .args(&args)
                    .output()
                    .with_context(|| format!("failed spawning git clone for '{repo_url}'"))?;
                if !out.status.success() {
                    bail!(
                        "git clone failed for '{repo_url}': {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    );
                }
                let sha_out = Command::new("git")
                    .args(["rev-parse", "HEAD"])
                    .current_dir(&tmp)
                    .output()?;
                let sha = if sha_out.status.success() {
                    Some(String::from_utf8_lossy(&sha_out.stdout).trim().to_string())
                } else {
                    None
                };

                let src_dir = match &subdir {
                    Some(sub) => confined_subdir(&tmp, sub).ok_or_else(|| {
                        anyhow::anyhow!("plugin subdirectory '{sub}' not found in cloned repo")
                    })?,
                    None => tmp.clone(),
                };
                (
                    src_dir,
                    Some(guard),
                    "git".to_string(),
                    repo_url,
                    git_ref,
                    subdir,
                    sha,
                )
            } else {
                let p = PathBuf::from(trimmed);
                let canon = p.canonical().with_context(|| {
                    format!("local plugin path '{}' does not exist", p.display())
                })?;
                if !canon.is_dir() {
                    bail!("local plugin path '{}' is not a directory", canon.display());
                }
                (
                    canon.clone(),
                    None,
                    "local".to_string(),
                    canon.to_string_lossy().to_string(),
                    None,
                    None,
                    None,
                )
            };

        let result = (|| -> Result<PluginRecord> {
            let manifest_src = stage_dir.join("kestrel-plugin.toml");
            if !manifest_src.is_file() {
                bail!(
                    "plugin source '{}' is missing required kestrel-plugin.toml",
                    stage_dir.display()
                );
            }
            let raw_bytes = std::fs::read(&manifest_src)?;
            let raw_str = std::str::from_utf8(&raw_bytes)
                .context("kestrel-plugin.toml must be valid UTF-8")?;
            let manifest: PluginManifest = toml::from_str(raw_str)
                .with_context(|| format!("invalid TOML in {}", manifest_src.display()))?;
            if !is_valid_plugin_name(&manifest.name) {
                bail!(
                    "invalid plugin name '{}': use 1-64 ASCII letters, digits, '-' or '_'",
                    manifest.name
                );
            }
            if let Some(ref min_ver) = manifest.min_kestrel_version {
                if !version_satisfies_min(env!("CARGO_PKG_VERSION"), min_ver) {
                    bail!(
                        "plugin '{}' requires Kestrel >= {} (current version is {})",
                        manifest.name,
                        min_ver,
                        env!("CARGO_PKG_VERSION")
                    );
                }
            }

            let stage_canon = stage_dir.canonical().unwrap_or_else(|_| stage_dir.clone());
            let normalized_name = manifest.name.to_ascii_lowercase();
            let dest_dir = plugins_root.join(&normalized_name);
            let dest_resolved = resolve_path_for_overlap(&dest_dir);
            if dest_resolved == stage_canon
                || dest_resolved.starts_with(&stage_canon)
                || stage_canon.starts_with(&dest_resolved)
            {
                bail!(
                    "plugin source '{}' overlaps install destination '{}' (install from a separate directory or use --global)",
                    stage_canon.display(),
                    dest_resolved.display()
                );
            }

            // Collect any existing directories matching the normalized plugin name (handles
            // case-only collisions like `Foo` vs `foo` on case-sensitive filesystems).
            let mut colliding_dirs: Vec<PathBuf> = Vec::new();
            if plugins_root.is_dir() {
                if let Ok(entries) = std::fs::read_dir(plugins_root) {
                    for entry in entries.flatten() {
                        let p = entry.path();
                        let fname = entry.file_name().to_string_lossy().to_ascii_lowercase();
                        if fname == normalized_name {
                            let resolved_existing = resolve_path_for_overlap(&p);
                            if resolved_existing == stage_canon
                                || resolved_existing.starts_with(&stage_canon)
                                || stage_canon.starts_with(&resolved_existing)
                            {
                                bail!(
                                    "plugin source '{}' overlaps existing install '{}'",
                                    stage_canon.display(),
                                    resolved_existing.display()
                                );
                            }
                            colliding_dirs.push(p);
                        }
                    }
                }
            }

            std::fs::create_dir_all(plugins_root)?;
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let stage_target = plugins_root.join(format!(
                ".staging-{normalized_name}-{}-{stamp}",
                std::process::id()
            ));
            if let Err(e) = copy_dir_safely(&stage_canon, &stage_canon, &stage_target) {
                let _ = std::fs::remove_dir_all(&stage_target);
                return Err(e);
            }

            // Move any existing/case-colliding installs aside into a temporary backup before
            // swapping the staged copy into place so failures never leave the plugin missing.
            let mut backups: Vec<(PathBuf, PathBuf)> = Vec::new();
            let mut to_replace = colliding_dirs;
            if dest_dir.exists() && !to_replace.iter().any(|p| p == &dest_dir) {
                to_replace.push(dest_dir.clone());
            }
            for (idx, old) in to_replace.into_iter().enumerate() {
                if !old.exists() {
                    continue;
                }
                let backup = plugins_root.join(format!(
                    ".backup-{normalized_name}-{}-{stamp}-{idx}",
                    std::process::id()
                ));
                if let Err(e) = std::fs::rename(&old, &backup) {
                    for (orig, bak) in backups.into_iter().rev() {
                        let _ = std::fs::rename(&bak, &orig);
                    }
                    let _ = std::fs::remove_dir_all(&stage_target);
                    return Err(e).with_context(|| {
                        format!("failed preparing replacement for {}", old.display())
                    });
                }
                backups.push((old, backup));
            }

            if let Err(e) = std::fs::rename(&stage_target, &dest_dir) {
                for (orig, bak) in backups.into_iter().rev() {
                    let _ = std::fs::rename(&bak, &orig);
                }
                let _ = std::fs::remove_dir_all(&stage_target);
                return Err(e).with_context(|| {
                    format!("failed swapping staged plugin into {}", dest_dir.display())
                });
            }
            for (_, bak) in backups {
                if bak.is_dir() {
                    let _ = std::fs::remove_dir_all(&bak);
                } else if bak.exists() {
                    let _ = std::fs::remove_file(&bak);
                }
            }

            let dest_canon = dest_dir.canonical().unwrap_or(dest_dir);
            let manifest_dest = dest_canon.join("kestrel-plugin.toml");
            let sha256 = compute_plugin_bundle_sha256(&dest_canon)?;

            if trust_flag && manifest.has_executable_capabilities() {
                trust_store.trust(&manifest.name, &manifest_dest, &sha256)?;
            }
            let trust = trust_store.evaluate(&manifest, &manifest_dest, &sha256);

            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let mut lock = PluginLockfile::load(lockfile_path);
            lock.plugins.insert(
                manifest.name.to_ascii_lowercase(),
                PluginLockEntry {
                    name: manifest.name.clone(),
                    version: manifest.version.clone(),
                    source_kind,
                    source: clean_source,
                    git_ref,
                    subdir,
                    commit_sha,
                    manifest_sha256: sha256.clone(),
                    installed_at: now,
                },
            );
            lock.save(lockfile_path)?;

            let skills_path = confined_subdir(&dest_canon, &manifest.skills_dir);
            let commands_path = confined_subdir(&dest_canon, &manifest.commands_dir);

            Ok(PluginRecord {
                manifest,
                root_dir: dest_canon,
                manifest_path: manifest_dest,
                manifest_sha256: sha256,
                scope: PluginScope::Workspace,
                enabled: true,
                trust,
                skills_path,
                commands_path,
            })
        })();

        result
    }

    /// Removes an installed plugin directory, trust entry, and lockfile entry.
    pub fn remove(
        plugins_root: &Path,
        lockfile_path: &Path,
        trust_store: &TrustedPluginsStore,
        name: &str,
    ) -> Result<bool> {
        let clean = name.trim();
        if !is_valid_plugin_name(clean) {
            bail!("invalid plugin name '{name}'");
        }
        let normalized = clean.to_ascii_lowercase();
        let mut target = plugins_root.join(&normalized);
        if !target.is_dir() {
            let exact = plugins_root.join(clean);
            if exact.is_dir() {
                target = exact;
            } else if plugins_root.is_dir() {
                let found = std::fs::read_dir(plugins_root)
                    .ok()
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path())
                    .find(|p| {
                        if !p.is_dir() {
                            return false;
                        }
                        if p.file_name()
                            .and_then(|f| f.to_str())
                            .is_some_and(|f| f.eq_ignore_ascii_case(&normalized))
                        {
                            return true;
                        }
                        let mpath = p.join("kestrel-plugin.toml");
                        std::fs::read_to_string(mpath)
                            .ok()
                            .and_then(|s| toml::from_str::<PluginManifest>(&s).ok())
                            .is_some_and(|m| m.name.eq_ignore_ascii_case(&normalized))
                    });
                match found {
                    Some(dir) => target = dir,
                    None => return Ok(false),
                }
            } else {
                return Ok(false);
            }
        }
        let manifest_path = target.join("kestrel-plugin.toml");
        let _ = trust_store.untrust(&manifest_path);
        std::fs::remove_dir_all(&target)
            .with_context(|| format!("failed removing plugin dir {}", target.display()))?;
        let mut lock = PluginLockfile::load(lockfile_path);
        if lock.plugins.remove(&normalized).is_some() {
            let _ = lock.save(lockfile_path);
        }
        Ok(true)
    }

    /// Scaffolds a new plugin bundle `<base_dir>/<name>/` with `kestrel-plugin.toml`,
    /// `skills/<name>/SKILL.md`, and `commands/<name>.md`.
    pub fn scaffold_plugin(base_dir: &Path, name: &str, description: &str) -> Result<PathBuf> {
        if !is_valid_plugin_name(name) {
            bail!("invalid plugin name '{name}': use 1-64 ASCII letters, digits, '-' or '_'");
        }
        let root = base_dir.join(name);
        let manifest_path = root.join("kestrel-plugin.toml");
        if manifest_path.exists() {
            bail!("plugin already exists at {}", manifest_path.display());
        }
        std::fs::create_dir_all(root.join("skills").join(name))?;
        std::fs::create_dir_all(root.join("commands"))?;

        let desc = if description.trim().is_empty() {
            format!("Kestrel plugin bundle for {name}")
        } else {
            description.trim().to_string()
        };
        let manifest = format!(
            "name = \"{name}\"\n\
version = \"0.1.0\"\n\
description = \"{desc}\"\n\
license = \"MIT\"\n\
skills_dir = \"skills\"\n\
commands_dir = \"commands\"\n\n\
# Uncomment to add executable capabilities (requires `kestrel plugin trust {name}`):\n\
# [[custom_tools]]\n\
# name = \"hello\"\n\
# description = \"Example custom shell tool\"\n\
# command = \"echo hello from {name}\"\n\
# read_only = true\n"
        );
        std::fs::write(&manifest_path, manifest)?;

        let skill_md = format!(
            "---\n\
name: {name}\n\
description: {desc}\n\
tags: [plugin]\n\
---\n\n\
# {name} Skill\n\n\
Follow these instructions whenever assisting with {name} tasks.\n"
        );
        std::fs::write(root.join("skills").join(name).join("SKILL.md"), skill_md)?;

        let cmd_md = format!(
            "---\n\
description: Run the {name} workflow\n\
---\n\n\
Execute the `{name}` checklist for: $ARGUMENTS\n"
        );
        std::fs::write(root.join("commands").join(format!("{name}.md")), cmd_md)?;
        Ok(manifest_path)
    }

    /// Searches one or more static JSON or TOML plugin catalogs (local file path or HTTP/HTTPS URL).
    pub fn search_catalogs(
        catalog_sources: &[String],
        query: &str,
    ) -> Result<Vec<PluginCatalogEntry>> {
        let mut all = Vec::new();
        for src in catalog_sources {
            let trimmed = src.trim();
            if trimmed.is_empty() {
                continue;
            }
            const MAX_CATALOG_BYTES: usize = 2 * 1024 * 1024;
            let raw = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                let transport = crate::llm::transport::DefaultHttpTransport;
                let mut buf = Vec::new();
                let (status, _) = crate::llm::transport::HttpTransport::send_stream(
                    &transport,
                    "GET",
                    trimmed,
                    &[("Accept", "application/json, text/plain")],
                    None,
                    15,
                    &mut |chunk| {
                        if buf.len().saturating_add(chunk.len()) > MAX_CATALOG_BYTES {
                            return Err(crate::llm::transport::LlmError::Transport(format!(
                                "plugin catalog exceeds maximum allowed size ({MAX_CATALOG_BYTES} bytes)"
                            )));
                        }
                        buf.extend_from_slice(chunk);
                        Ok(())
                    },
                )
                .map_err(|e| anyhow::anyhow!("failed fetching plugin catalog {trimmed}: {e}"))?;
                if !(200..300).contains(&status) {
                    bail!("plugin catalog {trimmed} returned HTTP {status}");
                }
                String::from_utf8_lossy(&buf).to_string()
            } else {
                let file = std::fs::File::open(trimmed)
                    .with_context(|| format!("failed opening plugin catalog {trimmed}"))?;
                let mut buf = Vec::new();
                std::io::Read::read_to_end(
                    &mut std::io::Read::take(file, (MAX_CATALOG_BYTES + 1) as u64),
                    &mut buf,
                )
                .with_context(|| format!("failed reading plugin catalog {trimmed}"))?;
                if buf.len() > MAX_CATALOG_BYTES {
                    bail!("plugin catalog {trimmed} exceeds maximum allowed size ({MAX_CATALOG_BYTES} bytes)");
                }
                String::from_utf8(buf)
                    .with_context(|| format!("plugin catalog {trimmed} is not valid UTF-8"))?
            };

            let parsed: PluginCatalogFile = if raw.trim_start().starts_with('{') {
                serde_json::from_str(&raw)
                    .with_context(|| format!("invalid JSON plugin catalog {trimmed}"))?
            } else if raw.trim_start().starts_with('[') {
                let list: Vec<PluginCatalogEntry> = serde_json::from_str(&raw)
                    .with_context(|| format!("invalid JSON array plugin catalog {trimmed}"))?;
                PluginCatalogFile { plugins: list }
            } else {
                toml::from_str(&raw)
                    .with_context(|| format!("invalid TOML plugin catalog {trimmed}"))?
            };
            all.extend(parsed.plugins);
        }

        let needle = query.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return Ok(all);
        }
        let terms: Vec<&str> = needle.split_whitespace().collect();
        let filtered = all
            .into_iter()
            .filter(|entry| {
                let hay = format!(
                    "{} {} {}",
                    entry.name.to_ascii_lowercase(),
                    entry.description.to_ascii_lowercase(),
                    entry.tags.join(" ").to_ascii_lowercase()
                );
                terms.iter().all(|t| hay.contains(t))
            })
            .collect();
        Ok(filtered)
    }
}

pub fn is_valid_plugin_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name == name.trim()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn resolve_plugin_arg_path(token: &str, plugin_root: &Path) -> String {
    let trimmed = token.trim();
    if trimmed.is_empty() || trimmed.starts_with('$') {
        return token.to_string();
    }
    if trimmed.starts_with('-') {
        if let Some((flag, val)) = trimmed.split_once('=') {
            let resolved_val = resolve_confined_relative_file(val, plugin_root);
            if resolved_val != val {
                return format!("{flag}={resolved_val}");
            }
        }
        return token.to_string();
    }
    let resolved = resolve_confined_relative_file(trimmed, plugin_root);
    if resolved != trimmed {
        resolved
    } else {
        token.to_string()
    }
}

fn resolve_confined_relative_file(val: &str, plugin_root: &Path) -> String {
    if val.is_empty()
        || val.starts_with('$')
        || Path::new(val).is_absolute()
        || !(val.starts_with("./") || val.contains('/') || val.contains('\\'))
    {
        return val.to_string();
    }
    if let Ok(canon) = plugin_root.join(val).canonical() {
        if canon.starts_with(plugin_root) && canon.is_file() {
            return canon.display().to_string();
        }
    }
    val.to_string()
}

fn namespace_identifier(plugin: &str, name: &str) -> String {
    let prefix = format!("{plugin}:");
    if name.starts_with(&prefix) {
        name.to_string()
    } else {
        format!("{prefix}{name}")
    }
}

fn confined_subdir(root: &Path, rel: &str) -> Option<PathBuf> {
    let rel_path = Path::new(rel.trim());
    if rel_path.as_os_str().is_empty() || rel_path.is_absolute() {
        return None;
    }
    for comp in rel_path.components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return None;
        }
    }
    let root_canon = root.canonical().ok()?;
    let candidate = root_canon.join(rel_path);
    if !candidate.is_dir() {
        return None;
    }
    let canon = candidate.canonical().ok()?;
    if canon.starts_with(&root_canon) {
        Some(canon)
    } else {
        None
    }
}

fn parse_semver_triplet(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next().unwrap_or("0").parse().ok()?;
    let patch: u64 = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Returns `true` if `current` satisfies `>= min_required` under semantic versioning.
pub fn version_satisfies_min(current: &str, min_required: &str) -> bool {
    match (
        parse_semver_triplet(current),
        parse_semver_triplet(min_required),
    ) {
        (Some(cur), Some(req)) => cur >= req,
        _ => false,
    }
}

/// Parses `https://github.com/org/repo[@ref][#subdir]` into `(url, ref, subdir)`.
pub fn parse_git_source_spec(raw: &str) -> (String, Option<String>, Option<String>) {
    let (without_sub, subdir) = match raw.split_once('#') {
        Some((l, r)) if !r.trim().is_empty() => (l, Some(r.trim().to_string())),
        Some((l, _)) => (l, None),
        None => (raw, None),
    };
    // Start searching for `@<ref>` strictly after the URL authority (`scheme://host/` or
    // SCP-style `git@host:`) so slash-containing refs like `@feature/my-branch` work while
    // preserving userinfo `@` in `git@github.com:...` and `https://user@host/...`.
    let search_start = if let Some(scheme_pos) = without_sub.find("://") {
        let after_scheme = scheme_pos + 3;
        match without_sub[after_scheme..].find('/') {
            Some(rel_slash) => after_scheme + rel_slash + 1,
            None => without_sub.len(),
        }
    } else if let Some(colon_pos) = without_sub.find(':') {
        colon_pos + 1
    } else {
        0
    };
    let split_at = without_sub[search_start..]
        .find('@')
        .map(|rel| search_start + rel);
    match split_at {
        Some(idx) => {
            let url = without_sub[..idx].to_string();
            let r = without_sub[idx + 1..].trim();
            let git_ref = if r.is_empty() {
                None
            } else {
                Some(r.to_string())
            };
            (url, git_ref, subdir)
        }
        None => (without_sub.to_string(), None, subdir),
    }
}

/// Canonicalizes `path` (or its deepest existing ancestor plus remaining normalized components)
/// so overlap checks work accurately even before `dest_dir` exists on disk.
fn resolve_path_for_overlap(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut existing = abs.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        if let Some(name) = existing.file_name() {
            tail.push(name.to_os_string());
        }
        if !existing.pop() {
            break;
        }
    }
    let mut base = existing.canonical().unwrap_or(existing);
    for seg in tail.into_iter().rev() {
        base.push(seg);
    }
    base
}

fn expand_command_placeholders(template: &str, args: &str) -> String {
    let positional: Vec<&str> = args.split_whitespace().collect();
    let bytes = template.as_bytes();
    let mut out = String::with_capacity(template.len() + args.len());
    let mut used_placeholder = false;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'$' {
            let rest = &template[i + 1..];
            if rest.starts_with("ARGUMENTS") {
                let after = i + 1 + "ARGUMENTS".len();
                let boundary = after >= bytes.len()
                    || !(bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_');
                if boundary {
                    out.push_str(args);
                    used_placeholder = true;
                    i = after;
                    continue;
                }
            }
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 {
                if let Ok(n) = template[i + 1..j].parse::<usize>() {
                    if n >= 1 && n <= positional.len() {
                        out.push_str(positional[n - 1]);
                        used_placeholder = true;
                        i = j;
                        continue;
                    }
                }
            }
        }
        let ch = template[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    if !used_placeholder && !args.trim().is_empty() {
        out.push_str("\n\nUser request: ");
        out.push_str(args.trim());
    }
    out
}

fn copy_dir_safely(root_canon: &Path, src: &Path, dst: &Path) -> Result<()> {
    let root_c = root_canon
        .canonical()
        .unwrap_or_else(|_| root_canon.to_path_buf());
    let mut visited_dirs = HashSet::new();
    if let Ok(src_c) = src.canonical() {
        visited_dirs.insert(src_c);
    }
    copy_dir_safely_inner(&root_c, src, dst, &mut visited_dirs)
}

fn copy_dir_safely_inner(
    root_c: &Path,
    src: &Path,
    dst: &Path,
    visited_dirs: &mut HashSet<PathBuf>,
) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            // Skip broken symlinks, symlinks pointing outside the plugin root, and all directory
            // symlinks (prevents ancestor loops like `loop -> .` and exponential tree duplication).
            let Ok(target_canon) = path.canonical() else {
                continue;
            };
            if !target_canon.starts_with(root_c) || target_canon.is_dir() {
                continue;
            }
            let dst_path = dst.join(&name);
            if target_canon.is_file() {
                std::fs::copy(&target_canon, &dst_path)?;
            }
            continue;
        }
        let dst_path = dst.join(&name);
        if meta.is_dir() {
            if let Ok(dir_c) = path.canonical() {
                if !dir_c.starts_with(root_c) || !visited_dirs.insert(dir_c) {
                    continue;
                }
            }
            copy_dir_safely_inner(root_c, &path, &dst_path, visited_dirs)?;
        } else if meta.is_file() {
            std::fs::copy(&path, &dst_path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_fips_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn parses_git_source_ref_and_subdir() {
        let (u, r, s) =
            parse_git_source_spec("https://github.com/org/kestrel-plugins.git@v1.2.0#plugins/sec");
        assert_eq!(u, "https://github.com/org/kestrel-plugins.git");
        assert_eq!(r.as_deref(), Some("v1.2.0"));
        assert_eq!(s.as_deref(), Some("plugins/sec"));

        let (u2, r2, s2) = parse_git_source_spec("git@github.com:org/repo.git#sub");
        assert_eq!(u2, "git@github.com:org/repo.git");
        assert_eq!(r2, None);
        assert_eq!(s2.as_deref(), Some("sub"));

        let (u3, r3, s3) =
            parse_git_source_spec("https://github.com/org/repo.git@feature/my-branch#plugins/a");
        assert_eq!(u3, "https://github.com/org/repo.git");
        assert_eq!(r3.as_deref(), Some("feature/my-branch"));
        assert_eq!(s3.as_deref(), Some("plugins/a"));

        let (u4, r4, s4) = parse_git_source_spec("git@github.com:org/repo.git@release/2026/q4");
        assert_eq!(u4, "git@github.com:org/repo.git");
        assert_eq!(r4.as_deref(), Some("release/2026/q4"));
        assert_eq!(s4, None);

        let (u5, r5, _) = parse_git_source_spec("https://user@github.com/org/repo.git");
        assert_eq!(u5, "https://user@github.com/org/repo.git");
        assert_eq!(r5, None);

        assert!(version_satisfies_min("0.7.0", "0.6.0"));
        assert!(version_satisfies_min("0.7.0", "v0.7.0"));
        assert!(!version_satisfies_min("0.7.0", "0.8.0"));
        assert!(!version_satisfies_min("0.7.0", "1.0.0"));
    }
}
