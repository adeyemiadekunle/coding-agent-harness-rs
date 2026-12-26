//! Rules that the administrator of a computer sets for everybody who uses Kestrel on it.
//!
//! They are in a file that only an administrator can change. They only forbid, except that they can
//! ask for reports, see [`crate::reports`]: a setting of the user or a project counts as long as it is
//! at least as strict. They are looked at where things
//! happen, and not only where settings are read, so they also hold for programs with Kestrel inside.

use crate::llm::capabilities::{ModelSpec, ProviderKind};
use crate::policy::{visible, PermissionMode};
use crate::rules::{CommandRule, RuleAction};
use crate::sandbox::SandboxMode;
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ManagedRules {
    /// Whom to ask about these rules, such as an e-mail address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact: Option<String>,
    /// The mode that lets the agent do the most. Stricter ones can be chosen too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub most_permissive_mode: Option<PermissionMode>,
    /// The weakest sandbox that can be chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_mode: Option<SandboxMode>,
    /// The most that one session may cost, in US dollars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f64>,
    /// The only models that can be used, such as `anthropic/*`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<String>>,
    /// Addresses for these models besides those of the companies themselves, such as a gateway.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub base_urls: Vec<String>,
    /// `false` turns off web pages and web search.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web: Option<bool>,
    /// The only websites that can be opened, such as `docs.rs` or `*.python.org`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_hosts: Option<Vec<String>>,
    /// `false` turns off the browser.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<bool>,
    /// The only MCP servers that can be used: addresses, or commands with ` *` for any arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<String>>,
    /// `false` turns off plugins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugins: Option<bool>,
    /// Commands to ask about or to deny, whatever the user's own rules say.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command_rules: Vec<CommandRule>,
    /// Where every session reports the models and tools it uses, in place of the user's setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reports: Option<crate::reports::ReportsConfig>,
    /// Why the file does not work. Nothing is allowed then, or a typing mistake would lift all rules.
    #[serde(skip)]
    problem: Option<String>,
}

/// Where the rules are on this computer, whether or not there are any.
pub fn path() -> PathBuf {
    // Only in programs that were built for tests, as anybody can set a variable.
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("KESTREL_TEST_MANAGED_RULES") {
        return path.into();
    }
    system_dir().join("kestrel").join("managed.toml")
}

#[cfg(target_os = "macos")]
fn system_dir() -> PathBuf {
    "/Library/Application Support".into()
}

#[cfg(not(any(target_os = "macos", windows)))]
fn system_dir() -> PathBuf {
    "/etc".into()
}

/// `C:\Program Files`. Everybody can create folders in `ProgramData`. Asks Windows, as the user can
/// change the variable with this name.
#[cfg(windows)]
fn system_dir() -> PathBuf {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStringExt;
    #[link(name = "shell32")]
    extern "system" {
        fn SHGetKnownFolderPath(
            id: *const [u8; 16],
            flags: u32,
            token: *mut c_void,
            path: *mut *mut u16,
        ) -> i32;
    }
    #[link(name = "ole32")]
    extern "system" {
        fn CoTaskMemFree(memory: *mut c_void);
    }
    // {905E63B6-C1BF-494E-B29C-65B732D3D21A}
    const PROGRAM_FILES: [u8; 16] = [
        0xB6, 0x63, 0x5E, 0x90, 0xBF, 0xC1, 0x4E, 0x49, 0xB2, 0x9C, 0x65, 0xB7, 0x32, 0xD3, 0xD2,
        0x1A,
    ];
    let mut text: *mut u16 = std::ptr::null_mut();
    // SAFETY: Windows sets `text` to a text that ends with a zero if it returns 0. It has to be freed
    // in any case.
    unsafe {
        let result = SHGetKnownFolderPath(&PROGRAM_FILES, 0, std::ptr::null_mut(), &mut text);
        let found = (result == 0 && !text.is_null()).then(|| {
            let length = (0..).take_while(|i| *text.add(*i) != 0).count();
            std::ffi::OsString::from_wide(std::slice::from_raw_parts(text, length))
        });
        CoTaskMemFree(text.cast());
        found.map_or_else(|| r"C:\Program Files".into(), PathBuf::from)
    }
}

/// The rules of this computer. They are read once, so a change counts from the next start on.
pub fn rules() -> &'static ManagedRules {
    static RULES: OnceLock<ManagedRules> = OnceLock::new();
    RULES.get_or_init(|| ManagedRules::read(&path()))
}

/// Whether `text` fits a pattern in which each `*` stands for anything.
fn fits(pattern: &str, text: &str) -> bool {
    let (pattern, text) = (pattern.trim().to_lowercase(), text.to_lowercase());
    let mut parts = pattern.split('*');
    let Some(mut rest) = parts.next().and_then(|start| text.strip_prefix(start)) else {
        return false;
    };
    let mut parts: Vec<&str> = parts.collect();
    let Some(end) = parts.pop() else {
        return rest.is_empty();
    };
    for part in parts {
        let Some(at) = rest.find(part) else {
            return false;
        };
        rest = &rest[at + part.len()..];
    }
    rest.ends_with(end)
}

/// The start of a web address up to its name, the name with the port, and the rest.
fn parts_of(address: &str) -> Option<(String, String, &str)> {
    let (scheme, rest) = address.trim().split_once("://")?;
    let end = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
    let (host, path) = rest.split_at(end);
    // What is before an `@` is a user, and can look like a website.
    let host = (!host.contains('@')).then(|| host.to_ascii_lowercase())?;
    Some((scheme.to_ascii_lowercase(), host, path))
}

/// Whether an address fits a pattern. A `*` in the name of the website never stands for a part of
/// what follows it.
fn fits_address(pattern: &str, address: &str) -> bool {
    let (Some(pattern), Some(address)) = (parts_of(pattern), parts_of(address)) else {
        return false;
    };
    let path = |path: &str| path.trim_end_matches('/').to_string();
    let leads_up = address
        .2
        .split(['/', '\\'])
        .any(|part| part.to_ascii_lowercase().replace("%2e", ".") == "..");
    pattern.0 == address.0
        && crate::policy::is_website(&pattern.1, &address.1)
        && !leads_up
        && (pattern.2 == "/*" && address.2.is_empty() || fits(&path(pattern.2), &path(address.2)))
}

impl ManagedRules {
    fn read(path: &Path) -> Self {
        let read = match std::fs::read_to_string(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(e) => Err(e.into()),
            Ok(text) => Self::parse(&text),
        };
        read.unwrap_or_else(|e| Self {
            problem: Some(format!(
                "the rules of your administrator in {} do not work, so nothing is allowed: {}",
                path.display(),
                visible(format!("{e:#}").trim())
            )),
            ..Self::default()
        })
    }

    fn parse(text: &str) -> Result<Self> {
        let rules: Self = toml::from_str(text)
            .context("maybe this Kestrel is too old for them, or there is a typing mistake")?;
        if let Some(limit) = rules.max_cost_usd {
            ensure!(
                limit.is_finite() && limit > 0.0,
                "max_cost_usd has to be more than 0"
            );
        }
        for rule in &rules.command_rules {
            ensure!(
                rule.action != RuleAction::Allow,
                "the rule for `{}` needs action = \"ask\" or \"deny\", as these rules can only forbid",
                rule.command
            );
        }
        for (name, only) in [
            ("web", rules.web),
            ("browser", rules.browser),
            ("plugins", rules.plugins),
        ] {
            ensure!(
                only != Some(true),
                "{name} can only be false, as these rules can only forbid"
            );
        }
        Ok(rules)
    }

    /// Why the file with the rules does not work.
    pub fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }

    /// Whether there are no rules at all.
    pub fn is_empty(&self) -> bool {
        self.problem.is_none() && self.lines().is_empty()
    }

    /// One line for each rule, for the user.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let list = |names: &[String]| match names.is_empty() {
            true => "none".to_string(),
            false => names.join(", "),
        };
        if let Some(mode) = self.most_permissive_mode {
            lines.push(format!("mode: at most {}", mode.as_str()));
        }
        if let Some(mode) = self.sandbox_mode {
            lines.push(format!("sandbox: at least {}", mode.as_str()));
        }
        if let Some(limit) = self.max_cost_usd {
            let limit = crate::config::usd(limit);
            lines.push(format!("cost of a session: at most {limit}"));
        }
        if let Some(models) = &self.models {
            lines.push(format!("models: only {}", list(models)));
        }
        if !self.base_urls.is_empty() {
            lines.push(format!("also at: {}", list(&self.base_urls)));
        }
        if self.web == Some(false) {
            lines.push("web pages and web search: off".into());
        }
        if let Some(hosts) = &self.web_hosts {
            lines.push(format!("websites: only {}", list(hosts)));
        }
        if self.browser == Some(false) {
            lines.push("browser: off".into());
        }
        if let Some(servers) = &self.mcp_servers {
            lines.push(format!("MCP servers: only {}", list(servers)));
        }
        if self.plugins == Some(false) {
            lines.push("plugins: off".into());
        }
        if let Some(reports) = &self.reports {
            let to = &reports.endpoint;
            lines.push(format!(
                "reports of models, tools and cost, without conversations: to {to}"
            ));
        }
        let rules = self.command_rules.iter();
        lines.extend(rules.map(|rule| format!("command: {}", rule.describe())));
        lines.iter().map(|line| visible(line)).collect()
    }

    /// What to say when something is not allowed.
    pub fn refuse(&self, what: &str) -> String {
        if let Some(problem) = &self.problem {
            return problem.clone();
        }
        let ask = self.contact.as_deref().map(visible);
        let ask = ask.map_or(String::new(), |contact| format!(". Ask {contact}"));
        format!("the administrator of this computer does not allow {what}{ask}")
    }

    /// The mode in place of one that was chosen.
    pub fn mode(&self, chosen: PermissionMode) -> PermissionMode {
        match (&self.problem, self.most_permissive_mode) {
            (Some(_), _) => PermissionMode::ReadOnly,
            (None, Some(most)) if most.is_stricter_than(chosen) => most,
            _ => chosen,
        }
    }

    pub fn sandbox(&self, chosen: SandboxMode) -> SandboxMode {
        let least = self.sandbox_mode.unwrap_or(SandboxMode::None);
        match least.strength() > chosen.strength() {
            true => least,
            false => chosen,
        }
    }

    pub fn cost(&self, chosen: Option<f64>) -> Option<f64> {
        match (chosen, self.max_cost_usd) {
            // One that is not a number allows nothing already.
            (Some(own), Some(most)) if own.is_nan() || own <= most => Some(own),
            (own, most) => most.or(own),
        }
    }

    pub fn check_command(&self, command: &str, root: &Path) -> Result<Option<&CommandRule>> {
        let rule = crate::rules::find(&self.command_rules, command, false, root);
        match rule {
            Some(rule) if rule.action == RuleAction::Deny => {
                bail!(self.refuse(&format!("this command, by the rule `{}`", rule.command)))
            }
            rule => Ok(rule),
        }
    }

    /// Whether a model can be used, wherever it is.
    pub fn check_name(&self, spec: &ModelSpec) -> Result<(), String> {
        if let Some(problem) = &self.problem {
            return Err(problem.clone());
        }
        let Some(allowed) = &self.models else {
            return Ok(());
        };
        // Answers from this program itself, for tests and the demo.
        if spec.provider == ProviderKind::Mock {
            return Ok(());
        }
        let name = spec.canonical_id();
        // The two APIs of OpenAI have the same models.
        let other = match spec.provider {
            ProviderKind::OpenAiResponses => format!("openai/{}", spec.model),
            _ => name.clone(),
        };
        match allowed.iter().any(|a| fits(a, &name) || fits(a, &other)) {
            true => Ok(()),
            false => Err(self.refuse(&format!("the model {name}"))),
        }
    }

    /// Whether a model can be used at this address.
    pub fn check_model(&self, spec: &ModelSpec, address: &str) -> Result<(), String> {
        self.check_name(spec)?;
        if self.models.is_none() {
            return Ok(());
        }
        let is_usual = match spec.provider {
            ProviderKind::Command | ProviderKind::Mock => true,
            cloud if cloud.is_cloud() => crate::llm::clouds::is_own_address(cloud, address),
            other => other
                .default_base_url()
                .is_some_and(|usual| address.trim_end_matches('/') == usual.trim_end_matches('/')),
        };
        let same = |a: &String| a.trim().trim_end_matches('/') == address.trim_end_matches('/');
        if is_usual || self.base_urls.iter().any(same) {
            return Ok(());
        }
        let name = spec.canonical_id();
        Err(self.refuse(&format!("{name} at the address {address}")))
    }

    pub fn allows_web(&self) -> bool {
        self.problem.is_none() && self.web != Some(false)
    }

    /// Whether pages of a website can be opened, by its name in small letters.
    ///
    /// The user's own computer is no website. Only the browser gets there.
    pub fn check_website(&self, host: &str) -> Result<()> {
        if host == "localhost" && self.allows_browser() {
            return Ok(());
        }
        if !self.allows_web() {
            bail!(self.refuse("web pages"));
        }
        match &self.web_hosts {
            Some(only) if !only.iter().any(|a| crate::policy::is_website(a, host)) => {
                bail!(self.refuse(&format!("the website {host}")))
            }
            _ => Ok(()),
        }
    }

    pub fn allows_browser(&self) -> bool {
        self.problem.is_none() && self.browser != Some(false)
    }

    pub fn allows_plugins(&self) -> bool {
        self.problem.is_none() && self.plugins != Some(false)
    }

    /// Whether an MCP server can be used, by its address or its command with the arguments.
    pub fn check_mcp_server(&self, target: &str) -> Result<()> {
        if self.problem.is_some() {
            bail!(self.refuse(""));
        }
        let Some(allowed) = &self.mcp_servers else {
            return Ok(());
        };
        let fits = |pattern: &String| match pattern.contains("://") {
            true => fits_address(pattern, target),
            false => crate::rules::covers(pattern, target),
        };
        if allowed.iter().any(fits) {
            return Ok(());
        }
        bail!(self.refuse(&format!("the MCP server {}", visible(target))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(text: &str) -> ManagedRules {
        ManagedRules::parse(text).unwrap()
    }

    #[test]
    fn rules_only_make_things_stricter() {
        use PermissionMode::{Interactive, ReadOnly, WorkspaceWrite};
        let none = ManagedRules::default();
        assert!(none.is_empty());
        assert_eq!(none.mode(WorkspaceWrite), WorkspaceWrite);
        assert_eq!(none.sandbox(SandboxMode::None), SandboxMode::None);
        assert_eq!(none.cost(None), None);

        let some = rules(
            "most_permissive_mode = 'interactive'\nsandbox_mode = 'auto'\nmax_cost_usd = 5\n",
        );
        assert_eq!(some.mode(WorkspaceWrite), Interactive);
        assert_eq!(some.mode(ReadOnly), ReadOnly);
        assert_eq!(some.sandbox(SandboxMode::None), SandboxMode::Auto);
        assert_eq!(
            some.sandbox(SandboxMode::OsEnforced),
            SandboxMode::OsEnforced
        );
        assert_eq!(some.cost(None), Some(5.0));
        assert_eq!(some.cost(Some(9.0)), Some(5.0));
        assert_eq!(some.cost(Some(1.0)), Some(1.0));
        assert!(some.cost(Some(f64::NAN)).unwrap().is_nan());
        assert_eq!(some.lines().len(), 3);
    }

    #[test]
    fn a_file_with_a_mistake_allows_nothing() {
        for text in [
            "most_permisive_mode = 'read-only'",
            "models = 'anthropic/*'",
            "max_cost_usd = 0",
            "web = true",
            "[[command_rules]]\ncommand = 'ls'\naction = 'allow'",
            "[[command_rules]]\ncommand = 'ls'",
            "not toml",
        ] {
            assert!(ManagedRules::parse(text).is_err(), "{text}");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("managed.toml");
        assert!(ManagedRules::read(&path).is_empty());
        std::fs::write(&path, "modles = []").unwrap();
        let broken = ManagedRules::read(&path);
        assert!(broken.problem().unwrap().contains("modles") && !broken.is_empty());
        assert_eq!(
            broken.mode(PermissionMode::WorkspaceWrite),
            PermissionMode::ReadOnly
        );
        for model in ["openai/gpt-6", "mock://echo"] {
            assert!(broken.check_name(&ModelSpec::parse(model)).is_err());
        }
        assert!(!broken.allows_browser() && !broken.allows_plugins() && !broken.allows_web());
        assert!(broken.check_mcp_server("npx x").is_err());
    }

    #[test]
    fn only_the_named_models_can_be_used_and_only_where_they_belong() {
        let rules = rules(
            "contact = 'it@example.com'\nmodels = ['Anthropic/*', 'openai/gpt-6*']\n\
             base_urls = ['https://ai.example.com/v1/']",
        );
        let check = |spec: &str, address: &str| rules.check_model(&ModelSpec::parse(spec), address);
        let (claude, own) = (
            "anthropic/claude-sonnet-5-6",
            "https://api.anthropic.com/v1",
        );
        check(claude, own).unwrap();
        check(claude, "https://ai.example.com/v1").unwrap();
        check("openai/gpt-6.2-sol", "https://api.openai.com/v1").unwrap();
        let why = check("gemini/gemini-4-neon", "x").unwrap_err();
        assert!(why.contains("gemini-4-neon") && why.contains("it@example.com"));
        assert!(check("openai/gpt-5", "https://api.openai.com/v1").is_err());
        // Another server could pass everything on to anyone.
        for other in [
            "https://api.anthropic.com.example.org/v1",
            "https://ai.example.com/v1/other",
            "http://api.anthropic.com/v1",
        ] {
            assert!(check(claude, other).is_err(), "{other}");
        }
    }

    #[test]
    fn patterns_do_not_reach_further_than_they_look() {
        assert!(fits("a/*", "a/b/c") && fits("*b*", "abc") && fits("a*c", "abc"));
        assert!(!fits("a*bc", "abxc") && !fits("a", "ab") && !fits("ab*b", "ab"));

        let rules = rules(
            "mcp_servers = ['https://mcp.example.com/*', 'https://*.tools.dev/mcp', 'npx -y files *']",
        );
        let allows = |target: &str| rules.check_mcp_server(target).is_ok();
        assert!(allows("https://mcp.example.com/sse") && allows("https://mcp.example.com"));
        assert!(allows("https://a.tools.dev/mcp/") && allows("npx -y files ."));
        for other in [
            "https://a.tools.dev/mcp/%2E%2e/other",
            "https://mcp.example.com/../x",
            "http://mcp.example.com/sse",
            "https://mcp.example.com.evil.org/sse",
            "https://mcp.example.com@evil.org/sse",
            "https://evil.org/.tools.dev/mcp",
            "https://evil.org#.tools.dev/mcp",
            "https://a.tools.dev/mcp/../other",
            "https://a.tools.dev/other",
            "npx -y other",
            "npx -y filesystem",
        ] {
            assert!(!allows(other), "{other}");
        }
    }

    #[test]
    fn websites_and_commands_are_checked() {
        let rules = rules(
            "web_hosts = ['docs.rs', '*.python.org']\n\
             [[command_rules]]\ncommand = 'git push *'\naction = 'deny'\n\
             [[command_rules]]\ncommand = 'npm *'\naction = 'ask'",
        );
        assert!(rules.check_website("docs.python.org").is_ok());
        assert!(rules.check_website("example.com").is_err());
        let off = super::tests::rules("web = false");
        assert!(off.check_website("docs.rs").is_err() && off.check_website("localhost").is_ok());
        let root = Path::new("/");
        let refused = rules.check_command("cd x && sudo git push origin", root);
        assert!(refused.unwrap_err().to_string().contains("git push *"));
        assert!(rules.check_command("npm test", root).unwrap().is_some());
        assert!(rules.check_command("ls", root).unwrap().is_none());
    }
}
