pub mod agent;
pub mod auth;
pub mod bench;
pub mod checkpoint;
pub mod cli;
pub mod codemode;
pub mod commands;
pub mod config;
pub mod context;
pub mod credentials;
pub mod eval;
pub mod hooks;
pub mod intel;
pub mod llm;
pub mod mcp;
pub mod memory;
pub mod paths;
pub mod plugins;
pub mod policy;
pub mod process;
pub mod repl;
pub mod router;
pub mod sandbox;
pub mod secrets;
pub mod server;
pub mod session;
pub mod skills;
pub mod tasks;
pub mod tools;
pub mod trust;
pub mod tui;
pub mod turn;
pub mod verify;
pub mod worktree;

/// Idiomatic Kestrel alias for [`agent::AgentHarness`].
pub type KestrelAgent = agent::AgentHarness;
/// Idiomatic Kestrel alias for [`config::HarnessConfig`].
pub type KestrelConfig = config::HarnessConfig;
