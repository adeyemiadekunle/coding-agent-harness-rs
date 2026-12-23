use crate::agent::{AgentHarness, TerminalEventSink};
use crate::codemode::ExecutionMode;
use crate::config::{HarnessConfig, ModelProfile};
use crate::context::{compact_conversation, estimate_messages_tokens};
use crate::llm::capabilities::{ModelSpec, ProviderKind, ToolCallMode};
use crate::llm::{has_provider_credentials, is_key_missing, list_provider_models, ClientOptions};
use crate::policy::PermissionMode;
use crate::session::Session;
use anyhow::Result;
use std::io::{self, BufRead, IsTerminal, Write};

pub fn run_repl(
    harness: &mut AgentHarness,
    config: &mut HarnessConfig,
    show_thinking: bool,
) -> Result<()> {
    println!(
        "\x1b[1mkestrel\x1b[0m | model: \x1b[36m{}\x1b[0m | mode: \x1b[33m{}\x1b[0m | exec: \x1b[35m{}\x1b[0m | workspace: {}",
        harness.client.spec.canonical_id(),
        harness.policy.mode.as_str(),
        harness.config.execution_mode.as_str(),
        harness.policy.workspace_root.display()
    );
    println!("Type a coding prompt or `/help` for commands. `/quit` to exit.\n");

    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let sink = TerminalEventSink::new(show_thinking);

    loop {
        print!("\x1b[1;34m>\x1b[0m ");
        let _ = io::stdout().flush();

        // Bytes, because pasted text that is not valid UTF-8 should not end the session.
        let mut raw = Vec::new();
        let n = reader.read_until(b'\n', &mut raw)?;
        let line = String::from_utf8_lossy(&raw);
        if n == 0 {
            println!();
            break;
        }
        let input = line.trim();
        if input.is_empty() {
            continue;
        }

        if input.starts_with('/') {
            let outcome = handle_slash_command(input, harness, config).unwrap_or_else(|e| {
                eprintln!("\x1b[31m[error]\x1b[0m {e:#}");
                SlashOutcome::Continue
            });
            match outcome {
                SlashOutcome::Continue => continue,
                SlashOutcome::Quit => break,
                SlashOutcome::RunPrompt(expanded) => {
                    match harness.run_prompt(&expanded, Vec::new(), &sink) {
                        Ok(_) => {}
                        Err(e) => eprintln!("\x1b[31m[error]\x1b[0m {e:#}"),
                    }
                    continue;
                }
            }
        }

        match harness.run_prompt(input, Vec::new(), &sink) {
            Ok(_) => {}
            Err(e) => eprintln!("\x1b[31m[error]\x1b[0m {e:#}"),
        }
    }

    Ok(())
}

enum SlashOutcome {
    Continue,
    Quit,
    RunPrompt(String),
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
                 /model <spec>         Hot-swap active LLM model mid-session\n\
                 /login [provider]     Save an API key\n\
                 /models               Show built-in supported model families\n\
                 /mode <mode>          Switch permission mode (read-only|workspace-write|interactive|yolo)\n\
                 /codemode <mode>      Switch execution mode (code|hybrid|classic)\n\
                 /tool-mode <mode>     Switch tool mode (auto|native|xml|none)\n\
                 /bench                Run speed & token-efficiency benchmark suite\n\
                 /plan                 Show current task plan\n\
                 /diff                 Show file changes from last turn\n\
                 /undo                 Revert file edits from last turn\n\
                 /compact              Compact conversation history\n\
                 /tokens               Show token usage & context estimate\n\
                 /save                 Save session to .kestrel/sessions/\n\
                 /sessions             List saved sessions\n\
                 /skills               List discovered SKILL.md skills\n\
                 /plugins              List discovered plugins & trust status\n\
                 /commands             List built-in & custom /commands (/review, /fix, /test, /refactor)\n\
                 /clear                Clear conversation messages\n\
                 /quit | /exit         Exit REPL"
            );
        }
        "/quit" | "/exit" => return Ok(SlashOutcome::Quit),
        "/model" => {
            if arg.is_empty() {
                println!("Active model: {}", harness.client.spec.canonical_id());
            } else {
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
                                        "  ({hidden} non-coding modality model(s) hidden; pass --all to show)"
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
                "yolo" => Some(PermissionMode::Yolo),
                _ => None,
            };
            match new_mode {
                Some(m) => {
                    harness.set_permission_mode(m);
                    println!("Permission mode set to {}", m.as_str());
                }
                None => println!("Usage: /mode <read-only|workspace-write|interactive|yolo>"),
            }
        }
        "/codemode" => {
            let em = match arg {
                "code" => Some(ExecutionMode::Code),
                "hybrid" => Some(ExecutionMode::Hybrid),
                "classic" => Some(ExecutionMode::Classic),
                _ => None,
            };
            match em {
                Some(m) => {
                    harness.set_execution_mode(m);
                    println!("Execution mode set to {}", m.as_str());
                }
                None => println!("Usage: /codemode <code|hybrid|classic>"),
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
            let plan = harness.plan.lock().unwrap();
            if plan.is_empty() {
                println!("No active plan steps.");
            } else {
                for (i, step) in plan.iter().enumerate() {
                    println!("  {}. [{}] {}", i + 1, step.status, step.title);
                }
            }
        }
        "/diff" => {
            let diffs = harness.checkpoints.diff_current_vs_last_turn();
            if diffs.is_empty() {
                println!("No recorded file modifications in the last turn.");
            } else {
                for d in diffs {
                    println!("{d}");
                }
            }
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
            let before = estimate_messages_tokens(&harness.session.messages);
            let compacted =
                compact_conversation(Some(&harness.client), &harness.session.messages, 6)?;
            let after = estimate_messages_tokens(&compacted);
            harness.session.messages = compacted;
            println!("Compacted context: {before} -> {after} est. tokens");
        }
        "/tokens" => {
            let est = estimate_messages_tokens(&harness.session.messages);
            let u = &harness.session.total_usage;
            println!(
                "Session usage: in={}, out={}, reasoning={}, cached={}, est_context={}/{}",
                u.input_tokens,
                u.output_tokens,
                u.reasoning_tokens,
                u.cached_tokens,
                est,
                harness.client.capabilities.context_window
            );
        }
        "/save" => {
            let path = harness.session.save()?;
            println!("Saved session {} to {}", harness.session.id, path.display());
        }
        "/sessions" => {
            let list = Session::list(&harness.policy.workspace_root)?;
            if list.is_empty() {
                println!("No saved sessions.");
            } else {
                for (id, model, turns) in list {
                    println!("  {id}  model={model}  turns={turns}");
                }
            }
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
            harness.session.messages.clear();
            println!("Cleared conversation history.");
        }
        other => {
            if let Some((resolved, expanded)) =
                harness.commands.expand_slash_input(input, &harness.skills)
            {
                println!("\x1b[36m[/{resolved}]\x1b[0m expanding command/skill...");
                return Ok(SlashOutcome::RunPrompt(expanded));
            }
            println!(
                "Unknown command `{other}`. Type `/help` or `/commands` for available commands."
            );
        }
    }

    Ok(SlashOutcome::Continue)
}
