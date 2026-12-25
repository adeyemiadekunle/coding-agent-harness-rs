#[cfg(any(target_os = "macos", target_os = "linux", test))]
use crate::git_dirs::{self, GitDirs, SETTINGS};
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
#[non_exhaustive]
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
                network: false,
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

/// Whether commands run in the OS sandbox with this setting, or not at all.
pub fn is_enforced(mode: SandboxMode) -> bool {
    match mode {
        SandboxMode::Auto => os_sandbox_available(),
        SandboxMode::OsEnforced => true,
        SandboxMode::EnvScrub | SandboxMode::None => false,
    }
}

/// Where the package managers in a command keep what they download. A command that may use the
/// network may write there too, or it could not install anything.
fn package_caches(command: &str) -> Vec<PathBuf> {
    let (Some(home), Some(cache)) = (dirs::home_dir(), dirs::cache_dir()) else {
        return Vec::new();
    };
    let own =
        |variable: &str, usual: PathBuf| std::env::var_os(variable).map_or(usual, PathBuf::from);
    let mentions = |names: &[&str]| {
        let word = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '.');
        let mut words = command.split(|c| !word(c));
        words.any(|w| names.contains(&w))
    };
    let mut found = Vec::new();
    if mentions(&["npm", "npx"]) {
        found.push(own("npm_config_cache", home.join(".npm")));
    }
    if mentions(&["pnpm"]) {
        found.extend([home.join("Library/pnpm/store"), cache.join("pnpm")]);
        found.push(home.join(".local/share/pnpm/store"));
    }
    if mentions(&["yarn"]) {
        found.extend([
            cache.join("Yarn"),
            cache.join("yarn"),
            home.join(".yarn/berry"),
        ]);
    }
    if mentions(&["bun", "bunx"]) {
        found.push(home.join(".bun/install/cache"));
    }
    if mentions(&["cargo"]) {
        // Not the whole folder, which also holds programs and settings.
        let cargo = own("CARGO_HOME", home.join(".cargo"));
        found.extend([cargo.join("registry"), cargo.join("git")]);
    }
    if mentions(&["pip", "pip3", "python", "python3"]) {
        found.push(cache.join("pip"));
    }
    if mentions(&["uv", "uvx"]) {
        found.extend([cache.join("uv"), home.join(".cache/uv")]);
    }
    if mentions(&["go"]) {
        found.push(own("GOPATH", home.join("go")).join("pkg"));
        found.push(cache.join("go-build"));
    }
    // One that is a link could lead anywhere.
    found.retain(|dir| {
        let parent = dir.parent().is_some_and(Path::is_dir);
        dir.is_absolute() && (dir.is_dir() || parent && std::fs::create_dir(dir).is_ok())
    });
    found
        .iter()
        .filter_map(|dir| dir.canonical().ok())
        .filter(|dir| {
            home.canonical()
                .is_ok_and(|h| dir.starts_with(&h) && *dir != h)
        })
        .collect()
}

/// What the user should know about how commands are run with this setting.
pub fn describe(mode: SandboxMode) -> &'static str {
    match mode {
        SandboxMode::None => "off (commands also see your API keys)",
        SandboxMode::EnvScrub => {
            "keys only (commands can change any of your files and use the network)"
        }
        _ if os_sandbox_available() => {
            "on (commands can only change files in the project, and have a network only if you allow it)"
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

/// What a confined program may write to and reach. It can read almost everything.
#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
pub(crate) struct Access {
    /// Whether it may change the workspace. Temporary folders are always writable.
    pub writable: bool,
    pub also_writable: Vec<PathBuf>,
    /// Keep the settings and hooks of the workspace's Git repositories as they are, and let it write
    /// to their data if the workspace is writable. See [`crate::git_dirs`].
    pub protect_git: bool,
    pub network: bool,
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
    let git = if access.protect_git {
        git_dirs::find(root)
    } else {
        GitDirs::default()
    };
    let may_write: Vec<&Path> = access
        .writable
        .then(|| std::iter::once(root).chain(git.writable.iter().map(PathBuf::as_path)))
        .into_iter()
        .flatten()
        .chain(access.also_writable.iter().map(PathBuf::as_path))
        .collect();
    let writable: String = may_write
        .iter()
        .map(|p| format!("(subpath {}) ", quoted(p)))
        .collect();
    let mut fixed: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut fix = |path: &Path| {
        fixed.insert(format!("(literal {})", quoted(path)));
        // The folders around it too, or they could be moved away and replaced.
        let around = path.ancestors().skip(1);
        let inside = around.take_while(|dir| {
            let within = |top: &&Path| dir.starts_with(top) && dir != top;
            may_write.iter().any(within)
        });
        fixed.extend(inside.map(|dir| format!("(literal {})", quoted(dir))));
    };
    git.links.iter().for_each(|link| fix(link));
    git.protected.iter().for_each(|dir| fix(dir));
    for dir in &git.protected {
        let settings = SETTINGS.map(|name| format!("(subpath {})", quoted(&dir.join(name))));
        fixed.extend(settings);
    }
    let protected = if fixed.is_empty() {
        String::new()
    } else {
        let fixed: Vec<String> = fixed.into_iter().collect();
        format!("\n(deny file-write* {})", fixed.join(" "))
    };
    // Only network addresses and looking up names, not the sockets of local programs such as Docker.
    let network = if access.network {
        "(allow system-socket)\n\
         (allow network-outbound (remote ip) (literal \"/private/var/run/mDNSResponder\"))\n\
         (allow network-bind (local ip))\n\
         (allow network-inbound (local ip))"
    } else {
        "(deny network*)"
    };
    format!(
        "(version 1)\n\
         (deny default)\n\
         (allow process*)\n\
         (allow sysctl-read)\n\
         (allow mach-lookup)\n\
         (deny mach-lookup (global-name \"com.apple.pasteboard.1\"))\n\
         (allow file-read*)\n\
         {hidden}\
         (allow file-write* {writable}(subpath \"/tmp\") (subpath \"/private/tmp\") (subpath \"/private/var/folders\") (subpath \"/var/folders\") (subpath \"/dev\"))\n\
         {network}{protected}"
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
    files.extend(sockets_in(Path::new("/tmp")));
    let agent = std::env::var_os("SSH_AUTH_SOCK").map(PathBuf::from);
    files.extend(agent.filter(|p| p.exists() && !p.starts_with("/run/user")));
    files.sort();
    files.dedup();
    files
}

/// Sockets of the user's programs, such as tmux or the SSH agent. Through them a command could
/// start programs outside of the sandbox, or use the user's keys.
#[cfg(any(target_os = "linux", all(test, unix)))]
fn sockets_in(dir: &Path) -> Vec<PathBuf> {
    use std::os::unix::fs::FileTypeExt;
    let list = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten();
    let mut found = Vec::new();
    for entry in list(dir).take(5000) {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_socket() {
            found.push(entry.path());
        } else if kind.is_dir() && entry.file_name() != ".X11-unix" {
            let inside = list(&entry.path()).take(200);
            found.extend(
                inside
                    .filter(|e| e.file_type().is_ok_and(|kind| kind.is_socket()))
                    .map(|e| e.path()),
            );
        }
    }
    found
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
    let git = if access.protect_git {
        git_dirs::find(root)
    } else {
        GitDirs::default()
    };
    if access.writable {
        for dir in &git.writable {
            add("--bind", &[dir, dir]);
        }
    }
    for link in git.links.iter().filter(|link| link.is_file()) {
        add("--ro-bind", &[link, link]);
    }
    // Each is mounted by itself, so that it cannot be moved away and replaced. So are the folders
    // around it in the data of a repository, such as `modules`. Sorted, so that none covers one
    // inside of it.
    let mut pinned: std::collections::BTreeSet<&Path> = std::collections::BTreeSet::new();
    for dir in &git.protected {
        let in_data = |path: &&Path| git.protected.iter().any(|data| path.starts_with(data));
        pinned.extend(dir.ancestors().take_while(in_data));
        // Worktrees use the hooks of their repository.
        if !dir.join("commondir").exists() {
            let _ = std::fs::create_dir(dir.join("hooks"));
        }
    }
    if access.writable {
        for dir in pinned {
            add("--bind", &[dir, dir]);
        }
    }
    // After all of the folders, as one can be inside of another.
    for path in git
        .protected
        .iter()
        .flat_map(|dir| SETTINGS.map(|name| dir.join(name)))
    {
        if path.exists() {
            add("--ro-bind", &[&path, &path]);
        }
    }
    for file in hidden {
        add("--ro-bind", &[Path::new("/dev/null"), file]);
    }
    // Without a view of other processes, whose environment may hold keys.
    if !access.network {
        add("--unshare-net", &[]);
    }
    for flag in [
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
    build_command(shell_cmd, cwd, workspace_root, mode, passthrough_env, false)
}

/// The same for a command that may use the network, if the user allowed that.
pub(crate) fn build_command(
    shell_cmd: &str,
    cwd: &Path,
    workspace_root: &Path,
    mode: SandboxMode,
    passthrough_env: &[String],
    network: bool,
) -> Result<Command> {
    let enforced = is_enforced(mode);
    let args = ["-c", shell_cmd];
    let mut cmd = if enforced {
        let access = Access {
            writable: true,
            also_writable: if network {
                package_caches(shell_cmd)
            } else {
                Vec::new()
            },
            protect_git: true,
            network,
        };
        confined("sh", &args, workspace_root, &access)?
    } else {
        let mut c = crate::process::shell()?;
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
    #[cfg(unix)]
    fn sockets_of_other_programs_are_found_and_planted_git_files_removed() {
        // Not in the usual folder, whose path is too long for a socket on macOS.
        let dir = tempfile::TempDir::new_in("/tmp").unwrap();
        std::fs::create_dir(dir.path().join("tmux-1")).unwrap();
        std::fs::write(dir.path().join("plain"), "").unwrap();
        let sockets = [dir.path().join("own"), dir.path().join("tmux-1/default")];
        let _open = sockets
            .each_ref()
            .map(|path| std::os::unix::net::UnixListener::bind(path).unwrap());
        let mut found = sockets_in(dir.path());
        found.sort();
        assert_eq!(found, sockets);

        let root = dir.path().canonicalize().unwrap();
        let git = root.join(".git");
        std::fs::create_dir(&git).unwrap();
        assert!(!git_dirs::remove_redirects(&root));
        std::fs::write(git.join("commondir"), "/elsewhere").unwrap();
        assert!(git_dirs::remove_redirects(&root) && !git.join("commondir").exists());
    }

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
        let root = ws.path().canonical().unwrap();
        let git = root.join(".git");
        std::fs::create_dir(&git).unwrap();
        std::fs::write(git.join("config"), "").unwrap();
        let module = git.join("modules/libs/sub");
        std::fs::create_dir_all(&module).unwrap();
        for file in ["HEAD", "config"] {
            std::fs::write(module.join(file), "").unwrap();
        }
        let access = Access {
            writable: true,
            also_writable: Vec::new(),
            protect_git: true,
            network: false,
        };
        let secret = PathBuf::from("/home/me/key");
        let args = bwrap_args(&root, &access, &[secret]);
        let args: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        let at = |wanted: &[&str]| {
            args.windows(wanted.len())
                .position(|w| w == wanted)
                .unwrap_or_else(|| panic!("{wanted:?} is not in {args:?}"))
        };
        let (root, git) = (root.to_string_lossy(), git.to_string_lossy());
        let config = format!("{git}/config").replace("\\/", "\\");
        for flag in ["--unshare-net", "--unshare-pid", "--unshare-ipc"] {
            at(&[flag]);
        }
        at(&["--ro-bind", "/dev/null", "/home/me/key"]);
        if cfg!(unix) {
            let modules = format!("{git}/modules");
            let sub = format!("{git}/modules/libs/sub");
            let sub_config = format!("{sub}/config");
            // Later mounts cover earlier ones.
            let order = [
                at(&["--bind", &git, &git]),
                at(&["--bind", &modules, &modules]),
                at(&["--bind", &sub, &sub]),
                at(&["--ro-bind", &sub_config, &sub_config]),
            ];
            assert!(order.is_sorted(), "{order:?}");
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
