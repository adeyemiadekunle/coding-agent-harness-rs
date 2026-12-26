//! The library behind the `kestrel` program. To use Kestrel in a program of your own, start with
//! [`kestrel-sdk`](https://docs.rs/kestrel-sdk).
//!
//! # What stays the same
//!
//! What this documentation shows only changes in a way that can break your program when the second
//! number of the version goes up, such as from 0.10 to 0.11. Modules that are not in it serve the
//! program, and can change at any time.
//!
//! - Enums can get new variants, so a `match` needs a `_ =>` arm.
//! - Types that Kestrel hands to you can get new fields, so a pattern needs `..`.
//! - Types that you fill in yourself can get new fields too. End them with
//!   `..Default::default()`:
//!
//! ```
//! use kestrel::mcp::McpServerConfig;
//!
//! let server = McpServerConfig {
//!     name: "files".into(),
//!     command: Some("files-mcp".into()),
//!     ..Default::default()
//! };
//! # assert!(server.url.is_none());
//! ```

/// Like `println!` and the others, for text with colors.
macro_rules! say_out {
    ($($text:tt)*) => { println!("{}", crate::status::styled(format!($($text)*), true)) };
}
macro_rules! write_out {
    ($($text:tt)*) => { print!("{}", crate::status::styled(format!($($text)*), true)) };
}
macro_rules! say_err {
    ($($text:tt)*) => { eprintln!("{}", crate::status::styled(format!($($text)*), false)) };
}
macro_rules! write_err {
    ($($text:tt)*) => { eprint!("{}", crate::status::styled(format!($($text)*), false)) };
}

#[doc(hidden)]
pub mod acp;
pub mod agent;
#[doc(hidden)]
pub mod auth;
#[doc(hidden)]
pub mod bench;
#[doc(hidden)]
pub mod browser;
pub mod checkpoint;
#[doc(hidden)]
pub mod cli;
pub(crate) mod clipboard;
pub mod codemode;
pub mod commands;
#[doc(hidden)]
pub mod completions;
pub mod config;
#[doc(hidden)]
pub mod context;
pub mod credentials;
pub(crate) mod editor;
#[doc(hidden)]
pub mod eval;
#[doc(hidden)]
pub mod eval_compare;
mod git;
mod git_dirs;
pub mod hooks;
#[doc(hidden)]
pub mod images;
mod instructions;
pub mod intel;
pub mod llm;
pub mod managed;
pub(crate) mod markdown;
pub mod mcp;
pub mod memory;
mod notebooks;
#[doc(hidden)]
pub mod notify;
mod own_files;
#[doc(hidden)]
pub mod paths;
pub mod plugins;
pub mod policy;
#[doc(hidden)]
pub mod process;
mod project_changes;
mod repeats;
#[doc(hidden)]
pub mod repl;
pub mod reports;
pub mod router;
pub mod rules;
pub mod sandbox;
#[doc(hidden)]
pub mod secrets;
#[doc(hidden)]
pub mod server;
pub mod session;
mod session_commands;
mod shared_files;
pub mod skills;
pub mod status;
pub mod suggest;
pub mod tasks;
#[doc(hidden)]
pub mod text_diff;
pub mod theme;
pub mod tools;
pub mod trust;
#[doc(hidden)]
pub mod tui;
pub mod turn;
#[doc(hidden)]
pub mod undo_store;
#[doc(hidden)]
pub mod updates;
pub mod usage;
#[doc(hidden)]
pub mod verify;
#[cfg(windows)]
mod windows_sandbox;
pub mod worktree;
mod writes;

/// Idiomatic Kestrel alias for [`agent::AgentHarness`].
pub type KestrelAgent = agent::AgentHarness;
/// Idiomatic Kestrel alias for [`config::HarnessConfig`].
pub type KestrelConfig = config::HarnessConfig;
