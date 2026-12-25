use crate::agent::{AgentHarness, TerminalEventSink};
use crate::config::{HarnessConfig, ModelProfile};
use crate::llm::capabilities::{ModelSpec, ProviderKind, ToolCallMode};
use crate::llm::{has_provider_credentials, is_key_missing, list_provider_models, ClientOptions};
use crate::policy::PermissionMode;
use crate::session::{Said, Session};
use crate::turn::TurnControl;
use anyhow::Result;
use std::collections::VecDeque;
use std::io::{self, BufRead, IsTerminal, Write};

pub fn run_repl(
    harness: &mut AgentHarness,
    config: &mut HarnessConfig,
    show_thinking: bool,
) -> Result<()> {
    println!(
        "\x1b[1mkestrel\x1b[0m | model: \x1b[36m{}\x1b[0m | mode: \x1b[33m{}\x1b[0m | workspace: {}",
        harness.client.spec.canonical_id(),
        harness.policy.mode.as_str(),
        harness.policy.workspace_root.display()
    );
    println!("Type a coding prompt or `/help` for commands. `/quit` to exit.\n");
    show_last(&harness.session);

    let sink = TerminalEventSink::new(show_thinking).while_typing();
    // Lines typed during a turn that run after it.
    let mut queued: VecDeque<String> = VecDeque::new();

    loop {
        if let Some(line) = queued.pop_front() {
            println!("\x1b[1;34m>\x1b[0m {line}");
            if !handle_line(&line, harness, config, &sink, &mut queued) {
                break;
            }
            continue;
        }
        print!("\x1b[1;34m>\x1b[0m ");
        let _ = io::stdout().flush();

        // Bytes, because pasted text that is not valid UTF-8 should not end the session.
        let mut raw = Vec::new();
        // Locked only while reading, because questions during a turn read answers too.
        let n = io::stdin().lock().read_until(b'\n', &mut raw)?;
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
            Said::User(text) => println!("\x1b[1;34m>\x1b[0m {text}\n"),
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
    if !input.starts_with('/') {
        run_turn(input, Vec::new(), harness, sink, queued);
        return true;
    }
    let outcome = handle_slash_command(input, harness, config).unwrap_or_else(|e| {
        eprintln!("\x1b[31m[error]\x1b[0m {e:#}");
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

/// Runs a turn. Meanwhile, lines that the user types go to the model, and Ctrl-C stops the turn.
fn run_turn(
    prompt: &str,
    images: Vec<crate::llm::types::ContentPart>,
    harness: &mut AgentHarness,
    sink: &TerminalEventSink,
    queued: &mut VecDeque<String>,
) {
    let control = harness.control.clone();
    let result = with_typing(&control, queued, || {
        harness.run_prompt(prompt, images, sink)
    });
    if let Err(e) = &result {
        eprintln!("\x1b[31m[error]\x1b[0m {e:#}");
    }
    // So that `--continue` finds it.
    if let Err(e) = harness.session.save() {
        eprintln!("\x1b[33m[warning]\x1b[0m this session could not be saved: {e:#}");
    }
    let mut unsent = control.take_unsent();
    if harness.was_stopped || result.is_err() {
        let (commands, prompts) = queued.drain(..).partition(|line| line.starts_with('/'));
        *queued = commands;
        unsent.extend::<VecDeque<String>>(prompts);
        for message in unsent {
            eprintln!("\x1b[33m[not sent]\x1b[0m {message}");
        }
    }
}

/// Without a terminal, input is a script whose lines run one after the other.
#[cfg(unix)]
fn with_typing<T>(
    control: &TurnControl,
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
                    typed_during_turn(line, control, queued);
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
    _queued: &mut VecDeque<String>,
    turn: impl FnOnce() -> T,
) -> T {
    turn()
}

#[cfg(unix)]
fn typed_during_turn(line: String, control: &TurnControl, queued: &mut VecDeque<String>) {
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
        // Before the messages that wait, which are meant for the new model.
        "/model" => queued.push_front(line.clone()),
        "/queue" => queued.push_back(rest.trim().to_string()),
        _ if command.starts_with('/') => queued.push_back(line.clone()),
        _ if control.steer(&line) => return,
        _ => queued.push_back(line.clone()),
    }
    eprintln!("\x1b[36m[queued]\x1b[0m runs after this turn");
}

pub(crate) fn plan_report(harness: &AgentHarness) -> String {
    let plan = harness.plan.lock().unwrap();
    if plan.is_empty() {
        return "There is no plan at the moment.".into();
    }
    let steps = plan.iter().enumerate();
    let steps = steps.map(|(i, step)| format!("  {}. [{}] {}", i + 1, step.status, step.title));
    steps.collect::<Vec<_>>().join("\n")
}

pub(crate) fn changes_report(harness: &AgentHarness) -> String {
    match harness.checkpoints.changes_of_last_turn() {
        changes if changes.is_empty() => "The last turn changed no files.".into(),
        changes => crate::policy::visible(&changes.join("\n\n")),
    }
}

pub(crate) fn usage_report(harness: &AgentHarness) -> String {
    let used = &harness.session.total_usage;
    format!(
        "Session usage: in={}, out={}, reasoning={}, cached={}, context={}/{} (compacts at {})",
        used.input_tokens,
        used.output_tokens,
        used.reasoning_tokens,
        used.cached_tokens,
        harness.context_tokens(),
        harness.client.capabilities.context_window,
        harness.compact_at()
    )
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

    match cmd {
        "/help" => {
            println!(
                "Slash commands:\n\
                 /help                 Show this help\n\
                 /model <spec>         Switch to another model; add --default to keep it\n\
                 /login [provider]     Save an API key\n\
                 /models               Show built-in supported model families\n\
                 /mode <mode>          Switch permission mode (read-only|workspace-write|interactive)\n\
                 /tool-mode <mode>     Switch tool mode (auto|native|xml|none)\n\
                 /bench                Run speed & token-efficiency benchmark suite\n\
                 /plan                 Show current task plan\n\
                 /diff                 Show file changes from last turn\n\
                 /undo                 Revert file edits from last turn\n\
                 /compact              Compact conversation history\n\
                 /tokens               Show token usage & context estimate\n\
                 /save                 Save session to .kestrel/sessions/\n\
                 /sessions             List saved sessions\n\
                 /resume <number>      Go on with a saved session\n\
                 /skills               List discovered SKILL.md skills\n\
                 /plugins              List discovered plugins & trust status\n\
                 /commands             List built-in & custom /commands (/review, /fix, /test, /refactor)\n\
                 /clear                Clear conversation messages\n\
                 While the model works:\n\
                 <text>                Reaches the model at its next step\n\
                 /queue <text>         Sent when the turn ends\n\
                 /model <spec>         Switches when the turn ends\n\
                 /stop | Ctrl-C        Stop the turn\n\
                 /quit | /exit         Exit REPL"
            );
        }
        "/quit" | "/exit" => return Ok(SlashOutcome::Quit),
        "/model" => {
            if arg.is_empty() {
                println!("Active model: {}", harness.client.spec.canonical_id());
            } else {
                let (arg, keep) = keeps_model(arg);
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
                    let targets: Vec<ProviderKind> = if let Some(p) = prov_arg {
                        vec![ProviderKind::from_prefix(p)
                            .unwrap_or_else(|| ModelSpec::parse(p).provider)]
                    } else {
                        ProviderKind::all()
                            .iter()
                            .copied()
                            .filter(|p| has_provider_credentials(*p))
                            .collect()
                    };
                    for provider in targets {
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
                Some("add") => {
                    let alias = parts.next();
                    let spec_str = parts.next();
                    let base_url = parts.next().map(ToString::to_string);
                    if let (Some(alias), Some(spec_str)) = (alias, spec_str) {
                        let parsed = ModelSpec::parse(spec_str);
                        let prof = ModelProfile {
                            provider: Some(parsed.provider.as_str().to_string()),
                            model: Some(parsed.model.clone()),
                            base_url,
                            ..Default::default()
                        };
                        let cfg_path = HarnessConfig::default_user_config_path(
                            &harness.policy.canonical_root,
                            false,
                        );
                        HarnessConfig::add_custom_model(&cfg_path, alias, prof.clone())?;
                        config.profiles.insert(alias.to_string(), prof);
                        println!(
                            "Added custom model `{alias}` -> `{}` (saved to {})",
                            parsed.canonical_id(),
                            cfg_path.display()
                        );
                    } else {
                        println!("Usage: /models add <alias> <provider/model> [base_url]");
                    }
                }
                Some("remove") => {
                    if let Some(alias) = parts.next() {
                        let mut paths = HarnessConfig::user_config_removal_paths(
                            &harness.policy.canonical_root,
                            false,
                        );
                        paths.extend(HarnessConfig::user_config_removal_paths(
                            &harness.policy.canonical_root,
                            true,
                        ));
                        let mut removed_any = false;
                        for cfg_path in &paths {
                            if crate::trust::preserving_trust(
                                &harness.policy.canonical_root,
                                || HarnessConfig::remove_custom_model(cfg_path, alias),
                            )? {
                                removed_any = true;
                            }
                        }
                        if removed_any {
                            config.profiles.remove(alias);
                            println!("Removed custom model `{alias}`.");
                        } else {
                            println!("Custom model `{alias}` not found.");
                        }
                    } else {
                        println!("Usage: /models remove <alias>");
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
        "/mode" => {
            let new_mode = match arg {
                "read-only" => Some(PermissionMode::ReadOnly),
                "workspace-write" | "workspace" => Some(PermissionMode::WorkspaceWrite),
                "interactive" => Some(PermissionMode::Interactive),
                _ => None,
            };
            match new_mode {
                Some(m) => {
                    harness.set_permission_mode(m);
                    println!("Permission mode set to {}", m.as_str());
                }
                None => println!("Usage: /mode <read-only|workspace-write|interactive>"),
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
        "/plan" => {
            println!("{}", plan_report(harness));
        }
        "/diff" => {
            println!("{}", changes_report(harness));
        }
        "/undo" => {
            let restored = harness.checkpoints.undo_last_turn()?;
            if restored.is_empty() {
                println!("Nothing to undo.");
            } else {
                println!("Reverted {} file(s):", restored.len());
                for p in restored {
                    println!("  {}", p.display());
                }
            }
        }
        "/compact" => {
            println!("Summarizing the conversation...");
            let (before, after) = harness.compact_now(0)?;
            println!("Compacted context: {before} -> {after} est. tokens");
        }
        "/tokens" => {
            println!("{}", usage_report(harness));
        }
        "/save" => {
            let path = harness.session.save()?;
            println!("Saved session {} to {}", harness.session.id, path.display());
        }
        "/sessions" => match crate::session::session_list(&harness.policy.workspace_root)? {
            Some(list) => println!("{list}\nGo on with one: /resume <number>"),
            None => println!("No saved sessions."),
        },
        "/resume" => {
            let title = harness.change_session(arg)?;
            println!("Going on with: {}", crate::policy::visible(&title));
        }
        "/skills" => {
            if harness.skills.is_empty() {
                println!("No SKILL.md skills discovered.");
            } else {
                for sk in harness.skills.list() {
                    println!(
                        "  /{:<22} [{}] {}",
                        sk.meta.name,
                        sk.source.label(),
                        sk.meta.description
                    );
                }
            }
        }
        "/plugins" => {
            if harness.plugins.is_empty() {
                println!("No plugins installed.");
            } else {
                for pl in harness.plugins.list() {
                    let st = if pl.enabled { "enabled" } else { "disabled" };
                    println!(
                        "  {:<22} v{:<8} [{:<9} | {:<8} | {}] {}",
                        pl.manifest.name,
                        pl.manifest.version,
                        pl.scope.label(),
                        st,
                        pl.trust.label(),
                        pl.manifest.description
                    );
                }
            }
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
                println!("\x1b[36m[/{resolved}]\x1b[0m expanding command/skill...");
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
