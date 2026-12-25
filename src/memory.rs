use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

static MEM_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum MemoryScope {
    #[default]
    Workspace,
    Global,
}

impl MemoryScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Global => "global",
        }
    }

    /// Parses a scope string (`workspace`/`project`/`local` or `global`/`user`).
    ///
    /// ```rust
    /// use kestrel::memory::MemoryScope;
    ///
    /// assert_eq!(MemoryScope::parse("workspace"), Some(MemoryScope::Workspace));
    /// assert_eq!(MemoryScope::parse("global"), Some(MemoryScope::Global));
    /// assert_eq!(MemoryScope::parse("invalid"), None);
    /// ```
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "workspace" | "project" | "local" => Some(Self::Workspace),
            "global" | "user" => Some(Self::Global),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct MemoryEntry {
    pub id: String,
    #[serde(default)]
    pub key: Option<String>,
    pub content: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub scope: MemoryScope,
    #[serde(default = "default_importance")]
    pub importance: u8,
    pub created_at: u64,
    pub updated_at: u64,
}

fn default_importance() -> u8 {
    3
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct MemoryFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    entries: Vec<MemoryEntry>,
}

/// Durable cross-session memory store backed by atomic JSON files in
/// `<workspace>/.kestrel/memory.json` and `~/.config/kestrel/memory.json`
/// (with automatic read/write fallback to legacy `.harness` / `coding-agent-harness` stores).
pub struct MemoryStore {
    workspace_path: PathBuf,
    global_path: Option<PathBuf>,
    /// The project that its memories must stay inside of.
    workspace: Option<PathBuf>,
    io_lock: Mutex<()>,
    /// What the model saved or deleted, for the user, who has not been told yet.
    news: Mutex<Vec<String>>,
}

impl MemoryStore {
    pub fn new(workspace_root: &Path) -> Self {
        let primary_ws = workspace_root.join(".kestrel").join("memory.json");
        let legacy_ws = workspace_root.join(".harness").join("memory.json");
        let workspace_path = if primary_ws.is_file() {
            primary_ws
        } else if legacy_ws.is_file() {
            legacy_ws
        } else {
            primary_ws
        };
        let global_path = dirs::config_dir().map(|d| {
            let primary = d.join("kestrel").join("memory.json");
            if primary.is_file() {
                return primary;
            }
            let legacy = d.join("coding-agent-harness").join("memory.json");
            if legacy.is_file() {
                return legacy;
            }
            primary
        });
        Self {
            workspace_path,
            global_path,
            workspace: Some(workspace_root.to_path_buf()),
            io_lock: Mutex::new(()),
            news: Mutex::default(),
        }
    }

    /// Creates a store with explicit file paths (useful for isolated tests or custom storage roots).
    pub fn with_paths(workspace_path: PathBuf, global_path: Option<PathBuf>) -> Self {
        Self {
            workspace_path,
            global_path,
            workspace: None,
            io_lock: Mutex::new(()),
            news: Mutex::default(),
        }
    }

    pub fn workspace_path(&self) -> &Path {
        &self.workspace_path
    }

    pub fn global_path(&self) -> Option<&Path> {
        self.global_path.as_deref()
    }

    fn path_for_scope(&self, scope: MemoryScope) -> Result<&Path> {
        match scope {
            MemoryScope::Workspace => {
                let path = &self.workspace_path;
                if let Some(root) = &self.workspace {
                    for file in [path.clone(), Self::lock_path(path)] {
                        crate::policy::inside(root, &file).with_context(|| {
                            format!("{} is a link out of the project", file.display())
                        })?;
                    }
                }
                Ok(path)
            }
            MemoryScope::Global => self
                .global_path
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("global memory directory unavailable")),
        }
    }

    fn lock_path(path: &Path) -> PathBuf {
        path.with_extension("json.lock")
    }

    /// Keeps other Kestrel processes from changing the store between our read and our write.
    /// Held until the returned file is dropped.
    fn lock_store(path: &Path) -> Result<std::fs::File> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed creating memory dir {}", parent.display()))?;
        }
        let lock_path = Self::lock_path(path);
        let file = std::fs::File::create(&lock_path)
            .with_context(|| format!("failed opening {}", lock_path.display()))?;
        file.lock()
            .with_context(|| format!("failed locking {}", lock_path.display()))?;
        Ok(file)
    }

    fn read_file(path: &Path) -> Result<MemoryFile> {
        if !path.is_file() {
            return Ok(MemoryFile {
                version: 1,
                entries: Vec::new(),
            });
        }
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed reading memory store {}", path.display()))?;
        if raw.trim().is_empty() {
            return Ok(MemoryFile {
                version: 1,
                entries: Vec::new(),
            });
        }
        let parsed: MemoryFile = serde_json::from_str(&raw)
            .with_context(|| format!("invalid memory store JSON in {}", path.display()))?;
        Ok(parsed)
    }

    fn write_file_atomic(path: &Path, file: &MemoryFile) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed creating memory dir {}", parent.display()))?;
        }
        let seq = MEM_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = path.with_extension(format!("json.tmp.{}.{seq}", std::process::id()));
        let data = serde_json::to_string_pretty(file)?;
        std::fs::write(&tmp_path, data)
            .with_context(|| format!("failed writing temp memory file {}", tmp_path.display()))?;
        std::fs::rename(&tmp_path, path)
            .with_context(|| format!("failed renaming memory file to {}", path.display()))?;
        Ok(())
    }

    /// Saves or upserts (when `key` matches an existing entry in the same scope) a durable memory entry.
    pub fn save(
        &self,
        content: impl Into<String>,
        key: Option<String>,
        tags: Vec<String>,
        scope: MemoryScope,
        importance: u8,
    ) -> Result<MemoryEntry> {
        let _guard = self.io_lock.lock().unwrap();
        let path = self.path_for_scope(scope)?;
        let _store_lock = Self::lock_store(path)?;
        let mut mf = Self::read_file(path)?;
        mf.version = 1;

        let now = epoch_secs();
        let clean_content = content.into().trim().to_string();
        if clean_content.is_empty() {
            anyhow::bail!("memory content cannot be empty");
        }
        let clean_key = key.map(|k| k.trim().to_string()).filter(|k| !k.is_empty());
        let clean_tags: Vec<String> = tags
            .into_iter()
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        let importance = importance.clamp(1, 5);

        if let Some(ref k) = clean_key {
            if let Some(existing) = mf.entries.iter_mut().find(|e| {
                e.key
                    .as_deref()
                    .is_some_and(|ek| ek.eq_ignore_ascii_case(k))
            }) {
                existing.content = clean_content;
                if !clean_tags.is_empty() {
                    existing.tags = clean_tags;
                }
                existing.importance = importance;
                existing.updated_at = now;
                let cloned = existing.clone();
                Self::write_file_atomic(path, &mf)?;
                return Ok(cloned);
            }
        }

        let seq = MEM_SEQ.fetch_add(1, Ordering::Relaxed);
        let entry = MemoryEntry {
            id: format!("mem-{now}-{}-{seq}", std::process::id()),
            key: clean_key,
            content: clean_content,
            tags: clean_tags,
            scope,
            importance,
            created_at: now,
            updated_at: now,
        };
        mf.entries.push(entry.clone());
        Self::write_file_atomic(path, &mf)?;
        Ok(entry)
    }

    /// Lists all durable memory entries for the given scope filter (`None` = both workspace & global).
    pub fn list(&self, scope: Option<MemoryScope>) -> Vec<MemoryEntry> {
        let _guard = self.io_lock.lock().unwrap();
        let mut out = Vec::new();
        if scope.is_none() || scope == Some(MemoryScope::Workspace) {
            let own = self.path_for_scope(MemoryScope::Workspace);
            if let Ok(mf) = own.and_then(Self::read_file) {
                for mut e in mf.entries {
                    e.scope = MemoryScope::Workspace;
                    out.push(e);
                }
            }
        }
        if scope.is_none() || scope == Some(MemoryScope::Global) {
            if let Some(ref gp) = self.global_path {
                if let Ok(mf) = Self::read_file(gp) {
                    for mut e in mf.entries {
                        e.scope = MemoryScope::Global;
                        out.push(e);
                    }
                }
            }
        }
        out.sort_by(|a, b| {
            b.importance
                .cmp(&a.importance)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
        });
        out
    }

    /// Deletes a memory entry by `id` or `key`. Returns `true` if any entry was removed.
    pub fn delete(&self, id_or_key: &str, scope: Option<MemoryScope>) -> Result<bool> {
        let _guard = self.io_lock.lock().unwrap();
        let needle = id_or_key.trim();
        let mut removed_any = false;

        let scopes: Vec<MemoryScope> = match scope {
            Some(s) => vec![s],
            None => vec![MemoryScope::Workspace, MemoryScope::Global],
        };
        for sc in scopes {
            let Ok(path) = self.path_for_scope(sc) else {
                continue;
            };
            if !path.is_file() {
                continue;
            }
            let _store_lock = Self::lock_store(path)?;
            let mut mf = Self::read_file(path)?;
            let before = mf.entries.len();
            mf.entries.retain(|e| {
                e.id != needle
                    && !e
                        .key
                        .as_deref()
                        .is_some_and(|k| k.eq_ignore_ascii_case(needle))
            });
            if mf.entries.len() != before {
                Self::write_file_atomic(path, &mf)?;
                removed_any = true;
            }
        }
        Ok(removed_any)
    }

    /// Searches durable memory entries using Okapi BM25 boosted by importance and tag matches.
    pub fn search(
        &self,
        query: &str,
        scope: Option<MemoryScope>,
        required_tags: &[String],
        limit: usize,
    ) -> Vec<(MemoryEntry, f64)> {
        let entries = self.list(scope);
        let limit = limit.clamp(1, 50);
        let filtered: Vec<MemoryEntry> = if required_tags.is_empty() {
            entries
        } else {
            let req: Vec<String> = required_tags
                .iter()
                .map(|t| t.trim().to_ascii_lowercase())
                .filter(|t| !t.is_empty())
                .collect();
            entries
                .into_iter()
                .filter(|e| req.iter().all(|rt| e.tags.iter().any(|t| t == rt)))
                .collect()
        };

        if filtered.is_empty() {
            return Vec::new();
        }

        let query_terms = tokenize(query);
        if query_terms.is_empty() {
            return filtered
                .into_iter()
                .take(limit)
                .map(|e| {
                    let score = e.importance as f64;
                    (e, score)
                })
                .collect();
        }

        let mut docs_tf: Vec<(HashMap<String, f64>, f64)> = Vec::with_capacity(filtered.len());
        let mut df: HashMap<String, usize> = HashMap::new();
        let mut total_len = 0.0f64;

        for e in &filtered {
            let mut tf: HashMap<String, f64> = HashMap::new();
            if let Some(ref k) = e.key {
                for tok in tokenize(k) {
                    *tf.entry(tok).or_insert(0.0) += 3.0;
                }
            }
            for tag in &e.tags {
                for tok in tokenize(tag) {
                    *tf.entry(tok).or_insert(0.0) += 2.5;
                }
            }
            for tok in tokenize(&e.content) {
                *tf.entry(tok).or_insert(0.0) += 1.0;
            }
            let len: f64 = tf.values().sum();
            total_len += len;
            for term in tf.keys() {
                *df.entry(term.clone()).or_insert(0) += 1;
            }
            docs_tf.push((tf, len));
        }

        let n = filtered.len() as f64;
        let avg_len = (total_len / n).max(1.0);
        let k1 = 1.5;
        let b = 0.75;

        let mut scored: Vec<(MemoryEntry, f64)> = Vec::new();
        for (entry, (tf, doc_len)) in filtered.into_iter().zip(docs_tf) {
            let mut bm25 = 0.0f64;
            for term in &query_terms {
                if let Some(&f) = tf.get(term) {
                    let df_f = *df.get(term).unwrap_or(&0) as f64;
                    let idf = ((n - df_f + 0.5) / (df_f + 0.5) + 1.0).ln();
                    let denom = f + k1 * (1.0 - b + b * (doc_len / avg_len));
                    bm25 += idf * ((f * (k1 + 1.0)) / denom);
                }
            }
            if bm25 > 0.0 {
                let importance_boost = 1.0 + (entry.importance.saturating_sub(1) as f64) * 0.15;
                scored.push((entry, bm25 * importance_boost));
            }
        }

        scored.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then_with(|| b.0.updated_at.cmp(&a.0.updated_at))
        });
        scored.truncate(limit);
        scored
    }

    /// Notes something for the user to be told.
    pub(crate) fn tell(&self, text: String) {
        self.news.lock().unwrap().push(text);
    }

    pub(crate) fn take_news(&self) -> Vec<String> {
        std::mem::take(&mut *self.news.lock().unwrap())
    }

    /// What was saved for all projects, whatever the user asks now, with the ids of these entries.
    /// Those that take too much room are left out, and are found like the others.
    pub(crate) fn preferences(&self) -> (Option<String>, Vec<String>) {
        const MOST_BYTES: usize = 4000;
        let mut text = String::new();
        let mut ids = Vec::new();
        for entry in self.list(Some(MemoryScope::Global)) {
            let words: Vec<&str> = entry.content.split_whitespace().collect();
            let name = entry.key.as_ref().unwrap_or(&entry.id);
            let line = format!("- [{name}] {}\n", words.join(" "));
            if text.len() + line.len() <= MOST_BYTES {
                text.push_str(&line);
                ids.push(entry.id);
            }
        }
        ((!text.is_empty()).then_some(text), ids)
    }

    /// Formats the most relevant durable memories for automatic system prompt injection.
    pub fn render_recall_prompt(&self, query_hint: &str, max_entries: usize) -> Option<String> {
        self.recall(query_hint, max_entries, &[])
    }

    /// The same, without the entries that the model has already.
    pub(crate) fn recall(
        &self,
        query_hint: &str,
        max_entries: usize,
        known: &[String],
    ) -> Option<String> {
        let mut chosen = self.search(query_hint, None, &[], max_entries + known.len());
        chosen.retain(|(entry, _)| !known.contains(&entry.id));
        chosen.truncate(max_entries);
        if chosen.len() < max_entries {
            for e in self.list(None) {
                let is_there = known.contains(&e.id) || chosen.iter().any(|(c, _)| c.id == e.id);
                // A rule of the project counts for requests that share no word with it, too.
                let is_wanted = e.importance >= 4 || e.scope == MemoryScope::Workspace;
                if is_wanted && !is_there {
                    chosen.push((e, 0.5));
                    if chosen.len() >= max_entries {
                        break;
                    }
                }
            }
        }
        if chosen.is_empty() {
            return None;
        }
        let mut out = String::from(
            "\n\n=== Durable Cross-Session Memory (use memory_save/memory_search/memory_delete to manage) ===\n",
        );
        for (e, _) in chosen {
            let key_part = e
                .key
                .as_deref()
                .map(|k| format!("[{k}] "))
                .unwrap_or_default();
            let tags_part = if e.tags.is_empty() {
                String::new()
            } else {
                format!(" (tags: {})", e.tags.join(", "))
            };
            out.push_str(&format!(
                "- [{}|imp={}]{} {}{}\n",
                e.scope.as_str(),
                e.importance,
                key_part,
                e.content,
                tags_part
            ));
        }
        Some(out)
    }
}

fn epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn tokenize(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|s| s.len() >= 2)
        .map(|s| s.to_lowercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn a_rule_of_the_project_is_there_whatever_the_user_asks() {
        let dir = tempfile::tempdir().unwrap();
        let global = Some(dir.path().join("global.json"));
        let store = MemoryStore::with_paths(dir.path().join("memory.json"), global);
        let save = |text: &str, key: &str, scope| {
            let saved = store.save(text, Some(key.into()), vec![], scope, 3);
            saved.unwrap();
        };
        save(
            "Add numbers up with math.fsum",
            "adding",
            MemoryScope::Workspace,
        );
        save("Prefers short replies", "replies", MemoryScope::Global);
        let shown = store.recall("write the mean of a list", 6, &[]).unwrap();
        assert!(
            shown.contains("math.fsum") && !shown.contains("short replies"),
            "{shown}"
        );
        // What fits the request comes first, and there is a limit.
        for n in 0..8 {
            save(
                &format!("Fact {n}"),
                &format!("fact{n}"),
                MemoryScope::Workspace,
            );
        }
        let shown = store.recall("adding numbers", 6, &[]).unwrap();
        assert_eq!(shown.matches("\n- [").count(), 6);
        assert!(shown.find("math.fsum") < shown.find("Fact"), "{shown}");
    }

    #[test]
    fn durable_memory_persists_upserts_searches_and_deletes_across_instances() {
        let tmp = TempDir::new().unwrap();
        let ws_mem = tmp.path().join("ws_memory.json");
        let gl_mem = tmp.path().join("global_memory.json");

        {
            let store = MemoryStore::with_paths(ws_mem.clone(), Some(gl_mem.clone()));
            let e1 = store
                .save(
                    "Always run cargo test --offline in sandboxed environments",
                    Some("test_cmd".into()),
                    vec!["rust".into(), "ci".into()],
                    MemoryScope::Workspace,
                    5,
                )
                .unwrap();
            assert_eq!(e1.importance, 5);

            // Upsert same key updates content in place
            let e1_upd = store
                .save(
                    "Run cargo test --offline --workspace for full verification",
                    Some("test_cmd".into()),
                    vec!["rust".into(), "ci".into()],
                    MemoryScope::Workspace,
                    5,
                )
                .unwrap();
            assert_eq!(e1_upd.id, e1.id);

            store
                .save(
                    "User prefers stacked PRs targeting main instead of direct pushes",
                    Some("git_workflow".into()),
                    vec!["git".into(), "pr".into()],
                    MemoryScope::Global,
                    4,
                )
                .unwrap();
        }

        // Reload in a brand-new MemoryStore instance (cross-session durability!)
        let reloaded = MemoryStore::with_paths(ws_mem, Some(gl_mem));
        assert_eq!(reloaded.list(None).len(), 2);

        let hits = reloaded.search("cargo test workspace", None, &[], 5);
        assert_eq!(hits[0].0.key.as_deref(), Some("test_cmd"));

        let prompt = reloaded
            .render_recall_prompt("git pull request", 4)
            .unwrap();
        assert!(prompt.contains("stacked PRs"));
        assert!(prompt.contains("cargo test --offline --workspace"));

        assert!(reloaded
            .delete("test_cmd", Some(MemoryScope::Workspace))
            .unwrap());
        assert_eq!(reloaded.list(Some(MemoryScope::Workspace)).len(), 0);
        assert_eq!(reloaded.list(Some(MemoryScope::Global)).len(), 1);
    }
}
