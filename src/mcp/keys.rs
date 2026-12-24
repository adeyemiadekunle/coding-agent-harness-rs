//! Keys for MCP servers over HTTP, and the `kestrel mcp` commands.

use super::{McpClient, McpServerConfig};
use crate::config::HarnessConfig;
use crate::credentials;
use crate::llm::get_env_var;
use anyhow::{bail, Context, Result};
use std::sync::Arc;

/// The name that keys of MCP servers are saved under. Each is tied to the address of its server.
const ACCOUNT: &str = "mcp";

/// Replaces each `${NAME}` with the value of that variable, and says whether there was one.
fn fill_in(text: &str) -> Result<(String, bool)> {
    let mut out = String::new();
    let mut rest = text;
    let mut found = false;
    while let Some((before, after)) = rest.split_once("${") {
        let (name, after) = after.split_once('}').context("a `${` has no `}`")?;
        let value = get_env_var(name).with_context(|| format!("the variable {name} is not set"))?;
        crate::secrets::register(&value);
        out.push_str(before);
        out.push_str(&value);
        rest = after;
        found = true;
    }
    out.push_str(rest);
    Ok((out, found))
}

/// Whether nobody on the way to this address can read what is sent.
fn is_private(url: &str) -> bool {
    if url.starts_with("https://") {
        return true;
    }
    let authority = url.strip_prefix("http://").unwrap_or_default();
    let authority = authority.split(['/', '?', '#']).next().unwrap_or_default();
    !authority.contains('@') && crate::server::is_loopback_authority(authority)
}

impl McpServerConfig {
    /// The headers that go with each request: `headers`, and the key, which is the one given
    /// here, the one in `api_key_env`, or the one saved with `kestrel mcp login`.
    fn http_headers(&self, url: &str, key: Option<&str>) -> Result<Vec<(String, String)>> {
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
        let key = match (key, &self.api_key_env) {
            (Some(key), _) => Some(key.to_string()),
            _ if has_key => None,
            (None, variable) => match variable.as_deref().and_then(get_env_var) {
                Some(key) => Some(key),
                None => credentials::load_for(ACCOUNT, url)?,
            },
        };
        if let Some(key) = key {
            crate::secrets::register(&key);
            headers.retain(|(name, _)| !name.eq_ignore_ascii_case("authorization"));
            headers.push(("Authorization".into(), format!("Bearer {key}")));
            secret = true;
        }
        if secret && !is_private(url) {
            bail!("a key would be sent unencrypted to {url}: use an https:// address");
        }
        Ok(headers)
    }

    /// Starts the server, or connects to it.
    pub fn connect(&self, passthrough_env: &[String]) -> Result<Arc<McpClient>> {
        match (&self.command, &self.url) {
            (Some(cmd), _) => {
                McpClient::connect_stdio(&self.name, cmd, &self.args, &self.env, passthrough_env)
            }
            (None, Some(url)) => self.connect_with_key(url, None),
            (None, None) => bail!("it has neither a `command` nor a `url`"),
        }
    }

    fn connect_with_key(&self, url: &str, key: Option<&str>) -> Result<Arc<McpClient>> {
        let headers = self.http_headers(url, key)?;
        McpClient::connect_http_with(&self.name, url, headers, None)
    }

    /// Where the key comes from, without showing it or opening the credential store.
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
        let saved = credentials::find_for(ACCOUNT, url);
        saved.map_or("none".into(), |saved| saved.location)
    }
}

/// The server with this name, and its address.
fn http_server<'a>(
    config: &'a HarnessConfig,
    name: &str,
) -> Result<(&'a McpServerConfig, &'a str)> {
    let server = config.mcp_servers.iter().find(|s| s.name == name);
    let server = server.with_context(|| {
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
pub fn login(config: &HarnessConfig, name: &str, no_verify: bool) -> Result<()> {
    let (server, url) = http_server(config, name)?;
    if !is_private(url) {
        bail!("a key would be sent unencrypted to {url}: use an https:// address");
    }
    let prompt = format!("Paste the key for {url} (hidden): ");
    let Some(raw) = crate::auth::read_key(&prompt)? else {
        println!("Cancelled.");
        return Ok(());
    };
    let key = credentials::clean_key(&raw)?;
    if !no_verify {
        println!("Trying the key with {url} ...");
        server
            .connect_with_key(url, Some(&key))
            .and_then(|client| client.list_tools())
            .context(
                "the key did not work, so it was not saved. Use --no-verify to save it anyway",
            )?;
        println!("The server answered.");
    }
    let saved = credentials::save_for(ACCOUNT, url, &key)?;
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
    let removed = credentials::remove_for(ACCOUNT, Some(url))?;
    match removed.first() {
        Some(saved) => println!("Removed the key for {url} from {}.", saved.location),
        None => println!("No saved key for {url}."),
    }
    Ok(())
}

/// `kestrel mcp list`, by line. Servers wrote some of the text: clean it before printing.
pub fn list(config: &HarnessConfig) -> Vec<String> {
    let mut lines = Vec::new();
    if config.mcp_servers.is_empty() {
        lines.push("No MCP servers. Add one with [[mcp_servers]] in kestrel.toml.".into());
    }
    for (server, found) in config.mcp_servers.iter().zip(config.connect_each_mcp()) {
        let target = server.command.as_ref().or(server.url.as_ref());
        lines.push(server.name.clone());
        lines.push(format!("  {}", target.map_or("nothing", |t| t)));
        lines.push(format!("  key: {}", server.key_source()));
        if found.connected {
            lines.push(format!(
                "  connected: {} tools, {} skills",
                found.tools.len(),
                found.skills.len()
            ));
        }
        lines.extend(found.problems.iter().map(|p| format!("  {p}")));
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
