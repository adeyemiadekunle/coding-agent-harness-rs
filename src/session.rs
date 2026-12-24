use crate::llm::types::{Message, TokenUsage};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Replaces `path` in one step, so an interrupted write never leaves half a file behind.
pub(crate) fn write_atomically(path: &Path, data: &str) -> std::io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let tmp = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let write = || {
        use std::io::Write;
        let mut file = std::fs::File::create_new(&tmp)?;
        // Before anything is in it, as the file may be private.
        if let Ok(old) = std::fs::metadata(path) {
            file.set_permissions(old.permissions())?;
        }
        file.write_all(data.as_bytes())
    };
    write()
        .and_then(|()| std::fs::rename(&tmp, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub title: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub created_at_epoch_secs: u64,
    pub model_spec: String,
    pub workspace_root: PathBuf,
    pub messages: Vec<Message>,
    pub plan: Vec<PlanStep>,
    pub total_usage: TokenUsage,
    #[serde(default)]
    pub total_cost_usd: f64,
    pub turns_completed: usize,
    #[serde(default)]
    pub vm_state: BTreeMap<String, serde_json::Value>,
}

impl Session {
    pub fn new(model_spec: impl Into<String>, workspace_root: PathBuf) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        // One process can create several sessions within a second.
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = match COUNTER.fetch_add(1, Ordering::Relaxed) {
            0 => format!("sess-{now}-{}", std::process::id()),
            n => format!("sess-{now}-{}-{n}", std::process::id()),
        };
        Self {
            id,
            created_at_epoch_secs: now,
            model_spec: model_spec.into(),
            workspace_root,
            messages: Vec::new(),
            plan: Vec::new(),
            total_usage: TokenUsage::default(),
            total_cost_usd: 0.0,
            turns_completed: 0,
            vm_state: BTreeMap::new(),
        }
    }

    pub fn sessions_dir(workspace_root: &Path) -> PathBuf {
        crate::config::workspace_data_dir(workspace_root).join("sessions")
    }

    pub fn save(&self) -> Result<PathBuf> {
        let dir = Self::sessions_dir(&self.workspace_root);
        if self.workspace_root.is_dir() {
            crate::policy::inside(&self.workspace_root, &dir)
                .with_context(|| format!("{} is a link out of the project", dir.display()))?;
        }
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("failed creating sessions dir {}", dir.display()))?;
        let path = dir.join(format!("{}.json", self.id));
        let data = serde_json::to_string_pretty(self)?;
        write_atomically(&path, &data)
            .with_context(|| format!("failed saving session {}", path.display()))?;
        Ok(path)
    }

    pub fn load(workspace_root: &Path, id: &str) -> Result<Self> {
        if id.is_empty() || id.contains(['/', '\\']) || id.contains("..") {
            anyhow::bail!("invalid session id '{id}'");
        }
        let primary = workspace_root
            .join(".kestrel")
            .join("sessions")
            .join(format!("{id}.json"));
        let legacy = workspace_root
            .join(".harness")
            .join("sessions")
            .join(format!("{id}.json"));
        let path = if primary.is_file() {
            primary
        } else if legacy.is_file() {
            legacy
        } else {
            Self::sessions_dir(workspace_root).join(format!("{id}.json"))
        };
        let data = std::fs::read_to_string(&path)
            .with_context(|| format!("failed reading session {}", path.display()))?;
        let session: Self = serde_json::from_str(&data)
            .with_context(|| format!("invalid session JSON in {}", path.display()))?;
        Ok(session)
    }

    pub fn list(workspace_root: &Path) -> Result<Vec<(String, String, usize)>> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for dir in [
            workspace_root.join(".kestrel").join("sessions"),
            workspace_root.join(".harness").join("sessions"),
        ] {
            if !dir.exists() {
                continue;
            }
            for entry in std::fs::read_dir(&dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("json") {
                    if let Ok(raw) = std::fs::read_to_string(&path) {
                        if let Ok(sess) = serde_json::from_str::<Session>(&raw) {
                            if seen.insert(sess.id.clone()) {
                                out.push((sess.id, sess.model_spec, sess.turns_completed));
                            }
                        }
                    }
                }
            }
        }
        out.sort_by(|a, b| b.0.cmp(&a.0));
        Ok(out)
    }
}
