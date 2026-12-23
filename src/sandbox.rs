use anyhow::{bail, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::path::Path;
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

/// Probes once whether OS kernel sandboxing (`sandbox-exec` on macOS, `bwrap` on Linux)
/// can actually be spawned in the current environment (handles nested sandboxes cleanly).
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
            Command::new("bwrap")
                .args(["--ro-bind", "/", "/", "/bin/true"])
                .output()
                .is_ok_and(|o| o.status.success())
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            false
        }
    })
}

/// Kestrel's own files that may hold API keys. Sandboxed commands have no reason to read them.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn key_files() -> Vec<std::path::PathBuf> {
    let Some(dir) = dirs::config_dir().map(|d| d.join("kestrel")) else {
        return Vec::new();
    };
    ["credentials.json", ".env"]
        .iter()
        .filter_map(|name| crate::paths::PathExt::canonical(dir.join(name).as_path()).ok())
        .collect()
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
    let effective = match mode {
        SandboxMode::Auto => {
            if os_sandbox_available() {
                SandboxMode::OsEnforced
            } else {
                SandboxMode::EnvScrub
            }
        }
        other => other,
    };

    let mut cmd = match effective {
        SandboxMode::OsEnforced => {
            #[cfg(target_os = "macos")]
            {
                if !os_sandbox_available() {
                    bail!("OS sandbox-exec unavailable (likely running inside an outer sandbox)");
                }
                let ws_esc = workspace_root
                    .to_string_lossy()
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"");
                let deny_keys = key_files()
                    .iter()
                    .map(|p| {
                        let p = p
                            .to_string_lossy()
                            .replace('\\', "\\\\")
                            .replace('"', "\\\"");
                        format!("(deny file-read* (literal \"{p}\"))\n")
                    })
                    .collect::<String>();
                let profile = format!(
                    "(version 1)\n\
                     (deny default)\n\
                     (allow process*)\n\
                     (allow sysctl-read)\n\
                     (allow mach-lookup)\n\
                     (allow file-read*)\n\
                     {deny_keys}\
                     (allow file-write* (subpath \"{ws_esc}\") (subpath \"/tmp\") (subpath \"/private/tmp\") (subpath \"/private/var/folders\") (subpath \"/var/folders\") (subpath \"/dev\"))\n\
                     (deny network*)"
                );
                let mut c = Command::new("/usr/bin/sandbox-exec");
                c.arg("-p").arg(profile).arg("sh").arg("-c").arg(shell_cmd);
                c
            }
            #[cfg(target_os = "linux")]
            {
                if !os_sandbox_available() {
                    bail!("OS bwrap sandbox unavailable");
                }
                let ws = workspace_root.to_string_lossy().to_string();
                let mut c = Command::new("bwrap");
                c.args([
                    "--ro-bind",
                    "/",
                    "/",
                    "--bind",
                    &ws,
                    &ws,
                    "--bind",
                    "/tmp",
                    "/tmp",
                    "--dev",
                    "/dev",
                    "--proc",
                    "/proc",
                    "--unshare-net",
                ]);
                for file in key_files() {
                    c.arg("--ro-bind").arg("/dev/null").arg(file);
                }
                c.args(["sh", "-c", shell_cmd]);
                c
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            {
                let _ = workspace_root;
                bail!("OS kernel sandbox not supported on this platform");
            }
        }
        SandboxMode::EnvScrub | SandboxMode::None | SandboxMode::Auto => {
            let mut c = Command::new("sh");
            c.arg("-c").arg(shell_cmd);
            c
        }
    };

    cmd.current_dir(cwd);

    if effective != SandboxMode::None {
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
}
