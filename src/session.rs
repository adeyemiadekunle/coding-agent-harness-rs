use crate::llm::types::{ContentPart, Message, Role, TokenUsage};
use crate::policy::PermissionMode;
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PlanStep {
    pub title: String,
    pub status: String,
}

/// A saved session, as shown in a list.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SessionInfo {
    pub id: String,
    pub title: String,
    pub model: String,
    pub turns: usize,
    pub modified: SystemTime,
}

impl std::fmt::Display for SessionInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The files may have come with the project.
        let clean = crate::policy::visible;
        write!(
            f,
            "{:<13} {}  ({}, {})",
            age(self.modified),
            clean(&self.title),
            clean(&self.model),
            clean(&self.id)
        )
    }
}

/// How long ago something was, in one unit.
fn age(time: SystemTime) -> String {
    let minutes = time.elapsed().unwrap_or_default().as_secs() / 60;
    let (count, unit) = match minutes {
        0 => return "just now".into(),
        1..60 => (minutes, "minute"),
        60..1440 => (minutes / 60, "hour"),
        _ => (minutes / 1440, "day"),
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural} ago")
}

/// The numbered list of sessions that `--resume` and `/sessions` show.
pub fn session_list(workspace_root: &Path) -> Result<Option<String>> {
    let sessions = Session::overview(workspace_root)?;
    let lines = sessions.iter().take(20).enumerate();
    let mut lines: Vec<_> = lines
        .map(|(i, session)| format!("{:>3}. {session}", i + 1))
        .collect();
    if sessions.len() > lines.len() {
        lines.push(format!("     and {} older", sessions.len() - lines.len()));
    }
    Ok((!lines.is_empty()).then(|| lines.join("\n")))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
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
    /// What the agent may do without asking, as it was when the session was saved last.
    #[serde(default)]
    pub mode: Option<PermissionMode>,
}

fn hash_of(prompt: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    prompt.trim().hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Something in a conversation that a person would remember of it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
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

    /// Mends what would make a provider refuse the whole conversation: calls without a result,
    /// because the program ended while they ran, and images that no provider takes.
    pub(crate) fn repair(&mut self) {
        let mut mended = Vec::with_capacity(self.messages.len());
        let mut messages = std::mem::take(&mut self.messages).into_iter().peekable();
        while let Some(mut message) = messages.next() {
            for part in &mut message.parts {
                if let ContentPart::Image { data_base64, .. } = part {
                    if let Err(why) = crate::images::check(data_base64) {
                        *part = ContentPart::text(format!("[An image was here, but {why}.]"));
                    }
                }
            }
            let mut open: Vec<_> = message.tool_calls().into_iter().cloned().collect();
            mended.push(message);
            while let Some(result) = messages.next_if(|m| !open.is_empty() && m.role == Role::Tool)
            {
                for part in &result.parts {
                    if let ContentPart::ToolResult(result) = part {
                        open.retain(|call| call.id != result.tool_call_id);
                    }
                }
                mended.push(result);
            }
            mended.extend(open.into_iter().map(|call| {
                let note = "[harness: Kestrel was closed before this call was finished. It may \
                            have done all of its work, a part of it, or nothing. Look before you \
                            do it again.]";
                Message::tool_result(call.id, call.name, note, true)
            }));
        }
        self.messages = mended;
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
        let sessions = Self::by_time(workspace_root)?;
        let mut sessions = sessions
            .iter()
            .filter_map(|(_, id)| Self::load(workspace_root, id).ok());
        Ok(sessions.find(|s| s.has_messages() || s.after_clear))
    }

    /// The files of the sessions, the last used first, without reading them.
    fn by_time(workspace_root: &Path) -> Result<Vec<(SystemTime, String)>> {
        let mut found = Vec::new();
        for id in Self::ids(workspace_root)? {
            let time =
                Self::path_of(workspace_root, &id).and_then(|p| Ok(p.metadata()?.modified()?));
            // One that cannot be read now is not worth an error.
            found.extend(time.ok().map(|time| (time, id)));
        }
        found.sort();
        found.reverse();
        Ok(found)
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
            mode: None,
        }
    }

    /// What the user first asked, on one line.
    pub fn title(&self) -> Option<String> {
        self.transcript().into_iter().find_map(|said| match said {
            Said::User(text) => {
                let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                Some(crate::status::fit(&text, 80))
            }
            _ => None,
        })
    }

    /// The sessions of this project in which something was said, the last used first.
    pub fn overview(workspace_root: &Path) -> Result<Vec<SessionInfo>> {
        let mut found = Vec::new();
        for (modified, id) in Self::by_time(workspace_root)? {
            let Ok(session) = Self::load(workspace_root, &id) else {
                continue;
            };
            if let Some(title) = session.title() {
                found.push(SessionInfo {
                    id,
                    title,
                    model: session.model_spec,
                    turns: session.turns_completed,
                    modified,
                });
            }
        }
        Ok(found)
    }

    /// A session by its number in [`Self::overview`], counted from 1, or by its ID.
    pub fn find(workspace_root: &Path, choice: &str) -> Result<Self> {
        let number = choice.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
        let known = match number {
            Some(number) => Self::overview(workspace_root)?.into_iter().nth(number),
            None => None,
        };
        match known {
            Some(info) => Self::load(workspace_root, &info.id),
            None if number.is_some() => anyhow::bail!("there is no session with number {choice}"),
            None => Self::load(workspace_root, choice),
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
        let made = match self.workspace_root.is_dir() {
            // Git ignores this one, so that `git add` does not take in whole conversations.
            true => crate::own_files::dir(&self.workspace_root, "sessions").map(|_| ()),
            false => std::fs::create_dir_all(&dir),
        };
        made.with_context(|| format!("failed creating sessions dir {}", dir.display()))?;
        let path = dir.join(format!("{}.json", self.id));
        let data = serde_json::to_string_pretty(self)?;
        write_atomically(&path, &data)
            .with_context(|| format!("failed saving session {}", path.display()))?;
        Ok(path)
    }

    pub(crate) fn check_id(id: &str) -> Result<()> {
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

    fn ids(workspace_root: &Path) -> Result<std::collections::BTreeSet<String>> {
        let mut ids = std::collections::BTreeSet::new();
        for dir in [".kestrel", ".harness"] {
            let dir = workspace_root.join(dir).join("sessions");
            if !dir.exists() {
                continue;
            }
            for entry in std::fs::read_dir(&dir)? {
                let path = entry?.path();
                if path.extension().is_some_and(|e| e == "json") {
                    let id = path.file_stem().and_then(|id| id.to_str());
                    ids.extend(id.map(str::to_string));
                }
            }
        }
        Ok(ids)
    }

    /// The ID, model and number of turns of each session, the newest first.
    pub fn list(workspace_root: &Path) -> Result<Vec<(String, String, usize)>> {
        let ids = Self::ids(workspace_root)?;
        let sessions = ids
            .iter()
            .rev()
            .filter_map(|id| Self::load(workspace_root, id).ok());
        Ok(sessions
            .map(|s| (s.id, s.model_spec, s.turns_completed))
            .collect())
    }
}

/// Shows other Kestrels that a session is open here, for as long as it lives.
#[derive(Debug)]
pub(crate) struct OpenSession {
    pub id: String,
    lock: Option<(PathBuf, std::fs::File)>,
}

impl OpenSession {
    /// `None` if another program has it open. Two that save the same one would lose the turns of
    /// each other.
    pub fn claim(workspace_root: &Path, id: &str) -> Option<std::sync::Arc<Self>> {
        type Known = BTreeMap<(PathBuf, String), std::sync::Weak<OpenSession>>;
        static OPEN: std::sync::Mutex<Known> = std::sync::Mutex::new(BTreeMap::new());
        let mut open = OPEN.lock().unwrap();
        let key = (workspace_root.to_path_buf(), id.to_string());
        if let Some(known) = open.get(&key).and_then(std::sync::Weak::upgrade) {
            return Some(known);
        }
        let lock = Session::check_id(id)
            .ok()
            .and_then(|()| crate::own_files::dir(workspace_root, "open").ok())
            .and_then(|dir| {
                let path = dir.join(format!("{id}.lock"));
                let mut options = std::fs::OpenOptions::new();
                let file = options.create(true).truncate(false).write(true).open(&path);
                Some((path, file.ok()?))
            });
        if let Some((_, file)) = &lock {
            if let Err(std::fs::TryLockError::WouldBlock) = file.try_lock() {
                return None;
            }
        }
        let id = id.to_string();
        let claim = std::sync::Arc::new(Self { id, lock });
        open.retain(|_, known| known.strong_count() > 0);
        open.insert(key, std::sync::Arc::downgrade(&claim));
        Some(claim)
    }
}

impl Drop for OpenSession {
    fn drop(&mut self) {
        if let Some((path, _)) = &self.lock {
            let _ = std::fs::remove_file(path);
        }
    }
}
