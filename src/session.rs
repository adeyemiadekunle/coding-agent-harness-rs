use crate::llm::types::{ContentPart, Message, Role, TokenUsage};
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
    /// Whether the user started it by clearing the conversation before it.
    #[serde(default)]
    pub after_clear: bool,
    /// The commands the user typed, such as `/review`, by a hash of the prompt each became.
    #[serde(default)]
    pub commands: BTreeMap<String, String>,
}

fn hash_of(prompt: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    prompt.trim().hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Something in a conversation that a person would remember of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Said {
    User(String),
    Assistant(String),
    /// What came before was replaced by a summary for the model.
    Summarized,
}

impl Session {
    /// The conversation as the user saw it: without tool calls, and without what Kestrel adds to
    /// messages for the model.
    pub fn transcript(&self) -> Vec<Said> {
        // A saved session is a file in the project, so it could hold control characters.
        let clean = |text: &str| -> String {
            let keep = |c: &char| !c.is_control() || matches!(c, '\n' | '\t');
            text.chars().filter(keep).collect::<String>().trim().into()
        };
        let user = |text: &str| {
            let command = self.commands.get(&hash_of(text)).map(String::as_str);
            Said::User(clean(command.unwrap_or(text)))
        };
        let mut said = Vec::new();
        for message in &self.messages {
            let mut texts = message.parts.iter().filter_map(|part| match part {
                ContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            });
            match message.role {
                Role::User => {
                    let first = texts.next().unwrap_or_default();
                    if first.starts_with(crate::context::SUMMARY_TAG) {
                        said.push(Said::Summarized);
                        // The user's words are wrapped there. The rest is not from the user.
                        let own =
                            texts.filter_map(|text| text.strip_prefix(crate::context::USER_TAG));
                        said.extend(own.map(|text| {
                            let text = text.trim_end();
                            user(text.strip_suffix("</user_message>").unwrap_or(text))
                        }));
                    } else if !first.starts_with("[harness")
                        && !first.starts_with(crate::context::TOOL_IMAGES)
                    {
                        let own = first.split("\n\n<hook_context>").next();
                        said.push(user(own.unwrap_or(first)));
                    }
                }
                Role::Assistant => said.push(Said::Assistant(clean(&message.text_content()))),
                Role::System | Role::Tool => {}
            }
        }
        said.retain(|s| !matches!(s, Said::User(text) | Said::Assistant(text) if text.is_empty()));
        said
    }

    /// Whether the user has said anything yet.
    pub fn has_messages(&self) -> bool {
        self.messages.iter().any(|m| m.role == Role::User)
    }

    /// Notes that `prompt` is what a command typed by the user became.
    pub fn remember_command(&mut self, typed: &str, prompt: &str) {
        self.commands.insert(hash_of(prompt), typed.into());
    }

    /// The session of this project that was used last. It is empty if the user cleared the
    /// conversation and left.
    pub fn latest(workspace_root: &Path) -> Result<Option<Self>> {
        let mut files = Vec::new();
        for (id, _, _) in Self::list(workspace_root)? {
            let time =
                Self::path_of(workspace_root, &id).and_then(|p| Ok(p.metadata()?.modified()?));
            // One that cannot be read now is not worth an error.
            files.extend(time.ok().map(|time| (time, id)));
        }
        files.sort();
        let sessions = files
            .iter()
            .rev()
            .map(|(_, id)| Self::load(workspace_root, id));
        Ok(sessions
            .flatten()
            .find(|s| s.has_messages() || s.after_clear))
    }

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
            after_clear: false,
            commands: BTreeMap::new(),
        }
    }

    pub fn sessions_dir(workspace_root: &Path) -> PathBuf {
        crate::config::workspace_data_dir(workspace_root).join("sessions")
    }

    pub fn save(&self) -> Result<PathBuf> {
        Self::check_id(&self.id)?;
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

    fn check_id(id: &str) -> Result<()> {
        if id.is_empty() || id.contains(['/', '\\']) || id.contains("..") {
            anyhow::bail!("invalid session id '{id}'");
        }
        Ok(())
    }

    pub(crate) fn path_of(workspace_root: &Path, id: &str) -> Result<PathBuf> {
        Self::check_id(id)?;
        let primary = workspace_root
            .join(".kestrel")
            .join("sessions")
            .join(format!("{id}.json"));
        let legacy = workspace_root
            .join(".harness")
            .join("sessions")
            .join(format!("{id}.json"));
        Ok(if primary.is_file() {
            primary
        } else if legacy.is_file() {
            legacy
        } else {
            Self::sessions_dir(workspace_root).join(format!("{id}.json"))
        })
    }

    pub fn load(workspace_root: &Path, id: &str) -> Result<Self> {
        let path = Self::path_of(workspace_root, id)?;
        let data = std::fs::read_to_string(&path)
            .with_context(|| format!("failed reading session {}", path.display()))?;
        let mut session: Self = serde_json::from_str(&data)
            .with_context(|| format!("invalid session JSON in {}", path.display()))?;
        // These decide where it is saved, and the file may have come with the project.
        session.id = id.into();
        session.workspace_root = workspace_root.into();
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
                    let Some(id) = path.file_stem().and_then(|id| id.to_str()) else {
                        continue;
                    };
                    if let Ok(raw) = std::fs::read_to_string(&path) {
                        if let Ok(sess) = serde_json::from_str::<Session>(&raw) {
                            if seen.insert(id.to_string()) {
                                out.push((id.to_string(), sess.model_spec, sess.turns_completed));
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
