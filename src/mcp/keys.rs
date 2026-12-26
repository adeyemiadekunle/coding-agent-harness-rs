//! Keys for MCP servers over HTTP, and the `kestrel mcp` commands.

use super::ask::Inbox;
use super::oauth::{self, OAuthLoginOptions};
use super::stdio::{Launch, MAX_COPIES};
use super::{McpClient, McpServerConfig};
use crate::config::HarnessConfig;
use crate::credentials;
use crate::llm::get_env_var;
use crate::llm::transport::DefaultHttpTransport;
use anyhow::{bail, Context, Result};
use std::io::IsTerminal;
use std::sync::Arc;

/// The name that keys of MCP servers are saved under. Each is tied to the address of its server.
const ACCOUNT: &str = "mcp";

/// Options for `kestrel mcp login`.
#[derive(Debug, Clone, Default)]
pub struct LoginOptions {
    pub no_verify: bool,
    pub force_oauth: bool,
    pub force_token: bool,
    pub no_browser: bool,
}

/// Replaces each `${NAME}` with the value of that variable, and says whether there was one. The
/// values are kept secret from then on.
pub(crate) fn fill_in(text: &str) -> Result<(String, bool)> {
    fill_in_by(text, crate::secrets::register)
}

/// The same for values that are no secrets, such as the name of the user.
pub(crate) fn fill_in_open(text: &str) -> Result<String> {
    Ok(fill_in_by(text, |_| ())?.0)
}

fn fill_in_by(text: &str, note: impl Fn(&str)) -> Result<(String, bool)> {
    let mut out = String::new();
    let mut rest = text;
    let mut found = false;
    while let Some((before, after)) = rest.split_once("${") {
        let (name, after) = after.split_once('}').context("a `${` has no `}`")?;
        let value = get_env_var(name).with_context(|| format!("the variable {name} is not set"))?;
        note(&value);
        out.push_str(before);
        out.push_str(&value);
        rest = after;
        found = true;
    }
    out.push_str(rest);
    Ok((out, found))
}

/// Whether nobody on the way to this address can read what is sent.
pub(crate) fn is_private(url: &str) -> bool {
    if url.starts_with("https://") {
        return true;
    }
    let authority = url.strip_prefix("http://").unwrap_or_default();
    let authority = authority.split(['/', '?', '#']).next().unwrap_or_default();
    !authority.contains('@') && crate::server::is_loopback_authority(authority)
}

struct ResolvedHttpAuth {
    headers: Vec<(String, String)>,
    oauth: Option<oauth::OAuthTokenBundle>,
}

impl McpServerConfig {
    /// Resolves configured headers and whether an explicit static key or saved OAuth session
    /// should be used for `url`.
    fn resolve_http_auth(&self, url: &str, explicit_key: Option<&str>) -> Result<ResolvedHttpAuth> {
        let mut headers = Vec::new();
        let mut secret = false;
        let mut has_key = false;
        for (name, value) in &self.headers {
            let (value, from_variable) =
                fill_in(value).with_context(|| format!("the header {name} cannot be sent"))?;
            let is_key = name.eq_ignore_ascii_case("authorization");
            if is_key {
                crate::secrets::register(value.rsplit(' ').next().unwrap_or_default());
            }
            has_key |= is_key;
            secret |= is_key || from_variable;
            headers.push((name.clone(), value));
        }

        let static_key = match (explicit_key, &self.api_key_env) {
            (Some(key), _) => Some(key.to_string()),
            _ if has_key => None,
            (None, variable) => match variable.as_deref().and_then(get_env_var) {
                Some(key) => Some(key),
                None => credentials::load_for(ACCOUNT, url)?,
            },
        };

        let oauth_bundle = if static_key.is_none() && !has_key {
            oauth::load_saved_bundle(url)?
        } else {
            None
        };

        if let Some(key) = static_key {
            crate::secrets::register(&key);
            headers.retain(|(name, _)| !name.eq_ignore_ascii_case("authorization"));
            headers.push(("Authorization".into(), format!("Bearer {key}")));
            secret = true;
        }
        if oauth_bundle.is_some() {
            secret = true;
        }
        if secret && !is_private(url) {
            bail!("a key would be sent unencrypted to {url}: use an https:// address");
        }
        Ok(ResolvedHttpAuth {
            headers,
            oauth: oauth_bundle,
        })
    }

    /// Starts the server, or connects to it.
    pub fn connect(&self, passthrough_env: &[String]) -> Result<Arc<McpClient>> {
        self.connect_for(passthrough_env, false)
    }

    /// The same, where the server is told whether it may ask the user something.
    pub fn connect_for(&self, passthrough_env: &[String], may_ask: bool) -> Result<Arc<McpClient>> {
        let client = self.connect_unlimited(passthrough_env, Inbox::new(&self.name, may_ask))?;
        if let Some(secs) = self.timeout_secs {
            client.limit_calls(std::time::Duration::from_secs(secs.max(1)));
        }
        Ok(client)
    }

    fn connect_unlimited(
        &self,
        passthrough_env: &[String],
        inbox: Arc<Inbox>,
    ) -> Result<Arc<McpClient>> {
        match (&self.command, &self.url) {
            (Some(cmd), _) => {
                let copies = self.copies.unwrap_or(1);
                if !(1..=MAX_COPIES).contains(&copies) {
                    bail!("`copies` must be from 1 to {MAX_COPIES}");
                }
                let launch = Launch::new(
                    &self.name,
                    cmd,
                    &self.args,
                    &self.env,
                    passthrough_env,
                    inbox,
                );
                McpClient::connect_copies(&self.name, launch, copies)
            }
            (None, Some(url)) => self.connect_with_key(url, None, inbox),
            (None, None) => bail!("it has neither a `command` nor a `url`"),
        }
    }

    fn connect_with_key(
        &self,
        url: &str,
        key: Option<&str>,
        inbox: Arc<Inbox>,
    ) -> Result<Arc<McpClient>> {
        let auth = self.resolve_http_auth(url, key)?;
        let sign_in = auth.oauth.map(|bundle| (bundle, true));
        McpClient::open_http(inbox, url, auth.headers, sign_in, None)
    }

    fn connect_with_oauth(
        &self,
        url: &str,
        bundle: oauth::OAuthTokenBundle,
    ) -> Result<Arc<McpClient>> {
        let mut headers = Vec::new();
        for (name, value) in &self.headers {
            if name.eq_ignore_ascii_case("authorization") {
                continue;
            }
            let (value, _) =
                fill_in(value).with_context(|| format!("the header {name} cannot be sent"))?;
            headers.push((name.clone(), value));
        }
        if !is_private(url) {
            bail!("a key would be sent unencrypted to {url}: use an https:// address");
        }
        McpClient::connect_http_oauth(&self.name, url, headers, bundle, false, None)
    }

    /// Where the key or OAuth session comes from, without showing it or opening the credential store.
    fn key_source(&self) -> String {
        let Some(url) = &self.url else {
            return "not needed".into();
        };
        if self
            .headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("authorization"))
        {
            return "in `headers`".into();
        }
        if let Some(name) = &self.api_key_env {
            if get_env_var(name).is_some() {
                return format!("{name} in the environment");
            }
        }
        if let Some(saved) = credentials::find_for(ACCOUNT, url) {
            return saved.location;
        }
        if let Some(saved) = oauth::find_saved_bundle(url) {
            return format!("OAuth ({})", saved.location);
        }
        "none".into()
    }
}

/// Name and target of the servers of a project that the user has not trusted.
fn switched_off(config: &HarnessConfig) -> impl Iterator<Item = (&str, &str)> {
    config
        .ignored_workspace_settings
        .iter()
        .filter_map(|line| line.strip_prefix("mcp_server ")?.split_once(": "))
}

/// The server with this name, and its address.
fn http_server<'a>(
    config: &'a HarnessConfig,
    name: &str,
) -> Result<(&'a McpServerConfig, &'a str)> {
    let server = config.mcp_servers.iter().find(|s| s.name == name);
    let server = server.with_context(|| {
        if switched_off(config).any(|(off, _)| off == name) {
            return format!(
                "'{name}' is in this project's kestrel.toml, but stays off until you have read the file and run `kestrel trust`"
            );
        }
        let names: Vec<&str> = config.mcp_servers.iter().map(|s| s.name.as_str()).collect();
        format!(
            "there is no MCP server '{name}' in kestrel.toml{}",
            if names.is_empty() {
                String::new()
            } else {
                format!("; there are {}", names.join(", "))
            }
        )
    })?;
    match (&server.command, &server.url) {
        (None, Some(url)) => Ok((server, url)),
        _ => bail!("'{name}' runs on this computer: give it its key with `env` in kestrel.toml"),
    }
}

/// `kestrel mcp login`.
pub fn login(config: &HarnessConfig, name: &str, opts: LoginOptions) -> Result<()> {
    let (server, url) = http_server(config, name)?;
    if !is_private(url) {
        bail!("a key would be sent unencrypted to {url}: use an https:// address");
    }

    let transport = DefaultHttpTransport;
    // Something piped in is a key: signing in needs a person.
    let piped = !opts.force_oauth && !std::io::stdin().is_terminal();
    let discovery = if opts.force_token || piped {
        None
    } else if opts.force_oauth {
        println!("Discovering OAuth metadata for {url} ...");
        let probed = oauth::probe_server_oauth(&transport, url)?;
        Some(match probed {
            Some(d) => d,
            None => oauth::discover_oauth(&transport, url, None)?,
        })
    } else {
        match oauth::probe_server_oauth(&transport, url) {
            Ok(Some(found)) if !oauth::can_sign_in(server, &found) => {
                println!("Signing in to `{name}` in a browser needs a `client_id` in its `oauth` settings. You can use a key instead.");
                None
            }
            Ok(found) => found,
            Err(e) => {
                println!("Signing in to `{name}` in a browser is not possible: {e:#}.");
                None
            }
        }
    };

    if let Some(discovery) = discovery {
        let oauth_opts = OAuthLoginOptions {
            no_browser: opts.no_browser,
            ..Default::default()
        };
        let mut bundle = oauth::run_oauth_login_with_handler(
            &transport,
            server,
            url,
            &discovery,
            &oauth_opts,
            |auth_url| {
                if opts.no_browser {
                    println!("Open this URL in your browser to sign in to `{name}`:");
                    println!("  {auth_url}");
                } else {
                    println!("Opening your browser to sign in to `{name}` ...");
                    println!("If it does not open, visit:\n  {auth_url}");
                    let _ = oauth::open_browser(auth_url);
                }
                println!("Waiting for callback on 127.0.0.1 ...");
                Ok(())
            },
        )?;
        if !opts.no_verify {
            println!("Verifying OAuth session with {url} ...");
            let client = server
                .connect_with_oauth(url, bundle.clone())
                .and_then(|client| client.list_tools().map(|_| client))
                .context(
                    "the OAuth token did not work, so it was not saved. Use --no-verify to save it anyway",
                )?;
            bundle = client.oauth_bundle().unwrap_or(bundle);
            println!("The server answered.");
        }
        let saved = oauth::save_bundle(url, &bundle)?;
        let _ = credentials::remove_for(ACCOUNT, Some(url));
        println!("Saved OAuth session for `{name}` in {}.", saved.location);
        if saved.location.ends_with("credentials.json") {
            println!("No system credential store was used; only your user account can read this file, but it is not encrypted.");
        }
        let used = server.key_source();
        if used != format!("OAuth ({})", saved.location) {
            println!("Kestrel uses another key first: {used}.");
        }
        return Ok(());
    }

    let prompt = format!("Paste the key for {url} (hidden): ");
    let Some(raw) = crate::auth::read_key(&prompt)? else {
        println!("Cancelled.");
        return Ok(());
    };
    let key = credentials::clean_key(&raw)?;
    if !opts.no_verify {
        println!("Trying the key with {url} ...");
        server
            .connect_with_key(url, Some(&key), Inbox::new(&server.name, false))
            .and_then(|client| client.list_tools())
            .context(
                "the key did not work, so it was not saved. Use --no-verify to save it anyway",
            )?;
        println!("The server answered.");
    }
    let saved = credentials::save_for(ACCOUNT, url, &key)?;
    let _ = oauth::remove_saved_bundle(url);
    println!("Saved the key for `{name}` in {}.", saved.location);
    if saved.location.ends_with("credentials.json") {
        println!("No system credential store was used; only your user account can read this file, but it is not encrypted.");
    }
    let used = server.key_source();
    if used != saved.location {
        println!("Kestrel uses another key first: {used}.");
    }
    Ok(())
}

/// `kestrel mcp logout`.
pub fn logout(config: &HarnessConfig, name: &str) -> Result<()> {
    let (_, url) = http_server(config, name)?;
    let mut removed = credentials::remove_for(ACCOUNT, Some(url))?;
    removed.extend(oauth::remove_saved_bundle(url)?);
    if removed.is_empty() {
        println!("No saved key or OAuth session for {url}.");
    } else {
        for saved in removed {
            let kind = if saved.provider == oauth::OAUTH_ACCOUNT {
                "OAuth session"
            } else {
                "key"
            };
            println!("Removed the {kind} for {url} from {}.", saved.location);
        }
    }
    Ok(())
}

/// What [`list`] says of a server that is new.
pub fn try_out(config: &HarnessConfig, server: McpServerConfig) -> Vec<String> {
    let mut config = config.clone();
    config.ignored_workspace_settings.clear();
    config.mcp_servers = vec![server];
    list(&config)
}

/// `kestrel mcp list`, by line. Servers wrote some of the text: clean it before printing.
pub fn list(config: &HarnessConfig) -> Vec<String> {
    let mut lines = Vec::new();
    if config.mcp_servers.is_empty() && switched_off(config).next().is_none() {
        lines.push("No MCP servers. Add one: kestrel mcp add <name> --url <address>, or kestrel mcp add <name> -- <command>".into());
    }
    for (name, target) in switched_off(config) {
        lines.push(name.into());
        lines.push(format!("  {target}"));
        lines.push("  off: read this project's kestrel.toml, then run `kestrel trust`".into());
    }
    for (server, found) in config
        .mcp_servers
        .iter()
        .zip(config.connect_each_mcp(false))
    {
        let target = server.command.as_ref().or(server.url.as_ref());
        lines.push(server.name.clone());
        lines.push(format!("  {}", target.map_or("nothing", |t| t)));
        lines.push(format!("  key: {}", server.key_source()));
        let mut problems = found.problems;
        if found.connected {
            let mut resources = 0;
            for client in &found.clients {
                match client.list_resources() {
                    Ok(list) => resources += list.len(),
                    Err(e) => problems.push(format!("no resources: {e:#}")),
                }
                resources += client
                    .list_resource_templates()
                    .map_or(0, |list| list.len());
            }
            lines.push(format!(
                "  connected: {} tools, {} skills, {} resources, {} prompts",
                found.tools.len(),
                found.skills.len(),
                resources,
                found.prompts.len()
            ));
        }
        lines.extend(problems.iter().map(|p| format!("  {p}")));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_only_travel_encrypted_or_inside_this_computer() {
        for url in [
            "https://mcp.test/x",
            "http://127.0.0.1:3000/mcp",
            "http://localhost/mcp",
            "http://[::1]:80",
        ] {
            assert!(is_private(url), "{url}");
        }
        for url in [
            "http://mcp.test/x",
            "http://127.0.0.1.evil.test/",
            "http://localhost@evil.test/",
            "http://evil.test#localhost",
            "ftp://localhost",
        ] {
            assert!(!is_private(url), "{url}");
        }
    }
}
