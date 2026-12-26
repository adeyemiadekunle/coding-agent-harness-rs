use crate::agent::{AgentHarness, EventSink, HarnessEvent};
use crate::config::{CatalogItem, HarnessConfig};
use crate::credentials::{account, clean_key};
use crate::llm::capabilities::ProviderKind;
use crate::llm::types::ContentPart;
use crate::llm::{check_api_key, effective_base_url, is_key_missing, KeyCheck, LlmClient};
use crate::policy::{
    ApprovalDecision, ApprovalRequest, ChannelApprovalHandler, PermissionMode, QuestionRequest,
};
use crate::session::{Said, Session};
use crate::session_commands::Watch;
use crate::status::{self, Activity};
use crate::theme::Theme;
use crate::turn::TurnControl;
use anyhow::Result;
use crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub enum ChatEntry {
    User(String),
    Assistant(String),
    Thinking(String),
    System(String),
    Error(String),
    Command(CommandEntry),
}

/// A command or script that the model ran.
#[derive(Debug, Clone)]
pub struct CommandEntry {
    /// The subagent that ran it, if one did.
    agent: Option<(u64, String)>,
    call_id: String,
    mark: &'static str,
    text: String,
    result: Option<CommandResult>,
}

#[derive(Debug, Clone)]
struct CommandResult {
    is_error: bool,
    duration: Duration,
    output: String,
}

impl CommandEntry {
    /// `None` for a tool that runs no commands.
    fn new(
        agent: Option<(u64, String)>,
        call_id: String,
        tool: &str,
        arguments: &serde_json::Value,
    ) -> Option<Self> {
        let (mark, name) = match tool {
            "bash" => ("$ ", "command"),
            "task_start" => ("[background] $ ", "command"),
            "code_execute" => ("[script] ", "code"),
            _ => return None,
        };
        let text = crate::policy::visible(arguments.get(name)?.as_str()?.trim());
        Some(Self {
            agent,
            call_id,
            mark,
            text,
            result: None,
        })
    }

    /// The start of the command and of its output, or the end of that if it failed. All of both
    /// with `is_open`.
    fn lines(&self, is_open: bool) -> Vec<Line<'static>> {
        const ROWS: usize = 4;
        const WIDTH: usize = 300;
        let gray = Style::default().fg(Color::DarkGray);
        let cut = |line: &str| {
            let start = match line.char_indices().nth(WIDTH) {
                Some((at, _)) if !is_open => format!("{}…", &line[..at]),
                _ => line.to_string(),
            };
            start.replace('\t', "    ")
        };
        let more =
            |n: usize| Line::styled(format!("    … {n} more line(s), Ctrl+O shows all"), gray);
        let mut lines = Vec::new();

        let style = Style::default().fg(Color::Magenta);
        let who = self.agent.as_ref().map(|(_, role)| format!("[{role}] "));
        let count = self.text.lines().count();
        let shown = if is_open || count <= ROWS + 1 {
            count
        } else {
            ROWS
        };
        for (i, line) in self.text.lines().take(shown).enumerate() {
            let start = match i {
                0 => format!("{}{}", who.as_deref().unwrap_or_default(), self.mark),
                _ => "  ".into(),
            };
            lines.push(Line::styled(format!("{start}{}", cut(line)), style));
        }
        if shown < count {
            lines.push(more(count - shown));
        }

        if let Some(result) = &self.result {
            let (word, color) = if result.is_error {
                ("failed", Color::Red)
            } else {
                ("ok", Color::Green)
            };
            let time = format!("{:.1} s", result.duration.as_secs_f32());
            lines.push(Line::styled(
                format!("  {word}, {time}"),
                Style::default().fg(color),
            ));
            let output: Vec<&str> = result.output.lines().collect();
            let (rows, is_end) = if result.is_error {
                (ROWS, true)
            } else {
                (1, false)
            };
            let shown = if is_open || output.len() <= rows + 1 {
                output.len()
            } else {
                rows
            };
            let hidden = output.len() - shown;
            let part = if is_end {
                &output[hidden..]
            } else {
                &output[..shown]
            };
            if hidden > 0 && is_end {
                lines.push(more(hidden));
            }
            let part = part.iter().map(|line| format!("    {}", cut(line)));
            lines.extend(part.map(|line| Line::styled(line, gray)));
            if hidden > 0 && !is_end {
                lines.push(more(hidden));
            }
        }
        lines.push(Line::raw(""));
        lines
    }
}

/// Which parts of the conversation are shown in full.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Shown {
    thinking: bool,
    commands: bool,
}

impl ChatEntry {
    fn text(&self) -> &str {
        let (Self::User(text)
        | Self::Assistant(text)
        | Self::Thinking(text)
        | Self::System(text)
        | Self::Error(text)
        | Self::Command(CommandEntry { text, .. })) = self;
        text
    }

    /// Without wrapping, and with an empty line after it.
    fn lines(&self, shown: Shown) -> Vec<Line<'static>> {
        let style = Style::default();
        let (mark, style) = match self {
            Self::User(_) => ("you> ", style.fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Self::Assistant(_) => ("", style),
            Self::Thinking(_) if !shown.thinking => return Vec::new(),
            Self::Thinking(text) => return thinking_lines(text, true),
            Self::System(_) => ("[sys] ", style.fg(Color::Yellow)),
            Self::Error(_) => ("[err] ", style.fg(Color::Red)),
            Self::Command(command) => return command.lines(shown.commands),
        };
        let text = format!("{mark}{}", self.text());
        let color = |line: &str| match line.as_bytes() {
            // The changes that /diff shows.
            [b'+', b' ', ..] if mark == "[sys] " => style.fg(Color::Green),
            [b'-', b' ', ..] if mark == "[sys] " => style.fg(Color::Red),
            _ => style,
        };
        let lines = text
            .lines()
            .map(|line| Line::styled(line.to_string(), color(line)));
        lines.chain([Line::raw("")]).collect()
    }
}

fn thinking_lines(text: &str, is_done: bool) -> Vec<Line<'static>> {
    let style = Style::default()
        .fg(Color::DarkGray)
        .add_modifier(Modifier::ITALIC);
    let lines = text.lines();
    let lines = lines.map(|line| Line::styled(format!("  [think] {line}"), style));
    lines.chain(is_done.then(|| Line::raw(""))).collect()
}

#[derive(Debug, Clone)]
pub struct ToolLogEntry {
    pub name: String,
    pub status: String,
    /// What it was called with.
    pub detail: String,
    /// The start of its output, once it is done.
    pub result: String,
    pub is_error: bool,
}

enum WorkerMsg {
    Event(HarnessEvent),
    Finished(Box<AgentHarness>, Result<String, TurnError>),
}

struct TurnError {
    text: String,
    is_key_refused: bool,
}

impl From<anyhow::Error> for TurnError {
    fn from(err: anyhow::Error) -> Self {
        let cause = err.downcast_ref::<crate::llm::transport::LlmError>();
        Self {
            text: format!("{err:#}"),
            is_key_refused: cause.is_some_and(|cause| cause.is_key_refused()),
        }
    }
}

struct ChannelEventSink(Sender<WorkerMsg>);

impl EventSink for ChannelEventSink {
    fn on_event(&self, event: &HarnessEvent) {
        let _ = self.0.send(WorkerMsg::Event(event.clone()));
    }
}

/// The hidden input box shown when a model needs an API key.
pub struct KeyPrompt {
    provider: ProviderKind,
    base_url: String,
    input: String,
    message: String,
    /// Set once the provider could not be reached, when Enter saves the same key anyway.
    unchecked: Option<String>,
    checking: Option<(String, Receiver<KeyCheck>)>,
}

/// The search for something that the user wrote before.
#[derive(Default)]
struct Recall {
    words: String,
    row: usize,
}

/// A question of the model, which the user is about to answer.
pub struct OpenQuestion {
    request: QuestionRequest,
    /// The chosen row: one of the options, or the user's own answer after them.
    row: usize,
    own: String,
}

impl OpenQuestion {
    fn new(request: QuestionRequest) -> Self {
        let options = request.question.options.len();
        Self {
            row: if request.question.is_typed {
                options
            } else {
                0
            },
            request,
            own: String::new(),
        }
    }

    fn write(&mut self, text: &str) {
        self.row = self.request.question.options.len();
        self.own.push_str(&text.replace(char::is_control, " "));
    }

    /// The answer in the chosen row, if there is one.
    fn answer(&self) -> Option<String> {
        let option = self.request.question.options.get(self.row).cloned();
        let own = self.own.trim();
        option.or_else(|| (!own.is_empty()).then(|| own.to_string()))
    }
}

/// Entry displayed in the TUI `F3` Skills & Commands Palette.
#[derive(Debug, Clone)]
pub struct PaletteEntry {
    pub slash: String,
    pub kind: String,
    pub source: String,
    pub description: String,
}

/// The commands of the terminal app itself.
const COMMANDS: &[(&str, &str)] = &[
    (
        "/model",
        "Choose the model; `/model <model> --default` keeps it",
    ),
    ("/models", "List, add or remove models"),
    ("/mode", "read-only, interactive or workspace-write"),
    ("/diff", "Show what the last turn changed"),
    (
        "/copy",
        "Copy the last reply; /copy code copies its last code",
    ),
    ("/undo", "Take back the file changes of the last turn"),
    ("/redo", "Bring back what was undone last"),
    (
        "/compact",
        "Shorten the conversation for the model: /compact <what to keep>",
    ),
    (
        "/tokens",
        "Show the tokens used, and what fills the context",
    ),
    (
        "/usage",
        "Show what all sessions have used and cost: /usage <days>",
    ),
    ("/add-dir", "Work in another folder too: /add-dir <folder>"),
    (
        "/limit",
        "Stop when this session has cost that much: /limit <dollars>",
    ),
    (
        "/thinking",
        "How much the model thinks: low to max, or default",
    ),
    ("/plan", "Show the plan of the agent"),
    ("/agents", "List the subagents that are set up"),
    (
        "/tasks",
        "List background tasks; /tasks stop <number> ends one",
    ),
    (
        "/sessions",
        "List the earlier sessions, or find some: /sessions <words>",
    ),
    (
        "/rewind",
        "Go back to one of your messages: /rewind <number>",
    ),
    ("/fork", "Keep a copy of the conversation as it is now"),
    ("/rename", "Give this session a name: /rename <name>"),
    ("/export", "Write the conversation to a Markdown file"),
    ("/edit", "Write the message in your editor, as with Ctrl+G"),
    ("/theme", "Change the colors: /theme <name>, such as light"),
    (
        "/memory",
        "Show what Kestrel remembers; /memory delete <number>",
    ),
    (
        "/resume",
        "Go on with an earlier session, by its number or name",
    ),
    ("/clear", "Start a new conversation"),
    ("/save", "Save this session now"),
    (
        "/image",
        "Attach an image: from a file, or from the clipboard",
    ),
    ("/login", "Save an API key"),
    ("/skills", "List the skills"),
    ("/plugins", "List the plugins"),
    ("/commands", "List the commands of this project"),
    ("/help", "Show the commands and keys"),
    ("/quit", "Leave Kestrel"),
];

/// Most rows of the input box, and of the suggestions above it.
const INPUT_ROWS: usize = 8;

/// The conversation, wrapped for the screen. Entries hardly ever change, so only new ones take work.
#[derive(Default)]
struct WrappedChat {
    width: usize,
    shown: Shown,
    /// With the place of the text each was made from, and whether it had its result.
    entries: Vec<((usize, usize, bool), Vec<Line<'static>>)>,
}

impl WrappedChat {
    fn update(&mut self, chat: &[ChatEntry], width: usize, shown: Shown) {
        if (self.width, self.shown) != (width, shown) {
            *self = Self {
                width,
                shown,
                entries: Vec::new(),
            };
        }
        let place = |entry: &ChatEntry| {
            let text = entry.text();
            let is_done = matches!(entry, ChatEntry::Command(c) if c.result.is_some());
            (text.as_ptr() as usize, text.len(), is_done)
        };
        let known = self.entries.iter().zip(chat);
        let known = known.take_while(|((from, _), entry)| *from == place(entry));
        let known = known.count();
        self.entries.truncate(known);
        for entry in &chat[known..] {
            let rows = match entry {
                ChatEntry::Assistant(text) => {
                    let mut rows = crate::markdown::rows(text, width, Style::default());
                    rows.push(Line::raw(""));
                    rows
                }
                _ => {
                    let rows = entry.lines(shown).into_iter();
                    rows.flat_map(|line| wrap_line(line, width)).collect()
                }
            };
            self.entries.push((place(entry), rows));
        }
    }

    fn rows(&self) -> impl Iterator<Item = &Line<'static>> {
        self.entries.iter().flat_map(|(_, rows)| rows)
    }
}

/// The files of the project, for completing `@name`.
#[derive(Default)]
struct ProjectFiles {
    names: Vec<String>,
    read: Option<Instant>,
    reading: Option<Receiver<Vec<String>>>,
}

/// Pure, backend-agnostic TUI application state (renderable to `CrosstermBackend` or `TestBackend`).
pub struct TuiApp {
    pub active_model: String,
    pub permission_mode: PermissionMode,
    pub workspace_display: String,
    pub session_id: String,
    pub show_thinking: bool,
    /// Whether commands and their output are shown in full.
    pub show_commands: bool,
    pub busy: bool,
    pub tick: usize,
    pub input: String,
    pub cursor: usize,
    /// What the user wrote in this session.
    pub history: Vec<String>,
    /// The same of the other sessions of this project, and where it comes from once it is read.
    older: Vec<String>,
    coming_older: Option<Receiver<Vec<String>>>,
    /// Which one of both together is in the input box.
    pub history_idx: Option<usize>,
    /// The search for an earlier message, if it is open.
    recall: Option<Recall>,
    pub chat: Vec<ChatEntry>,
    pub streaming_text: String,
    pub streaming_thinking: String,
    pub tools_log: Vec<ToolLogEntry>,
    pub scroll_from_bottom: u16,
    pub total_in_tokens: u64,
    pub total_out_tokens: u64,
    total_cached_tokens: u64,
    pub total_cost_usd: f64,
    max_cost_usd: Option<f64>,
    no_color: bool,
    /// Whether the terminal said that its background is light.
    is_light: bool,
    /// Puts a text into the clipboard. Tests must not use the real one.
    copy: fn(&str) -> Result<Option<&'static str>, String>,
    watch: Watch,
    pub running_bg_tasks: usize,
    pub status_message: String,
    /// What the agent does, and since when.
    activity: Option<(String, Instant)>,
    pub show_model_picker: bool,
    pub model_filter: String,
    pub model_picker_idx: usize,
    pub catalog: Vec<CatalogItem>,
    pub show_command_palette: bool,
    pub command_filter: String,
    pub command_picker_idx: usize,
    pub palette_entries: Vec<PaletteEntry>,
    pub pending_approval: Option<ApprovalRequest>,
    pub pending_question: Option<OpenQuestion>,
    /// The first line shown of what is to be approved.
    approval_scroll: std::cell::Cell<usize>,
    /// The first row shown in the open list of models or commands.
    list_offset: std::cell::Cell<usize>,
    /// Where the running turn starts in the conversation.
    turn_start: usize,
    pub key_prompt: Option<KeyPrompt>,
    pub should_quit: bool,
    /// Messages for the running turn that the model has not seen yet.
    pub steering: Vec<String>,
    /// Messages and commands to run after this turn, oldest first.
    pub queued: VecDeque<String>,
    /// Model to use after this turn.
    pub next_model: Option<String>,
    pub stopping: bool,
    control: TurnControl,
    last_typed: Option<Instant>,
    /// Images by the mark that stands for them in the text, such as `[image 1: shot.png]`.
    images: Vec<(String, ContentPart)>,
    workspace: PathBuf,
    /// What was in the input box before the user went back to earlier messages.
    draft: Option<String>,
    /// The row chosen in the suggestions, if the user moved there.
    suggestion: Option<usize>,
    /// The text for which the user closed the suggestions.
    closed_for: Option<String>,
    files: ProjectFiles,
    /// When Ctrl+C was pressed with nothing left to stop or clear.
    quit_asked: Option<Instant>,
    turn_started: Option<Instant>,
    /// Whether the terminal should ring at the next chance.
    ring: bool,
    /// What a notification says at the next chance.
    tell: Option<&'static str>,
    /// Whether the user wants to write in their editor.
    open_editor: bool,
    /// Whether a command of the user runs, and not the model.
    runs_own: bool,
    wrapped: std::cell::RefCell<WrappedChat>,
    /// How far the conversation can be scrolled up.
    max_scroll: std::cell::Cell<usize>,
}

impl TuiApp {
    /// Brings the number of background tasks up to date, as they end by themselves.
    fn poll_tasks(&mut self) -> bool {
        let running = self.watch.tasks.running_count();
        if self.busy {
            let usage = self.watch.usage();
            if usage.window > 0 {
                self.total_in_tokens = usage.tokens.input_tokens;
                self.total_out_tokens = usage.tokens.output_tokens;
                self.total_cached_tokens = usage.tokens.cached_tokens;
                self.total_cost_usd = usage.cost_usd;
            }
        }
        std::mem::replace(&mut self.running_bg_tasks, running) != running
    }

    fn accepts_text(&self) -> bool {
        self.pending_approval.is_none()
            && self.pending_question.is_none()
            && !self.show_model_picker
            && !self.show_command_palette
            && self.recall.is_none()
            && self.key_prompt.is_none()
    }

    /// Asks for an API key. Nothing typed into the box is shown or kept in the history.
    pub fn open_key_prompt(&mut self, provider: ProviderKind, base_url: Option<&str>) {
        self.key_prompt = Some(KeyPrompt {
            provider,
            base_url: effective_base_url(provider, base_url),
            input: String::new(),
            message: "Paste the key and press Enter. Esc closes this box.".into(),
            unchecked: None,
            checking: None,
        });
    }

    /// Whether the user is in the middle of typing. An approval question that appears then must not
    /// take the next letter for an answer.
    fn is_typing(&self) -> bool {
        let pause = Duration::from_secs(1);
        !self.input.is_empty() && self.last_typed.is_some_and(|at| at.elapsed() < pause)
    }

    /// Gives a message to the running turn, or keeps it for the next one if this one is over.
    fn steer(&mut self, message: String) {
        if self.control.steer(&message) {
            self.steering.push(message);
            self.status_message = "The model gets your message at its next step".into();
        } else {
            self.queue(message);
        }
    }

    fn queue(&mut self, line: String) {
        self.queued.push_back(line);
        self.status_message = "Queued for when this turn ends".into();
    }

    fn stop_turn(&mut self) {
        if self.control.stop() {
            self.stopping = true;
            self.status_message = "Stopping...".into();
        }
    }

    /// Puts everything that was not sent back into the input box, for the user to decide.
    fn return_unsent(&mut self, steering: Vec<String>) {
        let mut texts = steering;
        texts.extend(self.queued.drain(..));
        if texts.is_empty() {
            return;
        }
        if !self.input.trim().is_empty() {
            texts.push(std::mem::take(&mut self.input));
        }
        self.input = texts.join("\n");
        self.cursor = self.input.len();
        self.status_message = "Your unsent messages are back in the input box".into();
    }

    /// Empties the input box and returns what was in it, if anything.
    fn take_input(&mut self) -> Option<String> {
        let line = std::mem::take(&mut self.input).trim().to_string();
        self.cursor = 0;
        self.history_idx = None;
        self.draft = None;
        self.scroll_from_bottom = 0;
        if line.is_empty() {
            return None;
        }
        self.history.push(line.clone());
        Some(line)
    }

    /// What the keys do now, and what waits.
    fn input_hint(&self) -> String {
        let mut waiting = Vec::new();
        if !self.steering.is_empty() {
            waiting.push(format!("{} for the next step", self.steering.len()));
        }
        if !self.queued.is_empty() {
            waiting.push(format!("{} queued", self.queued.len()));
        }
        if let Some(model) = &self.next_model {
            waiting.push(format!("then {model}"));
        }
        let mut hint = String::new();
        if !self.suggestions().is_empty() {
            hint.push_str(" Tab: complete | Up/Down: choose ");
        } else if self.busy && !self.stopping {
            hint.push_str(" Enter: steer | Tab: queue | Esc: stop ");
        }
        if !waiting.is_empty() {
            hint.push_str(&format!("| {} ", waiting.join(", ")));
        }
        hint
    }

    /// Inserts at the cursor, which is a byte offset on a character boundary.
    pub fn insert_text(&mut self, text: &str) {
        self.input.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    pub fn cursor_left(&mut self) {
        if let Some(c) = self.input[..self.cursor].chars().next_back() {
            self.cursor -= c.len_utf8();
        }
    }

    pub fn cursor_right(&mut self) {
        if let Some(c) = self.input[self.cursor..].chars().next() {
            self.cursor += c.len_utf8();
        }
    }

    /// Where the line with the cursor starts and ends.
    fn current_line(&self) -> (usize, usize) {
        let (before, after) = self.input.split_at(self.cursor);
        let start = before.rfind('\n').map_or(0, |at| at + 1);
        let end = after
            .find('\n')
            .map_or(self.input.len(), |at| self.cursor + at);
        (start, end)
    }

    /// Moves the cursor to the line above or below. Returns whether there is one.
    fn cursor_line(&mut self, up: bool) -> bool {
        let (start, end) = self.current_line();
        let column = self.input[start..self.cursor].chars().count();
        let line = if up && start > 0 {
            let from = self.input[..start - 1].rfind('\n').map_or(0, |at| at + 1);
            from..start - 1
        } else if !up && end < self.input.len() {
            let rest = &self.input[end + 1..];
            end + 1..rest.find('\n').map_or(self.input.len(), |at| end + 1 + at)
        } else {
            return false;
        };
        let into = self.input[line.clone()].char_indices().nth(column);
        self.cursor = into.map_or(line.end, |(at, _)| line.start + at);
        true
    }

    /// The start of the word before the cursor, or the end of the one after it.
    fn word_edge(&self, forward: bool) -> usize {
        let is_word = |c: &char| c.is_alphanumeric() || *c == '_';
        let length = |chars: &mut dyn Iterator<Item = char>| {
            let mut chars = chars.peekable();
            let mut length = 0;
            while let Some(c) = chars.next_if(|c| !is_word(c)) {
                length += c.len_utf8();
            }
            while let Some(c) = chars.next_if(is_word) {
                length += c.len_utf8();
            }
            length
        };
        let (before, after) = self.input.split_at(self.cursor);
        if forward {
            self.cursor + length(&mut after.chars())
        } else {
            self.cursor - length(&mut before.chars().rev())
        }
    }

    fn remove(&mut self, from: usize, to: usize) {
        self.input.replace_range(from..to, "");
        self.cursor = from;
    }

    fn show_history(&mut self, back: bool) {
        let count = self.older.len() + self.history.len();
        let at = match (self.history_idx, back) {
            (None, true) if count > 0 => {
                self.draft = Some(self.input.clone());
                Some(count - 1)
            }
            (None, _) => return,
            (Some(at), true) => Some(at.saturating_sub(1)),
            (Some(at), false) => Some(at + 1).filter(|at| *at < count),
        };
        self.history_idx = at;
        self.input = match at {
            Some(at) => self.said().nth(at).cloned().unwrap_or_default(),
            None => self.draft.take().unwrap_or_default(),
        };
        self.cursor = self.input.len();
    }

    /// What the user wrote in this project, the latest last.
    fn said(&self) -> impl DoubleEndedIterator<Item = &String> {
        self.older.iter().chain(&self.history)
    }

    /// Reads the messages of the other sessions, which can take a moment if there are many.
    fn read_older(&mut self) {
        let (tx, rx) = mpsc::channel();
        let (root, id) = (self.workspace.clone(), self.session_id.clone());
        std::thread::spawn(move || {
            let _ = tx.send(Session::written_before(&root, &id));
        });
        self.older.clear();
        self.coming_older = Some(rx);
    }

    /// Takes the messages of the other sessions once they are there, and says whether they are.
    fn poll_older(&mut self) -> bool {
        let Some(Ok(older)) = self.coming_older.as_ref().map(Receiver::try_recv) else {
            return false;
        };
        self.coming_older = None;
        // The user can be looking at one of this session already.
        self.history_idx = self.history_idx.map(|at| at + older.len());
        self.older = older;
        true
    }

    /// The messages that have all the words of the search, the latest first and each once.
    fn recalled(&self) -> Vec<&String> {
        let words = self.recall.as_ref().map_or("", |recall| &recall.words);
        let words: Vec<String> = words.split_whitespace().map(str::to_lowercase).collect();
        let mut seen = std::collections::HashSet::new();
        let mut found: Vec<&String> = self.said().rev().collect();
        found.retain(|text| {
            let lower = text.to_lowercase();
            words.iter().all(|word| lower.contains(word)) && seen.insert(text.as_str())
        });
        found
    }

    fn render_recall(&self, f: &mut Frame, recall: &Recall) {
        let area = centered_rect(76, 70, f.area());
        f.render_widget(Clear, area);
        let parts = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(3), Constraint::Min(5)])
            .split(area);
        let words = Paragraph::new(format!("Search: {}", recall.words)).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow))
                .title(" Earlier messages (Up/Down + Enter, Esc to close) "),
        );
        f.render_widget(words, parts[0]);
        let found = self.recalled();
        let width = usize::from(area.width).saturating_sub(4);
        let rows = found.iter().enumerate().map(|(i, text)| {
            let is_chosen = i == recall.row;
            let mark = if is_chosen { "▶ " } else { "  " };
            let style = match is_chosen {
                true => Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
                false => Style::default(),
            };
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let row = status::fit(&text, width.saturating_sub(2));
            ListItem::new(format!("{mark}{row}")).style(style)
        });
        let title = match &self.coming_older {
            Some(_) => format!(" {} message(s), reading more ", found.len()),
            None => format!(" {} message(s) ", found.len()),
        };
        let list = List::new(rows.collect::<Vec<_>>())
            .block(Block::default().borders(Borders::ALL).title(title));
        self.render_list(f, list, recall.row, parts[1]);
    }

    /// The part of the text that a suggestion replaces: a command, or a file after `@`.
    fn unfinished_word(&self) -> Option<&str> {
        let before = &self.input[..self.cursor];
        let word = before.rsplit(char::is_whitespace).next()?;
        let is_command = word.starts_with('/') && word.len() == before.len();
        let after = self.input[self.cursor..].chars().next();
        let at_end = after.is_none_or(char::is_whitespace);
        (at_end && (is_command || word.starts_with('@'))).then_some(word)
    }

    /// How the unfinished word could go on, with an explanation of each.
    fn suggestions(&self) -> Vec<(String, String)> {
        let is_closed = self.closed_for.as_ref() == Some(&self.input);
        if !self.accepts_text() || self.history_idx.is_some() || is_closed {
            return Vec::new();
        }
        let Some(word) = self.unfinished_word() else {
            return Vec::new();
        };
        let wanted = word.to_lowercase();
        let mut found: Vec<(String, String)> = Vec::new();
        if let Some(wanted) = wanted.strip_prefix('@') {
            let mut files: Vec<_> = self
                .files
                .names
                .iter()
                .filter_map(|path| {
                    let lower = path.to_lowercase();
                    let name = lower.rsplit('/').next().unwrap_or(&lower);
                    let rank = match () {
                        _ if name.starts_with(wanted) => 0,
                        _ if lower.starts_with(wanted) => 1,
                        _ if lower.contains(wanted) => 2,
                        _ => return None,
                    };
                    Some((rank, path.len(), path))
                })
                .collect();
            files.sort();
            let files = files.into_iter().take(INPUT_ROWS);
            found.extend(files.map(|(_, _, path)| (format!("@{path}"), String::new())));
        } else {
            let own = COMMANDS.iter().map(|(name, what)| (*name, *what));
            let others = self.palette_entries.iter();
            let others = others.map(|e| (e.slash.as_str(), e.description.as_str()));
            for (name, what) in own.chain(others) {
                let is_new = found.iter().all(|(other, _)| other != name);
                if name.to_lowercase().starts_with(&wanted) && is_new {
                    found.push((name.to_string(), what.to_string()));
                }
            }
        }
        if found.len() == 1 && found[0].0 == word {
            found.clear();
        }
        found
    }

    /// Puts the chosen suggestion, or the first one, in place of the unfinished word.
    fn complete(&mut self) -> bool {
        let chosen = self.suggestion.take().unwrap_or(0);
        let Some((text, _)) = self.suggestions().into_iter().nth(chosen) else {
            return false;
        };
        let start = self.cursor - self.unfinished_word().map_or(0, str::len);
        self.remove(start, self.cursor);
        self.insert_text(&text);
        if !self.input[self.cursor..].starts_with(char::is_whitespace) {
            self.insert_text(" ");
        }
        true
    }

    /// Reads the names of the files while the user starts to type one. Returns whether they came.
    fn poll_files(&mut self) -> bool {
        const FRESH: Duration = Duration::from_secs(20);
        if let Some(names) = self.files.reading.as_ref().map(Receiver::try_recv) {
            let is_open = matches!(names, Err(mpsc::TryRecvError::Empty));
            if !is_open {
                self.files.reading = None;
                self.files.read = Some(Instant::now());
            }
            if let Ok(names) = names {
                self.files.names = names;
                return true;
            }
            return false;
        }
        let is_wanted = self.unfinished_word().is_some_and(|w| w.starts_with('@'));
        let is_fresh = self.files.read.is_some_and(|at| at.elapsed() < FRESH);
        if is_wanted && !is_fresh {
            let (tx, rx) = mpsc::channel();
            self.files.reading = Some(rx);
            let root = self.workspace.clone();
            std::thread::spawn(move || {
                let files = crate::tools::search_tools::walk_files(&root, false, false);
                let names = files.take(50_000).filter_map(|file| {
                    let path = file.path().strip_prefix(&root).ok()?;
                    Some(crate::paths::PathExt::slashed(path))
                });
                let _ = tx.send(names.collect());
            });
        }
        false
    }

    /// Stops, closes or clears one thing after the other. Only a second press leaves Kestrel.
    fn interrupt(&mut self) {
        if let Some(request) = self.pending_approval.take() {
            let _ = request.reply_tx.send(ApprovalDecision::Deny);
        }
        self.pending_question = None;
        let is_box_open = self.key_prompt.is_some()
            || self.show_model_picker
            || self.show_command_palette
            || self.recall.is_some();
        if is_box_open {
            self.key_prompt = None;
            self.show_model_picker = false;
            self.show_command_palette = false;
            self.recall = None;
        } else if self.busy && !self.stopping {
            self.stop_turn();
        } else if !self.input.is_empty() {
            // It can be brought back with Up.
            if let Some(line) = self.take_input() {
                self.status_message =
                    format!("Cleared. Up brings it back: {}", status::fit(&line, 30));
            }
        } else if self
            .quit_asked
            .is_some_and(|at| at.elapsed() < Duration::from_secs(3))
        {
            self.should_quit = true;
        } else {
            self.quit_asked = Some(Instant::now());
            self.status_message = "Press Ctrl+C again to quit".into();
        }
    }

    /// Puts a mark for an image into the text. It is sent with the text, if the mark is still there.
    pub fn attach(&mut self, name: &str, image: Result<ContentPart, String>) {
        match image {
            Ok(image) => {
                let mark = format!("[image {}: {name}]", self.images.len() + 1);
                self.insert_text(&format!("{mark} "));
                self.images.push((mark, image));
                self.status_message = "The image goes with your next message".into();
            }
            Err(why) => self.status_message = format!("{name} cannot be sent: {why}"),
        }
    }

    pub fn attach_file(&mut self, path: &Path) {
        let name = path.file_name().unwrap_or(path.as_os_str());
        let name = name.to_string_lossy().replace([']', '\n'], "_");
        let path = self.workspace.join(path);
        self.attach(&name, crate::images::from_file(&path));
    }

    /// The images whose marks are in a text.
    fn images_in(&self, line: &str) -> Vec<ContentPart> {
        let named = self.images.iter().filter(|(mark, _)| line.contains(mark));
        named.map(|(_, image)| image.clone()).collect()
    }

    pub fn backspace(&mut self) {
        let before = &self.input[..self.cursor];
        let mark = self.images.iter().find(|(m, _)| before.ends_with(m));
        if let Some(start) = mark.map(|(mark, _)| self.cursor - mark.len()) {
            self.input.replace_range(start..self.cursor, "");
            self.cursor = start;
            return;
        }
        let end = self.cursor;
        self.cursor_left();
        self.input.replace_range(self.cursor..end, "");
    }

    pub fn from_harness(
        harness: &AgentHarness,
        config: &HarnessConfig,
        show_thinking: bool,
    ) -> Self {
        let mut app = Self {
            active_model: harness.client.spec.canonical_id(),
            permission_mode: harness.policy.mode,
            workspace_display: harness.policy.canonical_root.display().to_string(),
            session_id: harness.session.id.clone(),
            show_thinking,
            busy: false,
            tick: 0,
            input: String::new(),
            cursor: 0,
            history: Vec::new(),
            older: Vec::new(),
            coming_older: None,
            history_idx: None,
            recall: None,
            chat: Vec::new(),
            streaming_text: String::new(),
            streaming_thinking: String::new(),
            show_commands: false,
            tools_log: Vec::new(),
            scroll_from_bottom: 0,
            total_in_tokens: harness.session.total_usage.input_tokens,
            total_out_tokens: harness.session.total_usage.output_tokens,
            total_cached_tokens: harness.session.total_usage.cached_tokens,
            total_cost_usd: harness.session.total_cost_usd,
            max_cost_usd: harness.config.max_cost_usd,
            no_color: crate::status::no_color(),
            is_light: false,
            copy: crate::clipboard::copy,
            watch: Watch::new(harness),
            running_bg_tasks: harness.tasks.running_count(),
            activity: None,
            status_message: "Ready — F2: Models | F3: Commands | Ctrl+C twice: Quit | F4: Thinking"
                .into(),
            show_model_picker: false,
            model_filter: String::new(),
            model_picker_idx: 0,
            catalog: config.all_models(),
            show_command_palette: false,
            command_filter: String::new(),
            command_picker_idx: 0,
            palette_entries: Self::build_palette_entries(harness),
            pending_approval: None,
            pending_question: None,
            approval_scroll: Default::default(),
            list_offset: Default::default(),
            turn_start: 0,
            key_prompt: None,
            should_quit: false,
            steering: Vec::new(),
            queued: VecDeque::new(),
            next_model: None,
            stopping: false,
            control: harness.control.clone(),
            last_typed: None,
            images: Vec::new(),
            workspace: harness.policy.canonical_root.clone(),
            draft: None,
            suggestion: None,
            closed_for: None,
            files: Default::default(),
            quit_asked: None,
            turn_started: None,
            ring: false,
            tell: None,
            open_editor: false,
            runs_own: false,
            wrapped: Default::default(),
            max_scroll: Default::default(),
        };
        app.chat.push(ChatEntry::System(format!(
            "Kestrel TUI — model={} mode={}. Type a prompt, /commands, or press F3 for Skills & Commands.",
            app.active_model,
            app.permission_mode.as_str()
        )));
        let runs_unasked = harness.policy.mode == PermissionMode::WorkspaceWrite;
        let note = crate::sandbox::missing_note(harness.policy.sandbox_mode);
        if let Some(note) = note.filter(|_| runs_unasked) {
            app.chat.push(ChatEntry::System(note.into()));
        }
        // What was printed before is out of sight now.
        for note in &harness.notes {
            app.chat.push(ChatEntry::System(note.clone()));
        }
        for problem in &config.unknown_settings {
            let note = format!("Unknown setting in {problem}");
            app.chat.push(ChatEntry::System(note));
        }
        for problem in &config.file_problems {
            app.chat
                .push(ChatEntry::System(format!("Warning: {problem}")));
        }
        if !config.ignored_workspace_settings.is_empty() {
            app.chat.push(ChatEntry::System(format!(
                "{} setting(s) of this project are off until you have read them (`kestrel trust --list`) and run `kestrel trust`.",
                config.ignored_workspace_settings.len()
            )));
        }
        app.show_earlier(&harness.session);
        app
    }

    /// Shows the conversation of a session that goes on.
    fn show_earlier(&mut self, session: &Session) {
        let earlier = session.transcript();
        if earlier.is_empty() {
            return;
        }
        for said in earlier {
            self.chat.push(match said {
                Said::User(text) => {
                    self.history.push(text.clone());
                    ChatEntry::User(text)
                }
                Said::Assistant(text) => ChatEntry::Assistant(text),
                Said::Summarized => {
                    ChatEntry::System("Older messages were summarized for the model.".into())
                }
            });
        }
        self.chat.push(ChatEntry::System(
            "This session goes on from here. PgUp shows more of it.".into(),
        ));
    }

    /// Lists the messages to go back to, or goes back to one, which is then in the input box.
    fn rewind(&mut self, harness: &mut AgentHarness, arg: &str) {
        let said = match crate::session_commands::rewind(harness, arg) {
            Ok((said, None)) => ChatEntry::System(said),
            Ok((said, Some(text))) => {
                self.show_session(harness);
                self.history.push(text.clone());
                self.input = text;
                self.cursor = self.input.len();
                ChatEntry::System(format!(
                    "{said}\nIt is in the input box, to change and send."
                ))
            }
            Err(e) => ChatEntry::Error(format!("{e:#}")),
        };
        self.chat.push(said);
    }

    /// Shows another session of this project instead of this one.
    fn change_session(&mut self, harness: &mut AgentHarness, choice: &str) -> Result<()> {
        harness.change_session(choice)?;
        self.show_session(harness);
        Ok(())
    }

    fn show_session(&mut self, harness: &AgentHarness) {
        self.chat.clear();
        self.tools_log.clear();
        self.history.clear();
        self.session_id = harness.session.id.clone();
        self.total_in_tokens = harness.session.total_usage.input_tokens;
        self.total_out_tokens = harness.session.total_usage.output_tokens;
        self.total_cost_usd = harness.session.total_cost_usd;
        self.show_earlier(&harness.session);
        self.read_older();
    }

    /// Puts what was written in the editor into the input box.
    fn take_edited(&mut self, written: Result<String>) {
        match written {
            Ok(text) => {
                self.input = text;
                self.cursor = self.input.len();
                self.history_idx = None;
            }
            Err(e) => self.chat.push(ChatEntry::Error(format!("{e:#}"))),
        }
    }

    /// Notes that a turn ended with this reply, which was usually shown already while it came in.
    pub fn finish_turn(&mut self, reply: String) {
        self.finish_streaming();
        let letters = |text: &str| -> String { text.split_whitespace().collect() };
        let this_turn = self.chat.get(self.turn_start..).unwrap_or(&self.chat);
        let shown: String = this_turn
            .iter()
            .filter_map(|entry| match entry {
                ChatEntry::Assistant(text) => Some(letters(text)),
                _ => None,
            })
            .collect();
        if !shown.contains(&letters(&reply)) {
            self.chat.push(ChatEntry::Assistant(reply));
        }
    }

    /// Draws a list so that the selected row is always in sight.
    fn render_list(&self, f: &mut Frame, list: List, selected: usize, area: Rect) {
        let mut state = ListState::default()
            .with_offset(self.list_offset.get())
            .with_selected(Some(selected));
        f.render_stateful_widget(list, area, &mut state);
        self.list_offset.set(state.offset());
    }

    pub fn build_palette_entries(harness: &AgentHarness) -> Vec<PaletteEntry> {
        let mut out = Vec::new();
        for c in harness.commands.list() {
            out.push(PaletteEntry {
                slash: format!("/{}", c.name),
                kind: "cmd".into(),
                source: c.source.label(),
                description: c.description.clone(),
            });
        }
        for s in harness.skills.list() {
            out.push(PaletteEntry {
                slash: format!("/{}", s.meta.name),
                kind: "skill".into(),
                source: s.source.label(),
                description: s.meta.description.clone(),
            });
        }
        out
    }

    pub fn filtered_palette(&self) -> Vec<&PaletteEntry> {
        let q = self.command_filter.trim().to_ascii_lowercase();
        if q.is_empty() {
            return self.palette_entries.iter().collect();
        }
        self.palette_entries
            .iter()
            .filter(|e| {
                e.slash.to_ascii_lowercase().contains(&q)
                    || e.kind.to_ascii_lowercase().contains(&q)
                    || e.source.to_ascii_lowercase().contains(&q)
                    || e.description.to_ascii_lowercase().contains(&q)
            })
            .collect()
    }

    pub fn filtered_models(&self) -> Vec<&CatalogItem> {
        let q = self.model_filter.trim().to_ascii_lowercase();
        if q.is_empty() {
            return self.catalog.iter().collect();
        }
        self.catalog
            .iter()
            .filter(|m| {
                m.spec.to_ascii_lowercase().contains(&q)
                    || m.family.to_ascii_lowercase().contains(&q)
                    || m.notes.to_ascii_lowercase().contains(&q)
                    || m.alias
                        .as_deref()
                        .is_some_and(|a| a.to_ascii_lowercase().contains(&q))
            })
            .collect()
    }

    pub fn ingest_event(&mut self, ev: HarnessEvent) {
        match ev {
            HarnessEvent::StepStarted {
                step,
                max_steps,
                model,
            } => {
                // What the model said before its tool calls is not a part of its answer.
                self.finish_streaming();
                self.status_message = format!("step {step}/{max_steps} on {model}");
            }
            HarnessEvent::RetryScheduled {
                wait_ms, reason, ..
            } => {
                let wait = Duration::from_millis(wait_ms);
                let when = match status::seconds(wait) {
                    time if time.is_empty() => "now".to_string(),
                    time => format!("in{time}"),
                };
                self.chat
                    .push(ChatEntry::System(format!("Trying again {when}: {reason}")));
                self.activity = Some((format!("Trying again {when}"), Instant::now()));
            }
            HarnessEvent::ReplyDiscarded => {
                self.streaming_text.clear();
                self.streaming_thinking.clear();
            }
            HarnessEvent::Status { activity, detail } => {
                // It says "Answering" too, because the text may be out of sight.
                let label = match activity {
                    Activity::Answering => Some("Answering".to_string()),
                    _ => activity.label(&detail),
                };
                self.activity = label.map(|label| (label, Instant::now()));
            }
            HarnessEvent::TextDelta(t) => {
                self.streaming_text.push_str(&t);
            }
            HarnessEvent::ThinkingDelta(th) => {
                self.streaming_thinking.push_str(&th);
            }
            HarnessEvent::ToolCallRequested {
                id,
                name,
                arguments,
            } => {
                let preview = serde_json::to_string(&arguments).unwrap_or_default();
                let short = if preview.chars().count() > 64 {
                    format!("{}...", preview.chars().take(64).collect::<String>())
                } else {
                    preview
                };
                if let Some(command) = CommandEntry::new(None, id, &name, &arguments) {
                    // What the model said comes before what it did.
                    self.finish_streaming();
                    self.chat.push(ChatEntry::Command(command));
                }
                self.tools_log.push(ToolLogEntry {
                    name,
                    status: "run".into(),
                    detail: short,
                    result: String::new(),
                    is_error: false,
                });
            }
            HarnessEvent::ToolCallCompleted {
                id,
                name,
                is_error,
                preview,
                output,
                duration_ms,
            } => {
                self.command_ended(None, &id, is_error, duration_ms, &output);
                let tag = if is_error {
                    format!("err {duration_ms}ms")
                } else {
                    format!("ok {duration_ms}ms")
                };
                let first = preview.lines().next().unwrap_or("");
                let result = first.chars().take(72).collect();
                let running = self.tools_log.iter_mut().rev();
                let mut running = running.filter(|t| t.name == name && t.status == "run");
                if let Some(last) = running.next() {
                    last.status = tag;
                    last.is_error = is_error;
                    last.result = result;
                } else {
                    self.tools_log.push(ToolLogEntry {
                        name,
                        status: tag,
                        detail: String::new(),
                        result,
                        is_error,
                    });
                }
            }
            HarnessEvent::Notice { text } => {
                self.finish_streaming();
                self.chat.push(ChatEntry::System(format!("Note: {text}")));
            }
            HarnessEvent::FallbackActivated { reason } => {
                self.chat.push(ChatEntry::System(format!(
                    "Tool fallback activated: {reason}"
                )));
            }
            HarnessEvent::ModelFailover { from, to, reason } => {
                self.active_model = to.clone();
                self.chat.push(ChatEntry::System(format!(
                    "Failover: {from} -> {to} ({reason})"
                )));
            }
            HarnessEvent::ContextCompacted {
                before_est_tokens,
                after_est_tokens,
            } => {
                self.chat.push(ChatEntry::System(format!(
                    "Context compacted: ~{before_est_tokens} -> ~{after_est_tokens} tokens."
                )));
            }
            HarnessEvent::EditsChecked { passed, report } => {
                self.finish_streaming();
                self.chat.push(ChatEntry::System(if passed {
                    "Edited code passes its checks.".into()
                } else {
                    format!("Checks found problems in the edited code:\n{report}")
                }));
            }
            HarnessEvent::Steered { text } => {
                if let Some(at) = self.steering.iter().position(|waiting| *waiting == text) {
                    self.steering.remove(at);
                }
                self.finish_streaming();
                self.chat.push(ChatEntry::User(text));
            }
            HarnessEvent::SteeringBlocked { reason } => {
                self.steering.clear();
                self.chat.push(ChatEntry::Error(format!(
                    "Your message was blocked: {reason}"
                )));
            }
            HarnessEvent::TurnStopped => {
                self.finish_streaming();
                self.chat.push(ChatEntry::System("Stopped.".into()));
            }
            HarnessEvent::TurnFinished { steps, usage, .. } => {
                self.activity = None;
                self.finish_streaming();
                // The usage is that of the whole session.
                let added_in = usage.input_tokens.saturating_sub(self.total_in_tokens);
                let added_out = usage.output_tokens.saturating_sub(self.total_out_tokens);
                self.total_in_tokens = usage.input_tokens;
                self.total_out_tokens = usage.output_tokens;
                self.status_message =
                    format!("Done ({steps} step(s), +{added_in} in / +{added_out} out tokens)");
            }
            HarnessEvent::Subagent { id, role, event } => match *event {
                HarnessEvent::ToolCallRequested {
                    id: call_id,
                    name,
                    arguments,
                } => {
                    self.status_message = format!("{role}: {name}...");
                    let agent = Some((id, role));
                    if let Some(command) = CommandEntry::new(agent, call_id, &name, &arguments) {
                        self.chat.push(ChatEntry::Command(command));
                    }
                }
                event => {
                    if let HarnessEvent::ToolCallCompleted {
                        id: call_id,
                        is_error,
                        output,
                        duration_ms,
                        ..
                    } = &event
                    {
                        self.command_ended(Some(id), call_id, *is_error, *duration_ms, output);
                    }
                    if let Some(detail) = event.summary() {
                        self.tools_log.push(ToolLogEntry {
                            name: role,
                            status: "agent".into(),
                            detail: detail.chars().take(72).collect(),
                            result: String::new(),
                            is_error: matches!(event, HarnessEvent::ToolCallCompleted { .. }),
                        });
                    }
                }
            },
            _ => {}
        }
    }

    /// Adds the result to the command that is running with this id.
    fn command_ended(
        &mut self,
        agent: Option<u64>,
        call_id: &str,
        is_error: bool,
        duration_ms: u64,
        output: &str,
    ) {
        // Some providers use the same ids again in later replies.
        let commands = self.chat.iter_mut().rev().filter_map(|entry| match entry {
            ChatEntry::Command(command) => Some(command),
            _ => None,
        });
        let is_it = |c: &&mut CommandEntry| {
            c.result.is_none()
                && c.call_id == call_id
                && c.agent.as_ref().map(|(id, _)| *id) == agent
        };
        if let Some(command) = commands.into_iter().find(is_it) {
            command.result = Some(CommandResult {
                is_error,
                duration: Duration::from_millis(duration_ms),
                // A program that draws its progress goes back to the start of the line for that.
                output: crate::policy::visible(
                    &output.trim_end().replace("\r\n", "\n").replace('\r', "\n"),
                ),
            });
        }
    }

    fn finish_streaming(&mut self) {
        if !self.streaming_thinking.is_empty() {
            let thinking = std::mem::take(&mut self.streaming_thinking);
            self.chat.push(ChatEntry::Thinking(thinking));
        }
        if !self.streaming_text.is_empty() {
            let text = std::mem::take(&mut self.streaming_text);
            self.chat.push(ChatEntry::Assistant(text));
        }
    }

    /// Moves through the text of what is to be approved.
    /// Answers the question that is open. Without an answer, the model has to go on by itself.
    fn answer_question(&mut self, answer: Option<String>) {
        let Some(open) = self.pending_question.take() else {
            return;
        };
        self.finish_streaming();
        self.chat.push(ChatEntry::System(format!(
            "{}\nYour answer: {}",
            open.request.question.text,
            answer.as_deref().unwrap_or("none")
        )));
        self.status_message = "The model goes on".into();
        let _ = open.request.reply_tx.send(answer);
    }

    fn render_question(&self, f: &mut Frame, open: &OpenQuestion) {
        let screen = f.area();
        let width = (screen.width * 4 / 5).clamp(40.min(screen.width), 110);
        let inner = usize::from(width.saturating_sub(2)).max(1);
        let question = &open.request.question;
        let mut lines: Vec<Line> = question
            .text
            .replace('\t', "    ")
            .split('\n')
            .flat_map(|line| wrap_exactly(line, inner))
            .map(Line::raw)
            .collect();
        lines.push(Line::raw(""));
        let own = match open.own.is_empty() && open.row < question.options.len() {
            true => "Type your own answer".to_string(),
            false => format!("{}_", open.own),
        };
        let options = question.options.iter().enumerate();
        let mut rows: Vec<String> = options
            .map(|(n, option)| match question.is_typed {
                true => option.clone(),
                false => format!("{}. {option}", question.key(n)),
            })
            .collect();
        rows.push(own);
        let mut chosen = 0;
        for (n, row) in rows.iter().enumerate() {
            let is_chosen = n == open.row;
            let (mark, style) = match is_chosen {
                true => {
                    let style = Style::default().fg(Color::Cyan);
                    ("> ", style.add_modifier(Modifier::BOLD))
                }
                false => ("  ", Style::default()),
            };
            for (part, text) in wrap_exactly(row, inner.saturating_sub(2).max(1))
                .into_iter()
                .enumerate()
            {
                let mark = if part == 0 { mark } else { "  " };
                lines.push(Line::styled(format!("{mark}{text}"), style));
            }
            if is_chosen {
                chosen = lines.len();
            }
        }
        // Keeps the chosen row in view if there is no room for all of it.
        let height = (lines.len() as u16 + 3).min(screen.height);
        let room = usize::from(height.saturating_sub(3)).max(1);
        let from = chosen.saturating_sub(room);
        let mut shown: Vec<Line> = lines.into_iter().skip(from).take(room).collect();
        shown.push(Line::styled(
            "[Up/Down] choose  [Enter] answer  [Esc] no answer",
            Style::default().fg(Color::Yellow),
        ));
        let area = Rect {
            x: screen.x + (screen.width - width) / 2,
            y: screen.y + (screen.height - height) / 2,
            width,
            height,
        };
        f.render_widget(Clear, area);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Yellow))
            .title(match question.server {
                Some(_) => " An MCP server asks ",
                None => " The model asks ",
            });
        f.render_widget(Paragraph::new(shown).block(block), area);
    }

    pub fn scroll_approval(&mut self, lines: isize) {
        let from = self.approval_scroll.get();
        self.approval_scroll.set(from.saturating_add_signed(lines));
    }

    /// Draws the suggestions right above the input box.
    fn render_suggestions(&self, f: &mut Frame, input: Rect) {
        let found = self.suggestions();
        if found.is_empty() {
            return;
        }
        let rows = found.len().min(INPUT_ROWS).min(input.y as usize);
        let area = Rect {
            x: input.x + 1,
            y: input.y - rows as u16,
            width: input.width.saturating_sub(2).min(90),
            height: rows as u16,
        };
        f.render_widget(Clear, area);
        let items: Vec<ListItem> = found
            .iter()
            .enumerate()
            .map(|(i, (text, what))| {
                let chosen = Some(i) == self.suggestion;
                let style = if chosen {
                    Style::default().fg(Color::Black).bg(Color::Cyan)
                } else {
                    Style::default().fg(Color::White).bg(Color::DarkGray)
                };
                let what = crate::policy::visible(what);
                let what = what.lines().next().unwrap_or_default();
                ListItem::new(format!(" {text:<14} {what}")).style(style)
            })
            .collect();
        let mut state = ListState::default().with_selected(self.suggestion);
        f.render_stateful_widget(List::new(items), area, &mut state);
    }

    pub fn render(&self, f: &mut Frame) {
        self.render_colored(f);
        if self.no_color {
            for cell in &mut f.buffer_mut().content {
                // What stood out by its background still has to.
                if cell.bg != Color::Reset {
                    cell.modifier.insert(Modifier::REVERSED);
                }
                (cell.fg, cell.bg) = (Color::Reset, Color::Reset);
            }
            return;
        }
        let theme = crate::theme::chosen().on(self.is_light);
        if theme != Theme::Dark {
            for cell in &mut f.buffer_mut().content {
                (cell.fg, cell.bg) = theme.cell(cell.fg, cell.bg);
            }
        }
    }

    fn render_colored(&self, f: &mut Frame) {
        let is_narrow = f.area().width < 100;
        // Two columns for the frame, two for the mark at the start.
        let input_w = f.area().width.saturating_sub(4) as usize;
        let (input_rows, (cursor_row, cursor_col)) = input_rows(&self.input, self.cursor, input_w);
        let input_h = input_rows.len().min(INPUT_ROWS);
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(8),
                Constraint::Length(input_h as u16 + 2),
            ])
            .split(f.area());

        // 1. Header bar
        let spinner = if self.busy {
            const FRAMES: [&str; 4] = ["|", "/", "-", "\\"];
            format!(" [BUSY {}]", FRAMES[self.tick % FRAMES.len()])
        } else {
            " [IDLE]".to_string()
        };
        let cached = match self.total_in_tokens {
            0 => 0,
            all => 100 * self.total_cached_tokens / all,
        };
        let limit = self
            .max_cost_usd
            .map(|limit| format!(" of {}", crate::config::usd(limit)));
        let limit = limit.unwrap_or_default();
        let used = if is_narrow {
            format!("  |  ${:.4}{limit}", self.total_cost_usd)
        } else {
            let cached = match cached {
                0 => String::new(),
                share => format!(", {share}% cached"),
            };
            format!(
                "  |  tok:{}in/{}out (${:.4}{limit}{cached})",
                self.total_in_tokens, self.total_out_tokens, self.total_cost_usd
            )
        };
        let header_line = Line::from(vec![
            Span::styled(
                if is_narrow {
                    " KESTREL "
                } else {
                    " KESTREL TUI "
                },
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled(
                &self.active_model,
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  |  perm:"),
            Span::styled(
                self.permission_mode.as_str(),
                Style::default().fg(Color::Magenta),
            ),
            Span::raw(used),
            if self.running_bg_tasks > 0 {
                Span::styled(
                    format!("  |  bg:{}", self.running_bg_tasks),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                Span::raw("")
            },
            Span::styled(spinner, Style::default().fg(Color::Cyan)),
        ]);
        let header = Paragraph::new(header_line).block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" Session {} ", self.session_id)),
        );
        f.render_widget(header, chunks[0]);

        // 2. Main split: Chat (68%) | Right sidebar (32%)
        let main_cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints(match is_narrow {
                // The conversation shows the commands too, so nothing is lost without the sidebar.
                true => [Constraint::Percentage(100), Constraint::Percentage(0)],
                false => [Constraint::Percentage(68), Constraint::Percentage(32)],
            })
            .split(chunks[1]);

        let visible_h = main_cols[0].height.saturating_sub(2) as usize;
        let inner_w = main_cols[0].width.saturating_sub(2) as usize;
        // Wrapped here rather than by the widget: scrolling to the end needs the real row count.
        let mut wrapped = self.wrapped.borrow_mut();
        let shown = Shown {
            thinking: self.show_thinking,
            commands: self.show_commands,
        };
        wrapped.update(&self.chat, inner_w, shown);
        let mut coming = Vec::new();
        if self.show_thinking {
            coming = thinking_lines(&self.streaming_thinking, false);
        }
        let mut coming: Vec<Line> = coming
            .into_iter()
            .flat_map(|line| wrap_line(line, inner_w))
            .collect();
        let style = Style::default().fg(Color::Green);
        coming.extend(crate::markdown::rows(&self.streaming_text, inner_w, style));
        let count = wrapped.rows().count() + coming.len();
        let max_scroll = count.saturating_sub(visible_h);
        self.max_scroll.set(max_scroll);
        let first = max_scroll.saturating_sub(self.scroll_from_bottom as usize);
        let visible = wrapped.rows().chain(&coming).skip(first).take(visible_h);
        let visible: Vec<Line> = visible.cloned().collect();
        let chat_widget = Paragraph::new(visible).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Conversation (PgUp/PgDn scroll) "),
        );
        f.render_widget(chat_widget, main_cols[0]);

        // Right sidebar: Tool/CodeMode Activity + Quick Help
        let right_rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(68), Constraint::Percentage(32)])
            .split(main_cols[1]);

        let tool_items: Vec<ListItem> = self
            .tools_log
            .iter()
            .rev()
            .take(30)
            .map(|t| {
                let color = if t.is_error {
                    Color::Red
                } else if t.status == "run" {
                    Color::Yellow
                } else {
                    Color::Green
                };
                let mut lines = vec![Line::from(vec![
                    Span::styled(format!("[{}] ", t.status), Style::default().fg(color)),
                    Span::styled(&t.name, Style::default().add_modifier(Modifier::BOLD)),
                ])];
                let gray = Style::default().fg(Color::DarkGray);
                let details = [("  ", &t.detail), ("  -> ", &t.result)];
                let details = details.into_iter().filter(|(_, text)| !text.is_empty());
                lines.extend(
                    details.map(|(start, text)| Line::styled(format!("{start}{text}"), gray)),
                );
                ListItem::new(lines)
            })
            .collect();
        let tools_widget = List::new(tool_items).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Code Mode & Tools "),
        );
        if !is_narrow {
            f.render_widget(tools_widget, right_rows[0]);
        }

        let info_lines = vec![
            Line::from(format!(
                "Thinking:  {} (F4)",
                if self.show_thinking {
                    "shown"
                } else {
                    "hidden"
                }
            )),
            Line::from("F2 / Ctrl+P : Model Picker"),
            Line::from("F3 / Ctrl+K : Skills & Commands"),
            Line::from("Ctrl+O : Commands in full"),
            Line::from("Ctrl+R : Earlier messages"),
            Line::from("Ctrl+V / /image : Attach an image"),
            Line::from("/undo /quit : Undo / Exit"),
            Line::from(format!("Workspace: {}", self.workspace_display)),
        ];
        let info_widget = Paragraph::new(info_lines)
            .wrap(Wrap { trim: false })
            .block(Block::default().borders(Borders::ALL).title(" Controls "));
        if !is_narrow {
            f.render_widget(info_widget, right_rows[1]);
        }

        // 3. Bottom input bar
        let input_title = match self.activity.as_ref().filter(|_| self.busy) {
            Some((label, since)) => format!(
                " {}…{} · {} ",
                status::fit(label, 60),
                status::seconds(since.elapsed()),
                self.status_message
            ),
            None => format!(" {} ", self.status_message),
        };
        // Scrolls so that the cursor stays in sight in long input.
        let first = (cursor_row + 1).saturating_sub(input_h);
        let shown = input_rows.iter().enumerate().skip(first).take(input_h);
        let shown: Vec<Line> = shown
            .map(|(i, row)| Line::raw(format!("{}{row}", if i == 0 { "> " } else { "  " })))
            .collect();
        let input_widget = Paragraph::new(shown).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan))
                .title(input_title)
                .title_bottom(self.input_hint()),
        );
        f.render_widget(input_widget, chunks[2]);

        if !self.show_model_picker {
            let cx = chunks[2].x + 3 + cursor_col as u16;
            let cy = chunks[2].y + 1 + (cursor_row - first) as u16;
            if cx < chunks[2].right() && cy < chunks[2].bottom() {
                f.set_cursor_position((cx, cy));
            }
        }
        self.render_suggestions(f, chunks[2]);

        // 4. Optional Model Picker modal overlay
        if self.show_model_picker {
            let area = centered_rect(76, 70, f.area());
            f.render_widget(Clear, area);
            let modal_chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(3), Constraint::Min(5)])
                .split(area);

            let filter_bar = Paragraph::new(format!("Filter: {}", self.model_filter)).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Yellow))
                    .title(" Select Model (Up/Down + Enter, Esc to close) "),
            );
            f.render_widget(filter_bar, modal_chunks[0]);

            let filtered = self.filtered_models();
            let list_items: Vec<ListItem> = filtered
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    let label = match &item.alias {
                        Some(a) => format!("{a} -> {}", item.spec),
                        None => item.spec.clone(),
                    };
                    let selected = i == self.model_picker_idx;
                    let prefix = if selected { "▶ " } else { "  " };
                    let style = if selected {
                        Style::default()
                            .fg(Color::Black)
                            .bg(Color::Cyan)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    };
                    ListItem::new(Line::from(Span::styled(
                        format!("{prefix}{:<44} {:<16} {}", label, item.family, item.notes),
                        style,
                    )))
                })
                .collect();
            let list_widget = List::new(list_items).block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" {} model(s) ", filtered.len())),
            );
            self.render_list(f, list_widget, self.model_picker_idx, modal_chunks[1]);
        }

        if let Some(recall) = &self.recall {
            self.render_recall(f, recall);
        }

        if let Some(p) = &self.key_prompt {
            let area = centered_rect(76, 40, f.area());
            f.render_widget(Clear, area);
            let typed = match p.input.chars().count() {
                0 => String::new(),
                n => format!("({n} characters entered)"),
            };
            let body = format!("{typed}\n\n{}\n\nFor {}", p.message, p.base_url);
            let title = format!(" API key for {} ", p.provider);
            let widget = Paragraph::new(body).wrap(Wrap { trim: false }).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Yellow))
                    .title(title),
            );
            f.render_widget(widget, area);
        }

        if self.show_command_palette {
            let area = centered_rect(76, 68, f.area());
            f.render_widget(Clear, area);
            let modal_chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(3), Constraint::Min(6)])
                .split(area);

            let filter_box = Paragraph::new(format!("Filter: {}", self.command_filter)).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Magenta))
                    .title(
                        " Skills & Commands Palette (F3 / Ctrl+K | Enter: Insert | Esc: Close) ",
                    ),
            );
            f.render_widget(filter_box, modal_chunks[0]);

            let filtered = self.filtered_palette();
            let items: Vec<ListItem> = filtered
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    let style = if i == self.command_picker_idx {
                        Style::default()
                            .fg(Color::Black)
                            .bg(Color::Magenta)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    };
                    let row = format!(
                        "{:<22} [{:<5} | {:<18}] {}",
                        e.slash, e.kind, e.source, e.description
                    );
                    ListItem::new(Line::from(Span::styled(row, style)))
                })
                .collect();
            let list_widget = List::new(items).block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" {} skill(s) & command(s) ", filtered.len())),
            );
            self.render_list(f, list_widget, self.command_picker_idx, modal_chunks[1]);
        }

        if let Some(ref req) = self.pending_approval {
            let screen = f.area();
            let width = (screen.width * 4 / 5).clamp(40.min(screen.width), 110);
            let inner = usize::from(width.saturating_sub(2)).max(1);
            let text: Vec<String> = req
                .action_summary
                .replace('\t', "    ")
                .split('\n')
                .flat_map(|line| wrap_exactly(line, inner))
                .collect();
            let mut choices = vec![
                ("[y] Allow once".to_string(), Color::Green),
                (
                    format!(
                        "[a] Allow {} for this session",
                        ChannelApprovalHandler::always_label(&req.action_summary)
                    ),
                    Color::Cyan,
                ),
                ("[n / Esc] Deny".to_string(), Color::Red),
            ];
            if let Some(label) = ChannelApprovalHandler::save_label(&req.action_summary) {
                let label = format!("[s] Allow {label} from now on");
                choices.insert(2, (label, Color::Cyan));
            }
            // The choices always show. The text scrolls if there is no room for all of it.
            let others = choices.len() as u16 + 4;
            let room = usize::from(screen.height.saturating_sub(others)).max(1);
            let rows = text.len().min(room);
            let last = text.len() - rows;
            let from = self.approval_scroll.get().min(last);
            self.approval_scroll.set(from);
            let height = (rows as u16 + others).min(screen.height);
            let area = Rect {
                x: screen.x + (screen.width - width) / 2,
                y: screen.y + (screen.height - height) / 2,
                width,
                height,
            };
            f.render_widget(Clear, area);
            let mut lines: Vec<Line> = text[from..from + rows]
                .iter()
                .map(|line| Line::raw(line.clone()))
                .collect();
            lines.push(if last > 0 {
                Line::styled(
                    format!(
                        "[Up/Down] lines {}-{} of {}",
                        from + 1,
                        from + rows,
                        text.len()
                    ),
                    Style::default().fg(Color::Yellow),
                )
            } else {
                Line::from("")
            });
            lines.extend(choices.into_iter().map(|(label, color)| {
                let style = Style::default().fg(color).add_modifier(Modifier::BOLD);
                Line::styled(label, style)
            }));
            let popup = Paragraph::new(lines).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Yellow))
                    .title(" Kestrel asks: allow this? "),
            );
            f.render_widget(popup, area);
        } else if let Some(open) = &self.pending_question {
            self.render_question(f, open);
        }
    }
}

/// The row of a list with `len` rows that a key leads to.
fn moved(row: usize, key: KeyCode, len: usize) -> usize {
    let to = match key {
        KeyCode::Up => row.saturating_sub(1),
        KeyCode::PageUp => row.saturating_sub(10),
        KeyCode::Down => row + 1,
        _ => row + 10,
    };
    to.min(len.saturating_sub(1))
}

/// Cuts a line into rows of at most `width` columns, without leaving anything out.
fn wrap_exactly(line: &str, width: usize) -> Vec<String> {
    let mut rows = vec![String::new()];
    let mut used = 0;
    for c in line.chars() {
        let wide = Span::raw(c.to_string()).width();
        if used + wide > width {
            rows.push(String::new());
            used = 0;
        }
        used += wide;
        rows.last_mut().expect("there is a row").push(c);
    }
    rows
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let vert = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vert[1])[1]
}

/// The text as rows of at most `width` columns, with the row and column of the cursor.
fn input_rows(text: &str, cursor: usize, width: usize) -> (Vec<String>, (usize, usize)) {
    let width = width.max(2);
    let mut rows = vec![String::new()];
    let mut used = 0;
    let mut at = (0, 0);
    let mut buf = [0u8; 4];
    for (i, c) in text.char_indices() {
        let c = if c == '\t' { ' ' } else { c };
        let wide = match c {
            '\n' => 0,
            _ => Span::raw(&*c.encode_utf8(&mut buf)).width(),
        };
        if used + wide > width {
            rows.push(String::new());
            used = 0;
        }
        if i == cursor {
            at = (rows.len() - 1, used);
        }
        if c == '\n' {
            rows.push(String::new());
            used = 0;
        } else {
            rows.last_mut().expect("there is a row").push(c);
            used += wide;
        }
    }
    if cursor >= text.len() {
        if used == width {
            rows.push(String::new());
            used = 0;
        }
        at = (rows.len() - 1, used);
    }
    (rows, at)
}

/// Splits a single-style line into rows of at most `width` columns, preferably at spaces.
fn wrap_line(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    if width == 0 || line.width() <= width || line.spans.len() != 1 {
        return vec![line];
    }
    let style = line.style.patch(line.spans[0].style);
    let text = line.spans[0].content.to_string();
    let mut rows = Vec::new();
    let mut start = 0;
    let mut used = 0;
    let mut last_space = None;
    let mut buf = [0u8; 4];
    for (i, c) in text.char_indices() {
        let w = Span::raw(&*c.encode_utf8(&mut buf)).width();
        if used + w > width && i > start {
            let cut = last_space.filter(|s| *s > start).unwrap_or(i);
            rows.push(Line::styled(text[start..cut].to_string(), style));
            start = cut;
            used = Span::raw(&text[start..i]).width();
            last_space = None;
        }
        used += w;
        if c == ' ' {
            last_space = Some(i + 1);
        }
    }
    rows.push(Line::styled(text[start..].to_string(), style));
    rows
}

fn take_terminal() -> Result<()> {
    enable_raw_mode()?;
    execute!(
        io::stdout(),
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableFocusChange
    )?;
    Ok(())
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(
        io::stdout(),
        DisableFocusChange,
        DisableBracketedPaste,
        LeaveAlternateScreen,
        crossterm::cursor::Show
    );
}

/// Gives the user their terminal back however the TUI ends.
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

/// Launches the full-screen interactive `ratatui` + `crossterm` TUI.
pub fn run_tui(
    harness: AgentHarness,
    config: &mut HarnessConfig,
    show_thinking: bool,
) -> Result<()> {
    let ui_thread = std::thread::current().id();
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Leave the alternate screen first, or the message would vanish with it. Panics on worker
        // threads are reported in the conversation instead.
        if std::thread::current().id() == ui_thread {
            restore_terminal();
            previous_hook(info);
        }
    }));

    let _guard = TerminalGuard;
    take_terminal()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;

    let res = run_tui_loop(&mut terminal, harness, config, show_thinking);
    drop(std::panic::take_hook()); // back to the default hook
    res
}

fn run_tui_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    mut harness: AgentHarness,
    config: &mut HarnessConfig,
    show_thinking: bool,
) -> Result<()> {
    let (approval_tx, approval_rx) = mpsc::channel::<ApprovalRequest>();
    let (question_tx, question_rx) = mpsc::channel::<QuestionRequest>();
    let handler = ChannelApprovalHandler::new(approval_tx).with_questions(question_tx);
    harness.policy.approval = Arc::new(handler);
    let (news_tx, news_rx) = mpsc::channel::<String>();
    let news_tx = std::sync::Mutex::new(news_tx);
    harness.tasks.on_end(move |task| {
        let _ = news_tx.lock().unwrap().send(task.news());
    });
    let mut app = TuiApp::from_harness(&harness, config, show_thinking);
    if !app.no_color {
        // Also with a theme that does not need it, as the user may go back to `auto`.
        let answer = crate::theme::look();
        app.is_light = answer.is_light.unwrap_or(false);
        app.insert_text(&answer.typed);
    }
    app.read_older();
    let mut harness_slot: Option<AgentHarness> = Some(harness);
    let mut worker_rx: Option<Receiver<WorkerMsg>> = None;

    let mut drawn = Instant::now();
    let mut changed = true;
    loop {
        // Poll pending interactive approval requests from the worker thread without blocking.
        let is_asked = app.pending_approval.is_some() || app.pending_question.is_some();
        if !is_asked {
            if let Ok(request) = question_rx.try_recv() {
                app.status_message = match &request.question.server {
                    Some(server) => format!("The MCP server `{server}` asks you something"),
                    None => "The model asks you something".into(),
                };
                app.pending_question = Some(OpenQuestion::new(request));
                app.ring = true;
                app.tell = Some("has a question for you");
                changed = true;
            } else if let Ok(req) = approval_rx.try_recv() {
                let save = if req.can_be_saved() { " [s] save," } else { "" };
                app.status_message = format!(
                    "Approval required — press [y] allow, [a] this session,{save} [n] deny"
                );
                app.pending_approval = Some(req);
                app.approval_scroll.set(0);
                app.ring = true;
                app.tell = Some("needs your approval");
                changed = true;
            }
        }

        while let Ok(mut news) = news_rx.try_recv() {
            app.running_bg_tasks = app.watch.tasks.running_count();
            if !app.busy {
                news.push_str(" The model hears of it with your next message.");
                app.ring = true;
                app.tell = Some("saw a background command end");
            }
            app.chat.push(ChatEntry::System(news));
            changed = true;
        }

        // Drain worker channel messages without blocking UI rendering.
        let mut finished = None;
        if let Some(ref rx) = worker_rx {
            while let Ok(msg) = rx.try_recv() {
                changed = true;
                match msg {
                    WorkerMsg::Event(ev) => app.ingest_event(ev),
                    WorkerMsg::Finished(h, res) => {
                        finished = Some((h, res));
                        break;
                    }
                }
            }
        }
        if let Some((mut h, res)) = finished {
            app.busy = false;
            app.stopping = false;
            // The user may be doing something else by now.
            let took = app.turn_started.take().map(|at| at.elapsed());
            if took.is_some_and(|took| took > Duration::from_secs(10)) {
                app.ring = true;
                app.tell = Some(match res {
                    Ok(_) => "is done",
                    Err(_) => "could not finish",
                });
            }
            let was_own = std::mem::take(&mut app.runs_own);
            app.steering.clear();
            app.pending_approval = None;
            app.pending_question = None;
            let unsent = h.control.take_unsent();
            let go_on = res.is_ok() && !h.was_stopped;
            app.active_model = h.client.spec.canonical_id();
            app.total_in_tokens = h.session.total_usage.input_tokens;
            app.total_out_tokens = h.session.total_usage.output_tokens;
            app.total_cached_tokens = h.session.total_usage.cached_tokens;
            app.total_cost_usd = h.session.total_cost_usd;
            app.running_bg_tasks = h.tasks.running_count();
            match res {
                Ok(output) if was_own => {
                    app.chat
                        .push(ChatEntry::System(crate::policy::visible(&output)));
                    app.status_message = "The model sees this with your next message".into();
                }
                Ok(reply) => {
                    app.finish_turn(reply);
                }
                Err(err) => {
                    app.streaming_text.clear();
                    app.streaming_thinking.clear();
                    app.chat.push(ChatEntry::Error(err.text));
                    app.status_message = "Turn failed — see conversation pane".into();
                    let opts = h.client.options();
                    // One that was given for this model comes before any that is saved.
                    if err.is_key_refused && opts.api_key.is_none() {
                        app.open_key_prompt(h.client.spec.provider, opts.base_url.as_deref());
                    } else {
                        offer_key_prompt(&mut app, &h.client);
                    }
                }
            }
            if let Err(e) = h.session.save() {
                app.status_message = format!("This session could not be saved: {e:#}");
            }
            if let Some(mode) = h.control.take_mode() {
                h.set_permission_mode(mode);
            }
            app.permission_mode = h.policy.mode;
            app.watch = Watch::new(&h);
            harness_slot = Some(*h);
            worker_rx = None;
            if let Some(model) = app.next_model.take() {
                switch_model(&mut app, &model, &mut harness_slot, config);
            }
            if !go_on || app.key_prompt.is_some() {
                app.return_unsent(unsent);
            }
        }
        while !app.busy && app.accepts_text() {
            let Some(line) = app.queued.pop_front() else {
                break;
            };
            submit(&mut app, line, &mut harness_slot, &mut worker_rx, config);
        }

        let is_checking = app
            .key_prompt
            .as_ref()
            .is_some_and(|p| p.checking.is_some());
        poll_key_check(&mut app, &mut harness_slot);
        changed |= is_checking || app.poll_files() || app.poll_tasks();
        changed |= app.poll_older();
        // A running turn shows how long it takes. Otherwise the screen stays as it is.
        if changed || app.busy && drawn.elapsed() > Duration::from_millis(200) {
            if app.busy {
                app.tick = app.tick.wrapping_add(1);
            }
            terminal.draw(|f| app.render(f))?;
            drawn = Instant::now();
            changed = false;
        }
        if std::mem::take(&mut app.ring) {
            crate::notify::ring();
        }
        if let Some(what) = app.tell.take() {
            // Several projects can be open at once.
            let project = app.workspace.file_name().unwrap_or_default();
            crate::notify::show(&format!("Kestrel {what} ({})", project.to_string_lossy()));
        }

        if app.should_quit {
            break;
        }
        if std::mem::take(&mut app.open_editor) {
            restore_terminal();
            let written = crate::editor::edit(&app.input);
            take_terminal()?;
            // `terminal.clear()` would ask the terminal where the cursor is, and fail if a slow
            // one does not answer in time.
            let all = crossterm::terminal::Clear(crossterm::terminal::ClearType::All);
            execute!(io::stdout(), all)?;
            *terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
            app.take_edited(written);
            changed = true;
            continue;
        }

        let is_waiting = app.busy || is_checking || app.files.reading.is_some();
        let wait = if is_waiting { 33 } else { 1000 };
        if event::poll(Duration::from_millis(wait))? {
            changed = true;
            let event = event::read()?;
            match &event {
                Event::FocusGained => crate::notify::focus(true),
                Event::FocusLost => crate::notify::focus(false),
                _ => crate::notify::seen(),
            }
            match event {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    handle_key(&mut app, key, &mut harness_slot, &mut worker_rx, config);
                }
                // Arrives whole, so a multi-line paste is not submitted at its first newline.
                Event::Paste(text) if app.key_prompt.is_some() => {
                    if let Some(p) = app.key_prompt.as_mut().filter(|p| p.checking.is_none()) {
                        p.input.push_str(&text);
                    }
                }
                Event::Paste(text) if app.pending_question.is_some() => {
                    if let Some(open) = app.pending_question.as_mut() {
                        open.write(&text);
                    }
                }
                Event::Paste(text) if app.accepts_text() => {
                    if let Some(path) = crate::images::dropped_file(&text) {
                        app.attach_file(&path);
                        continue;
                    }
                    app.insert_text(&text.replace("\r\n", "\n").replace('\r', "\n"));
                }
                _ => {}
            }
        }
    }

    if let Some(rx) = worker_rx {
        // Keeps the conversation of the unfinished turn, unless something does not let go.
        app.control.stop();
        let deadline = Instant::now() + Duration::from_secs(3);
        while let Ok(msg) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            if let WorkerMsg::Finished(h, _) = msg {
                harness_slot = Some(*h);
                break;
            }
        }
    }
    if let Some(h) = harness_slot {
        if h.session.has_messages() {
            let _ = h.session.save();
        }
    }
    Ok(())
}

/// Switches now, or after the running turn.
fn switch_model(
    app: &mut TuiApp,
    target: &str,
    harness_slot: &mut Option<AgentHarness>,
    config: &HarnessConfig,
) {
    let Some(h) = harness_slot.as_mut() else {
        app.status_message = format!("Switches to {target} after this turn");
        app.next_model = Some(target.to_string());
        return;
    };
    let (resolved, opts) = config.resolve_model_and_options(target, None, None, None);
    match h.switch_model(&resolved, opts) {
        Ok(caps) => {
            app.active_model = h.client.spec.canonical_id();
            app.chat.push(ChatEntry::System(format!(
                "Switched model to {} (ctx={}, vision={})",
                app.active_model, caps.context_window, caps.supports_vision
            )));
            app.status_message = format!("Active model: {}", app.active_model);
            offer_key_prompt(app, &h.client);
        }
        Err(e) => app.chat.push(ChatEntry::Error(e.to_string())),
    }
}

/// Opens the key box if the model in use has no key.
fn offer_key_prompt(app: &mut TuiApp, client: &LlmClient) {
    let opts = client.options();
    if is_key_missing(&client.spec.canonical_id(), &opts) {
        let provider = client.spec.provider;
        if let Err(why) = crate::auth::check_address(
            provider,
            &effective_base_url(provider, opts.base_url.as_deref()),
        ) {
            app.chat.push(ChatEntry::Error(why.to_string()));
            return;
        }
        app.open_key_prompt(provider, opts.base_url.as_deref());
    }
}

fn handle_key_prompt(app: &mut TuiApp, key: KeyEvent, harness_slot: &mut Option<AgentHarness>) {
    let Some(p) = app.key_prompt.as_mut() else {
        return;
    };
    if key.code == KeyCode::Esc {
        app.key_prompt = None;
        return;
    }
    if p.checking.is_some() {
        return;
    }
    match key.code {
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => p.input.clear(),
        KeyCode::Char(c) => p.input.push(c),
        KeyCode::Backspace => {
            p.input.pop();
        }
        KeyCode::Enter => match clean_key(&p.input) {
            Err(e) => {
                p.input.clear();
                p.message = format!("{e:#}");
            }
            Ok(key) if p.unchecked.as_ref() == Some(&key) => {
                save_prompted_key(app, harness_slot, &key)
            }
            Ok(key) => {
                p.message = "Checking the key...".into();
                let (tx, rx) = mpsc::channel();
                p.checking = Some((key.clone(), rx));
                let (provider, base_url) = (p.provider, p.base_url.clone());
                std::thread::spawn(move || {
                    let _ = tx.send(check_api_key(provider, &base_url, &key, None));
                });
            }
        },
        _ => {}
    }
}

fn handle_question(app: &mut TuiApp, key: KeyEvent) {
    let Some(open) = app.pending_question.as_mut() else {
        return;
    };
    let options = open.request.question.options.len();
    let is_typed = open.request.question.is_typed;
    match key.code {
        KeyCode::Esc => app.answer_question(None),
        KeyCode::Enter => {
            if let Some(answer) = open.answer() {
                app.answer_question(Some(answer));
            }
        }
        KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
            open.row = moved(open.row, key.code, options + 1);
        }
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => open.own.clear(),
        KeyCode::Char(_) if key.modifiers.contains(KeyModifiers::CONTROL) => {}
        KeyCode::Char(c) => match c.to_digit(10).map(|n| n as usize) {
            // In an answer of one's own, a digit is part of it.
            Some(n) if !is_typed && open.row < options && (1..=options).contains(&n) => {
                open.row = n - 1
            }
            _ => open.write(c.encode_utf8(&mut [0; 4])),
        },
        KeyCode::Backspace if open.row == options => {
            open.own.pop();
        }
        _ => {}
    }
}

/// Picks up the provider's answer about a key that was just entered.
fn poll_key_check(app: &mut TuiApp, harness_slot: &mut Option<AgentHarness>) {
    let Some(p) = app.key_prompt.as_mut() else {
        return;
    };
    let answer = match &p.checking {
        Some((_, rx)) => match rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                KeyCheck::Failed("the check stopped unexpectedly".into())
            }
            Ok(answer) => answer,
        },
        None => return,
    };
    let Some((key, _)) = p.checking.take() else {
        return;
    };
    match answer {
        KeyCheck::Accepted(_) | KeyCheck::NotChecked => save_prompted_key(app, harness_slot, &key),
        KeyCheck::Rejected(why) => {
            p.input.clear();
            p.message = format!("The provider rejected this key: {why}");
        }
        KeyCheck::Failed(why) => {
            p.message =
                format!("Could not check the key: {why}\nPress Enter again to save it anyway.");
            p.unchecked = Some(key);
        }
    }
}

fn save_prompted_key(app: &mut TuiApp, harness_slot: &mut Option<AgentHarness>, key: &str) {
    let Some(p) = app.key_prompt.take() else {
        return;
    };
    let result = crate::credentials::save(p.provider, &p.base_url, key).and_then(|saved| {
        if let Some(h) = harness_slot.as_mut() {
            h.use_saved_key(p.provider)?;
        }
        Ok(crate::auth::saved_message(p.provider, &saved))
    });
    match result {
        Ok(msg) => {
            app.status_message = format!("API key for {} saved", p.provider);
            app.chat.push(ChatEntry::System(msg));
        }
        Err(e) => app.chat.push(ChatEntry::Error(format!("{e:#}"))),
    }
}

fn handle_key(
    app: &mut TuiApp,
    key: KeyEvent,
    harness_slot: &mut Option<AgentHarness>,
    worker_rx: &mut Option<Receiver<WorkerMsg>>,
    config: &mut HarnessConfig,
) {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    if control && key.code == KeyCode::Char('c') {
        app.interrupt();
        return;
    }
    app.quit_asked = None;

    let typed =
        matches!(key.code, KeyCode::Char(_)) && !key.modifiers.contains(KeyModifiers::CONTROL);
    if app.pending_approval.is_some() && !(typed && app.is_typing()) {
        let decision = match key.code {
            KeyCode::Up | KeyCode::PageUp | KeyCode::Down | KeyCode::PageDown => {
                app.scroll_approval(match key.code {
                    KeyCode::Up => -1,
                    KeyCode::PageUp => -10,
                    KeyCode::Down => 1,
                    _ => 10,
                });
                None
            }
            // Not Enter: it is easily pressed for something else as the question appears.
            KeyCode::Char('y') | KeyCode::Char('Y') => Some(ApprovalDecision::AllowOnce),
            KeyCode::Char('a') | KeyCode::Char('A') => Some(ApprovalDecision::AlwaysAllowCategory),
            KeyCode::Char('s') | KeyCode::Char('S')
                if app
                    .pending_approval
                    .as_ref()
                    .is_some_and(ApprovalRequest::can_be_saved) =>
            {
                Some(ApprovalDecision::AlwaysSave)
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => Some(ApprovalDecision::Deny),
            _ => None,
        };
        if let Some(dec) = decision {
            if let Some(req) = app.pending_approval.take() {
                let label = match dec {
                    ApprovalDecision::AlwaysSave => "Allowed from now on",
                    ApprovalDecision::AllowOnce => "Allowed once",
                    ApprovalDecision::AlwaysAllowCategory => "Always allowed for session",
                    ApprovalDecision::Deny => "Denied",
                };
                app.status_message = format!("Approval: {label}");
                let _ = req.reply_tx.send(dec);
            }
        }
        return;
    }

    // Enter then sends what was typed.
    let typed = typed || key.code == KeyCode::Enter;
    if app.pending_question.is_some() && !(typed && app.is_typing()) {
        handle_question(app, key);
        return;
    }

    if app.key_prompt.is_some() {
        handle_key_prompt(app, key, harness_slot);
        return;
    }

    if app.show_model_picker {
        match key.code {
            KeyCode::Esc => {
                app.show_model_picker = false;
            }
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                let len = app.filtered_models().len();
                app.model_picker_idx = moved(app.model_picker_idx, key.code, len);
            }
            KeyCode::Backspace => {
                app.model_filter.pop();
                app.model_picker_idx = 0;
            }
            KeyCode::Char(c) => {
                app.model_filter.push(c);
                app.model_picker_idx = 0;
            }
            KeyCode::Enter => {
                let chosen = app
                    .filtered_models()
                    .get(app.model_picker_idx)
                    .map(|m| m.alias.clone().unwrap_or_else(|| m.spec.clone()));
                app.show_model_picker = false;
                if let Some(target) = chosen {
                    switch_model(app, &target, harness_slot, config);
                }
            }
            _ => {}
        }
        return;
    }

    if let Some(recall) = &app.recall {
        let row = recall.row;
        let mut search = |change: &dyn Fn(&mut String)| {
            if let Some(recall) = &mut app.recall {
                change(&mut recall.words);
                recall.row = 0;
            }
        };
        match key.code {
            KeyCode::Esc => app.recall = None,
            // Pressed again, it goes on to the one before, as in a shell.
            KeyCode::Char('r') if control => {
                let len = app.recalled().len();
                app.recall.as_mut().unwrap().row = moved(row, KeyCode::Down, len);
            }
            KeyCode::Char('u') if control => search(&String::clear),
            KeyCode::Char(_) if control => {}
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                let len = app.recalled().len();
                app.recall.as_mut().unwrap().row = moved(row, key.code, len);
            }
            KeyCode::Backspace => search(&|words| {
                words.pop();
            }),
            KeyCode::Char(c) => search(&|words| words.push(c)),
            KeyCode::Enter => {
                let chosen = app.recalled().get(row).map(|text| text.to_string());
                app.recall = None;
                if let Some(text) = chosen {
                    // As with the arrow keys, which also lead back to what was being written.
                    let at = app.said().rev().position(|said| *said == text);
                    let count = app.said().count();
                    if app.history_idx.is_none() {
                        app.draft = Some(app.input.clone());
                    }
                    app.history_idx = at.map(|from_end| count - 1 - from_end);
                    app.input = text;
                    app.cursor = app.input.len();
                }
            }
            _ => {}
        }
        return;
    }

    if app.show_command_palette {
        match key.code {
            KeyCode::Esc => {
                app.show_command_palette = false;
            }
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                let len = app.filtered_palette().len();
                app.command_picker_idx = moved(app.command_picker_idx, key.code, len);
            }
            KeyCode::Backspace => {
                app.command_filter.pop();
                app.command_picker_idx = 0;
            }
            KeyCode::Char(c) => {
                app.command_filter.push(c);
                app.command_picker_idx = 0;
            }
            KeyCode::Enter => {
                let chosen = app
                    .filtered_palette()
                    .get(app.command_picker_idx)
                    .map(|e| format!("{} ", e.slash));
                app.show_command_palette = false;
                if let Some(prefix) = chosen {
                    app.input = prefix;
                    app.cursor = app.input.len();
                    app.status_message =
                        "Command inserted — add optional arguments and press Enter".into();
                }
            }
            _ => {}
        }
        return;
    }

    let suggestions = app.suggestions().len();
    if suggestions > 0 {
        let last = suggestions - 1;
        match key.code {
            KeyCode::Down => {
                app.suggestion = Some(app.suggestion.map_or(0, |at| (at + 1).min(last)));
                return;
            }
            KeyCode::Up => {
                app.suggestion = Some(app.suggestion.map_or(last, |at| at.saturating_sub(1)));
                return;
            }
            KeyCode::Tab => {
                app.complete();
                return;
            }
            KeyCode::Enter if app.suggestion.is_some() => {
                app.complete();
                return;
            }
            KeyCode::Esc if !app.busy => {
                app.closed_for = Some(app.input.clone());
                return;
            }
            _ => {}
        }
    }
    app.suggestion = None;

    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Char('r') if control => {
            app.list_offset.set(0);
            app.recall = Some(Recall::default());
        }
        KeyCode::F(2) => {
            app.catalog = config.all_models();
            app.model_filter.clear();
            app.model_picker_idx = 0;
            app.show_model_picker = true;
        }
        KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.catalog = config.all_models();
            app.model_filter.clear();
            app.model_picker_idx = 0;
            app.show_model_picker = true;
        }
        KeyCode::Char('v') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.attach("clipboard", crate::images::from_clipboard());
        }
        KeyCode::F(3) => {
            if !app.busy {
                if let Some(h) = harness_slot.as_ref() {
                    app.palette_entries = TuiApp::build_palette_entries(h);
                }
                app.command_filter.clear();
                app.command_picker_idx = 0;
                app.show_command_palette = true;
            }
        }
        KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if !app.busy {
                if let Some(h) = harness_slot.as_ref() {
                    app.palette_entries = TuiApp::build_palette_entries(h);
                }
                app.command_filter.clear();
                app.command_picker_idx = 0;
                app.show_command_palette = true;
            }
        }
        KeyCode::F(4) => {
            app.show_thinking = !app.show_thinking;
            app.status_message = format!(
                "Thinking display: {}",
                if app.show_thinking { "ON" } else { "OFF" }
            );
        }
        KeyCode::Char('o') if control => {
            app.show_commands = !app.show_commands;
            app.status_message = if app.show_commands {
                "Commands and their output are shown in full".into()
            } else {
                "Commands are shown shortened".into()
            };
        }
        KeyCode::PageUp => {
            let most = app.max_scroll.get().min(u16::MAX.into()) as u16;
            app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(8).min(most);
        }
        KeyCode::PageDown => {
            app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(8);
        }
        KeyCode::Up if app.history_idx.is_some() || !app.cursor_line(true) => {
            app.show_history(true);
        }
        KeyCode::Down if app.history_idx.is_some() || !app.cursor_line(false) => {
            app.show_history(false);
        }
        KeyCode::Up | KeyCode::Down => {}
        KeyCode::Home => app.cursor = app.current_line().0,
        KeyCode::End => app.cursor = app.current_line().1,
        KeyCode::Char('a') if control => app.cursor = app.current_line().0,
        KeyCode::Char('e') if control => app.cursor = app.current_line().1,
        KeyCode::Char('g') if control => app.open_editor = true,
        KeyCode::Char('u') if control => {
            let start = app.current_line().0;
            app.remove(start, app.cursor);
        }
        KeyCode::Char('w') if control => {
            let start = app.word_edge(false);
            app.remove(start, app.cursor);
        }
        KeyCode::Char('d') if control && app.input.is_empty() => app.should_quit = true,
        KeyCode::Backspace if control || alt => {
            let start = app.word_edge(false);
            app.remove(start, app.cursor);
        }
        KeyCode::Delete => {
            let next = app.input[app.cursor..].chars().next();
            app.remove(app.cursor, app.cursor + next.map_or(0, char::len_utf8));
        }
        KeyCode::Left if control || alt => app.cursor = app.word_edge(false),
        KeyCode::Right if control || alt => app.cursor = app.word_edge(true),
        // What many terminals send for Alt with an arrow key.
        KeyCode::Char('b') if alt => app.cursor = app.word_edge(false),
        KeyCode::Char('f') if alt => app.cursor = app.word_edge(true),
        KeyCode::Char('j') if control => app.insert_text("\n"),
        KeyCode::Enter if alt || key.modifiers.contains(KeyModifiers::SHIFT) => {
            app.insert_text("\n");
        }
        KeyCode::Left => app.cursor_left(),
        KeyCode::Right => app.cursor_right(),
        KeyCode::Backspace => app.backspace(),
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.insert_text(c.encode_utf8(&mut [0; 4]));
            app.history_idx = None;
            app.last_typed = Some(Instant::now());
        }
        KeyCode::Esc if app.busy => app.stop_turn(),
        KeyCode::Tab if app.busy => {
            if let Some(line) = app.take_input() {
                app.queue(line);
            }
        }
        KeyCode::Enter => {
            let Some(line) = app.take_input() else {
                return;
            };
            if !app.busy {
                submit(app, line, harness_slot, worker_rx, config);
                return;
            }
            match line.split_whitespace().next().unwrap_or("") {
                "/quit" | "/exit" => app.should_quit = true,
                "/stop" => app.stop_turn(),
                "/model" | "/help" | "/image" | "/copy" | "/edit" | "/theme" => {
                    handle_tui_slash(app, &line, harness_slot, config);
                }
                command @ ("/plan" | "/diff" | "/tokens" | "/usage" | "/tasks" | "/memory"
                | "/mode") => {
                    let arg = line[command.len()..].trim();
                    app.chat.push(match app.watch.run(command, arg) {
                        Some(Err(e)) => ChatEntry::Error(format!("{e:#}")),
                        said => ChatEntry::System(said.and_then(Result::ok).unwrap_or_default()),
                    });
                }
                command if command.starts_with('/') => app.queue(line),
                _ if crate::repl::own_command(&line).is_some() => app.queue(line),
                // The running turn only takes text.
                _ if !app.images_in(&line).is_empty() => app.queue(line),
                _ => app.steer(line),
            }
        }
        _ => {}
    }
}

/// Runs a command, or starts a turn with a prompt.
fn submit(
    app: &mut TuiApp,
    line: String,
    harness_slot: &mut Option<AgentHarness>,
    worker_rx: &mut Option<Receiver<WorkerMsg>>,
    config: &mut HarnessConfig,
) {
    let is_command = line.starts_with('/');
    if is_command && !handle_tui_slash(app, &line, harness_slot, config) {
        return;
    }

    if let Some(mut h) = harness_slot.take() {
        let images = app.images_in(&line);
        if !images.is_empty() && !h.client.capabilities.supports_vision {
            app.chat.push(ChatEntry::System(format!(
                "{} cannot see images, so it only gets your text. Choose another model with /model.",
                h.client.spec.canonical_id()
            )));
        }
        app.turn_start = app.chat.len();
        app.chat.push(ChatEntry::User(line.clone()));
        app.busy = true;
        app.turn_started = Some(Instant::now());
        app.streaming_text.clear();
        app.streaming_thinking.clear();
        let own = crate::repl::own_command(&line).map(str::to_string);
        app.runs_own = own.is_some();
        app.status_message = match own {
            Some(_) => "Running your command...".into(),
            None => format!("Thinking with {}...", app.active_model),
        };
        h.control.begin();
        let (tx, rx) = mpsc::channel();
        *worker_rx = Some(rx);
        std::thread::spawn(move || {
            let sink = ChannelEventSink(tx.clone());
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let result = if let Some(command) = own {
                    h.run_own_command(&command)
                } else if let Some(focus) = focus_of(&line) {
                    compact(&mut h, focus)
                } else if is_command {
                    h.run_command_with(&line, images, &sink)
                } else {
                    h.run_prompt(&line, images, &sink)
                };
                result.map_err(TurnError::from)
            }))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("internal error: the agent crashed").into()));
            let _ = tx.send(WorkerMsg::Finished(Box::new(h), res));
        });
    }
}

/// What `/compact` has to keep. `None` if the line is something else.
fn focus_of(line: &str) -> Option<&str> {
    let focus = line.trim().strip_prefix("/compact")?;
    (focus.is_empty() || focus.starts_with(char::is_whitespace)).then_some(focus.trim())
}

/// Shortens the conversation as a turn of its own, so that it can be stopped.
fn compact(harness: &mut AgentHarness, focus: &str) -> Result<String> {
    let result = harness.compact(Some(focus));
    match result {
        _ if harness.was_stopped => Ok("[Stopped by the user.]".into()),
        Ok(sizes) => Ok(crate::session_commands::compacted(sizes)),
        Err(e) => Err(e),
    }
}

/// Runs a command of the TUI itself. Returns whether the line starts a turn instead.
fn handle_tui_slash(
    app: &mut TuiApp,
    line: &str,
    harness_slot: &mut Option<AgentHarness>,
    config: &mut HarnessConfig,
) -> bool {
    let mut parts = line.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("");
    let arg = parts.next().unwrap_or("").trim();

    if let Some(h) = harness_slot.as_mut() {
        if cmd == "/rewind" {
            app.rewind(h, arg);
            return false;
        }
        if let Some(said) = crate::session_commands::run(cmd, arg, h, config) {
            app.permission_mode = h.policy.mode;
            app.max_cost_usd = h.config.max_cost_usd;
            app.catalog = config.all_models();
            app.chat.push(match said {
                Ok(said) => ChatEntry::System(said),
                Err(e) => ChatEntry::Error(format!("{e:#}")),
            });
            return false;
        }
    }
    match cmd {
        "/quit" | "/exit" => {
            app.should_quit = true;
        }
        "/clear" => {
            app.chat.clear();
            app.tools_log.clear();
            if let Some(h) = harness_slot.as_mut() {
                if let Err(e) = h.clear_conversation() {
                    let note = format!("The earlier conversation could not be saved: {e:#}");
                    app.chat.push(ChatEntry::Error(note));
                }
                app.total_in_tokens = 0;
                app.total_out_tokens = 0;
                app.total_cost_usd = 0.0;
                app.session_id = h.session.id.clone();
            }
            app.status_message = "Conversation cleared".into();
        }
        "/help" => {
            let mut help = String::from(
                "Commands (F3 lists the ones of the project, plugins and skills too):\n",
            );
            for (name, what) in COMMANDS {
                help.push_str(&format!("  {name:<11} {what}\n"));
            }
            help.push_str(
                "Keys: Ctrl+J or Alt+Enter (new line), Tab (complete a /command or @file), Up/Down (earlier messages), Ctrl+R (search them), Ctrl+G (write in your editor), Ctrl+V (image from the clipboard), F2/Ctrl+P (models), F3/Ctrl+K (skills and commands), F4 (thinking), Ctrl+O (commands and their output in full), Ctrl+C (stop, clear, then quit).\n!<command> runs a command yourself, without the sandbox, and the model sees its output.\nWhile the model works: Enter (steer), Tab (queue), Esc (stop).",
            );
            app.chat.push(ChatEntry::System(help));
        }
        "/theme" => {
            let said = crate::repl::change_theme(harness_slot.as_ref(), config, arg);
            app.chat.push(match said {
                Ok(said) => ChatEntry::System(said),
                Err(e) => ChatEntry::Error(format!("{e:#}")),
            });
        }
        "/copy" => {
            let replies = app.chat.iter().rev();
            let last = replies.filter_map(|entry| match entry {
                ChatEntry::Assistant(text) => Some(text.as_str()),
                _ => None,
            });
            let said = crate::clipboard::copy_reply(last.take(1).next(), arg, app.copy);
            app.chat.push(match said {
                Ok(said) => ChatEntry::System(said),
                Err(e) => ChatEntry::Error(e),
            });
        }
        "/compact" => return true,
        "/edit" => {
            app.insert_text(arg);
            app.open_editor = true;
        }
        "/resume" => {
            let Some(h) = harness_slot.as_mut() else {
                return false;
            };
            let said = match app.change_session(h, arg) {
                Ok(()) => ChatEntry::System("The session before this one is saved.".into()),
                Err(e) => ChatEntry::Error(format!("{e:#}")),
            };
            app.chat.push(said);
        }
        "/image" => {
            // Quotes or escapes are fine here too.
            let whole = app.workspace.join(arg).to_string_lossy().into_owned();
            let path = crate::images::dropped_file(arg)
                .or_else(|| crate::images::dropped_file(&whole))
                .unwrap_or_else(|| PathBuf::from(arg));
            if arg.is_empty() {
                app.attach("clipboard", crate::images::from_clipboard());
            } else {
                app.attach_file(&path);
            }
        }
        "/commands" => {
            if let Some(h) = harness_slot.as_ref() {
                app.palette_entries = TuiApp::build_palette_entries(h);
            }
            app.command_filter.clear();
            app.command_picker_idx = 0;
            app.show_command_palette = true;
        }
        "/models" => {
            app.catalog = config.all_models();
            app.model_filter.clear();
            app.model_picker_idx = 0;
            app.show_model_picker = true;
        }
        "/login" => {
            let current = harness_slot.as_ref().map(|h| &h.client);
            let provider = if arg.is_empty() {
                current.map_or(ProviderKind::Mock, |c| c.spec.provider)
            } else {
                match crate::auth::parse_provider(arg) {
                    Ok(p) => p,
                    Err(e) => {
                        app.chat.push(ChatEntry::Error(format!("{e:#}")));
                        return false;
                    }
                }
            };
            if account(provider).is_none() {
                app.chat.push(ChatEntry::System(
                    "This model needs no API key. Usage: /login <provider>".into(),
                ));
            } else {
                let base_url = current
                    .filter(|c| c.spec.provider == provider)
                    .and_then(|c| c.base_url_override.clone());
                app.open_key_prompt(provider, base_url.as_deref());
            }
        }
        "/model" => {
            if arg.is_empty() {
                app.show_model_picker = true;
            } else {
                let (model, keep) = crate::repl::keeps_model(arg);
                if let Err(e) = config.check_model(model) {
                    app.chat.push(ChatEntry::Error(e.to_string()));
                    return false;
                }
                switch_model(app, model, harness_slot, config);
                if let Some(h) = harness_slot.as_ref().filter(|_| keep) {
                    app.chat
                        .push(match crate::repl::keep_model(h, config, model) {
                            Ok(said) => ChatEntry::System(said),
                            Err(e) => ChatEntry::Error(format!("{e:#}")),
                        });
                }
            }
        }
        _ => {
            if let Some(h) = harness_slot.as_ref() {
                if h.commands.find(line, &h.skills).is_some() {
                    return true;
                }
            }
            app.chat.push(ChatEntry::System(format!(
                "Unknown command `{cmd}`. Type /help or press F3."
            )));
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentConfig;
    use crate::llm::types::TokenUsage;
    use crate::llm::{ClientOptions, LlmClient};
    use crate::policy::WorkspacePolicy;
    use ratatui::backend::TestBackend;
    use std::sync::Arc;
    use tempfile::TempDir;

    #[test]
    fn tui_app_renders_split_panes_and_model_picker_on_test_backend() {
        let tmp = TempDir::new().unwrap();
        let client = Arc::new(LlmClient::from_spec(
            "mock://echo",
            ClientOptions::default(),
        ));
        let policy =
            WorkspacePolicy::new(tmp.path().to_path_buf(), PermissionMode::WorkspaceWrite).unwrap();
        let harness = AgentHarness::new(client, policy, AgentConfig::default());
        let cfg = HarnessConfig::default();

        let mut app = TuiApp::from_harness(&harness, &cfg, true);
        app.busy = true;
        app.ingest_event(HarnessEvent::Status {
            activity: Activity::RunningTool,
            detail: "Reading a.rs".into(),
        });
        let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        assert!(format!("{:?}", terminal.backend().buffer()).contains(" Reading a.rs… · "));
        app.ingest_event(HarnessEvent::ToolCallRequested {
            id: "t1".into(),
            name: "code_execute".into(),
            arguments: serde_json::json!({"code": "return 42;"}),
        });
        app.ingest_event(HarnessEvent::ToolCallCompleted {
            id: "t1".into(),
            name: "code_execute".into(),
            is_error: false,
            preview: "42".into(),
            output: "42".into(),
            duration_ms: 2,
        });
        app.ingest_event(HarnessEvent::TextDelta("Result is 42.".into()));
        app.ingest_event(HarnessEvent::TurnFinished {
            steps: 1,
            usage: TokenUsage {
                input_tokens: 120,
                output_tokens: 10,
                reasoning_tokens: 0,
                cached_tokens: 0,
                cache_write_tokens: 0,
                cost_usd: None,
            },
            cost_usd: 0.0,
            outcome: Default::default(),
            session_id: "s".into(),
            answer: None,
        });

        let backend = TestBackend::new(120, 32);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let rendered = format!("{:?}", terminal.backend().buffer());
        assert!(rendered.contains("KESTREL TUI"));
        assert!(rendered.contains("code_execute"));
        assert!(rendered.contains("Result is 42."));
        assert!(!rendered.contains("Reading a.rs"));

        // Open model picker and filter to Gemini
        app.show_model_picker = true;
        app.model_filter = "gemini".into();
        let filtered = app.filtered_models();
        assert!(!filtered.is_empty());
        assert!(filtered.iter().all(|m| m.spec.contains("gemini")));
        terminal.draw(|f| app.render(f)).unwrap();

        // Open F3 Skills & Commands Palette and verify built-in starters render
        app.show_model_picker = false;
        app.show_command_palette = true;
        app.command_filter = "review".into();
        let pal = app.filtered_palette();
        assert!(pal.iter().any(|e| e.slash == "/review"));
        terminal.draw(|f| app.render(f)).unwrap();
        let pal_rendered = format!("{:?}", terminal.backend().buffer());
        assert!(pal_rendered.contains("Skills & Commands Palette"));
        assert!(pal_rendered.contains("/review"));
    }

    #[test]
    fn long_lines_wrap_by_display_width_without_losing_text() {
        let text = "the quick brown 狐狸 jumps over the lazy dog and-one-very-long-word";
        let rows = wrap_line(Line::raw(text.to_string()), 10);
        assert!(rows.len() > 5);
        assert!(rows.iter().all(|r| r.width() <= 10), "{rows:?}");
        let joined: String = rows
            .iter()
            .flat_map(|r| r.spans.iter().map(|s| s.content.to_string()))
            .collect();
        assert_eq!(joined, text);
    }

    #[test]
    fn input_is_wrapped_and_knows_its_cursor() {
        let rows = |text: &str, cursor| input_rows(text, cursor, 4);
        assert_eq!(rows("héllo", 3), (vec!["héll".into(), "o".into()], (0, 2)));
        assert_eq!(rows("狐狸x", 6), (vec!["狐狸".into(), "x".into()], (1, 0)));
        assert_eq!(
            rows("ab\n\nc", 3),
            (vec!["ab".into(), "".into(), "c".into()], (1, 0))
        );
        assert_eq!(rows("abcd", 4), (vec!["abcd".into(), "".into()], (1, 0)));
        assert_eq!(rows("", 0), (vec!["".into()], (0, 0)));
    }

    /// A screen whose turn is running: the harness is away, as it is on the worker thread.
    #[test]
    fn a_wait_for_the_provider_is_shown() {
        let tmp = TempDir::new().unwrap();
        let (mut app, _, _) = working_app(&tmp);
        app.ingest_event(HarnessEvent::RetryScheduled {
            attempt: 1,
            wait_ms: 65_250,
            reason: "rate limited: too many requests".into(),
        });
        let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let screen = format!("{:?}", terminal.backend().buffer());
        assert!(screen.contains(" Trying again in 1m 5s… · "), "{screen}");
        assert!(screen.contains("rate limited: too many requests"));
    }

    fn working_app(tmp: &TempDir) -> (TuiApp, AgentHarness, HarnessConfig) {
        let options = ClientOptions::default();
        let client = Arc::new(LlmClient::from_spec("mock://echo", options));
        let mode = PermissionMode::WorkspaceWrite;
        let policy = WorkspacePolicy::new(tmp.path().to_path_buf(), mode).unwrap();
        let harness = AgentHarness::new(client, policy, AgentConfig::default());
        let config = HarnessConfig::default();
        let mut app = TuiApp::from_harness(&harness, &config, false);
        harness.control.begin();
        app.busy = true;
        (app, harness, config)
    }

    fn press(app: &mut TuiApp, config: &mut HarnessConfig, codes: &[KeyCode]) {
        for code in codes {
            let key = KeyEvent::new(*code, KeyModifiers::NONE);
            handle_key(app, key, &mut None, &mut None, config);
        }
    }

    #[test]
    fn keys_steer_queue_switch_and_stop_while_the_model_works() {
        let tmp = TempDir::new().unwrap();
        let (mut app, harness, mut config) = working_app(&tmp);
        app.insert_text("no tests");
        press(&mut app, &mut config, &[KeyCode::Enter]);
        assert_eq!(app.steering, ["no tests"]);
        app.insert_text("then the docs");
        press(&mut app, &mut config, &[KeyCode::Tab]);
        app.insert_text("/undo");
        press(&mut app, &mut config, &[KeyCode::Enter]);
        assert_eq!(app.queued, ["then the docs", "/undo"]);
        app.insert_text("/model openai/other");
        press(&mut app, &mut config, &[KeyCode::Enter]);
        assert_eq!(app.next_model.as_deref(), Some("openai/other"));

        let mut terminal = Terminal::new(TestBackend::new(140, 32)).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let shown = format!("{:?}", terminal.backend().buffer());
        for hint in [
            "Esc: stop",
            "1 for the next step",
            "2 queued",
            "then openai/other",
        ] {
            assert!(shown.contains(hint), "{hint}");
        }

        app.insert_text("half typed");
        press(&mut app, &mut config, &[KeyCode::Esc]);
        assert!(app.stopping && !harness.control.steer("late"));
        // Nothing is lost: it is all in the input box again.
        app.return_unsent(harness.control.take_unsent());
        assert_eq!(app.input, "no tests\nthen the docs\n/undo\nhalf typed");
    }

    #[test]
    fn images_go_with_the_text_that_names_them() {
        let tmp = TempDir::new().unwrap();
        // The smallest PNG: one pixel.
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let png = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, png).unwrap();
        let file = tmp.path().join("my shot.png");
        std::fs::write(&file, &png).unwrap();
        std::fs::write(tmp.path().join("bad.png"), "no image").unwrap();
        let (mut app, _harness, mut config) = working_app(&tmp);
        app.workspace = tmp.path().into();

        app.insert_text("/image my shot.png");
        press(&mut app, &mut config, &[KeyCode::Enter]);
        assert_eq!(app.input, "[image 1: my shot.png] ");
        app.insert_text("what is this");
        let line = app.input.clone();
        assert_eq!(app.images_in(&line).len(), 1);
        // The model works, so it waits instead of losing the image.
        press(&mut app, &mut config, &[KeyCode::Enter]);
        assert_eq!(app.queued, ["[image 1: my shot.png] what is this"]);
        assert!(app.steering.is_empty());

        app.attach_file(std::path::Path::new("bad.png"));
        assert!(app.input.is_empty() && app.status_message.contains("cannot be sent"));
        app.attach_file(&file);
        app.backspace();
        app.backspace();
        assert!(app.input.is_empty(), "the mark goes as a whole");

        // What terminals paste for a dropped file.
        let place = file.display().to_string();
        let url = crate::paths::to_file_url(&file);
        let mut pasted = vec![format!("'{place}'"), format!("\"{place}\" "), url];
        if cfg!(unix) {
            pasted.push(place.replace(' ', "\\ "));
        }
        for text in pasted {
            assert_eq!(
                crate::images::dropped_file(&text),
                Some(file.clone()),
                "{text}"
            );
        }
        for text in ["see my shot.png", "/etc/hosts", "", "shot.png"] {
            assert_eq!(crate::images::dropped_file(text), None, "{text}");
        }
    }

    #[test]
    fn typing_does_not_answer_an_approval_that_just_appeared() {
        let tmp = TempDir::new().unwrap();
        let (mut app, _harness, mut config) = working_app(&tmp);
        press(&mut app, &mut config, &[KeyCode::Char('m')]);
        let (reply_tx, reply) = mpsc::channel();
        app.pending_approval = Some(ApprovalRequest {
            action_summary: "run command".into(),
            reply_tx,
        });
        press(
            &mut app,
            &mut config,
            &[KeyCode::Char('a'), KeyCode::Char('y')],
        );
        assert!(app.input == "may" && reply.try_recv().is_err());
        app.last_typed = Instant::now().checked_sub(Duration::from_secs(2));
        press(&mut app, &mut config, &[KeyCode::Char('y')]);
        assert_eq!(reply.try_recv().unwrap(), ApprovalDecision::AllowOnce);
    }

    #[test]
    fn a_question_is_answered_with_an_option_or_in_own_words() {
        use KeyCode::{Backspace, Char, Down, Enter, Esc};
        let tmp = TempDir::new().unwrap();
        let (mut app, _harness, mut config) = working_app(&tmp);
        let mut ask = |keys: &[KeyCode]| {
            let (reply_tx, reply) = mpsc::channel();
            let options = vec!["Keep it".to_string(), "Delete it".to_string()];
            let question = crate::policy::Question::new("What about old.rs?", options);
            let request = QuestionRequest { question, reply_tx };
            app.pending_question = Some(OpenQuestion::new(request));
            press(&mut app, &mut config, keys);
            (reply.try_recv().ok(), screen(&app))
        };
        let some = |text: &str| Some(Some(text.to_string()));
        assert_eq!(ask(&[Enter]).0, some("Keep it"));
        assert_eq!(ask(&[Down, Enter]).0, some("Delete it"));
        let (answer, shown) = ask(&[Char('2')]);
        assert!(
            answer.is_none() && shown.contains("> 2. Delete it"),
            "{shown}"
        );
        assert!(shown.contains("What about old.rs?"), "{shown}");
        assert_eq!(ask(&[Char('2'), Enter]).0, some("Delete it"));
        let own = [Char('v'), Char('1'), Char('2'), Backspace, Enter];
        assert_eq!(ask(&own).0, some("v1"));
        // An empty answer is none yet, and Esc gives none.
        assert_eq!(ask(&[Down, Down, Enter]).0, None);
        let (answer, shown) = ask(&[Esc]);
        assert_eq!(answer, Some(None));
        assert!(shown.contains("Your answer: none"), "{shown}");

        // Where an answer has to be typed, a digit is never an option, and an option has to be chosen.
        let mut typed = |keys: &[KeyCode]| {
            let (reply_tx, reply) = mpsc::channel();
            let options = vec!["Decline to answer".to_string()];
            let mut question = crate::policy::Question::new("The address?", options);
            (question.is_typed, question.server) = (true, Some("mail".into()));
            app.pending_question = Some(OpenQuestion::new(QuestionRequest { question, reply_tx }));
            press(&mut app, &mut config, keys);
            (reply.try_recv().ok(), screen(&app))
        };
        assert_eq!(
            typed(&[Char('1'), Char(' '), Char('A'), Enter]).0,
            some("1 A")
        );
        assert_eq!(typed(&[KeyCode::Up, Enter]).0, some("Decline to answer"));
        let (answer, shown) = typed(&[Enter]);
        assert!(
            answer.is_none() && shown.contains("An MCP server asks"),
            "{shown}"
        );
        app.pending_question = None;

        // Who is typing at that moment writes on, and does not answer.
        press(&mut app, &mut config, &[Char('v')]);
        let (reply_tx, reply) = mpsc::channel();
        let question = crate::policy::Question::new("A or B?", vec!["A".into(), "B".into()]);
        app.pending_question = Some(OpenQuestion::new(QuestionRequest { question, reply_tx }));
        press(&mut app, &mut config, &[Char('2'), Enter]);
        assert!(reply.try_recv().is_err() && app.pending_question.is_some());
        assert!(app.input.is_empty() && app.steering == ["v2"]);
    }

    fn idle_app(tmp: &TempDir) -> (TuiApp, Option<AgentHarness>, HarnessConfig) {
        let (_, harness, config) = working_app(tmp);
        drop(harness.control.run());
        let app = TuiApp::from_harness(&harness, &config, false);
        (app, Some(harness), config)
    }

    fn screen(app: &TuiApp) -> String {
        let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let buffer = terminal.backend().buffer();
        let rows = buffer.content.chunks(120);
        let rows = rows.map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>());
        rows.collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn the_input_box_can_be_edited() {
        let tmp = TempDir::new().unwrap();
        let (mut app, mut slot, mut config) = idle_app(&tmp);
        let mut key = |app: &mut TuiApp, code, modifiers| {
            handle_key(
                app,
                KeyEvent::new(code, modifiers),
                &mut slot,
                &mut None,
                &mut config,
            );
        };
        let (none, ctrl) = (KeyModifiers::NONE, KeyModifiers::CONTROL);
        app.insert_text("fix the parsér");
        key(&mut app, KeyCode::Char('w'), ctrl);
        assert_eq!(app.input, "fix the ");
        key(&mut app, KeyCode::Char('j'), ctrl);
        app.insert_text("and docs");
        assert!(screen(&app).contains("> fix the") && screen(&app).contains("  and docs"));
        key(&mut app, KeyCode::Home, none);
        key(&mut app, KeyCode::Delete, none);
        assert_eq!(app.input, "fix the \nnd docs");
        key(&mut app, KeyCode::Up, none);
        assert_eq!(app.cursor, 0);
        key(&mut app, KeyCode::Right, ctrl);
        assert_eq!(app.cursor, 3);

        // An earlier message does not replace what is being written.
        app.history.push("earlier".into());
        key(&mut app, KeyCode::Up, none);
        assert_eq!(app.input, "earlier");
        key(&mut app, KeyCode::Down, none);
        assert_eq!(app.input, "fix the \nnd docs");

        key(&mut app, KeyCode::Char('c'), ctrl);
        assert!(app.input.is_empty() && !app.should_quit);
        key(&mut app, KeyCode::Char('c'), ctrl);
        assert!(!app.should_quit);
        key(&mut app, KeyCode::Char('c'), ctrl);
        assert!(app.should_quit);
        app.should_quit = false;
        app.busy = true;
        app.control.begin();
        key(&mut app, KeyCode::Char('c'), ctrl);
        assert!(app.stopping && !app.should_quit);
    }

    #[test]
    fn commands_and_files_are_suggested() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("src")).unwrap();
        for name in ["src/parser.rs", "src/main.rs", "README.md"] {
            std::fs::write(tmp.path().join(name), "").unwrap();
        }
        let (mut app, mut slot, mut config) = idle_app(&tmp);
        app.workspace = tmp.path().into();
        let mut press = |app: &mut TuiApp, code| {
            let key = KeyEvent::new(code, KeyModifiers::NONE);
            handle_key(app, key, &mut slot, &mut None, &mut config);
        };
        app.insert_text("/di");
        assert!(screen(&app).contains("Show what the last turn changed"));
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.input, "/diff ");
        press(&mut app, KeyCode::Enter);
        assert!(screen(&app).contains("The last turn changed no files."));

        app.insert_text("explain @pars");
        let start = Instant::now();
        while !app.poll_files() {
            assert!(start.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(screen(&app).contains("@src/parser.rs"));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.input, "explain @src/parser.rs ");
        assert!(app.suggestions().is_empty());
    }

    #[test]
    fn the_wrapped_conversation_is_kept_up_to_date() {
        let tmp = TempDir::new().unwrap();
        let (mut app, _slot, _config) = idle_app(&tmp);
        app.chat.push(ChatEntry::Assistant("first words".into()));
        assert!(screen(&app).contains("first words"));
        app.chat.push(ChatEntry::Thinking("deep thoughts".into()));
        app.streaming_text = "still coming".into();
        let shown = screen(&app);
        assert!(shown.contains("first words") && shown.contains("still coming"));
        assert!(!shown.contains("deep thoughts"));
        app.show_thinking = true;
        assert!(screen(&app).contains("deep thoughts"));
        app.chat.clear();
        app.chat.push(ChatEntry::User("new topic".into()));
        let shown = screen(&app);
        assert!(shown.contains("you> new topic") && !shown.contains("first words"));
    }

    #[test]
    fn every_command_stays_in_the_conversation() {
        let tmp = TempDir::new().unwrap();
        let (mut app, mut slot, mut config) = idle_app(&tmp);
        let asked = |id: &str, name: &str, arguments| HarnessEvent::ToolCallRequested {
            id: id.into(),
            name: name.into(),
            arguments,
        };
        let done = |id: &str, name: &str, is_error, output: &str| HarnessEvent::ToolCallCompleted {
            id: id.into(),
            name: name.into(),
            is_error,
            preview: output.chars().take(180).collect(),
            output: output.into(),
            duration_ms: 1500,
        };
        let numbered = |n: usize| (1..=n).map(|i| format!("row {i}\n")).collect::<String>();
        app.ingest_event(HarnessEvent::TextDelta("Let me test".into()));
        // Two at once, which end in the other order.
        let first = serde_json::json!({ "command": "make test\necho \u{1b}[2Jend" });
        app.ingest_event(asked("a", "bash", first));
        app.ingest_event(asked(
            "b",
            "bash",
            serde_json::json!({ "command": "ls src" }),
        ));
        app.ingest_event(done("b", "bash", false, "lib.rs"));
        app.ingest_event(done("a", "bash", true, &numbered(9)));
        let code: String = (1..=8).map(|i| format!("let v{i};\n")).collect();
        let role = "explorer".to_string();
        app.ingest_event(HarnessEvent::Subagent {
            id: 1,
            role: role.clone(),
            event: Box::new(asked(
                "a",
                "code_execute",
                serde_json::json!({ "code": code }),
            )),
        });
        app.ingest_event(HarnessEvent::Subagent {
            id: 1,
            role,
            event: Box::new(done("a", "code_execute", false, "script done")),
        });

        // Without the list on the right.
        let left = |row: &str| row.chars().take(80).collect::<String>() + "\n";
        let shown: String = screen(&app).lines().map(left).collect();
        let at = |text: &str| {
            shown
                .find(text)
                .unwrap_or_else(|| panic!("{text}: {shown}"))
        };
        let order = [
            at("Let me test"),
            at("$ make test"),
            at("failed, 1.5 s"),
            at("… 5 more line(s)"),
            at("row 9"),
            at("$ ls src"),
            at("ok, 1.5 s"),
            at("lib.rs"),
            at("[explorer] [script] let v1;"),
            at("… 4 more line(s)"),
            at("script done"),
        ];
        assert!(order.is_sorted(), "{order:?} {shown}");
        assert!(
            !shown.contains("row 5") && !shown.contains("let v8"),
            "{shown}"
        );
        assert!(
            shown.contains("u{1b}[2J"),
            "hidden characters are visible: {shown}"
        );

        let ctrl_o = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
        handle_key(&mut app, ctrl_o, &mut slot, &mut None, &mut config);
        assert!(screen(&app).contains("let v8"));
        app.scroll_from_bottom = 12;
        assert!(screen(&app).contains("row 5"), "{}", screen(&app));
    }

    #[test]
    fn an_earlier_session_can_be_opened() {
        let tmp = TempDir::new().unwrap();
        let (mut app, mut slot, mut config) = idle_app(&tmp);
        let mut earlier = Session::new("mock://echo", tmp.path().into());
        earlier.id = "earlier".into();
        let asked = crate::llm::types::Message::user("Fix the parser");
        earlier.messages.push(asked);
        earlier.save().unwrap();
        for line in ["/sessions", "/resume 1"] {
            assert!(!handle_tui_slash(&mut app, line, &mut slot, &mut config));
            assert!(screen(&app).contains("Fix the parser"), "{line}");
        }
        assert_eq!((app.session_id.as_str(), app.history.len()), ("earlier", 1));
        handle_tui_slash(&mut app, "/resume 7", &mut slot, &mut config);
        assert!(screen(&app).contains("[err] there is no session"));
    }

    #[test]
    fn messages_of_other_sessions_can_be_written_again() {
        let tmp = TempDir::new().unwrap();
        for (id, texts) in [
            ("one", &["Fix the parser", "And the\nlexer"][..]),
            ("two", &["Write docs", "Fix the parser"]),
        ] {
            let mut session = Session::new("mock://echo", tmp.path().into());
            session.id = id.into();
            for text in texts {
                let message = crate::llm::types::Message::user(*text);
                session.messages.push(message);
            }
            session.save().unwrap();
            // Their order is that of their files.
            std::thread::sleep(Duration::from_millis(20));
        }
        let before = |but| Session::written_before(tmp.path(), but);
        let (lexer, docs, parser) = ("And the\nlexer", "Write docs", "Fix the parser");
        assert_eq!(before(""), [lexer, docs, parser]);
        assert_eq!(before("two"), [parser, lexer]);

        let (mut app, mut slot, mut config) = idle_app(&tmp);
        app.workspace = tmp.path().into();
        let mut key = |app: &mut TuiApp, code, modifiers| {
            let event = KeyEvent::new(code, modifiers);
            handle_key(app, event, &mut slot, &mut None, &mut config);
        };
        let (none, ctrl) = (KeyModifiers::NONE, KeyModifiers::CONTROL);
        app.history.push("new".into());
        app.read_older();
        app.insert_text("draft");
        // What comes while the user looks at a message does not change which one that is.
        key(&mut app, KeyCode::Up, none);
        while !app.poll_older() {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(app.input, "new");
        for expected in [parser, docs, lexer, lexer] {
            // At the first line, and thus not a step within the message.
            app.cursor = 0;
            key(&mut app, KeyCode::Up, none);
            assert_eq!(app.input, expected);
        }
        for _ in 0..4 {
            key(&mut app, KeyCode::Down, none);
        }
        assert_eq!(app.input, "draft");

        key(&mut app, KeyCode::Char('r'), ctrl);
        let shown = screen(&app);
        assert!(shown.contains("4 message(s)") && shown.contains("And the lexer"));
        for c in "THE pars".chars() {
            key(&mut app, KeyCode::Char(c), none);
        }
        assert!(screen(&app).contains("1 message(s)"));
        key(&mut app, KeyCode::Esc, none);
        assert_eq!(app.input, "draft");
        key(&mut app, KeyCode::Char('r'), ctrl);
        key(&mut app, KeyCode::Char('r'), ctrl);
        key(&mut app, KeyCode::Enter, none);
        assert!(app.recall.is_none() && !app.busy);
        assert_eq!(app.input, parser);
        for expected in ["new", "draft"] {
            key(&mut app, KeyCode::Down, none);
            assert_eq!(app.input, expected);
        }
    }

    #[test]
    fn the_user_can_go_back_and_write_elsewhere() {
        let tmp = TempDir::new().unwrap();
        let (mut app, mut slot, mut config) = idle_app(&tmp);
        let harness = slot.as_mut().unwrap();
        for text in ["Fix the parser", "And the lexer"] {
            let sink = crate::agent::CollectingEventSink::default();
            harness.run_prompt(text, Vec::new(), &sink).unwrap();
        }
        handle_tui_slash(&mut app, "/rewind", &mut slot, &mut config);
        assert!(
            screen(&app).contains("2. Fix the parser"),
            "{}",
            screen(&app)
        );
        handle_tui_slash(&mut app, "/rewind 1", &mut slot, &mut config);
        assert_eq!(app.input, "And the lexer");
        let is_there = |text: &str| {
            let mut entries = app.chat.iter();
            entries.any(|entry| matches!(entry, ChatEntry::User(said) if said == text))
        };
        assert!(is_there("Fix the parser") && !is_there("And the lexer"));

        let ctrl_g = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL);
        handle_key(&mut app, ctrl_g, &mut slot, &mut None, &mut config);
        assert!(std::mem::take(&mut app.open_editor));
        app.take_edited(Ok("two\nlines".into()));
        assert_eq!((app.input.as_str(), app.cursor), ("two\nlines", 9));
        app.take_edited(Err(anyhow::anyhow!("no editor")));
        assert_eq!(app.input, "two\nlines");
        assert!(screen(&app).contains("no editor"));
    }

    #[cfg(unix)]
    #[test]
    fn a_command_of_the_user_runs_like_a_turn() {
        let tmp = TempDir::new().unwrap();
        let (mut app, mut slot, mut config) = idle_app(&tmp);
        let mut worker = None;
        submit(
            &mut app,
            "!echo $((40 + 2))".into(),
            &mut slot,
            &mut worker,
            &mut config,
        );
        assert!(app.busy && app.runs_own);
        let wait = Duration::from_secs(20);
        let done = worker.unwrap().recv_timeout(wait).unwrap();
        assert!(matches!(done, WorkerMsg::Finished(_, Ok(output)) if output == "42"));
        // While the model works, it waits.
        let (mut app, _, mut config) = working_app(&tmp);
        app.insert_text("!ls");
        press(&mut app, &mut config, &[KeyCode::Enter]);
        assert_eq!(app.queued, ["!ls"]);
        for (line, command) in [
            ("!ls -l", Some("ls -l")),
            ("![a](b.png)", None),
            ("!", None),
        ] {
            assert_eq!(crate::repl::own_command(line), command);
        }
    }

    fn small_app(dir: &TempDir) -> (TuiApp, AgentHarness) {
        let client = LlmClient::from_spec("mock://echo", ClientOptions::default());
        let root = dir.path().to_path_buf();
        let policy = WorkspacePolicy::new(root, PermissionMode::WorkspaceWrite).unwrap();
        let harness = AgentHarness::new(Arc::new(client), policy, AgentConfig::default());
        let app = TuiApp::from_harness(&harness, &HarnessConfig::default(), false);
        (app, harness)
    }

    fn drawn(app: &TuiApp, width: u16) -> ratatui::buffer::Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        terminal.backend().buffer().clone()
    }

    #[test]
    fn replies_are_laid_out_and_can_be_copied() {
        let tmp = TempDir::new().unwrap();
        let (mut app, mut slot, mut config) = idle_app(&tmp);
        app.copy = |text| match text {
            "Run **this**:\n```sh\nmake\n```" | "make" => Ok(None),
            other => Err(format!("wrong: {other}")),
        };
        let mut run = |app: &mut TuiApp, line| {
            handle_tui_slash(app, line, &mut slot, &mut config);
            screen(app)
        };
        assert!(run(&mut app, "/copy").contains("[err] there is no reply"));
        app.chat.push(ChatEntry::Assistant("Before".into()));
        app.streaming_text = "Run **this**:\n```sh\nmake\n```".into();
        let coming = screen(&app);
        app.finish_streaming();
        let done = run(&mut app, "/copy");
        for shown in [coming, done.clone()] {
            assert!(shown.contains("Run this:") && !shown.contains("```"));
        }
        assert!(
            done.contains("[sys] Copied the last reply (4 lines)."),
            "{done}"
        );
        assert!(run(&mut app, "/copy code").contains("Copied the last code (1 line)."));
        assert!(run(&mut app, "/copy x").contains("[err] use /copy"));
    }

    #[test]
    fn colors_suit_any_terminal() {
        let dir = TempDir::new().unwrap();
        let (mut app, _harness) = small_app(&dir);
        app.no_color = false;
        app.chat = vec![
            ChatEntry::Assistant("short".into()),
            ChatEntry::Error("wrong ".repeat(60)),
        ];
        let colors = |app: &TuiApp, text: &str| {
            let buffer = drawn(app, 120);
            let rows = buffer.content.chunks(120);
            let mut found = Vec::new();
            for row in rows {
                let line: String = row.iter().map(|cell| cell.symbol()).collect();
                if let Some(at) = line.find(text) {
                    let at = line[..at].chars().count();
                    found.push(row[at].fg);
                }
            }
            found
        };
        assert_eq!(colors(&app, "short"), [Color::Reset]);
        let wrapped = colors(&app, "wrong");
        assert!(wrapped.len() > 2 && wrapped.iter().all(|c| *c == Color::Red));
        // The same places in the colors of a light terminal, which asks for no more than that.
        let (fg, _) = Theme::Light.cell(Color::Red, Color::Reset);
        app.is_light = true;
        assert!(colors(&app, "wrong").iter().all(|c| *c == fg));
        assert_eq!(colors(&app, "KESTREL"), [Color::Indexed(231)]);
        let mut config = HarnessConfig::default();
        let mut run = |app: &mut TuiApp, line| {
            handle_tui_slash(app, line, &mut None, &mut config);
            screen(app)
        };
        assert!(run(&mut app, "/theme").contains("The theme is auto."));
        assert!(run(&mut app, "/theme pink").contains("[err] there is no theme `pink`"));
        assert!(run(&mut app, "/theme dark").contains("The theme is dark now."));
        app.chat.truncate(2);
        assert!(colors(&app, "wrong").iter().all(|c| *c == Color::Red));
        run(&mut app, "/theme auto");
        assert_eq!(config.theme, Theme::Auto);
        app.no_color = true;
        let plain = drawn(&app, 120);
        assert!(plain
            .content
            .iter()
            .all(|c| c.fg == Color::Reset && c.bg == Color::Reset));
    }

    #[test]
    fn a_narrow_terminal_shows_only_the_conversation() {
        let dir = TempDir::new().unwrap();
        let (app, _harness) = small_app(&dir);
        let text = |width| {
            let cells = drawn(&app, width).content;
            cells.iter().map(|cell| cell.symbol()).collect::<String>()
        };
        assert!(text(120).contains("Controls"));
        let narrow = text(80);
        assert!(!narrow.contains("Controls") && !narrow.contains("Code Mode & Tools"));
        assert!(narrow.contains("twice: Quit") && narrow.contains("workspace-write"));
    }

    #[test]
    fn a_running_turn_can_be_looked_at() {
        let dir = TempDir::new().unwrap();
        let (mut app, harness) = small_app(&dir);
        harness.plan.lock().unwrap().push(crate::session::PlanStep {
            title: "Write the parser".into(),
            status: "in_progress".into(),
        });
        harness.note_usage();
        app.busy = true;
        let mut config = HarnessConfig::default();
        for (line, answer) in [
            ("/plan", "Write the parser"),
            ("/diff", "changed no files"),
            ("/tokens", "Session usage"),
            ("/tasks", "no background tasks"),
            ("/mode interactive", "from the next step on"),
        ] {
            app.insert_text(line);
            press(&mut app, &mut config, &[KeyCode::Enter]);
            let said = app.chat.last().unwrap().text().to_string();
            assert!(said.contains(answer), "{line}: {said}");
        }
        assert!(app.queued.is_empty());
        assert_eq!(
            harness.control.take_mode(),
            Some(PermissionMode::Interactive)
        );
    }
}
