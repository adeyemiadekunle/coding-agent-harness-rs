use anyhow::{Context, Result};
use base64::Engine;
use clap::Parser;
use coding_agent_harness::agent::{AgentConfig, AgentHarness, JsonlEventSink, TerminalEventSink};
use coding_agent_harness::cli::{Cli, Commands, ModelAction};
use coding_agent_harness::config::{HarnessConfig, ModelProfile};
use coding_agent_harness::llm::capabilities::{ModelSpec, ProviderKind};
use coding_agent_harness::llm::types::ContentPart;
use coding_agent_harness::llm::{has_provider_credentials, list_provider_models, ClientOptions, LlmClient};
use coding_agent_harness::policy::{PermissionMode, WorkspacePolicy};
use coding_agent_harness::repl::run_repl;
use coding_agent_harness::session::Session;
use coding_agent_harness::tui::run_tui;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn main() -> Result<()> {
    let cli = Cli::parse();

    let workspace = match &cli.workspace {
        Some(w) => w.clone(),
        None => std::env::current_dir().context("failed to read current directory")?,
    };
    let mut config = HarnessConfig::load(cli.config.as_deref(), &workspace)?;

    match &cli.command {
        Some(Commands::Models {
            action,
            spec,
            provider,
            live,
            all,
        }) => {
            if let Some(act) = action {
                cmd_models_action(act, &workspace)?;
            } else {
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
        Some(Commands::Doctor) => {
            cmd_doctor(&workspace, &config);
            return Ok(());
        }
        Some(Commands::Demo) => {
            return cmd_demo();
        }
        Some(Commands::Sessions) => {
            let list = Session::list(&workspace)?;
            if list.is_empty() {
                println!("No saved sessions in {}", Session::sessions_dir(&workspace).display());
            } else {
                for (id, model, turns) in list {
                    println!("{id:<28} model={model:<36} turns={turns}");
                }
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
            let report = coding_agent_harness::bench::run_benchmark_suite(
                *iterations,
                *sim_ttft_ms,
                *sim_tps,
            );
            if *json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", coding_agent_harness::bench::format_benchmark_report(&report));
            }
            if *assert_budgets {
                coding_agent_harness::bench::assert_slo_budgets(&report)?;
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
            let mode = cli.mode.unwrap_or(PermissionMode::WorkspaceWrite);
            let mut policy = WorkspacePolicy::new(workspace.clone(), mode)?;
            policy.sandbox_mode = cli.sandbox.unwrap_or(config.sandbox_mode);
            policy.sandbox_passthrough_env = config.sandbox_passthrough_env.clone();
            let checkpoints = Arc::new(coding_agent_harness::checkpoint::CheckpointManager::new());
            let plan = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (_, catalog) = coding_agent_harness::tools::ToolRegistry::for_mode(
                coding_agent_harness::codemode::ExecutionMode::Code,
                mode == PermissionMode::ReadOnly,
                false,
                Vec::new(),
            );
            let ctx = coding_agent_harness::tools::ToolContext {
                policy,
                checkpoints,
                plan,
                subagent_runner: None,
                catalog: Some(catalog),
                vm_state: Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new())),
                depth: 0,
                max_depth: 1,
            };
            let tool = coding_agent_harness::codemode::tool::CodeExecuteTool;
            let out = coding_agent_harness::tools::Tool::execute(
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
            modes,
            suite,
            json,
            assert_pass,
        }) => {
            let model_list: Vec<String> = models
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            let mode_list: Vec<coding_agent_harness::codemode::ExecutionMode> = modes
                .split(',')
                .filter_map(|s| match s.trim().to_ascii_lowercase().as_str() {
                    "code" => Some(coding_agent_harness::codemode::ExecutionMode::Code),
                    "hybrid" => Some(coding_agent_harness::codemode::ExecutionMode::Hybrid),
                    "classic" => Some(coding_agent_harness::codemode::ExecutionMode::Classic),
                    _ => None,
                })
                .collect();
            let tasks = coding_agent_harness::eval::load_eval_suite(suite.as_deref())?;
            let report = coding_agent_harness::eval::run_eval_suite(
                &model_list,
                &mode_list,
                &tasks,
                &config,
            );
            if *json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", coding_agent_harness::eval::format_eval_report(&report));
            }
            if *assert_pass {
                coding_agent_harness::eval::assert_eval_passed(&report)?;
            }
            return Ok(());
        }
        _ => {}
    }

    let requested_model = cli
        .model
        .clone()
        .unwrap_or_else(|| config.default_model.clone());
    let tool_override = cli.tool_mode.map(Into::into);
    let (resolved_spec, client_opts) = config.resolve_model_and_options(
        &requested_model,
        cli.base_url.clone(),
        cli.api_key.clone(),
        tool_override,
    );

    let client = Arc::new(LlmClient::from_spec(&resolved_spec, client_opts));
    let mut router = coding_agent_harness::router::ModelRouter::new(client);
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
    let mut policy = WorkspacePolicy::new(workspace.clone(), mode)?;
    policy.sandbox_mode = cli.sandbox.unwrap_or(config.sandbox_mode);
    policy.sandbox_passthrough_env = config.sandbox_passthrough_env.clone();

    let agent_cfg = AgentConfig {
        max_steps: cli.max_steps.unwrap_or(config.max_steps),
        stream: !cli.no_stream && config.stream,
        thinking_budget_tokens: cli.thinking_budget.or(config.thinking_budget_tokens),
        execution_mode: cli.execution_mode.unwrap_or(config.default_execution_mode),
        ..Default::default()
    };

    let mut harness = AgentHarness::with_router(router, policy, agent_cfg);
    let mcp_tools = config.connect_configured_mcp_tools();
    if !mcp_tools.is_empty() {
        harness.set_extra_deferred_tools(mcp_tools);
    }
    if let Some(session_id) = &cli.resume {
        let loaded = Session::load(&workspace, session_id)?;
        *harness.plan.lock().unwrap() = loaded.plan.clone();
        *harness.vm_state.lock().unwrap() = loaded.vm_state.clone();
        harness.session = loaded;
    }

    match cli.command {
        Some(Commands::Run {
            prompt,
            images,
            json_events,
        }) => {
            let img_parts = load_image_parts(&images)?;
            if json_events {
                let sink = JsonlEventSink;
                let _ = harness.run_prompt(&prompt, img_parts, &sink)?;
            } else {
                let sink = TerminalEventSink::new(cli.show_thinking);
                let _ = harness.run_prompt(&prompt, img_parts, &sink)?;
            }
            let _ = harness.session.save();
        }
        Some(Commands::Serve { stdio: _, mcp, http }) => {
            if let Some(addr) = http {
                coding_agent_harness::server::serve_http(&addr, &mut harness)?;
            } else if mcp {
                coding_agent_harness::server::serve_mcp_stdio(&mut harness)?;
            } else {
                coding_agent_harness::server::serve_jsonrpc_stdio(&mut harness)?;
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

fn load_image_parts(paths: &[PathBuf]) -> Result<Vec<ContentPart>> {
    let mut parts = Vec::new();
    for p in paths {
        let bytes = std::fs::read(p).with_context(|| format!("failed reading image {}", p.display()))?;
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("png")
            .to_ascii_lowercase();
        let media_type = match ext.as_str() {
            "jpg" | "jpeg" => "image/jpeg",
            "gif" => "image/gif",
            "webp" => "image/webp",
            _ => "image/png",
        };
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        parts.push(ContentPart::Image {
            media_type: media_type.to_string(),
            data_base64: b64,
        });
    }
    Ok(parts)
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
            HarnessConfig::add_custom_model(&target_path, alias, profile)?;
            println!(
                "Added custom model `{alias}` -> `{}` in {}",
                parsed.canonical_id(),
                target_path.display()
            );
            println!("Use it anytime with: harness -m {alias}");
        }
        ModelAction::Remove { alias, local } => {
            let target_path = HarnessConfig::default_user_config_path(workspace, *local);
            if HarnessConfig::remove_custom_model(&target_path, alias)? {
                println!("Removed custom model `{alias}` from {}", target_path.display());
            } else {
                println!("Custom model `{alias}` not found in {}", target_path.display());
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
        let targets: Vec<ProviderKind> = if let Some(raw) = spec_opt {
            let p = ProviderKind::from_prefix(raw).unwrap_or_else(|| ModelSpec::parse(raw).provider);
            vec![p]
        } else {
            ProviderKind::all()
                .iter()
                .copied()
                .filter(|p| has_provider_credentials(*p))
                .collect()
        };

        if targets.is_empty() {
            println!("No provider credentials detected in environment. Set e.g. GEMINI_API_KEY, NVIDIA_API_KEY, OPENAI_API_KEY, or pass `harness models --live <provider>`.");
            return;
        }

        for provider in targets {
            let opts = if let Some(raw) = spec_opt {
                if config.profiles.contains_key(raw) {
                    config
                        .resolve_model_and_options(raw, cli.base_url.clone(), cli.api_key.clone(), None)
                        .1
                } else {
                    ClientOptions {
                        base_url: cli.base_url.clone(),
                        api_key: cli.api_key.clone(),
                        ..Default::default()
                    }
                }
            } else {
                ClientOptions::default()
            };

            println!("Live models for provider `{provider}`:");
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
                            "  ({hidden} non-coding modality model(s) hidden; pass --all to include TTS/image/embed/etc.)"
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
        let (resolved, opts) = config.resolve_model_and_options(raw, cli.base_url.clone(), cli.api_key.clone(), None);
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
        println!("Default Max Tokens:{}", caps.default_max_tokens);
        return;
    }

    let filter_kind = provider_filter.and_then(ProviderKind::from_prefix);
    println!("Supported Model Catalog (add custom models with `harness models add <alias> --spec <provider/model>`):\n");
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
    println!("Coding Agent Harness Doctor");
    println!("===========================");
    println!("Workspace:     {}", workspace.display());
    println!("Default Model: {}", config.default_model);
    println!("Default Mode:  {}", config.default_mode.as_str());
    println!("\nConfig Search Paths:");
    for p in HarnessConfig::config_search_paths(workspace) {
        let status = if p.is_file() { "FOUND" } else { "missing" };
        println!("  [{status:<7}] {}", p.display());
    }
    println!("\nDetected Provider Credentials:");
    let mut seen = std::collections::BTreeSet::new();
    for provider in ProviderKind::all() {
        for &var in provider.env_api_key_vars() {
            if seen.insert(var) {
                let present = coding_agent_harness::llm::get_env_var(var).is_some();
                println!("  {var:<26} {}", if present { "set" } else { "not set" });
            }
        }
    }
    let ollama_present = coding_agent_harness::llm::get_env_var("OLLAMA_HOST").is_some();
    println!(
        "  {:<26} {}",
        "OLLAMA_HOST",
        if ollama_present { "set" } else { "not set" }
    );
}

fn cmd_demo() -> Result<()> {
    let temp_dir = std::env::temp_dir().join(format!("harness-demo-{}", std::process::id()));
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

    println!("Running offline coding agent demo in {}\n", temp_dir.display());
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
