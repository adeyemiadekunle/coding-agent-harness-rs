use crate::agent::{AgentHarness, TerminalEventSink};
use crate::config::HarnessConfig;
use crate::llm::capabilities::{ModelSpec, ToolCallMode};
use crate::llm::{is_key_missing, list_provider_models, live_providers, ClientOptions};
use crate::session::{Said, Session};
use crate::session_commands::Watch;
use crate::turn::TurnControl;
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::io::{self, BufRead, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub fn run_repl(
    harness: &mut AgentHarness,
    config: &mut HarnessConfig,
    show_thinking: bool,
) -> Result<()> {
    say_out!(
        "\x1b[1mkestrel\x1b[0m | model: \x1b[36m{}\x1b[0m | mode: \x1b[33m{}\x1b[0m | workspace: {}",
        harness.client.spec.canonical_id(),
        harness.policy.mode.as_str(),
        harness.policy.workspace_root.display()
    );
    println!("Type a coding prompt or `/help` for commands. `/quit` to exit.\n");
    show_last(&harness.session);

    let sink = TerminalEventSink::new(show_thinking).while_typing();
    let waits = Arc::new(AtomicBool::new(false));
    let is_waiting = waits.clone();
    harness.tasks.on_end(move |task| {
        // After a turn, it is on the line where the user types.
        if is_waiting.load(Ordering::Relaxed) {
            eprintln!(
                "\n{} The model hears of it with your next message.",
                task.news()
            );
            crate::notify::tell("Kestrel saw a background command end");
            write_out!("\x1b[1;34m>\x1b[0m ");
            let _ = io::stdout().flush();
        } else {
            eprintln!("\n{}", task.news());
        }
    });
    // Lines typed during a turn that run after it.
    let mut queued: VecDeque<String> = VecDeque::new();

    loop {
        if let Some(line) = queued.pop_front() {
            say_out!("\x1b[1;34m>\x1b[0m {line}");
            if !handle_line(&line, harness, config, &sink, &mut queued) {
                break;
            }
            continue;
        }
        write_out!("\x1b[1;34m>\x1b[0m ");
        let _ = io::stdout().flush();

        // Bytes, because pasted text that is not valid UTF-8 should not end the session.
        let mut raw = Vec::new();
        // Locked only while reading, because questions during a turn read answers too.
        waits.store(true, Ordering::Relaxed);
        let n = io::stdin().lock().read_until(b'\n', &mut raw)?;
        waits.store(false, Ordering::Relaxed);
        crate::notify::seen();
        let line = String::from_utf8_lossy(&raw);
        if n == 0 {
            println!();
            break;
        }
        if !handle_line(line.trim(), harness, config, &sink, &mut queued) {
            break;
        }
    }

    Ok(())
}

/// Reminds the user of where a session that goes on was.
fn show_last(session: &Session) {
    let earlier = session.transcript();
    let is_user = |said: &Said| matches!(said, Said::User(_));
    let Some(from) = earlier.iter().rposition(is_user) else {
        return;
    };
    let count = earlier.iter().filter(|said| is_user(said)).count();
    println!("This session goes on, after {count} message(s) from you. The last one:\n");
    for said in &earlier[from..] {
        match said {
            Said::User(text) => say_out!("\x1b[1;34m>\x1b[0m {text}\n"),
            Said::Assistant(text) => println!("{text}\n"),
            Said::Summarized => {}
        }
    }
}

/// Runs a command or prompt. Returns whether to go on.
fn handle_line(
    input: &str,
    harness: &mut AgentHarness,
    config: &mut HarnessConfig,
    sink: &TerminalEventSink,
    queued: &mut VecDeque<String>,
) -> bool {
    if input.is_empty() {
        return true;
    }
    // A script must not run commands because a line of it happens to start like this.
    if let Some(command) = own_command(input).filter(|_| io::stdin().is_terminal()) {
        run_own_command(command, harness);
        return true;
    }
    if !input.starts_with('/') {
        run_turn(input, Vec::new(), harness, sink, queued);
        return true;
    }
    let outcome = handle_slash_command(input, harness, config).unwrap_or_else(|e| {
        say_err!("\x1b[31m[error]\x1b[0m {e:#}");
        SlashOutcome::Continue
    });
    match outcome {
        SlashOutcome::Continue => true,
        SlashOutcome::Quit => false,
        SlashOutcome::RunPrompt(expanded, images) => {
            run_turn(&expanded, images, harness, sink, queued);
            true
        }
    }
}

/// The command in `!command`, which the user runs. An image in Markdown starts alike.
pub(crate) fn own_command(line: &str) -> Option<&str> {
    let command = line.strip_prefix('!')?.trim();
    (!command.is_empty() && !line.starts_with("![")).then_some(command)
}

fn run_own_command(command: &str, harness: &mut AgentHarness) {
    #[cfg(unix)]
    let result = {
        let control = harness.control.clone();
        control.begin();
        let interrupt = crate::process::CatchInterrupt::new();
        let over = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            use std::sync::atomic::Ordering;
            s.spawn(|| {
                while !over.load(Ordering::Acquire) {
                    if interrupt.interrupted() {
                        control.stop();
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            });
            let result = harness.run_own_command(command);
            over.store(true, Ordering::Release);
            result
        })
    };
    #[cfg(not(unix))]
    let result = harness.run_own_command(command);
    match result {
        Ok(output) => println!("{}", crate::policy::visible(&output)),
        Err(e) => say_err!("\x1b[31m[error]\x1b[0m {e:#}"),
    }
}

/// Runs a turn. Meanwhile, lines that the user types go to the model, and Ctrl-C stops the turn.
fn run_turn(
    prompt: &str,
    images: Vec<crate::llm::types::ContentPart>,
    harness: &mut AgentHarness,
    sink: &TerminalEventSink,
    queued: &mut VecDeque<String>,
) {
    let control = harness.control.clone();
    let watch = Watch::new(harness);
    let result = with_typing(&control, &watch, queued, || {
        harness.run_prompt(prompt, images, sink)
    });
    if let Err(e) = &result {
        say_err!("\x1b[31m[error]\x1b[0m {e:#}");
    }
    // So that `--continue` finds it.
    if let Err(e) = harness.session.save() {
        say_err!("\x1b[33m[warning]\x1b[0m this session could not be saved: {e:#}");
    }
    if let Some(mode) = control.take_mode() {
        harness.set_permission_mode(mode);
    }
    crate::notify::tell(match &result {
        Err(_) => "Kestrel could not finish",
        Ok(_) => "Kestrel is done",
    });
    let mut unsent = control.take_unsent();
    if harness.was_stopped || result.is_err() {
        let (commands, prompts) = queued.drain(..).partition(|line| line.starts_with('/'));
        *queued = commands;
        unsent.extend::<VecDeque<String>>(prompts);
        for message in unsent {
            say_err!("\x1b[33m[not sent]\x1b[0m {message}");
        }
    }
}

/// Without a terminal, input is a script whose lines run one after the other.
#[cfg(unix)]
fn with_typing<T>(
    control: &TurnControl,
    watch: &Watch,
    queued: &mut VecDeque<String>,
    turn: impl FnOnce() -> T,
) -> T {
    use crate::process::{line_ready, CatchInterrupt, TERMINAL_INPUT};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    if !io::stdin().is_terminal() {
        return turn();
    }
    /// Ends the thread below, even if the turn panics.
    struct Over<'a>(&'a AtomicBool);
    impl Drop for Over<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    control.begin();
    let interrupt = CatchInterrupt::new();
    let over = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            while !over.load(Ordering::Acquire) {
                if interrupt.interrupted() {
                    control.stop();
                }
                let line = TERMINAL_INPUT.try_lock().ok().and_then(|_reading| {
                    let mut raw = Vec::new();
                    let read = line_ready(Duration::ZERO)
                        && io::stdin().lock().read_until(b'\n', &mut raw).is_ok();
                    read.then(|| String::from_utf8_lossy(&raw).trim().to_string())
                });
                if let Some(line) = line {
                    crate::notify::seen();
                    typed_during_turn(line, control, watch, queued);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let _over = Over(&over);
        turn()
    })
}

#[cfg(not(unix))]
fn with_typing<T>(
    _control: &TurnControl,
    _watch: &Watch,
    _queued: &mut VecDeque<String>,
    turn: impl FnOnce() -> T,
) -> T {
    turn()
}

#[cfg(unix)]
fn typed_during_turn(
    line: String,
    control: &TurnControl,
    watch: &Watch,
    queued: &mut VecDeque<String>,
) {
    let (command, rest) = line.split_once(char::is_whitespace).unwrap_or((&line, ""));
    match command {
        "" => return,
        "/stop" => {
            control.stop();
            return;
        }
        "/quit" | "/exit" => {
            queued.push_front(line);
            control.stop();
            return;
        }
        "/plan" | "/diff" | "/tokens" | "/usage" | "/tasks" | "/memory" | "/mode" => {
            let _hold = crate::status::hold();
            match watch.run(command, rest.trim()) {
                Some(Err(e)) => say_err!("\x1b[31m[error]\x1b[0m {e:#}"),
                said => eprintln!("{}", said.and_then(Result::ok).unwrap_or_default()),
            }
            return;
        }
        // Before the messages that wait, which are meant for the new model.
        "/model" => queued.push_front(line.clone()),
        "/queue" => queued.push_back(rest.trim().to_string()),
        _ if command.starts_with('/') => queued.push_back(line.clone()),
        _ if control.steer(&line) => return,
        _ => queued.push_back(line.clone()),
    }
    say_err!("\x1b[36m[queued]\x1b[0m runs after this turn");
}

/// Whether the user wants the model of `/model` as the default too.
pub(crate) fn keeps_model(arg: &str) -> (&str, bool) {
    match arg.strip_suffix("--default") {
        Some(model) if model.ends_with(char::is_whitespace) => (model.trim(), true),
        _ => (arg, false),
    }
}

/// Makes a model the default of the user, and says so.
pub(crate) fn keep_model(
    harness: &AgentHarness,
    config: &mut HarnessConfig,
    model: &str,
) -> Result<String> {
    let path = HarnessConfig::default_user_config_path(&harness.policy.workspace_root, false);
    HarnessConfig::set_default_model(&path, model)?;
    config.default_model = model.to_string();
    Ok(format!("It is the default now, in {}.", path.display()))
}

/// Changes the colors and keeps that for the next start, or lists the themes.
pub(crate) fn change_theme(
    harness: Option<&AgentHarness>,
    config: &mut HarnessConfig,
    arg: &str,
) -> Result<String> {
    use crate::theme::Theme;
    let names = Theme::ALL.map(Theme::as_str).join(", ");
    if arg.is_empty() {
        let now = config.theme.as_str();
        return Ok(format!(
            "The theme is {now}. Change it with /theme <name>: {names}."
        ));
    }
    let theme = Theme::parse(arg)
        .with_context(|| format!("there is no theme `{arg}`. There are {names}"))?;
    config.theme = theme;
    crate::theme::choose(theme);
    let name = theme.as_str();
    let Some(harness) = harness else {
        return Ok(format!(
            "The theme is {name} now. To keep it, choose it again when the model is done."
        ));
    };
    let path = HarnessConfig::default_user_config_path(&harness.policy.workspace_root, false);
    Ok(match HarnessConfig::set_theme(&path, theme) {
        Ok(()) => format!("The theme is {name} from now on, in {}.", path.display()),
        Err(e) => format!("The theme is {name} for now. It could not be saved: {e:#}"),
    })
}

enum SlashOutcome {
    Continue,
    Quit,
    RunPrompt(String, Vec<crate::llm::types::ContentPart>),
}

fn handle_slash_command(
    input: &str,
    harness: &mut AgentHarness,
    config: &mut HarnessConfig,
) -> Result<SlashOutcome> {
    let mut parts = input.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("");
    let arg = parts.next().unwrap_or("").trim();

    if let Some(said) = crate::session_commands::run(cmd, arg, harness, config) {
        println!("{}", said?);
        return Ok(SlashOutcome::Continue);
    }
    match cmd {
        "/help" => {
            let during = if cfg!(unix) {
                "While the model works:\n\
                 <text>                Reaches the model at its next step\n\
                 /queue <text>         Sent when the turn ends\n\
                 /model <spec>         Switches when the turn ends\n\
                 /mode <mode>          Applies from the next step on\n\
                 /plan /diff /tokens /usage /tasks /memory   Show how it goes\n\
                 /stop | Ctrl-C        Stop the turn\n"
            } else {
                ""
            };
            println!(
                "Slash commands:\n\
                 /help                 Show this help\n\
                 /model <spec>         Switch to another model; add --default to keep it\n\
                 /theme <name>         Change the colors, such as light or dark-colorblind\n\
                 /login [provider]     Save an API key\n\
                 /models               List the models; also live [provider], add and remove\n\
                 /mode <mode>          Switch permission mode (read-only|workspace-write|interactive)\n\
                 /tool-mode <mode>     Switch tool mode (auto|native|xml|none)\n\
                 /bench                Run speed & token-efficiency benchmark suite\n\
                 /tasks                List background tasks; /tasks stop <number> ends one\n\
                 /memory               Show what is remembered; /memory delete <number>\n\
                 /plan                 Show current task plan\n\
                 /diff                 Show file changes from last turn\n\
                 /copy                 Copy the last reply; /copy code copies its last code\n\
                 /undo                 Revert file edits from last turn\n\
                 /redo                 Bring back what was undone last\n\
                 /compact [what]       Shorten the conversation; say what the summary has to keep\n\
                 /tokens               Show the tokens used, and what fills the context\n\
                 /usage [days]         Show what all sessions have used and cost\n\
                 /add-dir [folder]     Work in another folder too, or list those you added\n\
                 /limit <dollars>      Stop when this session has cost that much; /limit off\n\
                 /thinking <level>     How much the model thinks: low, medium, high, xhigh, max or default\n\
                 /save                 Save session to .kestrel/sessions/\n\
                 /sessions [words]     List saved sessions, or find those with these words\n\
                 /resume <number>      Go on with a saved session, also by its name\n\
                 /rewind [number]      List your messages, or go back to before one\n\
                 /fork                 Keep a copy of the conversation as it is now\n\
                 /rename <name>        Give this session a name\n\
                 /export [file]        Write the conversation to a Markdown file\n\
                 /edit [text]          Write a message in your editor ($EDITOR)\n\
                 !<command>            Run a command yourself; the model sees its output\n\
                 /skills               List discovered SKILL.md skills\n\
                 /agents               List the subagents that are set up\n\
                 /plugins              List discovered plugins & trust status\n\
                 /commands             List built-in & custom /commands (/init, /review, /fix, /test, /refactor)\n\
                 /clear                Clear conversation messages\n\
                 {during}\
                 /quit | /exit         Exit REPL"
            );
        }
        "/quit" | "/exit" => return Ok(SlashOutcome::Quit),
        "/theme" => say_out!("{}", change_theme(Some(harness), config, arg)?),
        "/copy" => {
            let said = harness.session.transcript().into_iter().rev();
            let last = said.filter_map(|said| match said {
                crate::session::Said::Assistant(text) => Some(text),
                _ => None,
            });
            let last = last.take(1).next();
            let copied = crate::clipboard::copy_reply(last.as_deref(), arg, crate::clipboard::copy);
            println!("{}", copied.map_err(anyhow::Error::msg)?);
        }
        "/model" => {
            if arg.is_empty() {
                println!("Active model: {}", harness.client.spec.canonical_id());
            } else {
                let (arg, keep) = keeps_model(arg);
                config.check_model(arg)?;
                let (resolved, opts) = config.resolve_model_and_options(arg, None, None, None);
                if is_key_missing(&resolved, &opts)
                    && io::stdin().is_terminal()
                    && io::stdout().is_terminal()
                {
                    let provider = ModelSpec::parse(&resolved).provider;
                    crate::auth::prompt_for_key(provider, opts.base_url.as_deref())?;
                }
                let caps = harness.switch_model(&resolved, opts)?;
                println!(
                    "Switched model to {} (tool_mode={:?}, system_role={:?}, ctx={})",
                    harness.client.spec.canonical_id(),
                    caps.tool_call_mode,
                    caps.system_role_mode,
                    caps.context_window
                );
                if keep {
                    println!("{}", keep_model(harness, config, arg)?);
                }
            }
        }
        "/login" => {
            let provider = if arg.is_empty() {
                harness.client.spec.provider
            } else {
                crate::auth::parse_provider(arg)?
            };
            if crate::credentials::account(provider).is_none() {
                println!("{provider} needs no API key. Usage: /login <provider>");
            } else {
                let current = harness.client.spec.provider == provider;
                let base_url = harness.client.base_url_override.clone().filter(|_| current);
                if crate::auth::prompt_for_key(provider, base_url.as_deref())? {
                    harness.use_saved_key(provider)?;
                }
            }
        }
        "/models" => {
            let mut parts = arg.split_whitespace();
            match parts.next() {
                Some("live") => {
                    let mut show_all = false;
                    let mut prov_arg = None;
                    for tok in parts {
                        if tok == "--all" {
                            show_all = true;
                        } else if prov_arg.is_none() {
                            prov_arg = Some(tok);
                        }
                    }
                    for provider in live_providers(prov_arg) {
                        println!("Live models for `{provider}`:");
                        match list_provider_models(provider, &ClientOptions::default()) {
                            Ok(models) => {
                                let mut hidden = 0usize;
                                for m in models {
                                    if show_all || m.coding_suitable {
                                        println!("  {}", m.spec);
                                    } else {
                                        hidden += 1;
                                    }
                                }
                                if hidden > 0 {
                                    println!(
                                        "  ({hidden} model(s) that do not suit coding hidden; pass --all to show)"
                                    );
                                }
                            }
                            Err(e) => println!("  [error] {e}"),
                        }
                    }
                }
                _ => {
                    for entry in config.all_models() {
                        let label = match &entry.alias {
                            Some(a) => format!("{a} -> {}", entry.spec),
                            None => entry.spec.clone(),
                        };
                        println!("  {:<46} {:<18} {}", label, entry.family, entry.notes);
                    }
                }
            }
        }
        "/bench" => {
            let report = crate::bench::run_benchmark_suite(30, 350, 85);
            println!("{}", crate::bench::format_benchmark_report(&report));
        }
        "/tool-mode" => {
            let tm = match arg {
                "auto" => Some(ToolCallMode::Auto),
                "native" => Some(ToolCallMode::Native),
                "xml" => Some(ToolCallMode::PromptXml),
                "none" | "disabled" => Some(ToolCallMode::Disabled),
                _ => None,
            };
            match tm {
                Some(mode) => {
                    let cur = harness.client.spec.canonical_id();
                    let opts = ClientOptions {
                        tool_mode_override: Some(mode),
                        ..harness.client.options()
                    };
                    harness.switch_model(&cur, opts)?;
                    println!("Tool mode overridden to {:?}", mode);
                }
                None => println!("Usage: /tool-mode <auto|native|xml|none>"),
            }
        }
        "/edit" => {
            if !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
                anyhow::bail!("/edit needs a terminal");
            }
            let text = crate::editor::edit(arg)?;
            if text.trim().is_empty() {
                println!("The message is empty, so nothing was sent.");
            } else {
                say_out!("\x1b[1;34m>\x1b[0m {text}");
                return Ok(SlashOutcome::RunPrompt(text, Vec::new()));
            }
        }
        "/compact" => {
            println!("Summarizing the conversation...");
            let sizes = harness.compact(Some(arg))?;
            println!("{}", crate::session_commands::compacted(sizes));
        }
        "/resume" => {
            let title = harness.change_session(arg)?;
            println!("Going on with: {}", crate::policy::visible(&title));
        }
        "/commands" => {
            for c in harness.commands.list() {
                println!("  /{:<22} [{}] {}", c.name, c.source.label(), c.description);
            }
        }
        "/clear" => {
            harness.clear_conversation()?;
            println!("Cleared. This is a new session; `kestrel sessions` lists the earlier one.");
        }
        other => {
            if let Some((resolved, expanded, images)) =
                harness.commands.expand_slash_input_with_parts(
                    input,
                    &harness.skills,
                    Some(&harness.policy.canonical_root),
                )?
            {
                say_out!("\x1b[36m[/{resolved}]\x1b[0m expanding command/skill...");
                harness.session.remember_command(input, &expanded);
                return Ok(SlashOutcome::RunPrompt(expanded, images));
            }
            println!(
                "Unknown command `{other}`. Type `/help` or `/commands` for available commands."
            );
        }
    }

    Ok(SlashOutcome::Continue)
}
