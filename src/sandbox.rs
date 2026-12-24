use crate::paths::PathExt;
use anyhow::{bail, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// Controls environment scrubbing and OS-level process sandboxing for child commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxMode {
    /// Use OS kernel sandbox when available, otherwise fall back cleanly to EnvScrub.
    #[default]
    Auto,
    /// Scrub secret API keys/tokens from child environment without OS kernel wrapper.
    EnvScrub,
    /// Require OS kernel sandbox (`sandbox-exec` on macOS, `bwrap` on Linux); fail closed if unavailable.
    OsEnforced,
    /// Disable sandboxing and environment scrubbing.
    None,
}

impl SandboxMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::EnvScrub => "env-scrub",
            Self::OsEnforced => "os-enforced",
            Self::None => "none",
        }
    }
}

pub fn is_secret_env_var(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "OPENAI_API_KEY"
            | "ANTHROPIC_API_KEY"
            | "GEMINI_API_KEY"
            | "GOOGLE_API_KEY"
            | "OPENROUTER_API_KEY"
            | "DEEPSEEK_API_KEY"
            | "GROQ_API_KEY"
            | "TOGETHER_API_KEY"
            | "MISTRAL_API_KEY"
            | "XAI_API_KEY"
            | "GROK_API_KEY"
            | "META_API_KEY"
            | "MODEL_API_KEY"
            | "LLAMA_API_KEY"
            | "KESTREL_API_KEY"
            | "HARNESS_API_KEY"
            | "NVIDIA_API_KEY"
            | "BRAVE_SEARCH_API_KEY"
            | "NGC_API_KEY"
            | "HF_TOKEN"
            | "HUGGINGFACE_TOKEN"
            | "AWS_BEARER_TOKEN_BEDROCK"
            | "AWS_SECRET_ACCESS_KEY"
            | "AWS_SESSION_TOKEN"
            | "AWS_ACCESS_KEY_ID"
            | "DATABASE_URL"
            | "REDIS_URL"
            | "MONGODB_URI"
            | "MONGO_URL"
            | "PGPASSWORD"
            | "MYSQL_PWD"
            | "TOKEN"
            | "PASSWORD"
            | "SECRET"
    ) || upper.ends_with("_API_KEY")
        || upper.ends_with("_SECRET")
        || upper.ends_with("_SECRET_KEY")
        || upper.ends_with("_PRIVATE_KEY")
        || upper.ends_with("_ACCESS_KEY")
        || upper.ends_with("_TOKEN")
        || upper.ends_with("_PASSWORD")
        || upper.ends_with("_PASSWD")
        || upper.ends_with("_PASSPHRASE")
        || upper.ends_with("_CREDENTIALS_JSON")
        || upper.ends_with("_DATABASE_URL")
        || upper.ends_with("_DSN")
}

/// Probes once whether the OS sandbox (`sandbox-exec` on macOS, `bwrap` on Linux) works here. It
/// may not, for instance inside another sandbox or a container.
pub fn os_sandbox_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        #[cfg(target_os = "macos")]
        {
            Command::new("/usr/bin/sandbox-exec")
                .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
                .output()
                .is_ok_and(|o| o.status.success())
        }
        #[cfg(target_os = "linux")]
        {
            // With everything that commands get, since a system may allow only a part of it.
            let access = Access {
                writable: false,
                also_writable: Vec::new(),
                protect_git: false,
            };
            Command::new("bwrap")
                .args(bwrap_args(Path::new("/tmp"), &access, &hidden_files()))
                .arg("/bin/true")
                .output()
                .is_ok_and(|o| o.status.success())
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            false
        }
    })
}

/// What the user should know about how commands are run with this setting.
pub fn describe(mode: SandboxMode) -> &'static str {
    match mode {
        SandboxMode::None => "off (commands also see your API keys)",
        SandboxMode::EnvScrub => {
            "keys only (commands can change any of your files and use the network)"
        }
        _ if os_sandbox_available() => {
            "on (commands can only change files in the project, and have no network)"
        }
        SandboxMode::OsEnforced => "not available here, so commands are refused",
        SandboxMode::Auto => {
            "not available here (commands can change any of your files and use the network)"
        }
    }
}

/// A warning for users who expect a sandbox and do not get one. Not for those who turned it off.
pub fn missing_note(mode: SandboxMode) -> Option<&'static str> {
    if mode != SandboxMode::Auto || os_sandbox_available() {
        return None;
    }
    Some(if cfg!(target_os = "linux") {
        "No sandbox here: commands can change any of your files and use the network. Install `bubblewrap`, or use `--mode interactive` to be asked first."
    } else {
        "No sandbox here: commands can change any of your files and use the network. Use `--mode interactive` to be asked first."
    })
}

/// Kestrel's own files that may hold API keys. Sandboxed commands have no reason to read them.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn key_files() -> Vec<PathBuf> {
    let Some(dir) = dirs::config_dir() else {
        return Vec::new();
    };
    [
        "kestrel/credentials.json",
        "kestrel/.env",
        "coding-agent-harness/.env",
    ]
    .iter()
    .filter_map(|name| dir.join(name).canonical().ok())
    .collect()
}

/// What a confined program may write to. It can read almost everything and has no network.
#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
pub(crate) struct Access {
    /// Whether it may change the workspace. Temporary folders are always writable.
    pub writable: bool,
    pub also_writable: Vec<PathBuf>,
    /// Keep the settings and hooks of the workspace's Git repository as they are. They can name
    /// programs, which the user's next Git command would start outside of the sandbox.
    pub protect_git: bool,
}

#[cfg(target_os = "macos")]
fn seatbelt_profile(root: &Path, access: &Access) -> String {
    let quoted = |path: &Path| {
        let path = path.to_string_lossy();
        format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\""))
    };
    let hidden: String = key_files()
        .iter()
        .map(|p| format!("(deny file-read* (literal {}))\n", quoted(p)))
        .collect();
    let writable: String = access
        .writable
        .then_some(root)
        .into_iter()
        .chain(access.also_writable.iter().map(PathBuf::as_path))
        .map(|p| format!("(subpath {}) ", quoted(p)))
        .collect();
    let git = root.join(".git");
    let protected = if access.protect_git && git.exists() {
        // The folder itself too, or it could be moved away and replaced.
        format!(
            "\n(deny file-write* (literal {}) (literal {}) (literal {}) (literal {}) (subpath {}))",
            quoted(&git),
            quoted(&git.join("config")),
            quoted(&git.join("config.worktree")),
            // Names another folder to take the settings from.
            quoted(&git.join("commondir")),
            quoted(&git.join("hooks"))
        )
    } else {
        String::new()
    };
    format!(
        "(version 1)\n\
         (deny default)\n\
         (allow process*)\n\
         (allow sysctl-read)\n\
         (allow mach-lookup)\n\
         (allow file-read*)\n\
         {hidden}\
         (allow file-write* {writable}(subpath \"/tmp\") (subpath \"/private/tmp\") (subpath \"/private/var/folders\") (subpath \"/var/folders\") (subpath \"/dev\"))\n\
         (deny network*){protected}"
    )
}

/// Files and sockets through which a command could get at the keys or out of the sandbox: the
/// user's session bus reaches the credential store and can start programs, and so can Docker.
#[cfg(target_os = "linux")]
fn hidden_files() -> Vec<PathBuf> {
    let mut files = key_files();
    files.extend(
        ["/run/docker.sock", "/run/podman/podman.sock"]
            .iter()
            .map(PathBuf::from)
            .filter(|p| p.exists()),
    );
    let bus = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap_or_default();
    files.extend(
        bus.split([';', ','])
            .filter_map(|part| part.strip_prefix("unix:path="))
            .map(PathBuf::from)
            .filter(|p| p.exists() && !p.starts_with("/run/user")),
    );
    files
}

/// The arguments of `bwrap`, up to the program to run.
#[cfg(any(target_os = "linux", test))]
fn bwrap_args(root: &Path, access: &Access, hidden: &[PathBuf]) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = Vec::new();
    let mut add = |flag: &str, paths: &[&Path]| {
        args.push(flag.into());
        args.extend(paths.iter().map(|p| p.as_os_str().to_owned()));
    };
    let slash = Path::new("/");
    let tmp = Path::new("/tmp");
    add("--ro-bind", &[slash, slash]);
    add("--dev", &[Path::new("/dev")]);
    add("--proc", &[Path::new("/proc")]);
    let session = Path::new("/run/user");
    if session.exists() {
        add("--tmpfs", &[session]);
    }
    add("--bind", &[tmp, tmp]);
    // Programs on the screen can be controlled through this one.
    let screen = Path::new("/tmp/.X11-unix");
    if screen.exists() {
        add("--tmpfs", &[screen]);
    }
    if access.writable {
        add("--bind", &[root, root]);
    }
    for dir in &access.also_writable {
        add("--bind", &[dir, dir]);
    }
    let git = root.join(".git");
    if access.protect_git && git.is_file() {
        add("--ro-bind", &[&git, &git]);
    } else if access.protect_git && git.is_dir() {
        // Mounted by itself, so that it cannot be moved away and replaced.
        add("--bind", &[&git, &git]);
        let hooks = git.join("hooks");
        let _ = std::fs::create_dir(&hooks);
        for path in [git.join("config"), git.join("config.worktree"), hooks] {
            if path.exists() {
                add("--ro-bind", &[&path, &path]);
            }
        }
    }
    for file in hidden {
        add("--ro-bind", &[Path::new("/dev/null"), file]);
    }
    // Without a view of other processes, whose environment may hold keys.
    for flag in [
        "--unshare-net",
        "--unshare-pid",
        "--unshare-ipc",
        "--die-with-parent",
        "--new-session",
    ] {
        add(flag, &[]);
    }
    args
}

/// A command for `program` in the OS sandbox. Fails if there is none.
pub(crate) fn confined(
    program: &str,
    args: &[&str],
    root: &Path,
    access: &Access,
) -> Result<Command> {
    if !os_sandbox_available() {
        bail!("this system has no sandbox that works here");
    }
    let root = root.canonical().unwrap_or_else(|_| root.to_path_buf());
    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        cmd.arg("-p").arg(seatbelt_profile(&root, access));
        cmd.arg(program).args(args);
        Ok(cmd)
    }
    #[cfg(target_os = "linux")]
    {
        let mut cmd = Command::new("bwrap");
        cmd.args(bwrap_args(&root, access, &hidden_files()));
        cmd.arg(program).args(args);
        Ok(cmd)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (program, args, root, access);
        unreachable!("no sandbox is ever available here")
    }
}

/// Builds a `std::process::Command` configured with secret environment scrubbing and
/// optional OS kernel sandboxing.
pub fn build_sandboxed_command(
    shell_cmd: &str,
    cwd: &Path,
    workspace_root: &Path,
    mode: SandboxMode,
    passthrough_env: &[String],
) -> Result<Command> {
    let enforced = match mode {
        SandboxMode::Auto => os_sandbox_available(),
        SandboxMode::OsEnforced => true,
        SandboxMode::EnvScrub | SandboxMode::None => false,
    };
    let args = ["-c", shell_cmd];
    let mut cmd = if enforced {
        let access = Access {
            writable: true,
            also_writable: Vec::new(),
            protect_git: true,
        };
        confined("sh", &args, workspace_root, &access)?
    } else {
        let mut c = Command::new("sh");
        c.args(args);
        c
    };

    cmd.current_dir(cwd);

    if mode != SandboxMode::None {
        cmd.env_clear();
        for (k, v) in std::env::vars() {
            if !is_secret_env_var(&k) || passthrough_env.iter().any(|p| p == &k) {
                cmd.env(k, v);
            }
        }
    }

    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_env_scrubbing_covers_legacy_and_current_provider_tokens() {
        assert!(is_secret_env_var("HF_TOKEN"));
        assert!(is_secret_env_var("AWS_BEARER_TOKEN_BEDROCK"));
        assert!(is_secret_env_var("AWS_SESSION_TOKEN"));
        assert!(is_secret_env_var("NVIDIA_API_KEY"));
        assert!(is_secret_env_var("GEMINI_API_KEY"));
        for key in [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "NPM_TOKEN",
            "CARGO_REGISTRY_TOKEN",
            "DATABASE_URL",
            "APP_DATABASE_URL",
            "DB_PASSWORD",
            "SENTRY_DSN",
        ] {
            assert!(is_secret_env_var(key), "{key} must be scrubbed");
        }
        assert!(!is_secret_env_var("PATH"));
        assert!(!is_secret_env_var("SSH_AUTH_SOCK"));
        assert!(!is_secret_env_var("CARGO_HOME"));
    }

    #[test]
    fn linux_sandbox_hides_sessions_processes_and_git_settings() {
        let ws = tempfile::TempDir::new().unwrap();
        let git = ws.path().join(".git");
        std::fs::create_dir(&git).unwrap();
        std::fs::write(git.join("config"), "").unwrap();
        let access = Access {
            writable: true,
            also_writable: Vec::new(),
            protect_git: true,
        };
        let secret = PathBuf::from("/home/me/key");
        let args = bwrap_args(ws.path(), &access, &[secret]);
        let args: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        let at = |wanted: &[&str]| {
            args.windows(wanted.len())
                .position(|w| w == wanted)
                .unwrap_or_else(|| panic!("{wanted:?} is not in {args:?}"))
        };
        let (root, git) = (ws.path().to_string_lossy(), git.to_string_lossy());
        let config = format!("{git}/config").replace("\\/", "\\");
        for flag in ["--unshare-net", "--unshare-pid", "--unshare-ipc"] {
            at(&[flag]);
        }
        at(&["--ro-bind", "/dev/null", "/home/me/key"]);
        if cfg!(unix) {
            // Later mounts cover earlier ones.
            let order = [
                at(&["--ro-bind", "/", "/"]),
                at(&["--bind", &root, &root]),
                at(&["--bind", &git, &git]),
                at(&["--ro-bind", &config, &config]),
                at(&[
                    "--ro-bind",
                    &format!("{git}/hooks"),
                    &format!("{git}/hooks"),
                ]),
            ];
            assert!(order.is_sorted(), "{order:?}");
        }
    }
}
