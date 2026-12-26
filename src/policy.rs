use crate::paths::PathExt;
use crate::rules::{CommandRule, RuleAction};
use crate::sandbox::{SandboxExtra, SandboxMode};
use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::{self, BufRead, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, RwLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum, Default)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum PermissionMode {
    /// Reads files, and changes and runs nothing.
    ReadOnly,
    /// Changes files in the workspace and runs commands, without asking.
    #[default]
    #[serde(alias = "yolo")] // An old name for the same behavior, still found in config files.
    WorkspaceWrite,
    /// Asks before each change and command.
    Interactive,
}

impl PermissionMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::Interactive => "interactive",
        }
    }

    /// Whether this one lets the agent do less without asking.
    pub fn is_stricter_than(&self, other: Self) -> bool {
        let freedom = |mode| match mode {
            Self::ReadOnly => 0,
            Self::Interactive => 1,
            Self::WorkspaceWrite => 2,
        };
        freedom(*self) < freedom(other)
    }
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ActionKind {
    ReadFile(PathBuf),
    WriteFile(PathBuf),
    ShellCommand(String),
    /// A side-effecting tool implemented outside the harness (MCP server, webhook, SDK host).
    ExternalTool(String),
}

pub trait ApprovalHandler: Send + Sync {
    fn confirm(&self, action_summary: &str) -> bool;

    /// The same, for those who can also answer that a command is always allowed.
    fn decide(&self, action_summary: &str) -> ApprovalDecision {
        if self.confirm(action_summary) {
            ApprovalDecision::AllowOnce
        } else {
            ApprovalDecision::Deny
        }
    }

    /// The same, where the administrator wants the user to decide, and not a hook of theirs.
    fn decide_in_person(&self, action_summary: &str) -> ApprovalDecision {
        self.decide(action_summary)
    }

    /// Whether there is somebody to ask.
    fn can_ask(&self) -> bool {
        true
    }

    /// Whether [`Self::ask`] reaches somebody. Only then does the model get a tool for questions.
    fn can_answer(&self) -> bool {
        false
    }

    /// Asks the user to decide something for the model. Returns one of the options, or what the
    /// user wrote instead. `None` if they gave no answer.
    fn ask(&self, _question: &Question) -> Option<String> {
        None
    }

    /// Whether the user can answer in their own words, and not only choose an option.
    fn takes_own_words(&self) -> bool {
        true
    }

    /// Whether Kestrel opens the page of a question, on the computer where it runs. A program that
    /// shows questions itself opens [`Question::url`] for its user.
    fn opens_pages(&self) -> bool {
        true
    }
}

/// Something that the model, or an MCP server, wants to know from the user.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Question {
    pub text: String,
    /// Answers to choose from.
    pub options: Vec<String>,
    /// The MCP server that asks. Without one, it is the model.
    pub server: Option<String>,
    /// A page that the user is asked to open. Only open it if they choose to.
    pub url: Option<String>,
    /// Whether the user is meant to type the answer. What they type then never stands for an option.
    pub(crate) is_typed: bool,
}

impl Question {
    pub fn new(text: impl Into<String>, options: Vec<String>) -> Self {
        Self {
            text: text.into(),
            options,
            server: None,
            url: None,
            is_typed: false,
        }
    }

    /// What to type for an option, counted from 0.
    pub(crate) fn key(&self, option: usize) -> String {
        match self.is_typed {
            true => format!("/{}", option + 1),
            false => (option + 1).to_string(),
        }
    }

    /// The answer that this input stands for: the key of an option, or the user's own words.
    pub(crate) fn answer(&self, input: &str) -> Option<String> {
        let input = input.trim();
        let number = (0..self.options.len()).find(|n| self.key(*n) == input);
        let option = number.and_then(|n| self.options.get(n)).cloned();
        option.or_else(|| (!input.is_empty()).then(|| input.to_string()))
    }
}

/// Answers questions of the model with a function. Everything else is up to another handler.
pub struct AnswerHandler {
    approval: Arc<dyn ApprovalHandler>,
    answer: Box<AnswerFn>,
}

type AnswerFn = dyn Fn(&Question) -> Option<String> + Send + Sync;

impl AnswerHandler {
    /// `answer` returns one of the options, other words, or `None` for no answer.
    pub fn new(
        approval: Arc<dyn ApprovalHandler>,
        answer: impl Fn(&Question) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            approval,
            answer: Box::new(answer),
        }
    }
}

impl ApprovalHandler for AnswerHandler {
    fn confirm(&self, action_summary: &str) -> bool {
        self.approval.confirm(action_summary)
    }

    fn decide(&self, action_summary: &str) -> ApprovalDecision {
        self.approval.decide(action_summary)
    }

    fn can_ask(&self) -> bool {
        self.approval.can_ask()
    }

    fn can_answer(&self) -> bool {
        true
    }

    fn ask(&self, question: &Question) -> Option<String> {
        let answer = (self.answer)(question)?;
        let answer = answer.trim();
        (!answer.is_empty()).then(|| answer.to_string())
    }

    fn opens_pages(&self) -> bool {
        false
    }
}

#[derive(Debug, Default)]
pub struct AutoApprovalHandler {
    pub allow: bool,
}

impl ApprovalHandler for AutoApprovalHandler {
    fn confirm(&self, _action_summary: &str) -> bool {
        self.allow
    }

    fn can_ask(&self) -> bool {
        self.allow
    }
}

#[derive(Debug, Default)]
pub struct StdinApprovalHandler {
    always_allowed: Mutex<HashSet<String>>,
}

impl StdinApprovalHandler {
    fn meaning(answer: &str, can_save: bool) -> ApprovalDecision {
        match answer.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => ApprovalDecision::AllowOnce,
            "a" | "allow" | "always" => ApprovalDecision::AlwaysAllowCategory,
            "s" | "save" if can_save => ApprovalDecision::AlwaysSave,
            _ => ApprovalDecision::Deny,
        }
    }

    /// Waits for a line of input. `None` if there is none, or if the turn is stopped.
    fn read_line() -> Option<String> {
        let _ = io::stderr().flush();
        let _reading = crate::process::TERMINAL_INPUT.lock().unwrap();
        #[cfg(unix)]
        if io::IsTerminal::is_terminal(&io::stdin()) {
            while !crate::process::line_ready(std::time::Duration::from_millis(100)) {
                if crate::turn::stopped() {
                    return None;
                }
            }
        }
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line).ok()?;
        crate::notify::seen();
        Some(line)
    }
}

impl ApprovalHandler for StdinApprovalHandler {
    fn can_answer(&self) -> bool {
        self.can_ask()
    }

    fn ask(&self, question: &Question) -> Option<String> {
        static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
        let _asking = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let _hold = crate::status::hold();
        eprintln!("[question] {}", question.text.replace('\n', "\n    "));
        for (n, option) in question.options.iter().enumerate() {
            eprintln!("    {}. {option}", question.key(n));
        }
        match question.is_typed {
            true => eprint!(
                "Type your answer, or /1 and so on for one of these, or only Enter for no answer: "
            ),
            false => eprint!("Type a number or your own answer, or only Enter for no answer: "),
        }
        crate::notify::tell("Kestrel has a question for you");
        question.answer(&Self::read_line()?)
    }

    fn can_ask(&self) -> bool {
        crate::process::stdin_is_terminal()
    }

    fn confirm(&self, action_summary: &str) -> bool {
        self.decide(action_summary) != ApprovalDecision::Deny
    }

    fn decide(&self, action_summary: &str) -> ApprovalDecision {
        let category = ChannelApprovalHandler::category_for_summary(action_summary);
        if self.always_allowed.lock().unwrap().contains(&category) {
            return ApprovalDecision::AllowOnce;
        }
        let can_save = ChannelApprovalHandler::save_label(action_summary).is_some();
        let _hold = crate::status::hold();
        // Later lines are indented, so that they cannot pass for a prompt of their own.
        let shown = visible(action_summary).replace('\n', "\n    ");
        let what = ChannelApprovalHandler::always_label(action_summary);
        // The same letters as in the terminal app.
        let save = match can_save {
            true if action_summary.starts_with(WEBSITE) => ", [s]ave for all projects",
            true => ", [s]ave for this project",
            false => "",
        };
        eprint!("[approval] Allow {shown}? ([y]es, [a]llow {what} for this session{save}, [N]o): ");
        crate::notify::tell("Kestrel needs your approval");
        if let Some(line) = Self::read_line() {
            let decision = Self::meaning(&line, can_save);
            if decision == ApprovalDecision::AlwaysAllowCategory {
                self.always_allowed.lock().unwrap().insert(category);
                return ApprovalDecision::AllowOnce;
            }
            return decision;
        }
        ApprovalDecision::Deny
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ApprovalDecision {
    AllowOnce,
    AlwaysAllowCategory,
    /// Allow it from now on, also in later sessions: a command in this project, or a website.
    AlwaysSave,
    Deny,
}

/// A question to the user, which waits for an answer in `reply_tx`.
#[non_exhaustive]
pub struct ApprovalRequest {
    pub action_summary: String,
    pub reply_tx: mpsc::Sender<ApprovalDecision>,
}

impl ApprovalRequest {
    pub fn new(
        action_summary: impl Into<String>,
        reply_tx: mpsc::Sender<ApprovalDecision>,
    ) -> Self {
        Self {
            action_summary: action_summary.into(),
            reply_tx,
        }
    }

    /// Whether the user can answer that it is allowed from now on.
    pub fn can_be_saved(&self) -> bool {
        ChannelApprovalHandler::save_label(&self.action_summary).is_some()
    }
}

/// A question of the model to the user, which waits for an answer in `reply_tx`.
#[non_exhaustive]
pub struct QuestionRequest {
    pub question: Question,
    pub reply_tx: mpsc::Sender<Option<String>>,
}

/// How the question about a command starts.
pub(crate) const COMMAND: &str = "run command ";

/// How the question about a website starts. Its name follows, and the address on the next line.
const WEBSITE: &str = "open the website ";

/// Comes between the name of a tool from elsewhere and what it is called with.
pub(crate) const TOOL_ARGUMENTS: &str = "\nwith ";

/// Non-stdin channel-based approval handler used by interactive UIs (such as the `ratatui` TUI)
/// to display a modal confirmation dialog without blocking or corrupting raw terminal mode.
pub struct ChannelApprovalHandler {
    req_tx: Mutex<mpsc::Sender<ApprovalRequest>>,
    questions: Option<Mutex<mpsc::Sender<QuestionRequest>>>,
    always_allowed: Mutex<HashSet<String>>,
}

impl ChannelApprovalHandler {
    pub fn new(req_tx: mpsc::Sender<ApprovalRequest>) -> Self {
        Self {
            req_tx: Mutex::new(req_tx),
            questions: None,
            always_allowed: Mutex::new(HashSet::new()),
        }
    }

    /// Sends questions of the model here. Without this, it cannot ask any.
    pub fn with_questions(mut self, questions: mpsc::Sender<QuestionRequest>) -> Self {
        self.questions = Some(Mutex::new(questions));
        self
    }

    /// "Always allow" category. A command, a skill and a tool from elsewhere each have their own, so
    /// approving one never approves the others. For a tool it does not matter what it is called with.
    pub fn category_for_summary(summary: &str) -> String {
        if summary.starts_with("use external tool ") {
            return summary
                .split(TOOL_ARGUMENTS)
                .next()
                .unwrap_or(summary)
                .to_string();
        }
        if summary.starts_with(WEBSITE) {
            return summary.lines().next().unwrap_or(summary).to_string();
        }
        if summary.starts_with(COMMAND) || summary.starts_with("load skill ") {
            return summary.to_string();
        }
        summary
            .split_whitespace()
            .next()
            .unwrap_or("action")
            .to_ascii_lowercase()
    }

    /// What "always allow" would allow, for the user.
    pub fn always_label(summary: &str) -> &'static str {
        if summary.starts_with(COMMAND) {
            "this exact command"
        } else if summary.starts_with(WEBSITE) {
            "this website"
        } else if summary.starts_with("use external tool ") {
            "this tool"
        } else if summary.starts_with("load skill ") {
            "this skill"
        } else if summary.starts_with("write ") {
            "all file changes"
        } else {
            "this"
        }
    }

    /// What `AlwaysSave` would allow, for the user. `None` if it cannot be saved.
    pub fn save_label(summary: &str) -> Option<&'static str> {
        if summary.starts_with(COMMAND) {
            Some("this exact command in this project")
        } else if summary.starts_with(WEBSITE) {
            Some("this website in all projects")
        } else {
            None
        }
    }
}

impl ApprovalHandler for ChannelApprovalHandler {
    fn can_answer(&self) -> bool {
        self.questions.is_some()
    }

    fn ask(&self, question: &Question) -> Option<String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        let question = question.clone();
        let request = QuestionRequest { question, reply_tx };
        let questions = self.questions.as_ref()?;
        questions.lock().unwrap().send(request).ok()?;
        crate::turn::receive(&reply_rx, None)?
    }

    fn confirm(&self, action_summary: &str) -> bool {
        self.decide(action_summary) != ApprovalDecision::Deny
    }

    fn decide(&self, action_summary: &str) -> ApprovalDecision {
        let cat = Self::category_for_summary(action_summary);
        if self.always_allowed.lock().unwrap().contains(&cat) {
            return ApprovalDecision::AllowOnce;
        }
        let (reply_tx, reply_rx) = mpsc::channel();
        let req = ApprovalRequest {
            action_summary: visible(action_summary),
            reply_tx,
        };
        if self.req_tx.lock().unwrap().send(req).is_err() {
            return ApprovalDecision::Deny;
        }
        match crate::turn::receive(&reply_rx, None) {
            Some(ApprovalDecision::AlwaysAllowCategory) => {
                self.always_allowed.lock().unwrap().insert(cat);
                ApprovalDecision::AllowOnce
            }
            Some(decision) => decision,
            None => ApprovalDecision::Deny,
        }
    }
}

#[derive(Clone)]
#[non_exhaustive]
pub struct WorkspacePolicy {
    pub workspace_root: PathBuf,
    pub canonical_root: PathBuf,
    /// Folders outside of the project that are worked in as well, without links. See
    /// [`Self::add_folder`].
    pub folders: Vec<PathBuf>,
    pub mode: PermissionMode,
    pub sandbox_mode: SandboxMode,
    pub sandbox_passthrough_env: Vec<String>,
    pub sandbox_extra: SandboxExtra,
    pub approval: Arc<dyn ApprovalHandler>,
    pub rules: Arc<RwLock<Vec<CommandRule>>>,
    /// The settings file that new rules and websites are saved in.
    pub rules_file: Option<PathBuf>,
    /// Websites that may be opened without asking, such as `docs.rs`, `*.python.org` or `*`.
    pub web_hosts: Arc<RwLock<Vec<String>>>,
    /// Held during a question about a website, so that the answer counts for others that wait.
    pub(crate) asking: Arc<Mutex<()>>,
    /// What the user should know about the settings, and was not told yet.
    pub(crate) notes: Vec<String>,
}

impl WorkspacePolicy {
    pub fn new(workspace_root: PathBuf, mode: PermissionMode) -> Result<Self> {
        let canonical_root = workspace_root.canonical().with_context(|| {
            format!(
                "failed to canonicalize workspace {}",
                workspace_root.display()
            )
        })?;
        Ok(Self {
            workspace_root,
            canonical_root,
            folders: Vec::new(),
            mode,
            sandbox_mode: SandboxMode::Auto,
            sandbox_passthrough_env: Vec::new(),
            sandbox_extra: SandboxExtra::default(),
            approval: Arc::new(StdinApprovalHandler::default()),
            rules: Default::default(),
            rules_file: None,
            web_hosts: Default::default(),
            asking: Default::default(),
            notes: Vec::new(),
        })
    }

    /// The project, and the other folders that are worked in.
    pub fn roots(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(&self.canonical_root)
            .chain(&self.folders)
            .map(PathBuf::as_path)
    }

    /// The one of [`Self::roots`] that a file is in. The innermost, if one is inside of another.
    pub fn root_of(&self, path: &Path) -> Option<&Path> {
        self.roots()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count())
    }

    /// Lets the session work in another folder too, with the same permissions as in the project.
    /// Its settings, hooks, skills and plugins are not used. Returns where it really is. A path is
    /// relative to the project, or starts with `~`.
    pub fn add_folder(&mut self, folder: &Path) -> Result<PathBuf> {
        let home = dirs::home_dir();
        let path = match (folder.strip_prefix("~"), &home) {
            (Ok(rest), Some(home)) => home.join(rest),
            _ => self.workspace_root.join(folder),
        };
        let shown = folder.display();
        let real = path
            .canonical()
            .with_context(|| format!("there is no folder {shown}"))?;
        if !real.is_dir() {
            bail!("{shown} is not a folder");
        }
        let home = home.and_then(|home| home.canonical().ok());
        if home.is_some_and(|home| home.starts_with(&real)) {
            bail!("{shown} holds all of your files, so it cannot be added. Name a folder in it");
        }
        // Commands could then use the keys, and change who may sign in.
        let keys = crate::sandbox::key_folders();
        if keys.iter().any(|keys| real.starts_with(keys)) {
            bail!("{shown} is for keys, so it cannot be added");
        }
        if !self.roots().any(|root| real.starts_with(root)) {
            crate::secrets::look_in_too(&self.canonical_root, &real);
            self.folders.push(real.clone());
        }
        Ok(real)
    }

    /// Whether a tool may prepare a change to this file. In interactive mode, `ask_to_write` has to
    /// follow, once it is clear what changes.
    pub fn may_write(&self, path: &Path) -> Result<()> {
        if self.mode == PermissionMode::Interactive && !self.is_in_git_folder(path) {
            return Ok(());
        }
        self.check_action(&ActionKind::WriteFile(path.to_path_buf()))
    }

    /// Shows the user the change to a file and asks for permission, in interactive mode. `None`
    /// stands for no file.
    pub fn ask_to_write(&self, path: &Path, new: Option<&str>) -> Result<()> {
        if self.mode != PermissionMode::Interactive {
            return Ok(());
        }
        let old = std::fs::read(path).unwrap_or_default();
        let old = String::from_utf8_lossy(&old);
        let change = match new {
            Some(new) => match crate::notebooks::change_of_cells(path, &old, new) {
                Some((old, new)) => crate::text_diff::between(&old, &new, 400),
                None => crate::text_diff::between(&old, new, 400),
            },
            None => format!("(deletes the file, {} lines)", old.lines().count()),
        };
        let place = path.strip_prefix(&self.canonical_root).unwrap_or(path);
        if !self
            .approval
            .confirm(&format!("write to {}\n{change}", place.display()))
        {
            bail!("user denied write to {}", path.display());
        }
        Ok(())
    }

    /// Puts what the administrator allows in place of a mode or sandbox that goes further.
    pub(crate) fn keep_to_rules(&mut self) {
        let rules = crate::managed::rules();
        self.mode = rules.mode(self.mode);
        self.sandbox_mode = rules.sandbox(self.sandbox_mode);
    }

    /// Takes over what the settings say about folders, commands and websites.
    pub fn use_config(&mut self, config: &crate::config::HarnessConfig) {
        for folder in &config.folders {
            if let Err(e) = self.add_folder(Path::new(folder)) {
                let note = format!("`folders` in the settings: {e:#}");
                self.notes.push(note);
            }
        }
        self.sandbox_passthrough_env = config.sandbox_passthrough_env.clone();
        self.sandbox_extra.writable = config.sandbox_writable.clone();
        self.sandbox_extra.readable = config.sandbox_readable.clone();
        self.sandbox_extra.localhost = config.sandbox_localhost;
        self.rules = Arc::new(RwLock::new(config.command_rules.clone()));
        self.web_hosts = Arc::new(RwLock::new(config.web_hosts.clone()));
        self.rules_file = Some(crate::config::HarnessConfig::default_user_config_path(
            &self.workspace_root,
            false,
        ));
    }

    /// A command as it runs for this workspace, in the sandbox if there is one. Does not ask.
    pub(crate) fn shell(
        &self,
        command: &str,
        dir: &Path,
        network: bool,
    ) -> Result<std::process::Command> {
        crate::sandbox::build_command(
            command,
            dir,
            &self.canonical_root,
            &self.folders,
            self.sandbox_mode,
            &self.sandbox_passthrough_env,
            &self.sandbox_extra,
            network,
        )
    }

    /// Whether running this command may put a question to the user.
    pub fn may_ask_about(&self, command: &str, network: bool) -> bool {
        match crate::managed::rules().check_command(command, &self.canonical_root) {
            Err(_) => return false,
            Ok(Some(_)) => return true,
            Ok(None) => {}
        }
        let rules = self.rules.read().unwrap();
        let rule = crate::rules::find(&rules, command, network, &self.canonical_root);
        match rule.map(|rule| rule.action) {
            Some(RuleAction::Ask) => true,
            Some(_) => false,
            None => network || self.mode == PermissionMode::Interactive,
        }
    }

    /// Whether a command may run now. `network` is for one that needs the network, which the
    /// sandbox denies otherwise.
    pub fn check_command(&self, command: &str, network: bool) -> Result<()> {
        if is_catastrophic_shell_command(command) {
            bail!("blocked catastrophic shell command: {command}");
        }
        if self.mode == PermissionMode::ReadOnly {
            bail!("shell command blocked in read-only mode: {command}");
        }
        let managed = crate::managed::rules().check_command(command, &self.canonical_root)?;
        // Without a sandbox, every command has it.
        let network = network && crate::sandbox::is_enforced(self.sandbox_mode);
        let rule = {
            let rules = self.rules.read().unwrap();
            crate::rules::find(&rules, command, network, &self.canonical_root).cloned()
        };
        match rule {
            Some(rule) if rule.action == RuleAction::Deny => {
                bail!("the user's rule `{}` forbids this command", rule.command)
            }
            _ if managed.is_some() => {}
            Some(rule) if rule.action == RuleAction::Allow => return Ok(()),
            None if !network && self.mode == PermissionMode::WorkspaceWrite => return Ok(()),
            _ => {}
        }
        let with = if network { " with network access" } else { "" };
        if self.mode == PermissionMode::WorkspaceWrite && !self.approval.can_ask() {
            // The user's own rules cannot change what the administrator wants to be asked about.
            let help = match managed {
                Some(_) => ", as the administrator of this computer has set",
                None => ". The user can allow it beforehand with `kestrel rules add`",
            };
            bail!(
                "running this command{with} needs the user's approval, and nobody can be asked \
                 here{help}"
            );
        }
        let warning = if network {
            "\nIt can then send anywhere what it can read, and load and run programs."
        } else {
            ""
        };
        let question = format!("{COMMAND}`{command}`{with}{warning}");
        let answer = match managed {
            Some(_) => self.approval.decide_in_person(&question),
            None => self.approval.decide(&question),
        };
        match answer {
            ApprovalDecision::AllowOnce | ApprovalDecision::AlwaysAllowCategory => Ok(()),
            ApprovalDecision::AlwaysSave if managed.is_some() => Ok(()),
            ApprovalDecision::AlwaysSave => self.save_rule(command, network),
            ApprovalDecision::Deny => bail!("user denied shell command: {command}"),
        }
    }

    /// Whether the user has allowed this website before, by its name in small letters.
    pub(crate) fn allows_website(&self, host: &str) -> bool {
        if crate::managed::rules().check_website(host).is_err() {
            return false;
        }
        let hosts = self.web_hosts.read().unwrap();
        hosts.iter().any(|allowed| is_website(allowed, host))
    }

    /// Whether a page of this website may be opened. An address can carry text to its website.
    pub(crate) fn check_website(&self, host: &str, url: &str) -> Result<()> {
        // `Docs.RS.` is the same website as `docs.rs`.
        let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
        let host = host.as_str();
        if self.mode == PermissionMode::ReadOnly {
            bail!("web pages cannot be opened in read-only mode: {url}");
        }
        crate::managed::rules().check_website(host)?;
        let is_allowed = || self.allows_website(host);
        if is_allowed() {
            return Ok(());
        }
        let _asking = self.asking.lock().unwrap_or_else(|e| e.into_inner());
        if is_allowed() {
            return Ok(());
        }
        if !self.approval.can_ask() {
            bail!(
                "opening {host} needs the user's approval, and nobody can be asked here. The user \
                 can allow it beforehand with `web_hosts = [\"{host}\"]` in their settings"
            );
        }
        match self.approval.decide(&format!("{WEBSITE}{host}\n{url}")) {
            ApprovalDecision::AllowOnce | ApprovalDecision::AlwaysAllowCategory => {}
            ApprovalDecision::AlwaysSave => {
                if let Some(file) = &self.rules_file {
                    crate::config::HarnessConfig::add_web_host(file, host)
                        .context("the website could not be saved, so it was not opened")?;
                }
                self.web_hosts.write().unwrap().push(host.into());
            }
            ApprovalDecision::Deny => bail!("the user does not want {host} to be opened"),
        }
        Ok(())
    }

    /// Allows this exact command in this project from now on.
    fn save_rule(&self, command: &str, network: bool) -> Result<()> {
        let rule = CommandRule {
            command: command.trim().into(),
            action: RuleAction::Allow,
            network,
            project: Some(self.canonical_root.clone()),
            exact: command.trim().ends_with('*'),
        };
        if let Some(file) = &self.rules_file {
            crate::config::HarnessConfig::add_command_rule(file, &rule)
                .context("the rule could not be saved, so the command was not run")?;
        }
        self.rules.write().unwrap().push(rule);
        Ok(())
    }

    pub fn with_approval(mut self, approval: Arc<dyn ApprovalHandler>) -> Self {
        self.approval = approval;
        self
    }

    /// Resolves a path, which is relative to the project, and verifies that it stays inside of it or
    /// of one of the other folders.
    /// Handles not-yet-created files by canonicalizing the deepest existing ancestor.
    pub fn resolve_workspace_path(&self, raw_path: &str) -> Result<PathBuf> {
        let p = Path::new(raw_path);
        let joined = if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.workspace_root.join(p)
        };

        let normalized = lexical_normalize(&joined);
        if let Ok(canon) = normalized.canonical() {
            if self.root_of(&canon).is_none() {
                bail!(
                    "path '{}' resolves outside workspace root '{}'",
                    raw_path,
                    self.canonical_root.display()
                );
            }
            return Ok(canon);
        }

        // Walk up until an existing ancestor is found, canonicalize it, and verify confinement.
        let mut remainder = Vec::new();
        let mut cursor = normalized.as_path();
        // Not `exists`, which follows links: writing to a link whose target is missing would create
        // the target, wherever that is.
        while cursor.symlink_metadata().is_err() {
            if let Some(name) = cursor.file_name() {
                remainder.push(name.to_os_string());
            }
            match cursor.parent() {
                Some(parent) => cursor = parent,
                None => bail!("cannot resolve path '{}' inside workspace", raw_path),
            }
        }

        let canon_ancestor = cursor.canonical().with_context(|| {
            format!("'{raw_path}' leads through a link to something that is not there")
        })?;
        if self.root_of(&canon_ancestor).is_none() {
            bail!(
                "path '{}' escapes workspace root '{}'",
                raw_path,
                self.canonical_root.display()
            );
        }

        let mut resolved = canon_ancestor;
        for part in remainder.into_iter().rev() {
            resolved.push(part);
        }
        Ok(resolved)
    }

    /// Whether a path in the workspace is a `.git`, or in one.
    fn is_in_git_folder(&self, path: &Path) -> bool {
        let root = self.root_of(path).unwrap_or(&self.canonical_root);
        let inside = path.strip_prefix(root).unwrap_or(path);
        inside.components().any(|part| {
            let name = part.as_os_str().to_string_lossy();
            // macOS and Windows ignore case, and Windows also what follows here.
            let name = name.split(':').next().unwrap_or_default();
            name.trim_end_matches(['.', ' '])
                .eq_ignore_ascii_case(".git")
        })
    }

    pub fn check_action(&self, action: &ActionKind) -> Result<()> {
        match action {
            ActionKind::ReadFile(_) => Ok(()),
            // Its settings and hooks can name programs, which the user's next Git command would
            // start outside of the sandbox. The sandbox keeps commands from them too.
            ActionKind::WriteFile(path) if self.is_in_git_folder(path) => {
                bail!(
                    "write blocked: {} belongs to Git itself. Use Git commands instead",
                    path.display()
                )
            }
            ActionKind::WriteFile(path) => match self.mode {
                PermissionMode::ReadOnly => {
                    bail!("write blocked in read-only mode: {}", path.display())
                }
                PermissionMode::WorkspaceWrite => Ok(()),
                PermissionMode::Interactive => {
                    if self
                        .approval
                        .confirm(&format!("write to {}", path.display()))
                    {
                        Ok(())
                    } else {
                        bail!("user denied write to {}", path.display())
                    }
                }
            },
            ActionKind::ExternalTool(name) => match self.mode {
                PermissionMode::ReadOnly => {
                    bail!("external tool '{name}' blocked in read-only mode")
                }
                PermissionMode::WorkspaceWrite => Ok(()),
                PermissionMode::Interactive => {
                    if self.approval.confirm(&format!("use external tool {name}")) {
                        Ok(())
                    } else {
                        bail!("user denied external tool '{name}'")
                    }
                }
            },
            ActionKind::ShellCommand(cmd) => self.check_command(cmd, false),
        }
    }
}

/// Where a file that Kestrel reads or writes by itself really is, if that is inside `root`. A
/// project can hold links to anywhere.
pub(crate) fn inside(root: &Path, path: &Path) -> Option<PathBuf> {
    let policy = WorkspacePolicy::new(root.to_path_buf(), PermissionMode::ReadOnly).ok()?;
    policy.resolve_workspace_path(&path.to_string_lossy()).ok()
}

/// Whether an entry of `web_hosts` stands for this website.
pub(crate) fn is_website(allowed: &str, host: &str) -> bool {
    let allowed = allowed.trim().trim_end_matches('.').to_ascii_lowercase();
    match allowed.strip_prefix("*.") {
        // `python.org` and what is below it, but not `notpython.org`.
        Some(top) => host
            .strip_suffix(top)
            .is_some_and(|below| !top.is_empty() && (below.is_empty() || below.ends_with('.'))),
        None => allowed == "*" || allowed == host,
    }
}

/// Shows control characters instead of sending them to the terminal, where they could hide a part
/// of what the user is asked to approve.
pub(crate) fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let hides = matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}');
        match c {
            '\n' | '\t' => out.push(c),
            _ if c.is_control() || hides => out.extend(c.escape_unicode()),
            _ => out.push(c),
        }
    }
    out
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp);
                }
            }
            _ => out.push(comp),
        }
    }
    out
}

/// Whether a command deletes the whole disk, a folder at its top, or the user's home. Deeper
/// folders are for the sandbox to protect.
fn removes_everything(command: &str) -> bool {
    let separators = [';', '&', '|', '(', ')', '{', '}', '`', '\n', '"', '\''];
    let home = dirs::home_dir().map(|home| home.to_string_lossy().to_ascii_lowercase());
    command.split(separators).any(|part| {
        let mut words = part.split_whitespace().skip_while(|w| !w.ends_with("rm"));
        if !words
            .next()
            .is_some_and(|w| w == "rm" || w.ends_with("/rm"))
        {
            return false;
        }
        let (flags, places): (Vec<_>, Vec<_>) = words.partition(|w| w.starts_with('-'));
        let short = |flag: char| {
            let mut flags = flags.iter().filter(|f| !f.starts_with("--"));
            flags.any(|f| f.contains(flag))
        };
        if !(short('r') || flags.contains(&"--recursive")) {
            return false;
        }
        places.iter().any(|place| {
            let place = place.trim_end_matches('*').trim_end_matches('/');
            let is_home = matches!(place, "~" | "$home") || home.as_deref() == Some(place);
            let steps = place.split('/').filter(|s| !matches!(*s, "" | "."));
            let is_top = place.is_empty() || place.starts_with('/') && steps.count() <= 1;
            is_home || is_top
        })
    })
}

fn is_catastrophic_shell_command(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    removes_everything(&lower)
        || lower.contains(":(){ :|:& };:")
        || lower.contains("mkfs.")
        || (lower.contains("dd ") && lower.contains("of=/dev/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_mean_the_same_everywhere() {
        let meaning = StdinApprovalHandler::meaning;
        assert_eq!(meaning(" Y\n", true), ApprovalDecision::AllowOnce);
        assert_eq!(meaning("a", true), ApprovalDecision::AlwaysAllowCategory);
        assert_eq!(meaning("s", true), ApprovalDecision::AlwaysSave);
        for answer in ["", "n", "x"] {
            assert_eq!(meaning(answer, true), ApprovalDecision::Deny);
        }
        assert_eq!(meaning("s", false), ApprovalDecision::Deny);
    }
}
