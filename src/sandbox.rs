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
    /// Require OS kernel sandbox (`sandbox-exec` on macOS, `bwrap` on Linux, integrity levels on Windows, which
    /// cannot take the network away from every program); fail closed if unavailable.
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

    pub(crate) fn strength(self) -> u8 {
        match self {
            Self::None => 0,
            Self::EnvScrub => 1,
            Self::Auto => 2,
            Self::OsEnforced => 3,
        }
    }
}

pub(crate) fn names_a_credential(key: &str) -> bool {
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

/// Names that nearly always hold a secret, though a few may not. So this decides what is hidden, and
/// not which variables of an untrusted project may be read as keys.
pub fn is_secret_env_var(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    names_a_credential(key)
        || [
            "_KEY",
            "_PAT",
            "_PASS",
            "_PWD",
            "_CONNECTION_STRING",
            "_WEBHOOK_URL",
        ]
        .iter()
        .any(|end| upper.ends_with(end))
        || matches!(upper.as_str(), "POSTGRES_URL" | "MONGODB_URL" | "AMQP_URL")
}

/// The same, and also looks for a password in an address, as in `redis://me:password@host`. A
/// command could not use the network without the address of a proxy, so that one is left.
fn is_secret_env(key: &str, value: &str) -> bool {
    let has_login = || {
        let (_, rest) = value.split_once("://")?;
        let (login, _) = rest.split(['/', '?', '#']).next()?.rsplit_once('@')?;
        let (_, password) = login.split_once(':')?;
        Some(!password.is_empty())
    };
    let is_proxy = key.to_ascii_uppercase().ends_with("_PROXY");
    is_secret_env_var(key) || !is_proxy && has_login().unwrap_or(false)
}

/// Has to come first in `main` of a program that runs commands in the sandbox on Windows, where the
/// program starts itself again to confine one: if this is such a start, it does that and never
/// returns. Without this call, there is no sandbox there. Does nothing on other systems.
pub fn confine_if_asked() {
    #[cfg(windows)]
    crate::windows_sandbox::confine_if_asked();
}

/// Names another program that calls [`confine_if_asked`], such as `kestrel.exe`, to confine commands
/// on Windows. Has to be the same version.
#[cfg_attr(not(windows), allow(unused_variables))]
pub fn use_helper(program: &Path) {
    #[cfg(windows)]
    crate::windows_sandbox::use_helper(program);
}

/// Where commands in the sandbox can keep temporary files.
pub(crate) fn temp_dir() -> PathBuf {
    #[cfg(windows)]
    if let Ok(dir) = crate::windows_sandbox::temp_dir() {
        return dir;
    }
    std::env::temp_dir()
}

/// Probes once whether the OS sandbox (`sandbox-exec` on macOS, `bwrap` on Linux, integrity levels
/// on Windows) works here. It may not, for instance inside another sandbox or a container.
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
                folders: Vec::new(),
                also_writable: Vec::new(),
                protect_git: false,
                network: false,
                localhost: false,
                caches: Vec::new(),
                private: Private::default(),
            };
            Command::new("bwrap")
                .args(bwrap_args(Path::new("/tmp"), &access, &hidden_files()))
                .arg("/bin/true")
                .output()
                .is_ok_and(|o| o.status.success())
        }
        #[cfg(windows)]
        {
            crate::windows_sandbox::problem().is_none()
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        {
            false
        }
    })
}

/// Why there is no sandbox here, if that is known.
#[doc(hidden)]
pub fn problem() -> Option<&'static str> {
    #[cfg(windows)]
    return crate::windows_sandbox::problem();
    #[cfg(not(windows))]
    None
}

/// Whether commands run in the OS sandbox with this setting, or not at all.
pub fn is_enforced(mode: SandboxMode) -> bool {
    match mode {
        SandboxMode::Auto => os_sandbox_available(),
        SandboxMode::OsEnforced => true,
        SandboxMode::EnvScrub | SandboxMode::None => false,
    }
}

/// What the user lets commands in the sandbox do beyond the usual.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SandboxExtra {
    /// Folders outside of the project that commands may write to. `~` stands for the home folder.
    pub writable: Vec<String>,
    /// Folders with keys, such as `~/.ssh`, that commands may read.
    pub readable: Vec<String>,
    /// Lets commands use the network addresses of this computer itself, also without asking.
    pub localhost: bool,
}

fn folders(names: &[String]) -> Vec<PathBuf> {
    let home = dirs::home_dir().and_then(|home| home.canonical().ok());
    names
        .iter()
        .filter_map(|name| match name.strip_prefix('~') {
            Some(rest) => Some(home.clone()?.join(rest.trim_start_matches(['/', '\\']))),
            None => Some(PathBuf::from(name)),
        })
        .filter_map(|dir| dir.is_absolute().then(|| dir.canonical().ok())?)
        // The home folder has all kinds of files that programs run or trust.
        .filter(|dir| home.as_ref().is_none_or(|home| !home.starts_with(dir)))
        .collect()
}

/// Where macOS keeps the user's passwords.
const KEYCHAINS: &str = "Library/Keychains";

/// Whether a command names one of these programs.
fn mentions(command: &str, names: &[&str]) -> bool {
    let word = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '.');
    let mut words = command.split(|c| !word(c));
    words.any(|w| names.contains(&w))
}

/// The variables that sign `gh`, GitHub's own program, in.
const GITHUB_TOKENS: &[&str] = &[
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
];

/// Whether a command gets the tokens for GitHub: it runs `gh`, and otherwise at most programs that
/// neither use the network nor run anything of the project.
fn is_for_github(command: &str) -> bool {
    const HARMLESS: &[&str] = &["cd", "echo", "printf", "cat", "head", "tail", "grep", "wc"];
    programs_of(command).is_some_and(|programs| {
        programs.iter().any(|p| p == "gh")
            && programs
                .iter()
                .all(|p| p == "gh" || HARMLESS.contains(&p.as_str()))
    })
}

/// Whether this is a command for GitHub's program that did not get the tokens there are for it.
pub(crate) fn lacked_github_token(command: &str, output: &str) -> bool {
    mentions(command, &["gh"])
        && output.contains("gh auth login")
        && !is_for_github(command)
        && GITHUB_TOKENS
            .iter()
            .any(|name| std::env::var_os(name).is_some())
}

/// The programs that a shell command starts, by the names it has for them. `None` if that is not
/// certain, as with variables, substitutions and subshells.
fn programs_of(command: &str) -> Option<Vec<String>> {
    let mut programs = Vec::new();
    let mut chars = command.chars().peekable();
    // The first word of the current part, and whether it is complete.
    let (mut word, mut is_complete) = (String::new(), false);
    // The ends of the texts that follow after this line.
    let mut ends: Vec<String> = Vec::new();
    loop {
        let next = chars.next();
        match next {
            None | Some(';' | '&' | '|' | '\n') => {
                if !word.is_empty() {
                    programs.push(std::mem::take(&mut word));
                }
                is_complete = false;
                if next.is_none() {
                    return ends.is_empty().then_some(programs);
                }
                if next == Some('\n') {
                    for end in ends.drain(..) {
                        loop {
                            let line: String = chars.by_ref().take_while(|c| *c != '\n').collect();
                            if line == end {
                                break;
                            }
                            chars.peek()?;
                        }
                    }
                }
            }
            // What follows a `#` may be a comment, in which quotes mean nothing.
            Some('$' | '`' | '(' | ')' | '#') => return None,
            Some('<') if chars.peek() == Some(&'<') => {
                // Only with quotes is the text after it left as it is.
                let rest: String = chars.clone().skip(1).collect();
                let quoted = rest.trim_start_matches(' ').strip_prefix('\'')?;
                let (end, after) = quoted.split_once('\'')?;
                let is_whole = after.is_empty() || after.starts_with([' ', '\n', ';', '|', '&']);
                let is_plain = |c: char| c.is_ascii_alphanumeric() || c == '_';
                if !is_whole || end.is_empty() || !end.chars().all(is_plain) {
                    return None;
                }
                let skipped = 1 + (rest.len() - quoted.len()) + end.len() + 1;
                chars.nth(skipped - 1);
                ends.push(end.into());
                is_complete = !word.is_empty();
            }
            Some('<' | '>') => {
                // `2>&1` does not end the command.
                if matches!(chars.peek(), Some('&' | '|')) {
                    chars.next();
                }
                if word.is_empty() {
                    return None;
                }
            }
            Some(' ' | '\t') => is_complete = !word.is_empty(),
            Some(c) => {
                let mut text = String::new();
                match c {
                    '\'' => loop {
                        match chars.next()? {
                            '\'' => break,
                            '\n' if !ends.is_empty() => return None,
                            c => text.push(c),
                        }
                    },
                    '"' => loop {
                        match chars.next()? {
                            '"' => break,
                            '$' | '`' => return None,
                            '\n' if !ends.is_empty() => return None,
                            '\\' => text.push(chars.next()?),
                            c => text.push(c),
                        }
                    },
                    '\\' => match chars.next()? {
                        '\n' => {}
                        c => text.push(c),
                    },
                    c => text.push(c),
                }
                if !is_complete {
                    word.push_str(&text);
                }
            }
        }
    }
}

/// The variables with a password or key in them that a command did not get, and that it or its
/// output names.
pub(crate) fn hidden_variables(command: &str, output: &str, allowed: &[String]) -> Vec<String> {
    let is_named = |text: &str, name: &str| {
        text.match_indices(name).any(|(at, _)| {
            let part = |c: char| c.is_alphanumeric() || c == '_';
            !text[..at].ends_with(part) && !text[at + name.len()..].starts_with(part)
        })
    };
    let for_github = mentions(command, &["gh"]);
    std::env::vars()
        .filter(|(name, value)| !value.is_empty() && is_secret_env(name, value))
        .map(|(name, _)| name)
        .filter(|name| !allowed.contains(name))
        .filter(|name| !(for_github && GITHUB_TOKENS.contains(&name.as_str())))
        .filter(|name| is_named(command, name) || is_named(output, name))
        .take(5)
        .collect()
}

/// Settings that keep programs from trying again and again to reach something without a network. npm
/// would do so for minutes.
const NO_RETRIES: &[(&str, &str)] = &[
    ("npm_config_fetch_retries", "0"),
    ("PIP_RETRIES", "0"),
    ("UV_HTTP_RETRIES", "0"),
    ("CARGO_NET_RETRY", "0"),
    ("BUNDLE_RETRY", "0"),
];

/// The places in the home folder where keys are kept that commands have no reason to read, and what
/// may be read there nevertheless. A command that the user let use the network can read those of the
/// programs it names, such as Git, which needs `~/.ssh` to push.
#[derive(Debug, Default)]
pub(crate) struct Private {
    pub folders: Vec<PathBuf>,
    pub readable: Vec<PathBuf>,
    /// Those that the user's settings open for all commands.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub open: Vec<PathBuf>,
    /// Whether the command may read those of a program that it names.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub is_used: bool,
}

/// Where keys are, in the home folder. Two of them are only on Windows.
const KEY_FOLDERS: [&str; 9] = [
    ".ssh",
    ".gnupg",
    "AppData/Roaming/gnupg",
    ".aws",
    ".azure",
    ".config/gcloud",
    "AppData/Roaming/gcloud",
    ".kube",
    KEYCHAINS,
];

/// Those that there are.
pub(crate) fn key_folders() -> Vec<PathBuf> {
    let home = dirs::home_dir().unwrap_or_default();
    let dirs = KEY_FOLDERS.iter().map(|name| home.join(name).canonical());
    dirs.flatten().filter(|dir| dir.is_dir()).collect()
}

impl Private {
    pub fn for_command(command: &str, network: bool, extra: &SandboxExtra) -> Self {
        let home = dirs::home_dir();
        home.map_or_else(Self::default, |home| {
            Self::in_home(&home, command, network, &folders(&extra.readable))
        })
    }

    fn in_home(home: &Path, command: &str, network: bool, allowed: &[PathBuf]) -> Self {
        let uses = |names: &[&str]| network && mentions(command, names);
        let ssh = uses(&["git", "ssh", "scp", "sftp", "rsync", "ssh-add"]);
        let cloud = uses(&[
            "aws",
            "az",
            "gcloud",
            "gsutil",
            "bq",
            "kubectl",
            "helm",
            "terraform",
            "tofu",
            "pulumi",
            "cdk",
            "sam",
        ]);
        let keychain = uses(&[
            "git",
            "gh",
            "glab",
            "docker",
            "security",
            "codesign",
            "xcodebuild",
            "xcrun",
            "fastlane",
        ]);
        let mut found = Self::default();
        let gpg = uses(&["gpg"]);
        for name in KEY_FOLDERS {
            let is_used = match name {
                ".ssh" => ssh,
                ".gnupg" | "AppData/Roaming/gnupg" => gpg,
                KEYCHAINS => keychain,
                _ => cloud,
            };
            let Ok(dir) = home.join(name).canonical() else {
                continue;
            };
            if !dir.is_dir() {
                continue;
            }
            if allowed.iter().any(|a| dir.starts_with(a)) {
                found.open.push(dir);
                continue;
            }
            if is_used {
                found.is_used = true;
                continue;
            }
            found
                .readable
                .extend(allowed.iter().filter(|a| a.starts_with(&dir)).cloned());
            if name == ".ssh" {
                let files = std::fs::read_dir(&dir).into_iter().flatten().flatten();
                found
                    .readable
                    .extend(files.map(|f| f.path()).filter(|file| {
                        let name = file
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or_default();
                        let is_public = name.ends_with(".pub")
                            || ["config", "known_hosts", "allowed_signers"].contains(&name);
                        // One that is a link may lead to a private one.
                        is_public && file.symlink_metadata().is_ok_and(|m| m.is_file())
                    }));
            }
            found.folders.push(dir);
        }
        found
    }

    /// Leaves out the folder that is worked in.
    #[cfg_attr(windows, allow(dead_code))]
    fn outside_of<'a>(&'a self, root: &'a Path) -> impl Iterator<Item = &'a PathBuf> {
        self.folders
            .iter()
            .filter(move |dir| !root.starts_with(dir))
    }
}

/// Whether the output of a command that failed shows that it was kept from reading keys.
pub(crate) fn lacked_keys(output: &str) -> bool {
    let refused = [
        "Operation not permitted",
        "Permission denied",
        "No such file",
    ];
    [
        ".ssh/",
        ".gnupg",
        ".aws/",
        ".azure/",
        ".config/gcloud",
        ".kube/",
        KEYCHAINS,
    ]
    .iter()
    .any(|place| {
        let mut lines = output.lines().filter(|line| line.contains(place));
        lines.any(|line| refused.iter().any(|text| line.contains(text)))
    }) || output.contains("could not be found in the keychain")
        || output.contains(": no identity found")
}

/// Where the package managers in a command keep what they download. A command that may use the
/// network may write there too, or it could not install anything.
fn package_caches(command: &str) -> Vec<PathBuf> {
    let (Some(home), Some(cache)) = (dirs::home_dir(), dirs::cache_dir()) else {
        return Vec::new();
    };
    let own =
        |variable: &str, usual: PathBuf| std::env::var_os(variable).map_or(usual, PathBuf::from);
    let mentions = |names: &[&str]| mentions(command, names);
    let mut found = Vec::new();
    if mentions(&["npm", "npx"]) {
        let usual = if cfg!(windows) {
            cache.join("npm-cache")
        } else {
            home.join(".npm")
        };
        found.push(own("npm_config_cache", usual));
    }
    if mentions(&["pnpm"]) {
        found.extend([home.join("Library/pnpm/store"), cache.join("pnpm")]);
        found.push(home.join(".local/share/pnpm/store"));
        if cfg!(windows) {
            found.extend(["pnpm/store", "pnpm-cache"].map(|dir| cache.join(dir)));
        }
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
        if cfg!(windows) {
            found.push(cache.join("uv/cache"));
        } else {
            found.extend([cache.join("uv"), home.join(".cache/uv")]);
        }
    }
    if mentions(&["go"]) {
        found.push(own("GOPATH", home.join("go")).join("pkg"));
        found.push(cache.join("go-build"));
    }
    if mentions(&["gradle", "gradlew"]) {
        // Not the whole folder, whose scripts run in every project.
        let gradle = own("GRADLE_USER_HOME", home.join(".gradle"));
        let parts = [
            ".tmp",
            "caches",
            "daemon",
            "native",
            "notifications",
            "wrapper",
        ];
        found.extend(parts.map(|part| gradle.join(part)));
    }
    if mentions(&["mvn", "mvnw"]) {
        found.extend([".m2/repository", ".m2/wrapper"].map(|dir| home.join(dir)));
    }
    if mentions(&["dotnet"]) {
        found.push(own("NUGET_PACKAGES", home.join(".nuget/packages")));
        found.push(home.join(".local/share/NuGet"));
    }
    if mentions(&["bundle", "bundler"]) {
        found.push(home.join(".bundle/cache"));
    }
    if mentions(&["composer"]) {
        found.extend([cache.join("composer"), home.join(".composer/cache")]);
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
        _ if os_sandbox_available() && cfg!(windows) => {
            "on (commands can only change files in the project; most have a network only if you allow it, but some programs get around that)"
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
    } else if cfg!(windows) {
        "No sandbox here: commands can change any of your files and use the network. It needs Git for Windows (https://git-scm.com). Until then, use `--mode interactive` to be asked first."
    } else {
        "No sandbox here: commands can change any of your files and use the network. Use `--mode interactive` to be asked first."
    })
}

/// Kestrel's own files that may hold API keys. Sandboxed commands have no reason to read them.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) fn key_files() -> Vec<PathBuf> {
    let Some(dir) = dirs::config_dir() else {
        return Vec::new();
    };
    [
        "kestrel/credentials.json",
        "kestrel/credentials.key",
        "kestrel/.env",
        "coding-agent-harness/.env",
    ]
    .iter()
    .filter_map(|name| dir.join(name).canonical().ok())
    .collect()
}

/// What a confined program may write to and reach. It can read almost everything.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", windows)),
    allow(dead_code)
)]
pub(crate) struct Access {
    /// Whether it may change the workspace. Temporary folders are always writable.
    pub writable: bool,
    /// Folders that are worked in like the workspace.
    pub folders: Vec<PathBuf>,
    pub also_writable: Vec<PathBuf>,
    /// The downloads of package managers, which only commands with a network may change.
    pub caches: Vec<PathBuf>,
    /// Keep the settings and hooks of the workspace's Git repositories as they are, and let it write
    /// to their data if the workspace is writable. See [`crate::git_dirs`].
    pub protect_git: bool,
    pub network: bool,
    /// Only the addresses of this computer. On Linux each command has a network of its own anyway.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub localhost: bool,
    pub private: Private,
}

/// Programs with several processes, such as Python's `multiprocessing`, need semaphores. Of the memory
/// that programs can share, only that of Python and of OpenMP, which NumPy and others use, is open.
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
    let private: String = access
        .private
        .outside_of(root)
        .map(|dir| format!("(deny file-read* (subpath {}))\n", quoted(dir)))
        .collect();
    let readable = access.private.readable.iter();
    let readable: String = readable
        .map(|path| format!("(allow file-read* (subpath {}))\n", quoted(path)))
        .collect();
    let hidden = format!("{private}{readable}{hidden}");
    // Reading the files is not enough to protect them: a service of the system hands out what is in
    // them. Checking certificates is up to another service, `trustd`.
    let mut folders = access.private.folders.iter();
    let keychain = if folders.any(|dir| dir.ends_with(KEYCHAINS)) {
        "(deny mach-lookup (global-name \"com.apple.SecurityServer\") \
         (global-name \"com.apple.securityd.xpc\") (global-name \"com.apple.securityd.general\") \
         (global-name \"com.apple.securityd.system\") (global-name \"com.apple.security.agent\") \
         (global-name \"com.apple.secd\"))\n"
    } else {
        ""
    };
    let git = if access.protect_git {
        git_dirs::find_all(root, &access.folders)
    } else {
        GitDirs::default()
    };
    let may_write: Vec<&Path> = access
        .writable
        .then(|| {
            let folders = access.folders.iter().chain(&git.writable);
            std::iter::once(root).chain(folders.map(PathBuf::as_path))
        })
        .into_iter()
        .flatten()
        .chain(access.also_writable.iter().map(PathBuf::as_path))
        .chain(access.caches.iter().map(PathBuf::as_path))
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
    } else if access.localhost {
        "(deny network*)\n\
         (allow system-socket)\n\
         (allow network-outbound (remote ip \"localhost:*\"))\n\
         (allow network-bind (local ip \"localhost:*\"))\n\
         (allow network-inbound (local ip \"localhost:*\"))"
    } else {
        "(deny network*)"
    };
    format!(
        "(version 1)\n\
         (deny default)\n\
         (allow process*)\n\
         (allow sysctl-read)\n\
         (allow mach-lookup)\n\
         (allow ipc-posix-sem)\n\
         (allow ipc-posix-shm* (ipc-posix-name-regex #\"^/(psm_|__KMP_REGISTERED_LIB_)\"))\n\
         (deny mach-lookup (global-name \"com.apple.pasteboard.1\"))\n\
         {keychain}\
         (allow file-read*)\n\
         {hidden}\
         (allow file-write* {writable}(subpath \"/tmp\") (subpath \"/private/tmp\") (subpath \"/private/var/folders\") (subpath \"/var/folders\") (subpath \"/dev\"))\n\
         {network}{protected}"
    )
}

/// Files and sockets through which a command could get at the keys or out of the sandbox: the
/// user's session bus reaches the credential store and can start programs, and so can Docker and
/// the like.
#[cfg(target_os = "linux")]
fn hidden_files() -> Vec<PathBuf> {
    let mut files = key_files();
    let named = CONTAINER_VARIABLES.map(|name| std::env::var(name).unwrap_or_default());
    let home = dirs::home_dir().unwrap_or_default();
    let containers = container_sockets(&home, &named);
    files.extend(
        containers
            .into_iter()
            .filter(|p| !p.starts_with("/run/user")),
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

/// Variables that say where the socket of a program for containers is.
#[cfg(target_os = "linux")]
const CONTAINER_VARIABLES: [&str; 4] = [
    "DOCKER_HOST",
    "CONTAINER_HOST",
    "CONTAINERD_ADDRESS",
    "BUILDKIT_HOST",
];

/// Sockets of programs that run containers and virtual machines. Whoever reaches one can start a
/// container that sees the whole disk.
#[cfg(any(target_os = "linux", all(test, unix)))]
fn container_sockets(home: &Path, named: &[String]) -> Vec<PathBuf> {
    use std::os::unix::fs::FileTypeExt;
    const OF_THE_SYSTEM: &[&str] = &[
        "/run/docker.sock",
        "/run/podman/podman.sock",
        "/run/containerd/containerd.sock",
        "/run/k3s/containerd/containerd.sock",
        "/run/crio/crio.sock",
        "/run/buildkit/buildkitd.sock",
        "/run/libvirt/libvirt-sock",
        "/run/libvirt/virtqemud-sock",
        "/var/lib/lxd/unix.socket",
        "/var/snap/lxd/common/lxd/unix.socket",
        "/var/lib/incus/unix.socket",
    ];
    // Docker Desktop, Colima, Lima, Rancher Desktop, Kiri and Podman.
    const IN_HOME: &[&str] = &[
        ".docker",
        ".colima",
        ".config/colima",
        ".lima",
        ".rd",
        ".kiri",
        ".local/share/containers/podman/machine",
    ];
    let named = named.iter().map(|address| {
        let path = address.strip_prefix("unix:").unwrap_or(address);
        // As in `unix:///run/docker.sock`.
        PathBuf::from(path.strip_prefix("//").unwrap_or(path))
    });
    let mut found: Vec<PathBuf> = OF_THE_SYSTEM
        .iter()
        .map(PathBuf::from)
        .chain(named)
        .filter(|path| path.is_absolute())
        .filter_map(|path| path.canonicalize().ok())
        .filter(|path| {
            path.metadata()
                .is_ok_and(|data| data.file_type().is_socket())
        })
        .collect();
    for dir in IN_HOME.iter().map(|name| home.join(name)) {
        found.extend(sockets_in(&dir));
        // Lima has a folder for each machine, with one for its sockets.
        let machines = std::fs::read_dir(&dir).into_iter().flatten().flatten();
        found.extend(
            machines
                .take(100)
                .flat_map(|machine| sockets_in(&machine.path().join("sock"))),
        );
    }
    found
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
    for dir in access.private.outside_of(root) {
        add("--tmpfs", &[dir]);
    }
    for path in access.private.readable.iter().filter(|p| p.exists()) {
        add("--ro-bind", &[path, path]);
    }
    if access.writable {
        add("--bind", &[root, root]);
        for dir in &access.folders {
            add("--bind", &[dir, dir]);
        }
    }
    for dir in access.also_writable.iter().chain(&access.caches) {
        add("--bind", &[dir, dir]);
    }
    let git = if access.protect_git {
        git_dirs::find_all(root, &access.folders)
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
    #[cfg(windows)]
    return crate::windows_sandbox::confined(program, args, &root, access);
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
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
    let extra = SandboxExtra::default();
    build_command(
        shell_cmd,
        cwd,
        workspace_root,
        &[],
        mode,
        passthrough_env,
        &extra,
        false,
    )
}

/// The same for a command that may use the network, if the user allowed that.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_command(
    shell_cmd: &str,
    cwd: &Path,
    workspace_root: &Path,
    folders: &[PathBuf],
    mode: SandboxMode,
    passthrough_env: &[String],
    extra: &SandboxExtra,
    network: bool,
) -> Result<Command> {
    let enforced = is_enforced(mode);
    let args = ["-c", shell_cmd];
    let mut cmd = if enforced {
        let access = Access {
            writable: true,
            folders: folders.to_vec(),
            also_writable: self::folders(&extra.writable),
            caches: if network {
                package_caches(shell_cmd)
            } else {
                Vec::new()
            },
            protect_git: true,
            network,
            localhost: extra.localhost,
            private: Private::for_command(shell_cmd, network, extra),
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
        // Without a sandbox, nobody was asked about the network.
        let for_github = enforced && network && is_for_github(shell_cmd);
        for (k, v) in std::env::vars() {
            let is_wanted = for_github && GITHUB_TOKENS.contains(&k.as_str());
            if is_wanted {
                crate::secrets::register(&v);
            }
            if is_wanted || !is_secret_env(&k, &v) || passthrough_env.iter().any(|p| p == &k) {
                cmd.env(k, v);
            }
        }
        if enforced && !network {
            cmd.envs(NO_RETRIES.iter().copied());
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
    #[cfg(unix)]
    fn sockets_of_containers_are_found() {
        let dir = tempfile::TempDir::new_in("/tmp").unwrap();
        let home = dir.path().canonicalize().unwrap();
        let mut sockets = [
            ".docker/desktop/docker.sock",
            ".colima/default/docker.sock",
            ".lima/one/sock/docker.sock",
            ".rd/docker.sock",
            "own.sock",
        ]
        .map(|name| home.join(name));
        let _open = sockets.each_ref().map(|path| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::os::unix::net::UnixListener::bind(path).unwrap()
        });
        std::fs::write(home.join("plain"), "").unwrap();
        let named = [
            format!("unix://{}/own.sock", home.display()),
            format!("{}/plain", home.display()),
            "tcp://127.0.0.1:2375".into(),
            String::new(),
        ];
        let mut found = container_sockets(&home, &named);
        found.retain(|path| path.starts_with(&home));
        found.sort();
        sockets.sort();
        assert_eq!(found, sockets);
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
            "STRIPE_KEY",
            "GITHUB_PAT",
            "DB_PASS",
            "SLACK_WEBHOOK_URL",
        ] {
            assert!(is_secret_env_var(key), "{key} must be scrubbed");
        }
        for key in ["PATH", "PWD", "OLDPWD", "KEYBOARD", "COMPASS"] {
            assert!(!is_secret_env_var(key), "{key}");
        }
        assert!(is_secret_env("CACHE", "redis://me:pass@host/1"));
        assert!(!is_secret_env("CACHE", "redis://host:6379/a:b@c"));
        assert!(!is_secret_env("HTTPS_PROXY", "http://me:pass@proxy:3128"));
        assert!(!is_secret_env_var("SSH_AUTH_SOCK"));
        assert!(!is_secret_env_var("CARGO_HOME"));
    }

    #[test]
    fn keys_in_the_home_folder_are_private_unless_needed() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().canonical().unwrap();
        for name in [".ssh", ".aws", ".kube", KEYCHAINS] {
            std::fs::create_dir_all(home.join(name)).unwrap();
        }
        for name in ["id_ed25519", "id_ed25519.pub", "known_hosts"] {
            std::fs::write(home.join(".ssh").join(name), "").unwrap();
        }
        let of = |command: &str, network: bool, allowed: &[PathBuf]| {
            let found = Private::in_home(&home, command, network, allowed);
            let names = |paths: Vec<PathBuf>| {
                let mut names: Vec<String> = paths
                    .iter()
                    .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                    .collect();
                names.sort();
                names.join(" ")
            };
            (names(found.folders), names(found.readable))
        };
        let public = "id_ed25519.pub known_hosts".to_string();
        let all = (".aws .kube .ssh Keychains".to_string(), public.clone());
        assert_eq!(of("npm install", true, &[]), all);
        assert_eq!(of("git push", false, &[]), all);
        assert_eq!(
            of("git push", true, &[]),
            (".aws .kube".into(), String::new())
        );
        assert_eq!(
            of("aws s3 ls", true, &[]),
            (".ssh Keychains".into(), public)
        );
        let allowed = [".ssh", ".aws", KEYCHAINS].map(|name| home.join(name));
        assert_eq!(of("make", false, &allowed), (".kube".into(), String::new()));
    }

    #[test]
    fn only_commands_for_github_get_its_token() {
        for command in [
            "gh pr list",
            "  gh issue view 12 2>&1 | head -40",
            "cd web && gh pr create --title \"Fix; it\" --body 'Costs $5 (or `less`)'",
            "gh pr create --title x \\\n  --body-file - <<'EOF'\nRun $(this) && `that`\nEOF",
            "gh pr checks 3 > /tmp/checks.txt; cat /tmp/checks.txt",
            "gh api repos/{owner}/{repo}/pulls --jq '.[] | .title'",
        ] {
            assert!(is_for_github(command), "{command}");
        }
        for command in [
            "npm install gh",
            "npm test && gh pr create",
            "git push && gh pr create",
            "gh pr list | sh",
            "gh pr list & ./script.sh",
            "gh pr list\n./script.sh",
            "gh pr view $(./script.sh)",
            "gh pr view \"`./script.sh`\"",
            "gh pr comment --body \"$GH_TOKEN\"",
            "PATH=. gh pr list",
            "./gh pr list",
            "env gh pr list",
            "(gh pr list)",
            "gh pr create --body-file - <<EOF\n$(./script.sh)\nEOF",
            "gh pr create --body-file - <<'EOF'\ntext\nEOF\n./script.sh",
            "gh pr create --body-file - <<'EOF'\ntext",
            "gh pr view 'unfinished",
            // A shell sees the script in each of these.
            "gh pr list # <<'EOF'\n./script.sh\nEOF",
            "gh pr list # it's\n./script.sh # it's",
            "gh pr create --body-file - <<'EOF'X\ntext\nEOFX\n./script.sh\nEOF",
            "gh pr create --body-file - <<'EOF' 'a\nb'\ntext\nEOF",
            "> out gh pr list",
            "echo gh",
            "",
        ] {
            assert!(!is_for_github(command), "{command}");
        }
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
            folders: Vec::new(),
            also_writable: Vec::new(),
            caches: Vec::new(),
            protect_git: true,
            network: false,
            localhost: false,
            private: Private::default(),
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
