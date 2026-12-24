use crate::agent::{AgentHarness, EventSink, HarnessEvent};
use crate::config::{CatalogItem, HarnessConfig, ModelProfile};
use crate::credentials::{account, clean_key};
use crate::llm::capabilities::{ModelSpec, ProviderKind};
use crate::llm::types::ContentPart;
use crate::llm::{check_api_key, effective_base_url, is_key_missing, KeyCheck, LlmClient};
use crate::policy::{ApprovalDecision, ApprovalRequest, ChannelApprovalHandler, PermissionMode};
use crate::session::{Said, Session};
use crate::status::{self, Activity};
use crate::turn::TurnControl;
use anyhow::Result;
use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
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
}

#[derive(Debug, Clone)]
pub struct ToolLogEntry {
    pub name: String,
    pub status: String,
    pub detail: String,
    pub is_error: bool,
}

enum WorkerMsg {
    Event(HarnessEvent),
    Finished(Box<AgentHarness>, Result<String, String>),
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

/// Entry displayed in the TUI `F3` Skills & Commands Palette.
#[derive(Debug, Clone)]
pub struct PaletteEntry {
    pub slash: String,
    pub kind: String,
    pub source: String,
    pub description: String,
}

/// Pure, backend-agnostic TUI application state (renderable to `CrosstermBackend` or `TestBackend`).
pub struct TuiApp {
    pub active_model: String,
    pub permission_mode: PermissionMode,
    pub workspace_display: String,
    pub session_id: String,
    pub show_thinking: bool,
    pub busy: bool,
    pub tick: usize,
    pub input: String,
    pub cursor: usize,
    pub history: Vec<String>,
    pub history_idx: Option<usize>,
    pub chat: Vec<ChatEntry>,
    pub streaming_text: String,
    pub streaming_thinking: String,
    pub tools_log: Vec<ToolLogEntry>,
    pub scroll_from_bottom: u16,
    pub total_in_tokens: u64,
    pub total_out_tokens: u64,
    pub total_cost_usd: f64,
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
}

impl TuiApp {
    fn accepts_text(&self) -> bool {
        self.pending_approval.is_none()
            && !self.show_model_picker
            && !self.show_command_palette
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
        if self.busy && !self.stopping {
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
            history_idx: None,
            chat: Vec::new(),
            streaming_text: String::new(),
            streaming_thinking: String::new(),
            tools_log: Vec::new(),
            scroll_from_bottom: 0,
            total_in_tokens: harness.session.total_usage.input_tokens,
            total_out_tokens: harness.session.total_usage.output_tokens,
            total_cost_usd: harness.session.total_cost_usd,
            running_bg_tasks: harness.tasks.running_count(),
            activity: None,
            status_message:
                "Ready — F2/Ctrl+P: Models | F3/Ctrl+K: Skills & Commands | F4: Thinking | Ctrl+C: Quit"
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
        for problem in &config.unknown_settings {
            let note = format!("Unknown setting in {problem}");
            app.chat.push(ChatEntry::System(note));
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
                name, arguments, ..
            } => {
                let preview = serde_json::to_string(&arguments).unwrap_or_default();
                let short = if preview.chars().count() > 64 {
                    format!("{}...", preview.chars().take(64).collect::<String>())
                } else {
                    preview
                };
                self.tools_log.push(ToolLogEntry {
                    name,
                    status: "run".into(),
                    detail: short,
                    is_error: false,
                });
            }
            HarnessEvent::ToolCallCompleted {
                name,
                is_error,
                preview,
                duration_ms,
                ..
            } => {
                let tag = if is_error {
                    format!("err {duration_ms}ms")
                } else {
                    format!("ok {duration_ms}ms")
                };
                if let Some(last) = self
                    .tools_log
                    .iter_mut()
                    .rev()
                    .find(|t| t.name == name && t.status == "run")
                {
                    last.status = tag;
                    last.is_error = is_error;
                    last.detail = preview
                        .lines()
                        .next()
                        .unwrap_or("")
                        .chars()
                        .take(72)
                        .collect();
                } else {
                    self.tools_log.push(ToolLogEntry {
                        name,
                        status: tag,
                        detail: preview
                            .lines()
                            .next()
                            .unwrap_or("")
                            .chars()
                            .take(72)
                            .collect(),
                        is_error,
                    });
                }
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
            HarnessEvent::TurnFinished { steps, usage } => {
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
            HarnessEvent::Subagent { role, event, .. } => match *event {
                HarnessEvent::ToolCallRequested { name, .. } => {
                    self.status_message = format!("{role}: {name}...");
                }
                event => {
                    if let Some(detail) = event.summary() {
                        self.tools_log.push(ToolLogEntry {
                            name: role,
                            status: "agent".into(),
                            detail: detail.chars().take(72).collect(),
                            is_error: matches!(event, HarnessEvent::ToolCallCompleted { .. }),
                        });
                    }
                }
            },
            _ => {}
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
    pub fn scroll_approval(&mut self, lines: isize) {
        let from = self.approval_scroll.get();
        self.approval_scroll.set(from.saturating_add_signed(lines));
    }

    pub fn render(&self, f: &mut Frame) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(8),
                Constraint::Length(3),
            ])
            .split(f.area());

        // 1. Header bar
        let spinner = if self.busy {
            const FRAMES: [&str; 4] = ["|", "/", "-", "\\"];
            format!(" [BUSY {}]", FRAMES[self.tick % FRAMES.len()])
        } else {
            " [IDLE]".to_string()
        };
        let header_line = Line::from(vec![
            Span::styled(
                " KESTREL TUI ",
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
            Span::raw(format!(
                "  |  tok:{}in/{}out (${:.4})",
                self.total_in_tokens, self.total_out_tokens, self.total_cost_usd
            )),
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
            .constraints([Constraint::Percentage(68), Constraint::Percentage(32)])
            .split(chunks[1]);

        let mut chat_lines: Vec<Line> = Vec::new();
        for entry in &self.chat {
            match entry {
                ChatEntry::User(s) => {
                    let style = Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD);
                    for line in format!("you> {s}").lines() {
                        chat_lines.push(Line::styled(line.to_string(), style));
                    }
                    chat_lines.push(Line::raw(""));
                }
                ChatEntry::Assistant(s) => {
                    for line in s.lines() {
                        chat_lines.push(Line::from(Span::styled(
                            line.to_string(),
                            Style::default().fg(Color::White),
                        )));
                    }
                    chat_lines.push(Line::raw(""));
                }
                ChatEntry::Thinking(th) => {
                    if self.show_thinking {
                        for line in th.lines() {
                            chat_lines.push(Line::from(Span::styled(
                                format!("  [think] {line}"),
                                Style::default()
                                    .fg(Color::DarkGray)
                                    .add_modifier(Modifier::ITALIC),
                            )));
                        }
                        chat_lines.push(Line::raw(""));
                    }
                }
                ChatEntry::System(s) => {
                    let style = Style::default().fg(Color::Yellow);
                    for line in format!("[sys] {s}").lines() {
                        chat_lines.push(Line::styled(line.to_string(), style));
                    }
                    chat_lines.push(Line::raw(""));
                }
                ChatEntry::Error(s) => {
                    let style = Style::default().fg(Color::Red);
                    for line in format!("[err] {s}").lines() {
                        chat_lines.push(Line::styled(line.to_string(), style));
                    }
                    chat_lines.push(Line::raw(""));
                }
            }
        }
        if self.show_thinking && !self.streaming_thinking.is_empty() {
            for line in self.streaming_thinking.lines() {
                chat_lines.push(Line::from(Span::styled(
                    format!("  [think] {line}"),
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::ITALIC),
                )));
            }
        }
        if !self.streaming_text.is_empty() {
            for line in self.streaming_text.lines() {
                chat_lines.push(Line::from(Span::styled(
                    line.to_string(),
                    Style::default().fg(Color::Green),
                )));
            }
        }

        let visible_h = main_cols[0].height.saturating_sub(2) as usize;
        let inner_w = main_cols[0].width.saturating_sub(2) as usize;
        // Wrapped here rather than by the widget: scrolling to the end needs the real row count.
        let rows: Vec<Line> = chat_lines
            .into_iter()
            .flat_map(|l| wrap_line(l, inner_w))
            .collect();
        let max_scroll = rows.len().saturating_sub(visible_h);
        let first = max_scroll.saturating_sub(self.scroll_from_bottom as usize);
        let visible: Vec<Line> = rows.into_iter().skip(first).take(visible_h).collect();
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
                ListItem::new(vec![
                    Line::from(vec![
                        Span::styled(format!("[{}] ", t.status), Style::default().fg(color)),
                        Span::styled(&t.name, Style::default().add_modifier(Modifier::BOLD)),
                    ]),
                    Line::from(Span::styled(
                        format!("  {}", t.detail),
                        Style::default().fg(Color::DarkGray),
                    )),
                ])
            })
            .collect();
        let tools_widget = List::new(tool_items).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Code Mode & Tools "),
        );
        f.render_widget(tools_widget, right_rows[0]);

        let info_lines = vec![
            Line::from(format!("Workspace: {}", self.workspace_display)),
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
            Line::from("Ctrl+V / /image : Attach an image"),
            Line::from("/undo /quit : Undo / Exit"),
        ];
        let info_widget = Paragraph::new(info_lines)
            .wrap(Wrap { trim: false })
            .block(Block::default().borders(Borders::ALL).title(" Controls "));
        f.render_widget(info_widget, right_rows[1]);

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
        // Scroll sideways so the cursor stays visible in long input.
        let before_cursor = Line::raw(display_input(&self.input[..self.cursor])).width();
        let input_w = chunks[2].width.saturating_sub(5) as usize;
        let skip = before_cursor.saturating_sub(input_w);
        let full_input = display_input(&self.input);
        let shown = skip_columns(&full_input, skip);
        let input_widget = Paragraph::new(format!("> {shown}")).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan))
                .title(input_title)
                .title_bottom(self.input_hint()),
        );
        f.render_widget(input_widget, chunks[2]);

        if !self.show_model_picker {
            let cx = chunks[2].x + 3 + (before_cursor - skip) as u16;
            let cy = chunks[2].y + 1;
            if cx < chunks[2].x + chunks[2].width.saturating_sub(1) {
                f.set_cursor_position((cx, cy));
            }
        }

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
                        Style::default().fg(Color::White)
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
                        Style::default().fg(Color::White)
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
            if req.can_be_saved() {
                let label = "[s] Allow this exact command in this project from now on";
                choices.insert(2, (label.into(), Color::Cyan));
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
                .map(|line| Line::styled(line.clone(), Style::default().fg(Color::White)))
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

/// Pasted text may contain newlines; the input bar has a single row.
fn display_input(s: &str) -> String {
    s.replace('\n', "⏎").replace('\t', " ")
}

fn skip_columns(s: &str, columns: usize) -> &str {
    let mut skipped = 0;
    let mut buf = [0u8; 4];
    for (i, c) in s.char_indices() {
        if skipped >= columns {
            return &s[i..];
        }
        skipped += Span::raw(&*c.encode_utf8(&mut buf)).width();
    }
    if columns == 0 {
        s
    } else {
        ""
    }
}

/// Splits a single-style line into rows of at most `width` columns, preferably at spaces.
fn wrap_line(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    if width == 0 || line.width() <= width || line.spans.len() != 1 {
        return vec![line];
    }
    let style = line.spans[0].style;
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

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(
        io::stdout(),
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
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
    let backend = CrosstermBackend::new(stdout);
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
    harness.policy.approval = Arc::new(ChannelApprovalHandler::new(approval_tx));
    let mut app = TuiApp::from_harness(&harness, config, show_thinking);
    let mut harness_slot: Option<AgentHarness> = Some(harness);
    let mut worker_rx: Option<Receiver<WorkerMsg>> = None;

    loop {
        app.tick = app.tick.wrapping_add(1);

        // Poll pending interactive approval requests from the worker thread without blocking.
        if app.pending_approval.is_none() {
            if let Ok(req) = approval_rx.try_recv() {
                app.status_message =
                    "Approval required — press [y] allow, [a] always, [n] deny".into();
                app.pending_approval = Some(req);
                app.approval_scroll.set(0);
            }
        }

        // Drain worker channel messages without blocking UI rendering.
        let mut finished = None;
        if let Some(ref rx) = worker_rx {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    WorkerMsg::Event(ev) => app.ingest_event(ev),
                    WorkerMsg::Finished(h, res) => {
                        finished = Some((h, res));
                        break;
                    }
                }
            }
        }
        if let Some((h, res)) = finished {
            app.busy = false;
            app.stopping = false;
            app.steering.clear();
            app.pending_approval = None;
            let unsent = h.control.take_unsent();
            let go_on = res.is_ok() && !h.was_stopped;
            app.active_model = h.client.spec.canonical_id();
            app.total_in_tokens = h.session.total_usage.input_tokens;
            app.total_out_tokens = h.session.total_usage.output_tokens;
            app.total_cost_usd = h.session.total_cost_usd;
            app.running_bg_tasks = h.tasks.running_count();
            match res {
                Ok(reply) => {
                    app.finish_turn(reply);
                }
                Err(err) => {
                    app.streaming_text.clear();
                    app.streaming_thinking.clear();
                    app.chat.push(ChatEntry::Error(err));
                    app.status_message = "Turn failed — see conversation pane".into();
                    offer_key_prompt(&mut app, &h.client);
                }
            }
            if let Err(e) = h.session.save() {
                app.status_message = format!("This session could not be saved: {e:#}");
            }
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

        poll_key_check(&mut app, &mut harness_slot);
        terminal.draw(|f| app.render(f))?;

        if app.should_quit {
            break;
        }

        if event::poll(Duration::from_millis(33))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    handle_key(&mut app, key, &mut harness_slot, &mut worker_rx, config);
                }
                // Arrives whole, so a multi-line paste is not submitted at its first newline.
                Event::Paste(text) if app.key_prompt.is_some() => {
                    if let Some(p) = app.key_prompt.as_mut().filter(|p| p.checking.is_none()) {
                        p.input.push_str(&text);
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
        app.open_key_prompt(client.spec.provider, opts.base_url.as_deref());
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
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        if let Some(req) = app.pending_approval.take() {
            let _ = req.reply_tx.send(ApprovalDecision::Deny);
        }
        app.should_quit = true;
        return;
    }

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

    match key.code {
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
        KeyCode::PageUp => {
            app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(8);
        }
        KeyCode::PageDown => {
            app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(8);
        }
        KeyCode::Up => {
            if !app.history.is_empty() {
                let idx = match app.history_idx {
                    None => app.history.len() - 1,
                    Some(i) => i.saturating_sub(1),
                };
                app.history_idx = Some(idx);
                app.input = app.history[idx].clone();
                app.cursor = app.input.len();
            }
        }
        KeyCode::Down => {
            if let Some(i) = app.history_idx {
                if i + 1 < app.history.len() {
                    let next = i + 1;
                    app.history_idx = Some(next);
                    app.input = app.history[next].clone();
                    app.cursor = app.input.len();
                } else {
                    app.history_idx = None;
                    app.input.clear();
                    app.cursor = 0;
                }
            }
        }
        KeyCode::Left => app.cursor_left(),
        KeyCode::Right => app.cursor_right(),
        KeyCode::Backspace => app.backspace(),
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.insert_text(c.encode_utf8(&mut [0; 4]));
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
                "/model" | "/help" | "/image" => {
                    handle_tui_slash(app, &line, harness_slot, config);
                }
                command if command.starts_with('/') => app.queue(line),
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
        app.streaming_text.clear();
        app.streaming_thinking.clear();
        app.status_message = format!("Thinking with {}...", app.active_model);
        h.control.begin();
        let (tx, rx) = mpsc::channel();
        *worker_rx = Some(rx);
        std::thread::spawn(move || {
            let sink = ChannelEventSink(tx.clone());
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let result = if is_command {
                    h.run_command_with(&line, images, &sink)
                } else {
                    h.run_prompt(&line, images, &sink)
                };
                result.map_err(|e| format!("{e:#}"))
            }))
            .unwrap_or_else(|_| Err("internal error: the agent crashed".into()));
            let _ = tx.send(WorkerMsg::Finished(Box::new(h), res));
        });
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
            }
            app.status_message = "Conversation cleared".into();
        }
        "/help" => {
            app.chat.push(ChatEntry::System(
                "Commands: /model <spec>, /models, /login [provider], /skills, /plugins, /commands, /review, /fix, /test, /refactor, /mode <mode>, /image [file], /undo, /clear, /quit. Keys: Ctrl+V (image from the clipboard), F2/Ctrl+P (Models), F3/Ctrl+K (Skills & Commands), F4 (Thinking). While the model works: Enter (steer), Tab (queue), Esc (stop).".into(),
            ));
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
        "/skills" => {
            if let Some(h) = harness_slot.as_ref() {
                if h.skills.is_empty() {
                    app.chat
                        .push(ChatEntry::System("No SKILL.md skills discovered.".into()));
                } else {
                    let lines: Vec<String> = h
                        .skills
                        .list()
                        .into_iter()
                        .map(|s| {
                            format!(
                                "/{} [{}] — {}",
                                s.meta.name,
                                s.source.label(),
                                s.meta.description
                            )
                        })
                        .collect();
                    app.chat.push(ChatEntry::System(lines.join("\n")));
                }
            }
        }
        "/plugins" => {
            if let Some(h) = harness_slot.as_ref() {
                if h.plugins.is_empty() {
                    app.chat
                        .push(ChatEntry::System("No plugins installed.".into()));
                } else {
                    let lines: Vec<String> = h
                        .plugins
                        .list()
                        .into_iter()
                        .map(|p| {
                            format!(
                                "{} v{} [{} | {}]",
                                p.manifest.name,
                                p.manifest.version,
                                if p.enabled { "enabled" } else { "disabled" },
                                p.trust.label()
                            )
                        })
                        .collect();
                    app.chat.push(ChatEntry::System(lines.join("\n")));
                }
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
            let mut sub = arg.split_whitespace();
            if sub.next() == Some("add") {
                if let (Some(alias), Some(spec_str)) = (sub.next(), sub.next()) {
                    let base_url = sub.next().map(ToString::to_string);
                    let parsed = ModelSpec::parse(spec_str);
                    let prof = ModelProfile {
                        provider: Some(parsed.provider.as_str().to_string()),
                        model: Some(parsed.model.clone()),
                        base_url,
                        ..Default::default()
                    };
                    let ws = harness_slot
                        .as_ref()
                        .map(|h| h.policy.canonical_root.clone())
                        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
                    let cfg_path = HarnessConfig::default_user_config_path(&ws, false);
                    match HarnessConfig::add_custom_model(&cfg_path, alias, prof.clone()) {
                        Ok(()) => {
                            config.profiles.insert(alias.to_string(), prof);
                            app.catalog = config.all_models();
                            app.chat.push(ChatEntry::System(format!(
                                "Added custom model `{alias}` -> `{}`",
                                parsed.canonical_id()
                            )));
                        }
                        Err(e) => app.chat.push(ChatEntry::Error(e.to_string())),
                    }
                } else {
                    app.chat.push(ChatEntry::System(
                        "Usage: /models add <alias> <provider/model> [base_url]".into(),
                    ));
                }
            } else {
                app.catalog = config.all_models();
                app.model_filter.clear();
                app.model_picker_idx = 0;
                app.show_model_picker = true;
            }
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
                switch_model(app, arg, harness_slot, config);
            }
        }
        "/mode" => {
            let m = match arg {
                "read-only" => Some(PermissionMode::ReadOnly),
                "workspace-write" | "workspace" => Some(PermissionMode::WorkspaceWrite),
                "interactive" => Some(PermissionMode::Interactive),
                _ => None,
            };
            if let (Some(mode), Some(h)) = (m, harness_slot.as_mut()) {
                h.set_permission_mode(mode);
                app.permission_mode = mode;
                app.status_message = format!("Permission mode: {}", mode.as_str());
            } else {
                app.chat.push(ChatEntry::System(
                    "Usage: /mode <read-only|workspace-write|interactive>".into(),
                ));
            }
        }
        "/undo" => {
            if let Some(h) = harness_slot.as_ref() {
                match h.checkpoints.undo_last_turn() {
                    Ok(paths) if paths.is_empty() => {
                        app.chat.push(ChatEntry::System("Nothing to undo.".into()));
                    }
                    Ok(paths) => {
                        app.chat.push(ChatEntry::System(format!(
                            "Reverted {} file(s).",
                            paths.len()
                        )));
                    }
                    Err(e) => app.chat.push(ChatEntry::Error(e.to_string())),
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
    fn input_scrolls_by_columns() {
        assert_eq!(skip_columns("héllo", 0), "héllo");
        assert_eq!(skip_columns("héllo", 2), "llo");
        assert_eq!(skip_columns("狐狸x", 2), "狸x");
        assert_eq!(skip_columns("ab", 5), "");
    }

    /// A screen whose turn is running: the harness is away, as it is on the worker thread.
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
}
