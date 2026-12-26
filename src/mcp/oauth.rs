//! OAuth 2.1 (PKCE S256, RFC 9728 Protected Resource Metadata, RFC 8414 / OIDC discovery,
//! RFC 7591 Dynamic Client Registration, RFC 8707 Resource Indicators, and silent token refresh)
//! for remote HTTP MCP servers.

use super::keys::is_private;
use super::{McpOAuthConfig, McpServerConfig};
use crate::credentials::{self, SavedKey};
use crate::llm::get_env_var;
use crate::llm::transport::HttpTransport;
use crate::plugins::sha256_bytes;
use anyhow::{bail, Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Credential-store account name for MCP OAuth token bundles (kept separate from static keys).
pub(crate) const OAUTH_ACCOUNT: &str = "mcp-oauth";

const MAX_OAUTH_RESPONSE_BYTES: usize = 512 * 1024;
const EXPIRY_REFRESH_MARGIN_SECS: u64 = 60;
pub(crate) const DEFAULT_CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);

/// Persisted OAuth 2.1 token bundle stored in the system credential store (or owner-only fallback).
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct OAuthTokenBundle {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_epoch_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    pub token_endpoint: String,
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
}

/// Leaves the secrets out.
impl std::fmt::Debug for OAuthTokenBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthTokenBundle")
            .field("token_endpoint", &self.token_endpoint)
            .field("client_id", &self.client_id)
            .field("resource", &self.resource)
            .field("expires_at_epoch_secs", &self.expires_at_epoch_secs)
            .finish_non_exhaustive()
    }
}

impl OAuthTokenBundle {
    /// Registers every secret in this bundle with Kestrel's output/audit redactor.
    pub fn register_secrets(&self) {
        crate::secrets::register(&self.access_token);
        if let Some(rt) = &self.refresh_token {
            crate::secrets::register(rt);
        }
        if let Some(cs) = &self.client_secret {
            crate::secrets::register(cs);
        }
    }

    /// True if the access token has expired or will expire within `margin_secs`.
    pub fn is_expired_or_expiring(&self, now_secs: u64, margin_secs: u64) -> bool {
        self.expires_at_epoch_secs
            .is_some_and(|exp| now_secs.saturating_add(margin_secs) >= exp)
    }

    /// True if the access token should be proactively refreshed now.
    pub fn needs_refresh(&self) -> bool {
        self.is_expired_or_expiring(now_epoch_secs(), EXPIRY_REFRESH_MARGIN_SECS)
    }
}

/// Parsed `WWW-Authenticate: Bearer ...` challenge parameters.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WwwAuthenticateBearer {
    pub resource_metadata: Option<String>,
    pub scope: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

/// RFC 9728 Protected Resource Metadata.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProtectedResourceMetadata {
    #[serde(default)]
    pub resource: Option<String>,
    #[serde(default)]
    pub authorization_servers: Vec<String>,
    #[serde(default)]
    pub scopes_supported: Vec<String>,
}

/// RFC 8414 / OpenID Connect Authorization Server Metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AuthorizationServerMetadata {
    #[serde(default)]
    pub issuer: Option<String>,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default)]
    pub registration_endpoint: Option<String>,
    #[serde(default)]
    pub code_challenge_methods_supported: Vec<String>,
    #[serde(default)]
    pub scopes_supported: Vec<String>,
}

/// Result of OAuth 2.1 metadata discovery for an MCP server.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct OAuthDiscovery {
    pub resource: String,
    pub challenge: Option<WwwAuthenticateBearer>,
    pub protected_resource: Option<ProtectedResourceMetadata>,
    pub auth_server: AuthorizationServerMetadata,
}

/// Options controlling `run_oauth_login`.
#[derive(Debug, Clone)]
pub struct OAuthLoginOptions {
    pub no_browser: bool,
    pub callback_timeout: Duration,
}

impl Default for OAuthLoginOptions {
    fn default() -> Self {
        Self {
            no_browser: false,
            callback_timeout: DEFAULT_CALLBACK_TIMEOUT,
        }
    }
}

pub(crate) fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) fn load_saved_bundle(server_url: &str) -> Result<Option<OAuthTokenBundle>> {
    parse_bundle(credentials::load_for(OAUTH_ACCOUNT, server_url)?)
}

fn parse_bundle(raw: Option<String>) -> Result<Option<OAuthTokenBundle>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let bundle: OAuthTokenBundle = serde_json::from_str(&raw)
        .context("saved OAuth session is damaged; run `kestrel mcp login` again")?;
    bundle.register_secrets();
    Ok(Some(bundle))
}

pub(crate) fn save_bundle(server_url: &str, bundle: &OAuthTokenBundle) -> Result<SavedKey> {
    bundle.register_secrets();
    let json = serde_json::to_string(bundle)?;
    credentials::save_for(OAUTH_ACCOUNT, server_url, &json)
}

/// Gets a new access token for a session that is saved on this computer, and saves it. Most servers
/// accept a refresh token only once, so sessions of Kestrel take turns, and one that finds a newer
/// token than its own uses that.
pub(crate) fn refresh_saved_bundle(
    transport: &dyn HttpTransport,
    server_url: &str,
    bundle: &mut OAuthTokenBundle,
) -> Result<()> {
    let _turn = credentials::lock_for(OAUTH_ACCOUNT, server_url)?;
    let saved = parse_bundle(credentials::reload_for(OAUTH_ACCOUNT, server_url)?)?
        .context("you signed out of it")?;
    let newer = saved.access_token != bundle.access_token;
    *bundle = saved;
    if newer && !bundle.needs_refresh() {
        return Ok(());
    }
    refresh_access_token(transport, bundle)?;
    save_bundle(server_url, bundle).context("the renewed sign-in could not be saved")?;
    Ok(())
}

pub(crate) fn find_saved_bundle(server_url: &str) -> Option<SavedKey> {
    credentials::find_for(OAUTH_ACCOUNT, server_url)
}

pub(crate) fn remove_saved_bundle(server_url: &str) -> Result<Vec<SavedKey>> {
    credentials::remove_for(OAUTH_ACCOUNT, Some(server_url))
}

/// Strips fragment (`#...`) from an MCP URL to derive the canonical RFC 8707 resource URI.
pub fn canonical_resource_uri(url: &str) -> String {
    url.split('#').next().unwrap_or(url).to_string()
}

/// Splits an `http://` or `https://` URL into `(origin, path)` without query/fragment.
fn split_origin_and_path(url: &str) -> Result<(String, String)> {
    let (scheme, rest) = url
        .split_once("://")
        .with_context(|| format!("invalid URL '{url}': missing scheme"))?;
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        bail!("unsupported URL scheme in '{url}'");
    }
    let no_frag = rest.split('#').next().unwrap_or(rest);
    let no_query = no_frag.split('?').next().unwrap_or(no_frag);
    let (authority, path) = match no_query.find('/') {
        Some(idx) => (&no_query[..idx], &no_query[idx..]),
        None => (no_query, ""),
    };
    if authority.is_empty() {
        bail!("invalid URL '{url}': missing host");
    }
    let origin = format!("{}://{}", scheme.to_ascii_lowercase(), authority);
    let path = path.trim_end_matches('/').to_string();
    Ok((origin, path))
}

fn ensure_private_url(url: &str, label: &str) -> Result<()> {
    // Servers choose most of these, and they reach the terminal and the browser.
    if !url
        .chars()
        .all(|c| c.is_ascii_graphic() && !"\"<>\\^`{|}".contains(c))
    {
        bail!("{label} contains characters that are not allowed in a URL");
    }
    if !is_private(url) {
        bail!("{label} ({url}) must use https:// (or loopback http://)");
    }
    Ok(())
}

/// Whether an address that a server chose is fit to be shown and opened.
pub(crate) fn is_private_url(url: &str) -> bool {
    ensure_private_url(url, "it").is_ok()
}

/// The start of an error text from a server, fit to print.
fn excerpt(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(&body[..body.len().min(2000)]).into_owned();
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    text.trim().chars().take(300).collect()
}

/// Whether metadata for `resource` is also about `server_url`: the same address, or one above it.
/// Without this check, a server could get hold of a token that is meant for another one.
fn covers(resource: &str, server_url: &str) -> bool {
    let parts = |url: &str| {
        let (origin, path) = split_origin_and_path(url).ok()?;
        let origin = origin.to_ascii_lowercase();
        let port = if origin.starts_with("https:") {
            ":443"
        } else {
            ":80"
        };
        Some((origin.trim_end_matches(port).to_string(), path))
    };
    let (Some((origin, path)), Some((server_origin, server_path))) =
        (parts(resource), parts(server_url))
    else {
        return false;
    };
    origin == server_origin
        && server_path
            .strip_prefix(&path)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn same_issuer(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

/// Parses `WWW-Authenticate` response headers for a `Bearer` challenge and its parameters.
pub fn parse_www_authenticate_bearer(
    headers: &[(String, String)],
) -> Option<WwwAuthenticateBearer> {
    for (name, value) in headers {
        if !name.eq_ignore_ascii_case("www-authenticate") {
            continue;
        }
        if let Some(parsed) = parse_single_www_authenticate(value) {
            return Some(parsed);
        }
    }
    None
}

fn parse_single_www_authenticate(header: &str) -> Option<WwwAuthenticateBearer> {
    let bytes = header.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        let scheme_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b','
        {
            i += 1;
        }
        let scheme = &header[scheme_start..i];
        let is_bearer = scheme.eq_ignore_ascii_case("bearer");

        let mut params = BTreeMap::<String, String>::new();
        loop {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            // Save position in case the next token is actually a new auth scheme (not key=value).
            let checkpoint = i;
            let key_start = i;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && bytes[i] != b'='
                && bytes[i] != b','
            {
                i += 1;
            }
            let key = &header[key_start..i];
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() || bytes[i] != b'=' {
                // Not a key=value parameter: rewind so the outer loop parses the next scheme.
                i = checkpoint;
                break;
            }
            i += 1; // consume '='
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let val = if i < bytes.len() && bytes[i] == b'"' {
                i += 1;
                let mut s = String::new();
                while i < bytes.len() {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 1;
                        let ch = header[i..].chars().next().unwrap();
                        s.push(ch);
                        i += ch.len_utf8();
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        let ch = header[i..].chars().next().unwrap();
                        s.push(ch);
                        i += ch.len_utf8();
                    }
                }
                s
            } else {
                let v_start = i;
                while i < bytes.len() && bytes[i] != b',' && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                header[v_start..i].to_string()
            };
            if is_bearer && !key.is_empty() {
                params.insert(key.to_ascii_lowercase(), val);
            }
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b',' {
                i += 1;
                continue;
            }
            break;
        }

        if is_bearer {
            return Some(WwwAuthenticateBearer {
                resource_metadata: params.remove("resource_metadata"),
                scope: params.remove("scope"),
                error: params.remove("error"),
                error_description: params.remove("error_description"),
            });
        }
    }
    None
}

fn fetch_json_checked<T: for<'de> Deserialize<'de>>(
    transport: &dyn HttpTransport,
    url: &str,
    label: &str,
) -> Result<Option<T>> {
    ensure_private_url(url, label)?;
    let resp = transport
        .send_raw("GET", url, &[("Accept", "application/json")], None, 20)
        .map_err(|e| anyhow::anyhow!("failed fetching {label} from {url}: {e}"))?;
    if !(200..300).contains(&resp.status) {
        return Ok(None);
    }
    if resp.body.len() > MAX_OAUTH_RESPONSE_BYTES {
        bail!("{label} response from {url} exceeded {MAX_OAUTH_RESPONSE_BYTES} bytes");
    }
    // Many sites answer every address with the same page.
    Ok(serde_json::from_slice(&resp.body).ok())
}

/// Probes an MCP server endpoint to determine whether it advertises OAuth 2.1 authentication.
///
/// Returns `Ok(Some(discovery))` if OAuth metadata is found, `Ok(None)` if the server does not
/// appear to use OAuth (e.g. expects a static API key or allows unauthenticated access), and an
/// error if it does but not in a way that is safe to use.
pub fn probe_server_oauth(
    transport: &dyn HttpTransport,
    server_url: &str,
) -> Result<Option<OAuthDiscovery>> {
    ensure_private_url(server_url, "MCP server URL")?;
    let probe_body = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": super::HANDSHAKE_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "kestrel", "version": env!("CARGO_PKG_VERSION") }
        }
    }))?;
    let resp = transport
        .send_raw(
            "POST",
            server_url,
            &[
                ("Content-Type", "application/json"),
                ("Accept", "application/json, text/event-stream"),
            ],
            Some(&probe_body),
            20,
        )
        .map_err(|e| anyhow::anyhow!("could not reach {server_url}: {e}"))?;

    if !matches!(resp.status, 401 | 403) {
        return Ok(None);
    }
    let challenge = parse_www_authenticate_bearer(&resp.headers);
    find_oauth(transport, server_url, challenge)
}

/// Performs RFC 9728 + RFC 8414 / OIDC OAuth 2.1 discovery for `server_url`.
pub fn discover_oauth(
    transport: &dyn HttpTransport,
    server_url: &str,
    challenge: Option<WwwAuthenticateBearer>,
) -> Result<OAuthDiscovery> {
    find_oauth(transport, server_url, challenge)?.with_context(|| {
        format!(
            "no OAuth authorization server metadata found for {server_url} \
             (checked RFC 9728 / RFC 8414 / OIDC well-known endpoints)"
        )
    })
}

/// Like [`discover_oauth`], with `None` for a server that says nothing about OAuth.
fn find_oauth(
    transport: &dyn HttpTransport,
    server_url: &str,
    challenge: Option<WwwAuthenticateBearer>,
) -> Result<Option<OAuthDiscovery>> {
    ensure_private_url(server_url, "MCP server URL")?;
    let (origin, path) = split_origin_and_path(server_url)?;

    // 1. RFC 9728 Protected Resource Metadata candidates.
    let mut prm_candidates = Vec::new();
    if let Some(ref url) = challenge.as_ref().and_then(|c| c.resource_metadata.clone()) {
        ensure_private_url(url, "OAuth resource_metadata URL")?;
        prm_candidates.push(url.clone());
    }
    if !path.is_empty() {
        prm_candidates.push(format!(
            "{origin}/.well-known/oauth-protected-resource{path}"
        ));
    }
    prm_candidates.push(format!("{origin}/.well-known/oauth-protected-resource"));

    let mut protected_resource: Option<ProtectedResourceMetadata> = None;
    for candidate in &prm_candidates {
        if let Some(meta) = fetch_json_checked::<ProtectedResourceMetadata>(
            transport,
            candidate,
            "OAuth protected resource metadata",
        )? {
            if meta.resource.is_none() && meta.authorization_servers.is_empty() {
                continue;
            }
            if let Some(other) = meta.resource.as_deref().filter(|r| !covers(r, server_url)) {
                bail!(
                    "the sign-in details of {server_url} are for another server ({}), \
                     so signing in could give that server's access away",
                    excerpt(other.as_bytes())
                );
            }
            protected_resource = Some(meta);
            break;
        }
    }

    // 2. Choose Authorization Server issuer(s) to query.
    let mut issuers: Vec<String> = Vec::new();
    if let Some(ref prm) = protected_resource {
        for issuer in &prm.authorization_servers {
            ensure_private_url(issuer, "OAuth authorization server")?;
            issuers.push(issuer.clone());
        }
    }
    if issuers.is_empty() {
        // Fallback for MCP 2025-03-26 servers that serve AS metadata directly on the server origin.
        issuers.push(origin.clone());
    }

    // 3. RFC 8414 + OpenID Connect discovery candidates.
    let mut auth_server: Option<AuthorizationServerMetadata> = None;
    for issuer in &issuers {
        let (as_origin, as_path) = split_origin_and_path(issuer)?;
        let candidates = if as_path.is_empty() {
            vec![
                format!("{as_origin}/.well-known/oauth-authorization-server"),
                format!("{as_origin}/.well-known/openid-configuration"),
            ]
        } else {
            vec![
                format!("{as_origin}/.well-known/oauth-authorization-server{as_path}"),
                format!("{as_origin}/.well-known/openid-configuration{as_path}"),
                format!("{as_origin}{as_path}/.well-known/openid-configuration"),
            ]
        };
        for candidate in candidates {
            if let Some(meta) = fetch_json_checked::<AuthorizationServerMetadata>(
                transport,
                &candidate,
                "OAuth authorization server metadata",
            )? {
                if let Some(other) = meta.issuer.as_deref().filter(|i| !same_issuer(i, issuer)) {
                    bail!(
                        "the OAuth server {issuer} calls itself {}, so it cannot be trusted",
                        excerpt(other.as_bytes())
                    );
                }
                auth_server = Some(meta);
                break;
            }
        }
        if auth_server.is_some() {
            break;
        }
    }

    let Some(auth_server) = auth_server else {
        return Ok(None);
    };

    ensure_private_url(
        &auth_server.authorization_endpoint,
        "OAuth authorization_endpoint",
    )?;
    ensure_private_url(&auth_server.token_endpoint, "OAuth token_endpoint")?;
    if let Some(ref reg) = auth_server.registration_endpoint {
        ensure_private_url(reg, "OAuth registration_endpoint")?;
    }
    // MCP requires clients to stop when a server does not name it.
    let methods = &auth_server.code_challenge_methods_supported;
    if !methods.iter().any(|m| m == "S256") {
        bail!(
            "OAuth server for {server_url} does not support required PKCE method S256 \
             (advertised: {})",
            if methods.is_empty() {
                "none".to_string()
            } else {
                excerpt(methods.join(", ").as_bytes())
            }
        );
    }

    let resource = protected_resource
        .as_ref()
        .and_then(|p| p.resource.clone())
        .filter(|r| !r.trim().is_empty())
        .unwrap_or_else(|| canonical_resource_uri(server_url));

    Ok(Some(OAuthDiscovery {
        resource,
        challenge,
        protected_resource,
        auth_server,
    }))
}

/// Generates cryptographic random bytes from the OS CSPRNG without external crate dependencies.
#[cfg(unix)]
pub(crate) fn fill_random_bytes(buf: &mut [u8]) -> Result<()> {
    let mut f = std::fs::File::open("/dev/urandom").context("failed opening /dev/urandom")?;
    f.read_exact(buf).context("failed reading random bytes")?;
    Ok(())
}

#[cfg(windows)]
pub(crate) fn fill_random_bytes(buf: &mut [u8]) -> Result<()> {
    #[link(name = "bcrypt")]
    extern "system" {
        fn BCryptGenRandom(
            h_algorithm: *mut std::ffi::c_void,
            pb_buffer: *mut u8,
            cb_buffer: u32,
            dw_flags: u32,
        ) -> i32;
    }
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
    let len = u32::try_from(buf.len()).context("random buffer too large")?;
    // SAFETY: `buf` is valid for `len` writable bytes and `h_algorithm` is NULL as required
    // when `BCRYPT_USE_SYSTEM_PREFERRED_RNG` is set.
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            len,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status < 0 {
        bail!("BCryptGenRandom failed (0x{:08x})", status as u32);
    }
    Ok(())
}

/// Generates a PKCE S256 `(code_verifier, code_challenge)` pair (RFC 7636).
pub fn generate_pkce_s256() -> Result<(String, String)> {
    let mut raw = [0u8; 32];
    fill_random_bytes(&mut raw)?;
    let verifier = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
    let challenge = compute_pkce_s256_challenge(&verifier);
    Ok((verifier, challenge))
}

/// Computes `BASE64URL(SHA256(ASCII(verifier)))` per RFC 7636.
pub fn compute_pkce_s256_challenge(verifier: &str) -> String {
    let digest = sha256_bytes(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

/// Generates a 192-bit CSPRNG OAuth `state` nonce.
pub fn generate_state() -> Result<String> {
    let mut raw = [0u8; 24];
    fill_random_bytes(&mut raw)?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// RFC 3986 percent-encoding for query parameters and `application/x-www-form-urlencoded` bodies.
pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub(crate) fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn form_urlencode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Performs RFC 7591 Dynamic Client Registration for a public loopback OAuth client.
pub fn register_dynamic_client(
    transport: &dyn HttpTransport,
    registration_endpoint: &str,
    redirect_uri: &str,
) -> Result<(String, Option<String>)> {
    ensure_private_url(registration_endpoint, "OAuth registration_endpoint")?;
    let payload = serde_json::to_vec(&json!({
        "client_name": "Kestrel",
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none"
    }))?;
    let resp = transport
        .send_raw(
            "POST",
            registration_endpoint,
            &[
                ("Content-Type", "application/json"),
                ("Accept", "application/json"),
            ],
            Some(&payload),
            20,
        )
        .map_err(|e| anyhow::anyhow!("OAuth dynamic client registration failed: {e}"))?;
    if !(200..300).contains(&resp.status) {
        bail!(
            "OAuth dynamic client registration rejected (HTTP {}): {}",
            resp.status,
            excerpt(&resp.body)
        );
    }
    if resp.body.len() > MAX_OAUTH_RESPONSE_BYTES {
        bail!("OAuth registration response too large");
    }
    let val: Value = serde_json::from_slice(&resp.body)
        .context("invalid JSON in OAuth dynamic client registration response")?;
    let client_id = val
        .get("client_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .context("OAuth registration response missing `client_id`")?
        .to_string();
    let client_secret = val
        .get("client_secret")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| {
            crate::secrets::register(s);
            s.to_string()
        });
    Ok((client_id, client_secret))
}

fn resolve_scopes(
    oauth_cfg: Option<&McpOAuthConfig>,
    discovery: &OAuthDiscovery,
) -> Option<String> {
    if let Some(cfg) = oauth_cfg {
        let joined: Vec<&str> = cfg
            .scopes
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if !joined.is_empty() {
            return Some(joined.join(" "));
        }
    }
    if let Some(scope) = discovery
        .challenge
        .as_ref()
        .and_then(|c| c.scope.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(scope.to_string());
    }
    if let Some(prm) = &discovery.protected_resource {
        let joined: Vec<&str> = prm
            .scopes_supported
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if !joined.is_empty() {
            return Some(joined.join(" "));
        }
    }
    None
}

/// Builds the full OAuth 2.1 authorization URL with PKCE S256, state, and RFC 8707 resource.
#[allow(clippy::too_many_arguments)]
pub fn build_authorization_url(
    authorization_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    code_challenge: &str,
    state: &str,
    resource: Option<&str>,
    scope: Option<&str>,
) -> String {
    let mut params: Vec<(&str, &str)> = vec![
        ("response_type", "code"),
        ("client_id", client_id),
        ("redirect_uri", redirect_uri),
        ("code_challenge", code_challenge),
        ("code_challenge_method", "S256"),
        ("state", state),
    ];
    if let Some(res) = resource.filter(|s| !s.is_empty()) {
        params.push(("resource", res));
    }
    if let Some(sc) = scope.filter(|s| !s.is_empty()) {
        params.push(("scope", sc));
    }
    let sep = if authorization_endpoint.contains('?') {
        '&'
    } else {
        '?'
    };
    format!("{authorization_endpoint}{sep}{}", form_urlencode(&params))
}

fn html_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn write_callback_http_response(
    stream: &mut std::net::TcpStream,
    status: &str,
    title: &str,
    message: &str,
) {
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{}</title></head>\
         <body style=\"font-family:system-ui,sans-serif;max-width:34rem;margin:4rem auto;padding:0 1rem\">\
         <h1>{}</h1><p>{}</p></body></html>",
        html_escape(title),
        html_escape(title),
        html_escape(message)
    );
    let resp = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

/// Waits for the OAuth authorization redirect on a bound loopback `TcpListener`.
///
/// Any page in the browser can open this address, so an answer without the right state is refused
/// and the wait goes on.
pub fn wait_for_loopback_callback(
    listener: TcpListener,
    expected_state: &str,
    issuer: Option<&str>,
    timeout: Duration,
) -> Result<String> {
    listener
        .set_nonblocking(true)
        .context("failed configuring OAuth callback listener")?;
    let deadline = Instant::now() + timeout;

    loop {
        if Instant::now() >= deadline {
            bail!(
                "timed out after {}s waiting for OAuth sign-in callback",
                timeout.as_secs()
            );
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

                let mut reader = BufReader::new(stream.try_clone()?.take(64 * 1024));
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() || request_line.is_empty() {
                    continue;
                }
                // Drain request headers cleanly before replying.
                loop {
                    let mut hdr = String::new();
                    match reader.read_line(&mut hdr) {
                        Ok(0) | Err(_) => break,
                        Ok(_) if hdr == "\r\n" || hdr == "\n" => break,
                        Ok(_) => {}
                    }
                }

                let target = request_line.split_whitespace().nth(1).unwrap_or("");
                let (path, query) = target.split_once('?').unwrap_or((target, ""));
                if path != "/callback" {
                    write_callback_http_response(
                        &mut stream,
                        "404 Not Found",
                        "Not found",
                        "Waiting for OAuth callback at /callback.",
                    );
                    continue;
                }

                let mut params = BTreeMap::<String, String>::new();
                for pair in query.split('&') {
                    if pair.is_empty() {
                        continue;
                    }
                    let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                    params.insert(percent_decode(k), percent_decode(v));
                }

                let received_state = params.get("state").map(String::as_str).unwrap_or("");
                if !constant_time_eq(received_state.as_bytes(), expected_state.as_bytes()) {
                    write_callback_http_response(
                        &mut stream,
                        "400 Bad Request",
                        "Invalid OAuth state",
                        "The sign-in state parameter did not match. Kestrel is still waiting for the right page.",
                    );
                    continue;
                }

                // RFC 9207: the answer names the server that gave it.
                if let (Some(from), Some(issuer)) = (params.get("iss"), issuer) {
                    if !same_issuer(from, issuer) {
                        write_callback_http_response(
                            &mut stream,
                            "400 Bad Request",
                            "Wrong server",
                            "This answer came from a server that Kestrel did not ask.",
                        );
                        bail!(
                            "the sign-in was answered by {} instead of {issuer}",
                            excerpt(from.as_bytes())
                        );
                    }
                }

                if let Some(err) = params.get("error") {
                    let desc = params
                        .get("error_description")
                        .map(|d| format!(": {d}"))
                        .unwrap_or_default();
                    let reason = excerpt(format!("{err}{desc}").as_bytes());
                    write_callback_http_response(
                        &mut stream,
                        "400 Bad Request",
                        "Sign-in cancelled or failed",
                        &format!("The authorization server returned an error: {reason}"),
                    );
                    bail!("OAuth authorization failed: {reason}");
                }

                let Some(code) = params.get("code").filter(|c| !c.is_empty()) else {
                    write_callback_http_response(
                        &mut stream,
                        "400 Bad Request",
                        "Missing authorization code",
                        "No authorization code was included in the callback.",
                    );
                    bail!("OAuth callback missing authorization `code`");
                };

                write_callback_http_response(
                    &mut stream,
                    "200 OK",
                    "Signed in to Kestrel",
                    "Authentication succeeded. You can close this tab and return to your terminal.",
                );
                return Ok(code.clone());
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                return Err(e).context("OAuth callback listener failed");
            }
        }
    }
}

#[derive(Deserialize)]
struct TokenEndpointResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    token_type: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

fn parse_token_response(status: u16, body: &[u8]) -> Result<TokenEndpointResponse> {
    if !(200..300).contains(&status) {
        let msg = serde_json::from_slice::<Value>(body)
            .ok()
            .and_then(|v| {
                let err = v.get("error").and_then(|e| e.as_str())?;
                let desc = v
                    .get("error_description")
                    .and_then(|d| d.as_str())
                    .map(|d| format!(": {d}"))
                    .unwrap_or_default();
                Some(excerpt(format!("{err}{desc}").as_bytes()))
            })
            .unwrap_or_else(|| excerpt(body));
        bail!("OAuth token endpoint returned HTTP {status}: {msg}");
    }
    if body.len() > MAX_OAUTH_RESPONSE_BYTES {
        bail!("OAuth token response exceeded size limit");
    }
    let parsed: TokenEndpointResponse =
        serde_json::from_slice(body).context("invalid JSON from OAuth token endpoint")?;
    if parsed.access_token.trim().is_empty() {
        bail!("OAuth token response contained an empty `access_token`");
    }
    if let Some(ref tt) = parsed.token_type {
        if !tt.eq_ignore_ascii_case("bearer") {
            bail!("unsupported OAuth token_type '{tt}' (expected Bearer)");
        }
    }
    Ok(parsed)
}

/// Exchanges an authorization code + PKCE `code_verifier` for an [`OAuthTokenBundle`].
#[allow(clippy::too_many_arguments)]
pub fn exchange_authorization_code(
    transport: &dyn HttpTransport,
    token_endpoint: &str,
    code: &str,
    redirect_uri: &str,
    client_id: &str,
    client_secret: Option<&str>,
    code_verifier: &str,
    resource: Option<&str>,
) -> Result<OAuthTokenBundle> {
    ensure_private_url(token_endpoint, "OAuth token_endpoint")?;
    let mut fields = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("client_id", client_id),
        ("code_verifier", code_verifier),
    ];
    if let Some(secret) = client_secret.filter(|s| !s.is_empty()) {
        fields.push(("client_secret", secret));
    }
    if let Some(res) = resource.filter(|s| !s.is_empty()) {
        fields.push(("resource", res));
    }
    let body = form_urlencode(&fields);
    let resp = transport
        .send_raw(
            "POST",
            token_endpoint,
            &[
                ("Content-Type", "application/x-www-form-urlencoded"),
                ("Accept", "application/json"),
            ],
            Some(body.as_bytes()),
            30,
        )
        .map_err(|e| anyhow::anyhow!("OAuth token exchange failed: {e}"))?;
    let tok = parse_token_response(resp.status, &resp.body)?;
    let expires_at_epoch_secs = tok
        .expires_in
        .map(|secs| now_epoch_secs().saturating_add(secs));
    let bundle = OAuthTokenBundle {
        access_token: tok.access_token,
        refresh_token: tok.refresh_token,
        expires_at_epoch_secs,
        token_type: tok.token_type.or_else(|| Some("Bearer".into())),
        scope: tok.scope,
        token_endpoint: token_endpoint.to_string(),
        client_id: client_id.to_string(),
        client_secret: client_secret.map(|s| s.to_string()),
        resource: resource.map(|s| s.to_string()),
    };
    bundle.register_secrets();
    Ok(bundle)
}

/// Refreshes an [`OAuthTokenBundle`] in place using its `refresh_token` (RFC 6749 §6).
pub fn refresh_access_token(
    transport: &dyn HttpTransport,
    bundle: &mut OAuthTokenBundle,
) -> Result<()> {
    let refresh_token = bundle
        .refresh_token
        .clone()
        .context("OAuth session has no refresh_token")?;
    ensure_private_url(&bundle.token_endpoint, "OAuth token_endpoint")?;

    let mut fields = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token.as_str()),
        ("client_id", bundle.client_id.as_str()),
    ];
    if let Some(ref secret) = bundle.client_secret {
        if !secret.is_empty() {
            fields.push(("client_secret", secret.as_str()));
        }
    }
    if let Some(ref res) = bundle.resource {
        if !res.is_empty() {
            fields.push(("resource", res.as_str()));
        }
    }
    let body = form_urlencode(&fields);
    let resp = transport
        .send_raw(
            "POST",
            &bundle.token_endpoint,
            &[
                ("Content-Type", "application/x-www-form-urlencoded"),
                ("Accept", "application/json"),
            ],
            Some(body.as_bytes()),
            30,
        )
        .map_err(|e| anyhow::anyhow!("OAuth token refresh failed: {e}"))?;
    let tok = parse_token_response(resp.status, &resp.body)?;

    bundle.access_token = tok.access_token;
    if let Some(rotated) = tok.refresh_token.filter(|s| !s.is_empty()) {
        bundle.refresh_token = Some(rotated);
    }
    bundle.expires_at_epoch_secs = tok
        .expires_in
        .map(|secs| now_epoch_secs().saturating_add(secs));
    if let Some(tt) = tok.token_type {
        bundle.token_type = Some(tt);
    }
    if let Some(sc) = tok.scope {
        bundle.scope = Some(sc);
    }
    bundle.register_secrets();
    Ok(())
}

/// Opens a verified HTTPS/loopback URL in the system's default browser.
pub fn open_browser(url: &str) -> Result<()> {
    ensure_private_url(url, "OAuth authorization URL")?;
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("open");
        c.arg(url);
        c
    };
    #[cfg(target_os = "linux")]
    let mut cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };
    #[cfg(target_os = "windows")]
    let mut cmd = {
        // Not `cmd /C start`, which would run what follows an `&` in the URL.
        let mut c = Command::new("rundll32");
        c.args(["url.dll,FileProtocolHandler", url]);
        c
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("could not open the system browser")?;
    Ok(())
}

/// Whether Kestrel has, or can get, the client ID that signing in to this server needs.
pub(crate) fn can_sign_in(server: &McpServerConfig, discovery: &OAuthDiscovery) -> bool {
    let id = server.oauth.as_ref().and_then(|o| o.client_id.as_deref());
    id.is_some_and(|id| !id.trim().is_empty())
        || discovery.auth_server.registration_endpoint.is_some()
}

/// Runs the complete OAuth 2.1 browser PKCE login flow for an HTTP MCP server.
///
/// `on_auth_url` receives the constructed authorization URL right before Kestrel blocks waiting
/// on the loopback callback listener (production prints the URL and optionally launches the
/// browser; tests can simulate the browser redirect directly).
pub fn run_oauth_login_with_handler<F>(
    transport: &dyn HttpTransport,
    server: &McpServerConfig,
    server_url: &str,
    discovery: &OAuthDiscovery,
    opts: &OAuthLoginOptions,
    on_auth_url: F,
) -> Result<OAuthTokenBundle>
where
    F: FnOnce(&str) -> Result<()>,
{
    ensure_private_url(server_url, "MCP server URL")?;
    let port = server
        .oauth
        .as_ref()
        .and_then(|o| o.redirect_port)
        .unwrap_or(0);
    let listener = TcpListener::bind(("127.0.0.1", port)).with_context(|| {
        format!("failed binding loopback OAuth callback listener on 127.0.0.1:{port}")
    })?;
    let bound_port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{bound_port}/callback");

    // Resolve client_id (+ optional client_secret): config override first, then RFC 7591 DCR.
    let (client_id, client_secret) = if let Some(cid) = server
        .oauth
        .as_ref()
        .and_then(|o| o.client_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let secret = match server
            .oauth
            .as_ref()
            .and_then(|o| o.client_secret_env.as_deref())
        {
            Some(env_name) => {
                let val = get_env_var(env_name)
                    .with_context(|| format!("OAuth client_secret_env '{env_name}' is not set"))?;
                crate::secrets::register(&val);
                Some(val)
            }
            None => None,
        };
        (cid.to_string(), secret)
    } else if let Some(ref reg_url) = discovery.auth_server.registration_endpoint {
        register_dynamic_client(transport, reg_url, &redirect_uri)?
    } else {
        bail!(
            "OAuth server for '{}' does not support Dynamic Client Registration (RFC 7591). \
             Add `oauth = {{ client_id = \"...\" }}` under `[[mcp_servers]]` in kestrel.toml",
            server.name
        );
    };

    let (code_verifier, code_challenge) = generate_pkce_s256()?;
    let state = generate_state()?;
    let scope = resolve_scopes(server.oauth.as_ref(), discovery);
    let auth_url = build_authorization_url(
        &discovery.auth_server.authorization_endpoint,
        &client_id,
        &redirect_uri,
        &code_challenge,
        &state,
        Some(&discovery.resource),
        scope.as_deref(),
    );

    on_auth_url(&auth_url)?;
    let code = wait_for_loopback_callback(
        listener,
        &state,
        discovery.auth_server.issuer.as_deref(),
        opts.callback_timeout,
    )?;

    exchange_authorization_code(
        transport,
        &discovery.auth_server.token_endpoint,
        &code,
        &redirect_uri,
        &client_id,
        client_secret.as_deref(),
        &code_verifier,
        Some(&discovery.resource),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_www_authenticate_bearer_with_resource_metadata_and_scope() {
        let headers = vec![(
            "WWW-Authenticate".to_string(),
            r#"Bearer realm="mcp", resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource", scope="read:issues write:issues""#
                .to_string(),
        )];
        let parsed = parse_www_authenticate_bearer(&headers).expect("should parse Bearer");
        assert_eq!(
            parsed.resource_metadata.as_deref(),
            Some("https://mcp.example.com/.well-known/oauth-protected-resource")
        );
        assert_eq!(parsed.scope.as_deref(), Some("read:issues write:issues"));
    }

    #[test]
    fn parses_multiple_challenges_on_single_header() {
        let headers = vec![(
            "www-authenticate".to_string(),
            r#"Basic realm="other", Bearer resource_metadata="https://auth.example.com/prm""#
                .to_string(),
        )];
        let parsed = parse_www_authenticate_bearer(&headers).expect("should find Bearer");
        assert_eq!(
            parsed.resource_metadata.as_deref(),
            Some("https://auth.example.com/prm")
        );
    }

    #[test]
    fn pkce_s256_matches_rfc7636_test_vector() {
        // RFC 7636 Appendix B test vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(compute_pkce_s256_challenge(verifier), expected);
    }

    #[test]
    fn bundle_expiry_uses_refresh_margin() {
        let b = OAuthTokenBundle {
            access_token: "tok".into(),
            refresh_token: Some("ref".into()),
            expires_at_epoch_secs: Some(1000),
            token_type: Some("Bearer".into()),
            scope: None,
            token_endpoint: "https://auth.example.com/token".into(),
            client_id: "cid".into(),
            client_secret: None,
            resource: None,
        };
        assert!(!b.is_expired_or_expiring(900, 60));
        assert!(b.is_expired_or_expiring(940, 60));
        assert!(b.is_expired_or_expiring(1001, 60));
    }

    #[test]
    fn authorization_url_includes_pkce_state_and_resource() {
        let url = build_authorization_url(
            "https://auth.example.com/authorize",
            "client-123",
            "http://127.0.0.1:4321/callback",
            "challenge_abc",
            "state_xyz",
            Some("https://mcp.example.com/mcp"),
            Some("mcp:read mcp:write"),
        );
        assert!(url.starts_with("https://auth.example.com/authorize?"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains("code_challenge=challenge_abc"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("state=state_xyz"));
        assert!(url.contains("resource=https%3A%2F%2Fmcp.example.com%2Fmcp"));
        assert!(url.contains("scope=mcp%3Aread%20mcp%3Awrite"));
    }

    #[test]
    fn a_browser_sign_in_needs_a_client_id_from_somewhere() {
        let mut found: OAuthDiscovery = OAuthDiscovery {
            resource: "https://mcp.test".into(),
            challenge: None,
            protected_resource: None,
            auth_server: serde_json::from_value(json!({
                "authorization_endpoint": "https://auth.test/go",
                "token_endpoint": "https://auth.test/token",
            }))
            .unwrap(),
        };
        let mut server = McpServerConfig::default();
        assert!(!can_sign_in(&server, &found));
        server.oauth = Some(McpOAuthConfig {
            client_id: Some("me".into()),
            ..Default::default()
        });
        assert!(can_sign_in(&server, &found));
        server.oauth = None;
        found.auth_server.registration_endpoint = Some("https://auth.test/register".into());
        assert!(can_sign_in(&server, &found));
    }
}
