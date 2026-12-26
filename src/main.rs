use anyhow::{Context, Result};
use clap::Parser;
use kestrel::agent::{AgentConfig, AgentHarness, JsonlEventSink, TerminalEventSink};
use kestrel::cli::{
    AuthAction, Cli, Commands, McpAction, MemoryAction, ModelAction, PluginAction, RulesAction,
    SessionsAction, SkillAction, ToolAction, WorktreeAction,
};
use kestrel::config::{HarnessConfig, ModelProfile, NO_MODEL};
use kestrel::llm::capabilities::{compaction_threshold, ModelSpec, ProviderKind};
use kestrel::llm::types::ContentPart;
use kestrel::llm::{
    is_key_missing, list_provider_models, live_providers, ClientOptions, LlmClient,
};
use kestrel::mcp::McpServerConfig;
use kestrel::memory::{MemoryScope, MemoryStore};
use kestrel::policy::{ApprovalHandler, PermissionMode, WorkspacePolicy};
use kestrel::repl::run_repl;
use kestrel::rules::{CommandRule, RuleAction};
use kestrel::session::Session;
use kestrel::tools::custom_tools::CustomToolConfig;
use kestrel::tools::ToolRegistry;
use kestrel::trust::{preserving_trust, workspace_digest, WorkspaceTrust};
use kestrel::tui::run_tui;
use kestrel::worktree::WorktreeManager;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn main() -> Result<()> {
    kestrel::sandbox::confine_if_asked(); // before all else
    kestrel::process::hide_secret_environment();
    kestrel::process::stdin_is_terminal(); // before anything reads it
    if complete_if_asked() {
        return Ok(());
    }
    let mut cli = Cli::parse();
    kestrel::process::install_signal_forwarding();

    let workspace = match &cli.workspace {
        Some(w) => w.clone(),
        None => std::env::current_dir().context("failed to read current directory")?,
    };
    if let Some(Commands::Trust { revoke, list }) = &cli.command {
        return cmd_trust(&workspace, *revoke, *list);
    }
    match &cli.command {
        Some(Commands::Completions { shell }) => {
            print!("{}", kestrel::completions::script(*shell));
            return Ok(());
        }
        Some(Commands::Usage { days, here, json }) => {
            let dir = kestrel::usage::default_dir().context("there is no folder for local data")?;
            let project = here.then(|| WorkspacePolicy::new(workspace, PermissionMode::ReadOnly));
            let project = project.transpose()?.map(|policy| policy.canonical_root);
            let report = kestrel::usage::report(&dir, *days, project.as_deref())?;
            match json {
                true => println!("{}", serde_json::to_string_pretty(&report)?),
                false => println!("{}", report.text()),
            }
            return Ok(());
        }
        Some(Commands::Update) => {
            let transport = kestrel::llm::transport::DefaultHttpTransport;
            println!("{}", kestrel::updates::report(&transport)?);
            return Ok(());
        }
        _ => {}
    }
    if matches!(cli.command, Some(Commands::Acp)) {
        let input = std::io::stdin().lock();
        return kestrel::acp::serve(
            input,
            std::io::stdout(),
            Box::new(move |w, servers, asks| open_for_editor(&cli, w, servers, asks)),
        );
    }
    let mut config = load_config(&cli, &workspace)?;
    let trust_store = trust_store();
    let plugins_mgr = kestrel::plugins::PluginManager::discover(&workspace, &[], &trust_store);
    plugins_mgr.apply_to_config(&mut config);

    match &cli.command {
        Some(Commands::Models {
            action,
            spec,
            provider,
            live,
            all,
        }) => {
            if let Some(name) = provider {
                ProviderKind::from_prefix(name).with_context(|| {
                    let names: Vec<_> = ProviderKind::all().iter().map(|p| p.as_str()).collect();
                    format!(
                        "'{name}' is not a provider; choose from {}",
                        names.join(", ")
                    )
                })?;
            }
            if let Some(act) = action {
                cmd_models_action(act, &workspace)?;
            } else {
                let is_provider = |name: &&String| ProviderKind::from_prefix(name).is_some();
                if let Some(spec) = spec.as_ref().filter(|s| !(*live && is_provider(s))) {
                    config.check_model(spec)?;
                }
                let main = cli.model.as_ref().unwrap_or(&config.default_model).clone();
                config.resolve_main_model(&main, None, None, None);
                cmd_models(
                    spec.as_deref(),
                    provider.as_deref(),
                    *live,
                    *all,
                    &cli,
                    &config,
                );
            }
            return Ok(());
        }
        Some(Commands::Auth { action }) => {
            if cli.api_key.is_some() {
                anyhow::bail!("don't pass the key as an argument, where other programs can see it; type it at the prompt or pipe it in");
            }
            let base_url = cli.base_url.as_deref();
            return match action {
                AuthAction::Login {
                    provider,
                    no_verify,
                } => kestrel::auth::login(provider, base_url, *no_verify),
                AuthAction::List => {
                    kestrel::auth::print_sources();
                    Ok(())
                }
                AuthAction::Logout { provider } => kestrel::auth::logout(provider, base_url),
            };
        }
        Some(Commands::Mcp { action }) => {
            return match action {
                McpAction::List => {
                    for line in kestrel::mcp::keys::list(&config) {
                        println!("{}", sanitize_terminal_inline(&line));
                    }
                    Ok(())
                }
                McpAction::Add {
                    name,
                    url,
                    api_key_env,
                    env,
                    local,
                    command,
                } => {
                    let mut env_map = std::collections::BTreeMap::new();
                    for pair in env {
                        let (name, value) =
                            pair.split_once('=').context("--env takes NAME=VALUE")?;
                        env_map.insert(name.to_string(), value.to_string());
                    }
                    let server = McpServerConfig {
                        name: name.clone(),
                        command: command.first().cloned(),
                        args: command.iter().skip(1).cloned().collect(),
                        env: env_map,
                        url: url.clone(),
                        api_key_env: api_key_env.clone(),
                        ..Default::default()
                    };
                    let path = HarnessConfig::default_user_config_path(&workspace, *local);
                    preserving_trust(&workspace, || HarnessConfig::add_mcp_server(&path, &server))?;
                    println!("Added the MCP server `{name}` to {}.", path.display());
                    for line in kestrel::mcp::keys::try_out(&config, server) {
                        println!("{}", sanitize_terminal_inline(&line));
                    }
                    Ok(())
                }
                McpAction::Remove { name, local } => {
                    let paths = HarnessConfig::user_config_removal_paths(&workspace, *local);
                    let mut found = false;
                    for path in &paths {
                        let remove = || HarnessConfig::remove_mcp_server(path, name);
                        if preserving_trust(&workspace, remove)? {
                            println!("Removed the MCP server `{name}` from {}.", path.display());
                            found = true;
                        }
                    }
                    if !found {
                        let places = paths.iter().map(|p| p.display().to_string());
                        let places = places.collect::<Vec<_>>().join(" or ");
                        anyhow::bail!("there is no MCP server `{name}` in {places}");
                    }
                    Ok(())
                }
                McpAction::Login {
                    name,
                    no_verify,
                    oauth,
                    token,
                    no_browser,
                } => kestrel::mcp::keys::login(
                    &config,
                    name,
                    kestrel::mcp::keys::LoginOptions {
                        no_verify: *no_verify,
                        force_oauth: *oauth,
                        force_token: *token,
                        no_browser: *no_browser,
                    },
                ),
                McpAction::Logout { name } => kestrel::mcp::keys::logout(&config, name),
            };
        }
        Some(Commands::Doctor) => {
            cmd_doctor(&workspace, &config);
            return Ok(());
        }
        Some(Commands::Demo) => {
            return cmd_demo();
        }
        Some(Commands::Sessions {
            action: Some(action),
        }) => return cmd_sessions(action, &workspace),
        Some(Commands::Sessions { action: None }) => {
            let dir = Session::sessions_dir(&workspace);
            match kestrel::session::session_list(&workspace)? {
                Some(list) => println!("{list}\n\nGo on with one: kestrel --resume <number>"),
                None => println!("No saved sessions in {}", dir.display()),
            }
            return Ok(());
        }
        Some(Commands::Bench {
            json,
            iterations,
            sim_ttft_ms,
            sim_tps,
            assert_budgets,
        }) => {
            let report = kestrel::bench::run_benchmark_suite(*iterations, *sim_ttft_ms, *sim_tps);
            if *json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", kestrel::bench::format_benchmark_report(&report));
            }
            if *assert_budgets {
                kestrel::bench::assert_slo_budgets(&report)?;
            }
            return Ok(());
        }
        Some(Commands::ExecCode { script, dry_run }) => {
            let code = if let Some(path) = script.strip_prefix('@') {
                std::fs::read_to_string(path)
                    .with_context(|| format!("failed reading script file '{path}'"))?
            } else {
                script.clone()
            };
            let mode = cli.mode.unwrap_or(config.default_mode);
            let mut policy = WorkspacePolicy::new(workspace.clone(), mode)?;
            policy.sandbox_mode = cli.sandbox.unwrap_or(config.sandbox_mode);
            policy.use_config(&config);
            add_folders(&cli, &mut policy)?;
            let (_, catalog) =
                ToolRegistry::with_catalog(mode == PermissionMode::ReadOnly, false, {
                    let mut tools = config.build_custom_tools();
                    tools.retain(|tool| tool.works_with(None));
                    tools
                });
            let mut ctx = kestrel::tools::ToolContext::new(policy);
            ctx.catalog = Some(catalog);
            ctx.lsp = Arc::new(kestrel::intel::lsp::LspManager::new(
                workspace.clone(),
                config.lsp_servers.clone(),
            ));
            let skill_dirs = plugins_mgr.enabled_skill_dirs();
            let skills = kestrel::skills::SkillManager::discover(&workspace, &skill_dirs);
            ctx.skills = Arc::new(skills.chosen(&config));
            ctx.gate.hooks = Arc::new(kestrel::hooks::HookRunner::new(
                config.hooks.clone(),
                config.sandbox_passthrough_env.clone(),
            ));
            ctx.gate.audit = Some(Arc::new(kestrel::hooks::AuditLogger::new(&workspace)));
            ctx.gate.session_id = "exec-code".into();
            ctx.gate.verify_command = config.verify_command.clone();
            let tool = kestrel::codemode::tool::CodeExecuteTool;
            let out = kestrel::tools::Tool::execute(
                &tool,
                serde_json::json!({ "code": code, "atomic": true, "dry_run": dry_run }),
                &ctx,
            );
            if out.is_error {
                eprintln!("{}", out.content);
                std::process::exit(1);
            } else {
                println!("{}", out.content);
            }
            return Ok(());
        }
        Some(Commands::Eval {
            models,
            suite,
            attempts,
            modes: _,
            repeat,
            only,
            jobs,
            compare,
            report_md,
            json,
            assert_pass,
        }) => {
            let model_list: Vec<String> = models
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            let mut tasks = kestrel::eval::load_eval_suite(suite.as_deref())?;
            if let Some(id) = only.iter().find(|id| !tasks.iter().any(|t| t.id == **id)) {
                anyhow::bail!("there is no task `{id}` in this suite");
            }
            tasks.retain(|task| only.is_empty() || only.contains(&task.id));
            if let Some(first) = model_list.first() {
                config.resolve_main_model(first, cli.base_url.clone(), cli.api_key.clone(), None);
            }
            // Before the runs, which can take long.
            let base: Option<kestrel::eval::EvalSuiteReport> = match compare {
                Some(path) => {
                    let text = std::fs::read_to_string(path)
                        .with_context(|| format!("cannot read {}", path.display()))?;
                    Some(serde_json::from_str(&text).with_context(|| {
                        format!(
                            "{} is not a report of `kestrel eval --json`",
                            path.display()
                        )
                    })?)
                }
                None => None,
            };
            let runs = match repeat {
                Some(runs) => kestrel::eval::EvalRuns::Always(*runs),
                None => kestrel::eval::EvalRuns::UntilPassed((*attempts).clamp(1, 5)),
            };
            let report = kestrel::eval::run_eval_suite_jobs(
                &model_list,
                &tasks,
                &config,
                runs,
                *jobs,
                &|line| eprintln!("{line}"),
            );
            if let Some(md_path) = report_md {
                let md = kestrel::eval::format_eval_markdown(&report);
                std::fs::write(md_path, md)?;
            }
            if *json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", kestrel::eval::format_eval_report(&report));
            }
            if let Some(base) = base {
                for comparison in kestrel::eval_compare::compare(&base, &report)? {
                    let text = kestrel::eval_compare::format(&comparison);
                    // With --json, the output stays valid JSON.
                    if *json {
                        eprint!("{text}");
                    } else {
                        print!("{text}");
                    }
                }
            }
            if *assert_pass {
                kestrel::eval::assert_eval_passed(&report)?;
            }
            return Ok(());
        }
        Some(Commands::Rules { action }) => {
            cmd_rules(action.as_ref(), &workspace, &config)?;
            return Ok(());
        }
        Some(Commands::Memory { action }) => {
            cmd_memory(action.as_ref(), &workspace)?;
            return Ok(());
        }
        Some(Commands::Tools { action }) => {
            cmd_tools(action.as_ref(), &workspace, &config)?;
            return Ok(());
        }
        Some(Commands::Worktree { action }) => {
            cmd_worktree(action.as_ref(), &workspace)?;
            return Ok(());
        }
        Some(Commands::Skill { action }) => {
            cmd_skill(action.as_ref(), &workspace, &plugins_mgr, &config)?;
            return Ok(());
        }
        Some(Commands::Plugin { action }) => {
            cmd_plugin(action.as_ref(), &workspace, &config, &trust_store)?;
            return Ok(());
        }
        _ => {}
    }

    let earlier = match cli.resume.as_deref() {
        Some("") => Some(choose_session(&workspace)?),
        Some(choice) => Some(Session::find(&workspace, choice)?),
        None if cli.continue_last => Some(
            Session::latest(&workspace)?
                .context("there is no earlier session in this project to continue")?,
        ),
        None => None,
    };
    let of_session = earlier
        .as_ref()
        .filter(|_| cli.model.is_none() && cli.base_url.is_none())
        .and_then(|s| config.model_of_session(&s.model_spec));
    let reused = of_session.as_ref().map(|model| {
        let model = sanitize_terminal_inline(model);
        format!("Using {model}, as before in this session. Choose another one with --model.")
    });
    let mut requested_model = cli
        .model
        .clone()
        .or(of_session)
        .unwrap_or_else(|| config.default_model.clone());
    let can_ask = matches!(cli.command, None | Some(Commands::Tui | Commands::Repl))
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal();
    // Before anything starts that a mistake in it would waste.
    let schema = match &cli.command {
        Some(Commands::Run {
            schema: Some(schema),
            ..
        }) => Some(read_schema(schema)?),
        _ => None,
    };
    if requested_model == NO_MODEL && matches!(cli.command, Some(Commands::Run { .. })) {
        anyhow::bail!(kestrel::auth::no_model_message());
    }
    if can_ask && cli.model.is_none() && requested_model == NO_MODEL {
        let path = HarnessConfig::default_user_config_path(&workspace, false);
        if let Some(model) = kestrel::auth::first_run_setup(&path)? {
            config.default_model = model.clone();
            requested_model = model;
        } else {
            requested_model = "mock://demo".into();
        }
    }
    if cli.base_url.is_none() {
        config.check_model(&requested_model)?;
    }
    let (resolved_spec, client_opts) = config.resolve_main_model(
        &requested_model,
        cli.base_url.clone(),
        cli.api_key.clone(),
        cli.tool_mode.map(Into::into),
    );
    if can_ask && is_key_missing(&resolved_spec, &client_opts) {
        let provider = ModelSpec::parse(&resolved_spec).provider;
        kestrel::auth::prompt_for_key(provider, client_opts.base_url.as_deref())?;
    }

    let earlier_mode = earlier.as_ref().and_then(|s| s.mode);
    let stricter = earlier_mode.filter(|mode| mode.is_stricter_than(config.default_mode));
    let mode_note = stricter.filter(|_| cli.mode.is_none()).map(|mode| {
        cli.mode = Some(mode);
        let mode = mode.as_str();
        format!("Using {mode} mode, as before in this session. Choose another one with --mode.")
    });
    let mode = cli.mode.unwrap_or(config.default_mode);
    let watched = std::io::stderr().is_terminal() && mode == PermissionMode::WorkspaceWrite;
    let sandbox = cli.sandbox.unwrap_or(config.sandbox_mode);
    if let Some(note) = kestrel::sandbox::missing_note(sandbox).filter(|_| watched) {
        eprintln!("note: {note}");
    }
    let mut approval: Option<Arc<dyn ApprovalHandler>> = None;
    if matches!(cli.command, Some(Commands::Serve { .. })) {
        // stdin carries the protocol (or nobody is watching), so an approval prompt would hang.
        approval = Some(Arc::new(kestrel::policy::AutoApprovalHandler {
            allow: false,
        }));
        if mode == PermissionMode::Interactive {
            eprintln!("note: `serve` cannot ask for approval; actions that need it will be denied in interactive mode");
        }
    }
    let client = LlmClient::from_spec(&resolved_spec, client_opts);
    let mut harness = build_harness(&cli, &config, client, &workspace, approval)?;
    harness
        .notes
        .splice(0..0, reused.into_iter().chain(mode_note));
    // A server leaves its sessions to the program that uses it.
    harness.save_each_step = !matches!(cli.command, Some(Commands::Serve { .. }));
    if harness.save_each_step {
        harness.undo_dir = kestrel::undo_store::default_dir();
    }
    if let Some(loaded) = earlier {
        harness.resume(loaded);
    }
    if matches!(cli.command, None | Some(Commands::Tui | Commands::Repl)) {
        tell_about_updates(&mut harness, &config);
    }
    for note in &harness.notes {
        eprintln!("note: {note}");
    }

    match cli.command {
        Some(Commands::Run {
            prompt,
            images,
            json_events,
            schema: _,
        }) => {
            let img_parts = load_image_parts(&images)?;
            let prompt = with_piped_text(prompt)?;
            let terminal = TerminalEventSink::new(cli.show_thinking);
            let result = match (&schema, json_events) {
                (None, false) => harness.run_prompt(&prompt, img_parts, &terminal),
                (None, true) => harness.run_prompt(&prompt, img_parts, &JsonlEventSink),
                (Some(schema), false) => {
                    harness.run_for_json(&prompt, img_parts, schema, &WithoutText(terminal))
                }
                (Some(schema), true) => {
                    harness.run_for_json(&prompt, img_parts, schema, &JsonlEventSink)
                }
            };
            if !json_events {
                kestrel::notify::run_ended();
            }
            // Also after a failure, so that a long task can go on from where it was.
            let saved = harness.session.save();
            if let Err(e) = &saved {
                eprintln!("warning: this session could not be saved: {e:#}");
            }
            if let Err(e) = result {
                eprintln!("Error: {}", sanitize_terminal_multiline(&format!("{e:#}")));
                if saved.is_ok() && harness.session.has_messages() {
                    eprintln!(
                        "\nThe conversation so far is saved. To go on: kestrel --resume {} run \"continue\"",
                        harness.session.id
                    );
                }
                drop(harness);
                std::process::exit(1);
            }
            if schema.is_some() && !json_events {
                match &harness.answer {
                    Some(answer) => println!("{answer:#}"),
                    // The report on what is done so far.
                    None => eprintln!(
                        "\n{}",
                        sanitize_terminal_multiline(result.as_deref().unwrap_or_default())
                    ),
                }
            }
            use kestrel::agent::TurnOutcome;
            if matches!(
                harness.outcome,
                TurnOutcome::StepLimit | TurnOutcome::SpendingLimit
            ) {
                // So that a script can tell this from work that is done.
                drop(harness);
                std::process::exit(3);
            }
            if schema.is_some() && harness.answer.is_none() {
                eprintln!("Error: the model gave no answer that fits the schema");
                drop(harness);
                std::process::exit(1);
            }
        }
        Some(Commands::Serve {
            stdio: _,
            mcp,
            http,
        }) => {
            if let Some(addr) = http {
                kestrel::server::serve_http(&addr, &mut harness)?;
            } else if mcp {
                kestrel::server::serve_mcp_stdio(&mut harness)?;
            } else {
                kestrel::server::serve_jsonrpc_stdio(&mut harness)?;
            }
        }
        Some(Commands::Tui) => {
            run_tui(harness, &mut config, cli.show_thinking)?;
        }
        Some(Commands::Repl) => {
            run_repl(&mut harness, &mut config, cli.show_thinking)?;
        }
        None => {
            if std::io::stdout().is_terminal() && std::io::stdin().is_terminal() {
                run_tui(harness, &mut config, cli.show_thinking)?;
            } else {
                run_repl(&mut harness, &mut config, cli.show_thinking)?;
            }
        }
        _ => {}
    }

    Ok(())
}

/// Shows what happens in a turn, but not what the model writes: stdout is for its answer.
struct WithoutText(TerminalEventSink);

impl kestrel::agent::EventSink for WithoutText {
    fn on_event(&self, event: &kestrel::agent::HarnessEvent) {
        if !matches!(event, kestrel::agent::HarnessEvent::TextDelta(_)) {
            self.0.on_event(event);
        }
    }
}

/// A JSON Schema, from a file or from the command line itself.
fn read_schema(given: &str) -> Result<serde_json::Value> {
    let text = match given.trim_start().starts_with('{') {
        true => given.to_string(),
        false => std::fs::read_to_string(given)
            .with_context(|| format!("the schema {given} cannot be read"))?,
    };
    let schema = serde_json::from_str(&text).context("the schema is not valid JSON")?;
    kestrel::tools::answer_tool::AnswerTool::new(&schema)?;
    Ok(schema)
}

fn cmd_sessions(action: &SessionsAction, workspace: &Path) -> Result<()> {
    match action {
        SessionsAction::Search { words } => {
            match kestrel::session::search_list(workspace, &words.join(" "))? {
                Some(list) => println!("{list}\n\nGo on with one: kestrel --resume <number>"),
                None => println!("No session of this project has these words."),
            }
        }
        SessionsAction::Rename { session, name } => {
            let mut session = Session::find(workspace, session)?;
            session.rename(name)?;
            session.save()?;
            match &session.name {
                Some(name) => println!("The session is called {name} now."),
                None => println!("The session has no name any more."),
            }
        }
        SessionsAction::Export { session, file } => {
            let session = Session::find(workspace, session)?;
            if file.as_deref() == Some("-") {
                print!("{}", session.to_markdown());
                return Ok(());
            }
            let here = std::env::current_dir()?;
            let file = file.as_deref().unwrap_or_default();
            let path = kestrel::session::export_to(&session, &here, file)?;
            println!("Wrote {}", path.display());
        }
    }
    Ok(())
}

fn choose_session(workspace: &Path) -> Result<Session> {
    let list = kestrel::session::session_list(workspace)?
        .context("there is no earlier session in this project to resume")?;
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        anyhow::bail!("choose a session with `--resume <number>`:\n{list}");
    }
    println!("{list}\n");
    loop {
        let answer = kestrel::auth::ask("Number of the session: ")?;
        if answer.is_empty() {
            anyhow::bail!("no session was chosen");
        }
        match Session::find(workspace, &answer) {
            Ok(session) => return Ok(session),
            Err(e) => println!("{e:#}"),
        }
    }
}

/// Adds the text that was piped into `kestrel run`, such as the output of another command.
fn with_piped_text(prompt: String) -> Result<String> {
    use std::io::Read;
    const MOST: usize = 1_000_000;
    let all = prompt.trim() == "-";
    if kestrel::process::stdin_is_terminal() {
        if all {
            anyhow::bail!(
                "`-` takes the prompt from another command: echo \"fix it\" | kestrel run -"
            );
        }
        return Ok(prompt);
    }
    // Some programs leave the input open and never write to it, so the first part has to come soon.
    let (first, started) = std::sync::mpsc::channel();
    let (done, read) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock().take(MOST as u64 + 1);
        let mut text = vec![0; 8192];
        let result = input.read(&mut text).and_then(|n| {
            text.truncate(n);
            let _ = first.send(());
            input.read_to_end(&mut text)
        });
        let _ = done.send(result.map(|_| text));
    });
    let patience = std::time::Duration::from_secs(if all { 600 } else { 3 });
    if started.recv_timeout(patience) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
        return Ok(prompt);
    }
    let text = match read.recv()? {
        Ok(text) => text,
        // It was closed, or is a folder.
        Err(_) if !all => return Ok(prompt),
        Err(e) => return Err(e).context("the prompt could not be read"),
    };
    if text.len() > MOST {
        anyhow::bail!(
            "more than 1 MB of text was piped in; save it to a file and name that instead"
        );
    }
    let text = String::from_utf8_lossy(&text);
    let text = text.trim_end();
    Ok(match (all, text.is_empty()) {
        (true, true) => anyhow::bail!("the prompt is empty"),
        (true, false) => text.to_string(),
        (false, true) => prompt,
        (false, false) => format!("{prompt}\n\n<piped_input>\n{text}\n</piped_input>"),
    })
}

fn load_image_parts(paths: &[PathBuf]) -> Result<Vec<ContentPart>> {
    let load = |path: &PathBuf| {
        kestrel::images::from_file(path)
            .map_err(|why| anyhow::anyhow!("cannot send the image {}: {why}", path.display()))
    };
    paths.iter().map(load).collect()
}

fn cmd_models_action(action: &ModelAction, workspace: &Path) -> Result<()> {
    match action {
        ModelAction::Add {
            alias,
            spec,
            base_url,
            api_key_env,
            context_window,
            vision,
            reasoning,
            notes,
            local,
        } => {
            let parsed = ModelSpec::parse(spec);
            let profile = ModelProfile {
                provider: Some(parsed.provider.as_str().to_string()),
                model: Some(parsed.model.clone()),
                base_url: base_url.clone(),
                api_key_env: api_key_env.clone(),
                context_window: *context_window,
                supports_vision: if *vision { Some(true) } else { None },
                is_reasoning_model: if *reasoning { Some(true) } else { None },
                notes: notes.clone(),
                ..Default::default()
            };
            let target_path = HarnessConfig::default_user_config_path(workspace, *local);
            preserving_trust(workspace, || {
                HarnessConfig::add_custom_model(&target_path, alias, profile)
            })?;
            println!(
                "Added custom model `{alias}` -> `{}` in {}",
                parsed.canonical_id(),
                target_path.display()
            );
            println!("Use it anytime with: kestrel -m {alias}");
        }
        ModelAction::Remove { alias, local } => {
            let paths = HarnessConfig::user_config_removal_paths(workspace, *local);
            let mut removed_any = false;
            for path in &paths {
                if preserving_trust(workspace, || {
                    HarnessConfig::remove_custom_model(path, alias)
                })? {
                    println!("Removed custom model `{alias}` from {}", path.display());
                    removed_any = true;
                }
            }
            if !removed_any {
                let checked: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
                println!(
                    "Custom model `{alias}` not found in {}",
                    checked.join(" or ")
                );
            }
        }
    }
    Ok(())
}

fn cmd_models(
    spec_opt: Option<&str>,
    provider_filter: Option<&str>,
    live: bool,
    show_all: bool,
    cli: &Cli,
    config: &HarnessConfig,
) {
    if live {
        let targets = live_providers(spec_opt);
        if targets.is_empty() {
            println!("No provider has an API key. Add one with `kestrel auth login <provider>`, or pass `kestrel models --live <provider>`.");
            return;
        }

        for provider in targets {
            let opts = if let Some(raw) = spec_opt {
                // A bare provider name resolves like one of its models.
                let spec = if config.profiles.contains_key(raw) {
                    raw.to_string()
                } else {
                    format!("{provider}/")
                };
                config
                    .resolve_model_and_options(
                        &spec,
                        cli.base_url.clone(),
                        cli.api_key.clone(),
                        None,
                    )
                    .1
            } else {
                ClientOptions::default()
            };

            println!("Live models for provider `{provider}`:");
            if provider == ProviderKind::Azure {
                println!("  (These can be deployed. If you gave a deployment another name, write azure/<model>@<deployment>.)");
            }
            match list_provider_models(provider, &opts) {
                Ok(models) if models.is_empty() => {
                    println!("  (0 models returned)");
                }
                Ok(models) => {
                    let total = models.len();
                    let filtered: Vec<_> = if show_all {
                        models
                    } else {
                        models.into_iter().filter(|m| m.coding_suitable).collect()
                    };
                    let hidden = total.saturating_sub(filtered.len());
                    for m in filtered {
                        let ctx = m
                            .context_window
                            .map(|c| format!(" ctx={c}"))
                            .unwrap_or_default();
                        let name = m
                            .display_name
                            .map(|d| format!(" ({d})"))
                            .unwrap_or_default();
                        println!("  {:<52}{}{}", m.spec, ctx, name);
                    }
                    if hidden > 0 {
                        println!(
                            "  ({hidden} model(s) that do not suit coding hidden, such as speech and image models; pass --all to list them)"
                        );
                    }
                }
                Err(e) => {
                    println!("  [error] {e}");
                }
            }
            println!();
        }
        return;
    }

    if let Some(raw) = spec_opt {
        let (resolved, opts) =
            config.resolve_model_and_options(raw, cli.base_url.clone(), cli.api_key.clone(), None);
        let client = LlmClient::from_spec(&resolved, opts);
        let caps = &client.capabilities;
        println!("Model Spec:        {}", client.spec.canonical_id());
        if config.profiles.contains_key(raw) {
            println!("Custom Alias:      {raw}");
        }
        println!("Provider:          {}", caps.provider);
        println!("Tool Call Mode:    {:?}", caps.tool_call_mode);
        println!("System Role Mode:  {:?}", caps.system_role_mode);
        println!("Streaming:         {}", caps.supports_streaming);
        println!("Temperature:       {}", caps.supports_temperature);
        println!("Thinking:          {}", caps.supports_thinking);
        println!("Vision:            {}", caps.supports_vision);
        println!("Parallel Tools:    {}", caps.supports_parallel_tools);
        println!("Strict Alternation:{}", caps.strict_turn_alternation);
        println!("Reasoning Model:   {}", caps.is_reasoning_model);
        println!("Context Window:    {}", caps.context_window);
        println!(
            "Compacts At:       {}",
            compaction_threshold(
                caps.context_window,
                cli.compact_at.or(config.compact_at_tokens)
            )
        );
        println!("Default Max Tokens:{}", caps.default_max_tokens);
        return;
    }

    let filter_kind = provider_filter.and_then(ProviderKind::from_prefix);
    println!("Supported Model Catalog (add custom models with `kestrel models add <alias> --spec <provider/model>`):\n");
    println!(
        "{:<46} {:<18} {:>9}  NOTES",
        "MODEL SPEC / ALIAS", "FAMILY", "CONTEXT"
    );
    println!("{}", "-".repeat(108));
    for item in config.all_models() {
        if let Some(fk) = filter_kind {
            if item.provider != fk {
                continue;
            }
        }
        let label = match &item.alias {
            Some(a) => format!("{a} -> {}", item.spec),
            None => item.spec.clone(),
        };
        let ctx_k = format!("{}k", item.context_window / 1000);
        println!(
            "{:<46} {:<18} {:>9}  {}",
            label, item.family, ctx_k, item.notes
        );
    }
}

fn cmd_doctor(workspace: &Path, config: &HarnessConfig) {
    println!("Kestrel Doctor (v{})", env!("CARGO_PKG_VERSION"));
    println!("=======================");
    println!("Workspace:     {}", workspace.display());
    if config.default_model == NO_MODEL {
        println!("Default Model: none yet");
        println!("               {}", kestrel::auth::no_model_message());
    } else {
        println!("Default Model: {}", config.default_model);
    }
    println!("Default Mode:  {}", config.default_mode.as_str());
    println!(
        "Sandbox:       {}",
        kestrel::sandbox::describe(config.sandbox_mode)
    );
    if let Some(problem) = kestrel::sandbox::problem() {
        println!("               {problem}");
    }
    let rules = kestrel::managed::rules();
    if !rules.is_empty() {
        println!("Administrator: {}", kestrel::managed::path().display());
        for line in rules.lines() {
            println!("               {}", sanitize_terminal_inline(&line));
        }
    }
    if let Some(reports) = kestrel::reports::settings(Some(config)) {
        let to = sanitize_terminal_inline(&reports.endpoint);
        match kestrel::reports::check(reports) {
            Ok(()) => println!("Reports:       sent to {to}, which takes them"),
            Err(e) => println!(
                "Reports:       not sent. {}",
                sanitize_terminal_inline(&format!("{e:#}"))
            ),
        }
    }
    let curl = std::process::Command::new("curl").arg("--version").output();
    let has_curl = curl.is_ok_and(|run| run.status.success());
    println!(
        "curl:          {}",
        match has_curl {
            true => "found",
            false => "not found. Install it, as Kestrel reaches all providers over https with it",
        }
    );
    println!(
        "Browser:       {}",
        match (config.browser, config.browser_program()) {
            (false, _) => "turned off with `browser = false`".into(),
            (_, Some(path)) => path.display().to_string(),
            (_, None) =>
                "not found. With Chrome, Edge or Chromium, the model can try web apps".into(),
        }
    );
    println!("\nConfig Search Paths:");
    for p in HarnessConfig::config_search_paths(workspace) {
        let status = if p.is_file() { "FOUND" } else { "missing" };
        println!("  [{status:<7}] {}", p.display());
    }
    println!("\nDetected Provider Credentials (add one with `kestrel auth login <provider>`):");
    kestrel::auth::print_sources();
    let ollama_present = kestrel::llm::get_env_var("OLLAMA_HOST").is_some();
    println!(
        "  {:<12} {}",
        "OLLAMA_HOST",
        if ollama_present { "set" } else { "not set" }
    );
    println!("\nDetected Language Servers (lazy on-demand LSP):");
    for (lang, cmd, installed) in
        kestrel::intel::lsp::detect_installed_lsp_servers(&config.lsp_servers)
    {
        println!(
            "  {lang:<14} {cmd:<30} {}",
            if installed {
                "installed"
            } else {
                "not found (fallback ready)"
            }
        );
    }
    let trust_store = kestrel::plugins::TrustedPluginsStore::new(
        kestrel::plugins::TrustedPluginsStore::default_path(),
    );
    let plugins = kestrel::plugins::PluginManager::discover(workspace, &[], &trust_store);
    let skills = kestrel::skills::SkillManager::discover(workspace, &plugins.enabled_skill_dirs())
        .chosen(config);
    println!("\nDiscovered Skills (SKILL.md): {}", skills.len());
    for sk in skills.list().into_iter().take(12) {
        println!(
            "  {:<26} [{}] {}",
            sanitize_terminal_inline(&sk.meta.name),
            sanitize_terminal_inline(&sk.source.label()),
            sanitize_terminal_inline(&sk.meta.description)
        );
    }
    println!("\nDiscovered Plugins: {}", plugins.len());
    for pl in plugins.list().into_iter().take(12) {
        let state = if pl.enabled { "enabled" } else { "disabled" };
        println!(
            "  {:<24} v{:<8} [{:<9} | {:<8} | {}]",
            pl.manifest.name,
            pl.manifest.version,
            pl.scope.label(),
            state,
            pl.trust.label()
        );
    }
}

fn cmd_trust(workspace: &Path, revoke: bool, list: bool) -> Result<()> {
    let store = kestrel::plugins::TrustedPluginsStore::new(
        kestrel::plugins::TrustedPluginsStore::default_path(),
    );
    if revoke {
        let removed = store.untrust_workspace(workspace)?;
        println!(
            "{} {}",
            if removed {
                "Revoked trust for"
            } else {
                "Was not trusted:"
            },
            workspace.display()
        );
        return Ok(());
    }
    // Take the digest first: an edit made while the list is printed must not be trusted unseen.
    let digest = workspace_digest(workspace);
    let mode = WorkspaceTrust::Store(store.clone());
    let pending =
        HarnessConfig::load_with_trust(None, workspace, &mode)?.ignored_workspace_settings;
    if pending.is_empty() {
        println!("Nothing in {} is waiting for trust.", workspace.display());
        return Ok(());
    }
    println!(
        "{} in {}:",
        if list {
            "Ignored until trusted"
        } else {
            "Now trusted"
        },
        workspace.display()
    );
    for item in &pending {
        println!("  - {}", sanitize_terminal_inline(item));
    }
    if !list {
        store.trust_workspace(workspace, &digest)?;
        println!("Trust ends if these files change. Undo with `kestrel trust --revoke`.");
    }
    Ok(())
}

fn sanitize_terminal_inline(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
                ' '
            } else {
                c
            }
        })
        .collect()
}

fn sanitize_terminal_multiline(raw: &str) -> String {
    raw.chars()
        .filter(|&c| {
            c == '\n'
                || c == '\t'
                || (!c.is_control()
                    && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        })
        .collect()
}

fn cmd_demo() -> Result<()> {
    let temp_dir = std::env::temp_dir().join(format!("kestrel-demo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp_dir);
    std::fs::create_dir_all(temp_dir.join("src"))?;

    std::fs::write(
        temp_dir.join("Cargo.toml"),
        "[package]\nname = \"demo_calc\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    std::fs::write(
        temp_dir.join("src/lib.rs"),
        "pub fn add_positive(a: i32, b: i32) -> i32 {\n    a + b + 1\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn test_add() {\n        assert_eq!(add_positive(2, 3), 5);\n    }\n}\n",
    )?;

    println!(
        "Running offline coding agent demo in {}\n",
        temp_dir.display()
    );
    let client = Arc::new(LlmClient::from_spec("mock://demo", Default::default()));
    let policy = WorkspacePolicy::new(temp_dir.clone(), PermissionMode::WorkspaceWrite)?;
    let mut harness = AgentHarness::new(client, policy, AgentConfig::default());
    let sink = TerminalEventSink::new(true);

    let _final_reply = harness.run_prompt(
        "Find and fix the bug in this crate, then run `cargo test --offline` to verify.",
        Vec::new(),
        &sink,
    )?;

    let _ = std::fs::remove_dir_all(&temp_dir);
    Ok(())
}

fn cmd_memory(action: Option<&MemoryAction>, workspace: &Path) -> Result<()> {
    let store = MemoryStore::new(workspace);
    match action {
        None | Some(MemoryAction::List { scope: None }) => {
            print_memory_entries(&store.list(None), &store);
        }
        Some(MemoryAction::List { scope: Some(sc) }) => {
            let parsed = MemoryScope::parse(sc).ok_or_else(|| {
                anyhow::anyhow!("unknown scope '{sc}' (use 'workspace' or 'global')")
            })?;
            print_memory_entries(&store.list(Some(parsed)), &store);
        }
        Some(MemoryAction::Save {
            content,
            key,
            tags,
            scope,
            importance,
        }) => {
            let parsed = MemoryScope::parse(scope).ok_or_else(|| {
                anyhow::anyhow!("unknown scope '{scope}' (use 'workspace' or 'global')")
            })?;
            let entry = store.save(content, key.clone(), tags.clone(), parsed, *importance)?;
            println!(
                "Saved durable memory {} [scope={}, importance={}]",
                entry.id,
                entry.scope.as_str(),
                entry.importance
            );
            if let Some(ref k) = entry.key {
                println!("  key:     {k}");
            }
            println!("  content: {}", entry.content);
        }
        Some(MemoryAction::Search {
            query,
            scope,
            limit,
        }) => {
            let parsed = match scope {
                Some(sc) => Some(MemoryScope::parse(sc).ok_or_else(|| {
                    anyhow::anyhow!("unknown scope '{sc}' (use 'workspace' or 'global')")
                })?),
                None => None,
            };
            let hits = store.search(query, parsed, &[], *limit);
            if hits.is_empty() {
                println!("No durable memory entries matched '{query}'.");
            } else {
                for (entry, score) in hits {
                    let key_tag = entry
                        .key
                        .as_deref()
                        .map(|k| format!(" key={k}"))
                        .unwrap_or_default();
                    println!(
                        "[{:<9} p{} score={:.2}] {}{}: {}",
                        entry.scope.as_str(),
                        entry.importance,
                        score,
                        entry.id,
                        key_tag,
                        entry.content
                    );
                }
            }
        }
        Some(MemoryAction::Delete { id_or_key, scope }) => {
            let parsed = match scope {
                Some(sc) => Some(MemoryScope::parse(sc).ok_or_else(|| {
                    anyhow::anyhow!("unknown scope '{sc}' (use 'workspace' or 'global')")
                })?),
                None => None,
            };
            if store.delete(id_or_key, parsed)? {
                println!("Deleted memory entry '{id_or_key}'.");
            } else {
                println!("No memory entry matched '{id_or_key}'.");
            }
        }
    }
    Ok(())
}

fn print_memory_entries(entries: &[kestrel::memory::MemoryEntry], store: &MemoryStore) {
    println!("Workspace store: {}", store.workspace_path().display());
    if let Some(gp) = store.global_path() {
        println!("Global store:    {}", gp.display());
    }
    if entries.is_empty() {
        println!("\nNo durable memories stored yet. Use `kestrel memory save \"...\"` or let the agent call `memory_save`.");
        return;
    }
    println!(
        "\n{:<10} {:<4} {:<24} {:<16} CONTENT",
        "SCOPE", "IMP", "ID", "KEY"
    );
    println!("{}", "-".repeat(96));
    for e in entries {
        let key = e.key.as_deref().unwrap_or("-");
        let tags = if e.tags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", e.tags.join(","))
        };
        println!(
            "{:<10} p{:<3} {:<24} {:<16} {}{}",
            e.scope.as_str(),
            e.importance,
            e.id,
            key,
            e.content,
            tags
        );
    }
}

fn cmd_tools(action: Option<&ToolAction>, workspace: &Path, config: &HarnessConfig) -> Result<()> {
    match action {
        None | Some(ToolAction::List) => {
            let custom = config.build_custom_tools();
            let custom_names: std::collections::BTreeMap<&str, &str> = config
                .custom_tools
                .iter()
                .map(|c| (c.name.as_str(), c.kind_label()))
                .collect();
            let (_, catalog) = ToolRegistry::with_catalog(false, true, custom);
            println!("{:<24} {:<14} {:<6} DESCRIPTION", "TOOL", "SOURCE", "RO");
            println!("{}", "-".repeat(96));
            for entry in catalog.entries() {
                let def = &entry.definition;
                let source = custom_names
                    .get(def.name.as_str())
                    .copied()
                    .unwrap_or("built-in");
                let ro = if entry.tool.is_read_only() {
                    "yes"
                } else {
                    "no"
                };
                println!(
                    "{:<24} {:<14} {:<6} {}",
                    def.name, source, ro, def.description
                );
            }
            println!(
                "\nTip: Add your own tools with `kestrel tools add <name> --description \"...\" --command \"...\"` (or `--http-url`)."
            );
        }
        Some(ToolAction::Add {
            name,
            description,
            command,
            http_url,
            http_method,
            schema,
            read_only,
            local,
        }) => {
            if command.is_none() && http_url.is_none() {
                anyhow::bail!("provide either --command <shell> or --http-url <url>");
            }
            let parameters = match schema {
                Some(raw) => Some(
                    serde_json::from_str::<serde_json::Value>(raw)
                        .with_context(|| "invalid JSON passed to --schema")?,
                ),
                None => None,
            };
            let cfg = CustomToolConfig {
                name: name.clone(),
                description: description.clone(),
                command: command.clone(),
                http_url: http_url.clone(),
                http_method: http_method.clone(),
                headers: std::collections::BTreeMap::new(),
                parameters,
                read_only: *read_only,
                expose_directly: false,
                plugin_root: None,
                timeout_secs: None,
            };
            let target = HarnessConfig::default_user_config_path(workspace, *local);
            preserving_trust(workspace, || HarnessConfig::add_custom_tool(&target, cfg))?;
            println!("Registered custom tool `{name}` in {}", target.display());
            println!("The model finds it with `tool_search`, and can call it from scripts too.");
        }
        Some(ToolAction::Remove { name, local }) => {
            let paths = HarnessConfig::user_config_removal_paths(workspace, *local);
            let mut removed_any = false;
            for path in &paths {
                if preserving_trust(workspace, || HarnessConfig::remove_custom_tool(path, name))? {
                    println!("Removed custom tool `{name}` from {}", path.display());
                    removed_any = true;
                }
            }
            if !removed_any {
                let checked: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
                println!(
                    "Custom tool `{name}` was not found in {}",
                    checked.join(" or ")
                );
            }
        }
    }
    Ok(())
}

fn cmd_worktree(action: Option<&WorktreeAction>, workspace: &Path) -> Result<()> {
    match action {
        None | Some(WorktreeAction::List) => {
            let list = WorktreeManager::list(workspace)?;
            if list.is_empty() {
                println!(
                    "No active worktrees in {}",
                    WorktreeManager::worktrees_dir(workspace).display()
                );
            } else {
                println!("{:<32} {:<38} PATH", "ID", "BRANCH");
                println!("{}", "-".repeat(100));
                for wt in list {
                    println!("{:<32} {:<38} {}", wt.id, wt.branch, wt.path.display());
                }
            }
        }
        Some(WorktreeAction::Create { label, base }) => {
            let info = WorktreeManager::create(workspace, label.as_deref(), base.as_deref())?;
            println!("Created isolated worktree `{}`", info.id);
            println!("  branch: {}", info.branch);
            println!("  path:   {}", info.path.display());
        }
        Some(WorktreeAction::Diff { id }) => {
            let diff = WorktreeManager::diff(workspace, id)?;
            println!("{diff}");
        }
        Some(WorktreeAction::Merge { id, keep }) => {
            let outcome = WorktreeManager::merge_into_workspace(workspace, id, !*keep)?;
            println!("{}", outcome.summary);
            if !outcome.diff.is_empty() {
                println!("\n{}", outcome.diff);
            }
            if !outcome.merged {
                std::process::exit(1);
            }
        }
        Some(WorktreeAction::Remove { id, no_force }) => {
            WorktreeManager::remove(workspace, id, !*no_force)?;
            println!("Removed worktree `{id}`.");
        }
    }
    Ok(())
}

fn cmd_skill(
    action: Option<&SkillAction>,
    workspace: &Path,
    plugins: &kestrel::plugins::PluginManager,
    config: &HarnessConfig,
) -> Result<()> {
    use kestrel::skills::{SkillChoices, SkillManager};
    let extra_dirs = plugins.enabled_skill_dirs();
    // Includes the skills of MCP servers, which have to be started for that.
    let all = || {
        let mcp = config.connect_mcp();
        for problem in &mcp.problems {
            eprintln!("note: {}", sanitize_terminal_inline(problem));
        }
        SkillManager::discover(workspace, &extra_dirs).with_remote(mcp.skills)
    };
    match action {
        None | Some(SkillAction::List) => {
            let everything = all();
            let mgr = everything.clone().chosen(config);
            let trusted = SkillChoices::load().trusted;
            println!(
                "{:<24} {:<20} {:<24} DESCRIPTION",
                "SKILL", "SOURCE", "TRIGGERS / GLOBS"
            );
            println!("{}", "-".repeat(104));
            for sk in mgr.list() {
                let mut hints = sk.meta.triggers.clone();
                hints.extend(sk.meta.globs.clone());
                let hint_str: String = sanitize_terminal_inline(&hints.join(", "))
                    .chars()
                    .take(22)
                    .collect();
                let asks = sk.remote.as_ref().is_some_and(|remote| {
                    trusted.get(&sk.meta.name) != Some(&remote.fingerprint())
                });
                println!(
                    "{:<24} {:<20} {:<24} {}{}",
                    sanitize_terminal_inline(&sk.meta.name),
                    sanitize_terminal_inline(&sk.source.label()),
                    hint_str,
                    if asks { "[asks first] " } else { "" },
                    sanitize_terminal_inline(&sk.meta.description)
                );
            }
            let off: Vec<String> = everything
                .list()
                .into_iter()
                .filter(|sk| mgr.get(&sk.meta.name).is_none())
                .map(|sk| sanitize_terminal_inline(&sk.meta.name))
                .collect();
            if !off.is_empty() {
                println!("\nTurned off: {}", off.join(", "));
            }
        }
        Some(SkillAction::Show { name }) => {
            let mgr = all();
            let Some(sk) = mgr.get(name) else {
                anyhow::bail!("skill '{name}' not found");
            };
            println!("Name:        {}", sanitize_terminal_inline(&sk.meta.name));
            println!(
                "Source:      {}",
                sanitize_terminal_inline(&sk.source.label())
            );
            println!("Path:        {}", sk.skill_file.display());
            println!(
                "Description: {}",
                sanitize_terminal_inline(&sk.meta.description)
            );
            if !sk.meta.globs.is_empty() {
                println!(
                    "Globs:       {}",
                    sanitize_terminal_inline(&sk.meta.globs.join(", "))
                );
            }
            if !sk.meta.triggers.is_empty() {
                println!(
                    "Triggers:    {}",
                    sanitize_terminal_inline(&sk.meta.triggers.join(", "))
                );
            }
            if !sk.meta.allowed_tools.is_empty() {
                println!(
                    "Tools:       {}",
                    sanitize_terminal_inline(&sk.meta.allowed_tools.join(", "))
                );
            }
            let resources = mgr.list_resources(&sk.meta.name).unwrap_or_default();
            if !resources.is_empty() {
                println!(
                    "Resources:   {}",
                    sanitize_terminal_inline(&resources.join(", "))
                );
            }
            println!("\n---\n\n{}", sanitize_terminal_multiline(&mgr.body(sk)?));
        }
        Some(SkillAction::New {
            name,
            description,
            global,
        }) => {
            let base = if *global {
                dirs::config_dir()
                    .map(|d| d.join("kestrel").join("skills"))
                    .unwrap_or_else(|| workspace.join(".kestrel").join("skills"))
            } else {
                workspace.join(".kestrel").join("skills")
            };
            let created = kestrel::skills::SkillManager::scaffold_skill(&base, name, description)?;
            println!("Created skill `{name}` at {}", created.display());
        }
        Some(SkillAction::Disable { name }) => {
            let mut choices = SkillChoices::load();
            let key = name.trim().to_ascii_lowercase();
            // An MCP server need not be running to turn off its skill.
            if !key.contains(':')
                && SkillManager::discover(workspace, &extra_dirs)
                    .get(&key)
                    .is_none()
            {
                anyhow::bail!("skill '{name}' not found");
            }
            choices.disabled.insert(key);
            choices.save()?;
            println!("Turned off the skill `{name}` in all projects.");
        }
        Some(SkillAction::Enable { name }) => {
            let mut choices = SkillChoices::load();
            let key = name.trim().to_ascii_lowercase();
            choices.disabled.remove(&key);
            choices.save()?;
            let in_settings = config.disabled_skills.iter();
            if in_settings
                .clone()
                .any(|n| n.trim().eq_ignore_ascii_case(&key))
            {
                anyhow::bail!(
                    "`{name}` is also in `disabled_skills` in kestrel.toml: remove it there"
                );
            }
            println!("Turned on the skill `{name}`.");
        }
        Some(SkillAction::Trust { name }) => {
            let mgr = all();
            let Some(sk) = mgr.get(name) else {
                anyhow::bail!("skill '{name}' not found");
            };
            let Some(remote) = &sk.remote else {
                anyhow::bail!("only skills of MCP servers need this: `{name}` can be used already");
            };
            // Shows what is being trusted, and checks that it is what the server listed.
            let body = mgr.body(sk)?;
            println!("{}\n", sanitize_terminal_multiline(&body));
            let mut choices = SkillChoices::load();
            let trusted = &mut choices.trusted;
            trusted.insert(sk.meta.name.clone(), remote.fingerprint());
            choices.save()?;
            println!(
                "Kestrel may now use `{}` from the MCP server `{}` without asking, until it changes.",
                sanitize_terminal_inline(&sk.meta.name),
                sanitize_terminal_inline(remote.server())
            );
            let files = remote.files();
            if !files.is_empty() {
                println!(
                    "It also has: {}",
                    sanitize_terminal_inline(&files.join(", "))
                );
            }
        }
    }
    Ok(())
}

fn cmd_plugin(
    action: Option<&PluginAction>,
    workspace: &Path,
    config: &HarnessConfig,
    trust_store: &kestrel::plugins::TrustedPluginsStore,
) -> Result<()> {
    use kestrel::plugins::{PluginManager, PluginStateStore};

    let target_paths = |global: bool| -> (PathBuf, PathBuf, PathBuf) {
        if global {
            let base = dirs::config_dir()
                .unwrap_or_else(|| workspace.to_path_buf())
                .join("kestrel");
            (
                base.join("plugins"),
                base.join("plugins-lock.json"),
                base.join("plugins-state.json"),
            )
        } else {
            let base = workspace.join(".kestrel");
            (
                base.join("plugins"),
                base.join("plugins-lock.json"),
                base.join("plugins-state.json"),
            )
        }
    };

    match action {
        None | Some(PluginAction::List) => {
            let mgr = PluginManager::discover(workspace, &[], trust_store);
            if mgr.is_empty() {
                println!(
                    "No plugins installed. Install with `kestrel plugin install <path|git-url>` or scaffold with `kestrel plugin new <name>`."
                );
                return Ok(());
            }
            println!(
                "{:<22} {:<8} {:<10} {:<9} {:<12} {:<20} DESCRIPTION",
                "PLUGIN", "VER", "SCOPE", "STATE", "TRUST", "CAPABILITIES"
            );
            println!("{}", "-".repeat(112));
            for pl in mgr.list() {
                let state = if pl.enabled { "enabled" } else { "disabled" };
                let mut caps = pl.manifest.capability_labels();
                if pl.skills_path.is_some() {
                    caps.push("skills".into());
                }
                if pl.commands_path.is_some() {
                    caps.push("cmds".into());
                }
                let caps_str: String = caps.join(",").chars().take(19).collect();
                println!(
                    "{:<22} {:<8} {:<10} {:<9} {:<12} {:<20} {}",
                    sanitize_terminal_inline(&pl.manifest.name),
                    sanitize_terminal_inline(&pl.manifest.version),
                    pl.scope.label(),
                    state,
                    pl.trust.label(),
                    caps_str,
                    sanitize_terminal_inline(&pl.manifest.description)
                );
            }
        }
        Some(PluginAction::Search { query, catalogs }) => {
            let mut sources = config.plugin_catalogs.clone();
            sources.extend(catalogs.iter().cloned());
            if sources.is_empty() {
                println!(
                    "No plugin catalogs configured. Pass `--catalog <path-or-url>` or add `plugin_catalogs = [...]` in kestrel.toml."
                );
                return Ok(());
            }
            let hits = PluginManager::search_catalogs(&sources, query)?;
            if hits.is_empty() {
                println!("No catalog plugins matched '{query}'.");
            } else {
                println!("{:<22} {:<8} {:<40} DESCRIPTION", "PLUGIN", "VER", "SOURCE");
                println!("{}", "-".repeat(104));
                for h in hits {
                    println!(
                        "{:<22} {:<8} {:<40} {}",
                        sanitize_terminal_inline(&h.name),
                        sanitize_terminal_inline(h.version.as_deref().unwrap_or("-")),
                        sanitize_terminal_inline(&h.source),
                        sanitize_terminal_inline(&h.description)
                    );
                }
            }
        }
        Some(PluginAction::Install {
            source,
            global,
            trust,
        }) => {
            let (root, lock, _) = target_paths(*global);
            let rec = PluginManager::install(&root, &lock, source, trust_store, *trust)?;
            println!(
                "Installed plugin `{}` v{} to {} [trust: {}]",
                rec.manifest.name,
                rec.manifest.version,
                rec.root_dir.display(),
                rec.trust.label()
            );
            if rec.manifest.has_executable_capabilities() && !rec.trust.allows_executable() {
                println!(
                    "Note: `{}` declares executable capabilities ({}). Inspect {} and run `kestrel plugin trust {}` to activate them.",
                    rec.manifest.name,
                    rec.manifest.capability_labels().join(", "),
                    rec.manifest_path.display(),
                    rec.manifest.name
                );
            }
        }
        Some(PluginAction::Remove { name, global }) => {
            let (root, lock, _) = target_paths(*global);
            if PluginManager::remove(&root, &lock, trust_store, name)? {
                println!("Removed plugin `{name}` from {}", root.display());
            } else {
                println!("Plugin `{name}` not found in {}", root.display());
            }
        }
        Some(PluginAction::Enable { name, global }) => {
            let (_, _, state_path) = target_paths(*global);
            PluginStateStore::new(state_path).set_enabled(name, true)?;
            println!("Enabled plugin `{name}`.");
        }
        Some(PluginAction::Disable { name, global }) => {
            let (_, _, state_path) = target_paths(*global);
            PluginStateStore::new(state_path).set_enabled(name, false)?;
            println!("Disabled plugin `{name}`.");
        }
        Some(PluginAction::Trust { name }) => {
            let mgr = PluginManager::discover(workspace, &[], trust_store);
            let Some(rec) = mgr.get(name) else {
                anyhow::bail!("plugin '{name}' not found");
            };
            trust_store.trust(&rec.manifest.name, &rec.manifest_path, &rec.manifest_sha256)?;
            println!(
                "Trusted plugin `{}` (SHA-256: {}).",
                rec.manifest.name, rec.manifest_sha256
            );
        }
        Some(PluginAction::New {
            name,
            description,
            global,
        }) => {
            let (root, _, _) = target_paths(*global);
            let created = PluginManager::scaffold_plugin(&root, name, description)?;
            println!("Scaffolded plugin `{name}` at {}", created.display());
        }
    }
    Ok(())
}

fn cmd_rules(action: Option<&RulesAction>, workspace: &Path, config: &HarnessConfig) -> Result<()> {
    let project =
        WorkspacePolicy::new(workspace.to_path_buf(), PermissionMode::ReadOnly)?.canonical_root;
    let file = HarnessConfig::default_user_config_path(workspace, false);
    match action {
        None | Some(RulesAction::List) => {
            let here =
                |rule: &&CommandRule| rule.project.as_ref().is_none_or(|p| project.starts_with(p));
            let rules: Vec<_> = config.command_rules.iter().filter(here).collect();
            if rules.is_empty() {
                println!("No rules for commands here. Add one: kestrel rules add \"npm install *\" --network");
            }
            for rule in rules {
                println!("{}", sanitize_terminal_inline(&rule.describe()));
            }
            for rule in &kestrel::managed::rules().command_rules {
                let rule = sanitize_terminal_inline(&rule.describe());
                println!("{rule}  set by the administrator");
            }
        }
        Some(RulesAction::Add {
            command,
            network,
            ask,
            deny,
            everywhere,
        }) => {
            let rule = CommandRule {
                command: command.trim().into(),
                action: match (ask, deny) {
                    (true, _) => RuleAction::Ask,
                    (_, true) => RuleAction::Deny,
                    _ => RuleAction::Allow,
                },
                network: *network,
                project: (!everywhere).then_some(project),
                exact: false,
            };
            if rule.command.is_empty() {
                anyhow::bail!("the command is empty");
            }
            HarnessConfig::add_command_rule(&file, &rule)?;
            println!("Saved in {}:\n{}", file.display(), rule.describe());
        }
        Some(RulesAction::Remove { command }) => {
            if !HarnessConfig::remove_command_rule(&file, command, &project)? {
                anyhow::bail!("there is no rule for `{command}` in {}", file.display());
            }
            println!("Removed the rule for `{command}`.");
        }
    }
    Ok(())
}

fn trust_store() -> kestrel::plugins::TrustedPluginsStore {
    use kestrel::plugins::TrustedPluginsStore;
    TrustedPluginsStore::new(TrustedPluginsStore::default_path())
}

/// Loads the settings, and says on stderr what is wrong with them.
/// Answers a shell whose user has pressed Tab. That must not print anything else.
fn complete_if_asked() -> bool {
    use kestrel::completions::{answer, Names, ASKED};
    let mut args = std::env::args_os().skip(1);
    if args.next().is_none_or(|first| first != ASKED) {
        return false;
    }
    let words: Vec<String> = args
        .map(|word| word.to_string_lossy().into_owned())
        .collect();
    let answer = answer(&words, |which| {
        let workspace = std::env::current_dir().unwrap_or_default();
        let config = HarnessConfig::load(None, &workspace).unwrap_or_default();
        match which {
            Names::Models => {
                let models = config.all_models().into_iter();
                let named = models.map(|model| (model.alias.unwrap_or(model.spec), model.notes));
                named.collect()
            }
            Names::McpServers => {
                let servers = config.mcp_servers.into_iter();
                let about = |s: &McpServerConfig| s.url.clone().or(s.command.clone());
                let named = servers.map(|s| (s.name.clone(), about(&s).unwrap_or_default()));
                named.collect()
            }
            _ => Vec::new(),
        }
    });
    // The shell may not wait for all of it.
    use std::io::Write;
    let _ = std::io::stdout().write_all(answer.as_bytes());
    true
}

fn load_config(cli: &Cli, workspace: &Path) -> Result<HarnessConfig> {
    let mut config = HarnessConfig::load(cli.config.as_deref(), workspace)?;
    if cli.suggestion_model.is_some() {
        config.suggestion_model = cli.suggestion_model.clone();
    }
    for problem in &config.unknown_settings {
        eprintln!("warning: unknown setting in {problem}");
    }
    for problem in &config.file_problems {
        eprintln!("warning: {}", sanitize_terminal_inline(problem));
    }
    if !config.ignored_workspace_settings.is_empty() {
        eprintln!(
            "warning: ignored {} setting(s) from this workspace's config because it is not trusted.\n         Review them with `kestrel trust --list`, then enable with `kestrel trust`.",
            config.ignored_workspace_settings.len()
        );
    }
    Ok(config)
}

/// Only where somebody sits at a terminal, and only if they have asked for it.
fn tell_about_updates(harness: &mut AgentHarness, config: &HarnessConfig) {
    let is_seen = std::io::stdout().is_terminal() && std::io::stdin().is_terminal();
    if config.update_check && is_seen {
        let transport = kestrel::llm::transport::DefaultHttpTransport;
        harness.notes.extend(kestrel::updates::note(transport));
    }
}

/// Sets up the agent for a project, with everything that the flags and settings ask for.
fn build_harness(
    cli: &Cli,
    config: &HarnessConfig,
    client: LlmClient,
    workspace: &Path,
    approval: Option<Arc<dyn ApprovalHandler>>,
) -> Result<AgentHarness> {
    let mut router = kestrel::router::ModelRouter::new(Arc::new(client));
    if let Some(pm) = cli
        .planner_model
        .as_deref()
        .or(config.router.planner_model.as_deref())
    {
        let (p_spec, p_opts) = config.resolve_model_and_options(pm, None, None, None);
        router = router.with_planner(Some(Arc::new(LlmClient::from_spec(&p_spec, p_opts))));
    }
    if let Some(fm) = cli
        .fast_model
        .as_deref()
        .or(config.router.fast_model.as_deref())
    {
        let (f_spec, f_opts) = config.resolve_model_and_options(fm, None, None, None);
        router = router.with_fast(Some(Arc::new(LlmClient::from_spec(&f_spec, f_opts))));
    }
    let fb_list = if !cli.fallback_models.is_empty() {
        cli.fallback_models.clone()
    } else {
        config.router.fallback_models.clone()
    };
    if !fb_list.is_empty() {
        let fbs = fb_list
            .iter()
            .map(|m| {
                let (fb_spec, fb_opts) = config.resolve_model_and_options(m, None, None, None);
                Arc::new(LlmClient::from_spec(&fb_spec, fb_opts))
            })
            .collect();
        router = router.with_fallbacks(fbs);
    }

    let mode = cli.mode.unwrap_or(config.default_mode);
    let mut policy = WorkspacePolicy::new(workspace.to_path_buf(), mode)?;
    policy.sandbox_mode = cli.sandbox.unwrap_or(config.sandbox_mode);
    policy.use_config(config);
    add_folders(cli, &mut policy)?;
    if let Some(approval) = approval {
        policy.approval = approval;
    }

    let agent_cfg = AgentConfig {
        max_steps: cli.max_steps.unwrap_or(config.max_steps),
        max_cost_usd: cli.max_cost.or(config.max_cost_usd),
        compact_at_tokens: cli.compact_at.or(config.compact_at_tokens),
        line_numbers: config.line_numbers,
        cached_summaries: config.cached_summaries,
        verify: config.verify,
        verify_command: config.verify_command.clone(),
        stream: !cli.no_stream && config.stream,
        thinking_level: cli.thinking,
        thinking_budget_tokens: cli.thinking_budget,
        ..Default::default()
    };

    let mut harness = AgentHarness::with_router(router, policy, agent_cfg);
    harness.set_harness_config(config.clone());
    if !config.subagents.is_empty() {
        harness.set_subagent_presets(config.subagents.clone());
    }
    let mut extra_tools = config.build_custom_tools();
    // A program that uses `serve` on stdio says with each prompt whether it can answer.
    let is_served = matches!(
        cli.command,
        Some(Commands::Serve {
            mcp: false,
            http: None,
            ..
        })
    );
    let mcp = config.connect_mcp_for(is_served || harness.policy.approval.can_answer());
    kestrel::notify::start(config.notify);
    kestrel::theme::choose(config.theme);
    if config.usage_log {
        harness.usage_dir = kestrel::usage::default_dir();
    }
    let notes = kestrel::context::instruction_notes(workspace);
    harness.notes.extend(notes);
    harness.notes.extend(kestrel::reports::note(config));
    let rules = kestrel::managed::rules();
    if harness.policy.mode != mode {
        let what = format!("the mode {}", mode.as_str());
        harness.notes.push(rules.refuse(&what));
    }
    if cli.thinking.is_some() || config.thinking_level.is_some() {
        harness.notes.extend(harness.thinking_note());
    }
    let problems = mcp.problems.iter();
    let problems = problems.map(|problem| sanitize_terminal_inline(problem));
    harness.notes.extend(problems);
    harness.add_mcp_skills(mcp.skills);
    harness.add_mcp_prompts(mcp.prompts);
    harness.add_mcp_clients(mcp.clients);
    extra_tools.extend(mcp.tools);
    if !extra_tools.is_empty() {
        harness.set_extra_deferred_tools(extra_tools);
    }
    Ok(harness)
}

/// The folders of `--add-dir`, which are relative to where the user is.
fn add_folders(cli: &Cli, policy: &mut WorkspacePolicy) -> Result<()> {
    let here = std::env::current_dir()?;
    for folder in &cli.add_dirs {
        let full = match folder.starts_with("~") {
            true => folder.clone(),
            false => here.join(folder),
        };
        policy.add_folder(&full).context("--add-dir")?;
    }
    Ok(())
}

/// A session of an editor. Flags given to `kestrel acp` count for all of them.
fn open_for_editor(
    cli: &Cli,
    workspace: &Path,
    servers: Vec<McpServerConfig>,
    approval: Arc<dyn ApprovalHandler>,
) -> Result<(AgentHarness, HarnessConfig)> {
    let mut config = load_config(cli, workspace)?;
    kestrel::plugins::PluginManager::discover(workspace, &[], &trust_store())
        .apply_to_config(&mut config);
    // The user's own server comes before one of the editor with the same name.
    let own = config.mcp_servers.len();
    for server in servers {
        if config.mcp_servers[..own]
            .iter()
            .all(|s| s.name != server.name)
        {
            config.mcp_servers.push(server);
        }
    }
    let model = cli.model.as_ref().unwrap_or(&config.default_model).clone();
    kestrel::acp::check_model(&model)?;
    let tool_mode = cli.tool_mode.map(Into::into);
    let (spec, options) =
        config.resolve_main_model(&model, cli.base_url.clone(), cli.api_key.clone(), tool_mode);
    let client = LlmClient::from_spec(&spec, options);
    let mut harness = build_harness(cli, &config, client, workspace, Some(approval))?;
    harness.save_each_step = true;
    harness.undo_dir = kestrel::undo_store::default_dir();
    for note in &harness.notes {
        eprintln!("note: {note}");
    }
    Ok((harness, config))
}
