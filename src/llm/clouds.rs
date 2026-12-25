//! Models in a company's own cloud account: Amazon Bedrock, Google Vertex AI and Microsoft Azure.
//!
//! They offer models of other companies, each in the format of the company that made it. Only the
//! address, the sign-in and a few names differ, which is what this module is about. Without a key,
//! it uses the sign-in of the cloud's own program, such as `gcloud`, and only for addresses of
//! that cloud.

use super::capabilities::{claude_version, ModelSpec, ProviderKind};
use super::transport::{HttpTransport, LlmError};
use super::{effective_base_url, is_coding_suitable_model, own_env_var, RemoteModelInfo};
use base64::Engine;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// How long to use a token before asking the program again, which renews it when needed.
const TOKEN_LIFE: Duration = Duration::from_secs(600);
/// Signing in can take a while the first time.
const PROGRAM_TIMEOUT: Duration = Duration::from_secs(60);

fn setting(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| own_env_var(name))
}

/// Whether it can be a part of an address without changing where that leads.
fn is_name(text: &str) -> bool {
    let ok = |c: char| c.is_ascii_alphanumeric() || c == '-';
    !text.is_empty() && text.chars().all(ok)
}

/// What to set so that Kestrel knows where the cloud's models are.
pub(crate) fn what_to_set(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::Bedrock => "AWS_REGION, such as us-east-1",
        ProviderKind::Azure => {
            "AZURE_OPENAI_ENDPOINT, such as https://my-resource.openai.azure.com"
        }
        _ => "GOOGLE_CLOUD_PROJECT, the ID of your project",
    }
}

pub(crate) fn address_missing(provider: ProviderKind) -> LlmError {
    LlmError::AuthMissing(format!(
        "{provider} is not set up yet. Set {}",
        what_to_set(provider)
    ))
}

/// Where the user's models are, from the variables that the clouds' own programs use too.
pub(super) fn address(provider: ProviderKind) -> Option<String> {
    match provider {
        ProviderKind::Bedrock => {
            let region = setting(&["AWS_REGION", "AWS_DEFAULT_REGION"]).filter(|r| is_name(r))?;
            Some(format!("https://bedrock-runtime.{region}.amazonaws.com"))
        }
        ProviderKind::Vertex => {
            let Some(project) = setting(&["GOOGLE_CLOUD_PROJECT"]) else {
                // Enough for an API key.
                return setting(provider.env_api_key_vars())
                    .map(|_| "https://aiplatform.googleapis.com/v1".into());
            };
            let place = setting(&["GOOGLE_CLOUD_LOCATION"]).unwrap_or_else(|| "global".into());
            // Older projects are called `example.com:project`.
            if !is_name(&place) || !project.split(['.', ':']).all(is_name) {
                return None;
            }
            let host = match place.as_str() {
                "global" => "aiplatform.googleapis.com".to_string(),
                "us" | "eu" => format!("aiplatform.{place}.rep.googleapis.com"),
                _ => format!("{place}-aiplatform.googleapis.com"),
            };
            Some(format!(
                "https://{host}/v1/projects/{project}/locations/{place}"
            ))
        }
        ProviderKind::Azure => setting(&["AZURE_OPENAI_ENDPOINT", "AZURE_OPENAI_BASE_URL"])
            .or_else(|| {
                let name = setting(&["AZURE_RESOURCE_NAME", "ANTHROPIC_FOUNDRY_RESOURCE"]);
                Some(format!(
                    "https://{}.openai.azure.com",
                    name.filter(|n| is_name(n))?
                ))
            }),
        _ => None,
    }
}

/// The part of an address that all models share. Azure shows people the addresses of single models
/// and formats, which they copy.
pub(super) fn tidy(provider: ProviderKind, address: String) -> String {
    let address = address.trim_end_matches('/');
    if provider != ProviderKind::Azure {
        return address.to_string();
    }
    if is_own_address(provider, address) {
        let host = address["https://".len()..].split('/').next();
        return format!("https://{}", host.unwrap_or_default());
    }
    address.trim_end_matches("/openai/v1").to_string()
}

/// Whether the address belongs to the cloud itself. Others, such as a company's gateway, never get
/// the user's sign-in.
fn is_own_address(provider: ProviderKind, address: &str) -> bool {
    let Some(rest) = address.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let within = |start: &str, end: &str| {
        let middle = host
            .strip_prefix(start)
            .and_then(|rest| rest.strip_suffix(end));
        middle.is_some_and(is_name)
    };
    match provider {
        ProviderKind::Bedrock => {
            within("bedrock-runtime.", ".amazonaws.com") || within("bedrock-mantle.", ".api.aws")
        }
        ProviderKind::Vertex => {
            host == "aiplatform.googleapis.com"
                || within("", "-aiplatform.googleapis.com")
                || within("aiplatform.", ".rep.googleapis.com")
        }
        ProviderKind::Azure => [".openai", ".services.ai", ".cognitiveservices"]
            .iter()
            .any(|kind| within("", &format!("{kind}.azure.com"))),
        _ => false,
    }
}

/// The address for requests in the format of the company that made the model.
fn address_for(spec: &ModelSpec, address: &str) -> String {
    let path = match (spec.provider, spec.original().provider) {
        (ProviderKind::Vertex, ProviderKind::Anthropic) => "publishers/anthropic",
        (ProviderKind::Vertex, ProviderKind::Gemini) => "publishers/google",
        (ProviderKind::Vertex, _) => "endpoints/openapi",
        (ProviderKind::Azure, ProviderKind::Anthropic) => {
            let address = address.replace(".openai.azure.com", ".services.ai.azure.com");
            return format!("{address}/anthropic/v1");
        }
        (_, ProviderKind::Anthropic) => "anthropic/v1",
        (ProviderKind::Bedrock, ProviderKind::OpenAiCompatible)
            if address.contains("//bedrock-mantle.") =>
        {
            "v1"
        }
        _ => "openai/v1",
    };
    format!("{address}/{path}")
}

/// What Claude costs more where requests stay in one region, compared to the list price.
pub(super) fn surcharge(spec: &ModelSpec, address: &str) -> f64 {
    let is_regional = spec.provider == ProviderKind::Vertex
        && address.contains("/locations/")
        && !address.contains("/locations/global");
    let is_newer = claude_version(&spec.model).is_some_and(|(_, a, b)| (a, b) >= (4, 5));
    match is_regional && is_newer {
        true => 1.1,
        false => 1.0,
    }
}

/// The program that knows the user's sign-in, and how to sign in with it.
pub(super) fn program(provider: ProviderKind) -> (&'static str, &'static str) {
    match provider {
        ProviderKind::Bedrock => ("aws", "aws sso login"),
        ProviderKind::Azure => ("az", "az login"),
        _ => ("gcloud", "gcloud auth login"),
    }
}

fn find_program(name: &str) -> Option<std::path::PathBuf> {
    let names = match cfg!(windows) {
        true => vec![format!("{name}.exe"), format!("{name}.cmd")],
        false => vec![name.to_string()],
    };
    let folders = std::env::var_os("PATH")?;
    std::env::split_paths(&folders)
        .filter(|folder| folder.is_absolute())
        .flat_map(|folder| names.iter().map(move |name| folder.join(name)))
        .find(|path| path.is_file())
}

/// Keys of AWS that are in the environment, as in most build systems.
fn aws_keys() -> Option<AwsKeys> {
    Some(AwsKeys {
        id: own_env_var("AWS_ACCESS_KEY_ID")?,
        secret: own_env_var("AWS_SECRET_ACCESS_KEY")?,
        session: own_env_var("AWS_SESSION_TOKEN"),
    })
}

/// Where a sign-in for this address could come from, without trying it.
pub(crate) fn sign_in(provider: ProviderKind, address: &str) -> Option<String> {
    if !is_own_address(provider, address)
        || (provider == ProviderKind::Vertex && !address.contains("/projects/"))
    {
        return None;
    }
    if provider == ProviderKind::Bedrock && aws_keys().is_some() {
        return Some("AWS_ACCESS_KEY_ID in the environment".into());
    }
    let (name, _) = program(provider);
    find_program(name).map(|_| format!("your sign-in with `{name}`"))
}

/// Whether [`sign_in`] gave this, so that it is not a key.
pub(super) fn is_sign_in(source: &str) -> bool {
    source.starts_with("your sign-in")
}

/// What to do when neither a key nor a sign-in works.
pub(crate) fn how_to_sign_in(provider: ProviderKind) -> String {
    let (name, command) = program(provider);
    format!(
        "Sign in with `{command}`, which needs the program `{name}`, or set {}",
        provider.env_api_key_vars()[0]
    )
}

struct AwsKeys {
    id: String,
    secret: String,
    session: Option<String>,
}

/// Asks the cloud's program for a token.
fn new_token(provider: ProviderKind, address: &str) -> Result<String, LlmError> {
    let missing =
        |why: String| LlmError::AuthMissing(format!("{why}. {}", how_to_sign_in(provider)));
    let ask = |args: &[&str]| -> Result<String, LlmError> {
        let (name, _) = program(provider);
        let path = find_program(name)
            .ok_or_else(|| missing(format!("there is no key or sign-in for {provider}")))?;
        let mut cmd = Command::new(path);
        // Not in the project, whose files could change what the program does.
        cmd.args(args)
            .current_dir(dirs::home_dir().unwrap_or_else(std::env::temp_dir));
        if let Some(profile) = own_env_var("AWS_PROFILE") {
            cmd.env("AWS_PROFILE", profile);
        }
        let run = crate::process::run_captured(cmd, None, PROGRAM_TIMEOUT)
            .map_err(|e| missing(format!("`{name}` does not start: {e}")))?;
        if run.stopped {
            return Err(LlmError::Transport("the user stopped the turn".into()));
        }
        let answer = run.stdout.trim();
        if !run.success() || answer.is_empty() {
            let mut lines = run.stderr.lines().rev().map(str::trim);
            let why = lines.find(|line| !line.is_empty()).unwrap_or("no answer");
            let why: String = why.chars().filter(|c| !c.is_control()).take(300).collect();
            return Err(missing(format!("`{name}` gave no sign-in ({why})")));
        }
        Ok(answer.to_string())
    };
    match provider {
        ProviderKind::Bedrock => {
            let keys = match aws_keys() {
                Some(keys) => keys,
                None => {
                    let raw = ask(&["configure", "export-credentials", "--format", "process"])?;
                    let answer: Value = serde_json::from_str(&raw).unwrap_or_default();
                    let field = |name: &str| Some(answer[name].as_str()?.to_string());
                    let unreadable = || missing("`aws` gave no keys".into());
                    AwsKeys {
                        id: field("AccessKeyId").ok_or_else(unreadable)?,
                        secret: field("SecretAccessKey").ok_or_else(unreadable)?,
                        session: field("SessionToken"),
                    }
                }
            };
            crate::secrets::register(&keys.secret);
            let region = address.split('.').nth(1).unwrap_or_default();
            let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
            Ok(bedrock_token(
                &keys,
                region,
                now.unwrap_or_default().as_secs(),
            ))
        }
        ProviderKind::Azure => ask(&[
            "account",
            "get-access-token",
            "--resource",
            "https://ai.azure.com",
            "--query",
            "accessToken",
            "-o",
            "tsv",
        ]),
        _ => ask(&["auth", "print-access-token"]).or_else(|first| {
            // The other sign-in of Google, for programs.
            ask(&["auth", "application-default", "print-access-token"]).map_err(|_| first)
        }),
    }
}

fn hash(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// HMAC with SHA-256, as in RFC 2104.
fn hmac(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    match key.len() > block.len() {
        true => block[..32].copy_from_slice(&hash(key)),
        false => block[..key.len()].copy_from_slice(key),
    }
    let with = |pad: u8, message: &[u8]| {
        let mut data: Vec<u8> = block.iter().map(|b| b ^ pad).collect();
        data.extend_from_slice(message);
        hash(&data)
    };
    with(0x5c, &with(0x36, message))
}

fn percent_encoded(text: &str) -> String {
    let encode = |b: u8| match b {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
            char::from(b).to_string()
        }
        _ => format!("%{b:02X}"),
    };
    text.bytes().map(encode).collect()
}

/// What AWS calls a presigned request: one that whoever has the address can make for a while.
struct Presigned<'a> {
    method: &'a str,
    host: &'a str,
    path: &'a str,
    /// Such as `("Action", "…")`, sorted, and before `X-Amz-…`.
    query: &'a [(&'a str, &'a str)],
    region: &'a str,
    service: &'a str,
    payload_hash: &'a str,
    /// Seconds since 1970.
    time: u64,
    valid_for: u64,
}

impl Presigned<'_> {
    /// The address without `https://`.
    fn address(&self, keys: &AwsKeys) -> String {
        let time = crate::acp::iso_time(self.time).replace(['-', ':'], "");
        let day = &time[..8];
        let scope = format!("{day}/{}/{}/aws4_request", self.region, self.service);
        let credential = format!("{}/{scope}", keys.id);
        let valid_for = self.valid_for.to_string();
        let mut query = self.query.to_vec();
        query.extend([
            ("X-Amz-Algorithm", "AWS4-HMAC-SHA256"),
            ("X-Amz-Credential", &credential),
            ("X-Amz-Date", &time),
            ("X-Amz-Expires", &valid_for),
        ]);
        if let Some(session) = &keys.session {
            query.push(("X-Amz-Security-Token", session));
        }
        query.push(("X-Amz-SignedHeaders", "host"));
        let query: Vec<String> = query
            .iter()
            .map(|(name, value)| format!("{name}={}", percent_encoded(value)))
            .collect();
        let query = query.join("&");
        let request = format!(
            "{}\n{}\n{query}\nhost:{}\n\nhost\n{}",
            self.method, self.path, self.host, self.payload_hash
        );
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{time}\n{scope}\n{}",
            hex(&hash(request.as_bytes()))
        );
        let mut key = hmac(format!("AWS4{}", keys.secret).as_bytes(), day.as_bytes());
        for part in [self.region, self.service, "aws4_request"] {
            key = hmac(&key, part.as_bytes());
        }
        let signature = hex(&hmac(&key, to_sign.as_bytes()));
        format!(
            "{}{}?{query}&X-Amz-Signature={signature}",
            self.host, self.path
        )
    }
}

/// A key for Bedrock that lasts as long as the sign-in, but at most 12 hours. The same as in
/// <https://github.com/aws/aws-bedrock-token-generator-python>.
fn bedrock_token(keys: &AwsKeys, region: &str, time: u64) -> String {
    let request = Presigned {
        method: "POST",
        host: "bedrock.amazonaws.com",
        path: "/",
        query: &[("Action", "CallWithBearerToken")],
        region,
        service: "bedrock",
        payload_hash: &hex(&hash(b"")),
        time,
        valid_for: 43_200,
    };
    let address = format!("{}&Version=1", request.address(keys));
    let encoded = base64::engine::general_purpose::STANDARD.encode(address);
    format!("bedrock-api-key-{encoded}")
}

/// Tokens by the address they are for. All clients share them, as each can take a second to get.
static TOKENS: Mutex<BTreeMap<String, (String, Instant)>> = Mutex::new(BTreeMap::new());

/// Adds the user's key or sign-in to every request.
pub(super) struct SignedIn {
    provider: ProviderKind,
    address: String,
    key: Option<String>,
    inner: Arc<dyn HttpTransport>,
}

impl SignedIn {
    /// The header with the key or token, and whether that is one from before.
    fn header(&self) -> Result<(&'static str, String, bool), LlmError> {
        if let Some(key) = &self.key {
            // A key can also be a token that the user got elsewhere.
            let is_token = key.starts_with("ya29.") || key.starts_with("eyJ");
            return Ok(match self.provider {
                ProviderKind::Azure if !is_token => ("api-key", key.clone(), false),
                ProviderKind::Vertex if !is_token => ("x-goog-api-key", key.clone(), false),
                _ => ("Authorization", format!("Bearer {key}"), false),
            });
        }
        if self.address.is_empty() {
            return Err(address_missing(self.provider));
        }
        if sign_in(self.provider, &self.address).is_none() {
            return Err(LlmError::AuthMissing(format!(
                "there is no key or sign-in for {}. {}",
                self.provider,
                how_to_sign_in(self.provider)
            )));
        }
        // Held while the program runs, so that subagents do not all start one.
        let mut tokens = TOKENS.lock().unwrap();
        let known = tokens.get(&self.address);
        if let Some((token, _)) = known.filter(|(_, since)| since.elapsed() < TOKEN_LIFE) {
            return Ok(("Authorization", format!("Bearer {token}"), true));
        }
        let token = new_token(self.provider, &self.address)?;
        crate::secrets::register(&token);
        let header = format!("Bearer {token}");
        tokens.insert(self.address.clone(), (token, Instant::now()));
        Ok(("Authorization", header, false))
    }
}

impl HttpTransport for SignedIn {
    fn send_stream(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        if self.address.is_empty() {
            return Err(address_missing(self.provider));
        }
        let is_model = url.contains("/publishers/anthropic/models/claude")
            || url.contains("/endpoints/openapi");
        if is_model && !url.contains("/projects/") && is_own_address(self.provider, url) {
            return Err(LlmError::AuthMissing(
                "at Vertex AI, an API key only works for Gemini. Remove VERTEX_API_KEY, set \
                 GOOGLE_CLOUD_PROJECT, and sign in with `gcloud auth login`"
                    .into(),
            ));
        }
        loop {
            let (name, value, is_old) = self.header()?;
            // The clients leave the value of their own header for the key empty.
            let own = headers
                .iter()
                .filter(|(_, v)| !v.is_empty() && *v != "Bearer ");
            let headers: Vec<(&str, &str)> = own.copied().chain([(name, value.as_str())]).collect();
            let sent = self
                .inner
                .send_stream(method, url, &headers, body, timeout_secs, on_chunk);
            match sent {
                // The token may have run out, or been taken back.
                Err(LlmError::HttpStatus {
                    status: 401 | 403, ..
                }) if is_old => {
                    TOKENS.lock().unwrap().remove(&self.address);
                }
                sent => return sent,
            }
        }
    }
}

/// How to reach a model: the address for its format, and a connection that adds the sign-in.
pub(super) fn connect(
    spec: &ModelSpec,
    address: &str,
    key: Option<String>,
    inner: Arc<dyn HttpTransport>,
) -> (String, Arc<dyn HttpTransport>) {
    let mut address = address.to_string();
    let is_api_key = key.as_ref().is_some_and(|key| !key.starts_with("ya29."));
    if spec.provider == ProviderKind::Vertex
        && is_api_key
        && is_own_address(spec.provider, &address)
    {
        // An API key belongs to a project already, and is refused at the address of one.
        address = "https://aiplatform.googleapis.com/v1".into();
    }
    let place = address_for(spec, &address);
    let connection = SignedIn {
        provider: spec.provider,
        address,
        key,
        inner,
    };
    (place, Arc::new(connection))
}

/// The models that the cloud offers in the user's region. Azure lists those that can be deployed.
pub(super) fn list_models(
    provider: ProviderKind,
    base_url: Option<&str>,
    key: Option<String>,
    inner: Arc<dyn HttpTransport>,
) -> Result<Vec<RemoteModelInfo>, LlmError> {
    let address = effective_base_url(provider, base_url);
    if address.is_empty() {
        return Err(address_missing(provider));
    }
    let spec = ModelSpec::parse(&format!("{provider}/any"));
    let (place, connection) = connect(&spec, &address, key, inner);
    let project = address.split("/projects/").nth(1).unwrap_or_default();
    let project = project.split('/').next().unwrap_or_default();
    let get = |url: &str| -> Result<Value, LlmError> {
        let headers = [("x-goog-user-project", project)];
        let answer = connection.send("GET", url, &headers, None, 30)?;
        serde_json::from_slice(&answer.body)
            .map_err(|e| LlmError::Parse(format!("invalid list of models from {provider}: {e}")))
    };
    let mut found: Vec<(String, Option<String>, bool)> = Vec::new();
    let mut add = |list: &Value, id: &str, name: &str| {
        for item in list.as_array().into_iter().flatten() {
            let is_old = item["modelLifecycle"]["status"] == "LEGACY";
            let cannot_chat = item["capabilities"]["chat_completion"] == false;
            if let Some(id) = item[id].as_str() {
                let id = id.rsplit("/models/").next().unwrap_or(id).to_string();
                let name = item[name].as_str().map(str::to_string);
                found.push((id, name, !is_old && !cannot_chat));
            }
        }
    };
    match provider {
        ProviderKind::Bedrock if address.contains("//bedrock-runtime.") => {
            let address = address.replace("//bedrock-runtime.", "//bedrock.");
            let kind = "byInferenceType=ON_DEMAND&byOutputModality=TEXT";
            let across_regions = "type=SYSTEM_DEFINED&maxResults=1000";
            let list = get(&format!("{address}/inference-profiles?{across_regions}"))?;
            add(
                &list["inferenceProfileSummaries"],
                "inferenceProfileId",
                "inferenceProfileName",
            );
            let list = get(&format!("{address}/foundation-models?{kind}"))?;
            add(&list["modelSummaries"], "modelId", "modelName");
        }
        ProviderKind::Vertex => {
            let companies = match place.contains("/projects/") {
                true => vec!["anthropic", "google"],
                false => vec!["google"],
            };
            let host = address.split("/v1").next().unwrap_or(&address);
            for company in companies {
                let list = format!("{host}/v1beta1/publishers/{company}/models?pageSize=200");
                let mut page = String::new();
                // More pages than there are models, in case that the last one never comes.
                for _ in 0..20 {
                    let answer = get(&format!("{list}{page}"))?;
                    add(&answer["publisherModels"], "name", "");
                    match answer["nextPageToken"].as_str() {
                        Some(next) if !next.is_empty() => {
                            page = format!("&pageToken={}", percent_encoded(next));
                        }
                        _ => break,
                    }
                }
            }
            found.retain(|(id, ..)| id.starts_with("claude-") || id.starts_with("gemini-"));
        }
        _ => {
            let list = get(&format!("{place}/models"))?;
            add(&list["data"], "id", "");
        }
    }
    found.sort();
    found.dedup_by(|a, b| a.0 == b.0);
    let models = found.into_iter().map(|(id, display_name, is_usable)| {
        let spec = ModelSpec::parse(&format!("{provider}/{id}"));
        RemoteModelInfo {
            coding_suitable: is_usable && is_coding_suitable_model(&id, display_name.as_deref()),
            spec: spec.canonical_id(),
            id,
            provider,
            display_name,
            context_window: None,
        }
    });
    Ok(models.collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_signed_as_aws_describes() {
        // The example in Amazon's documentation on signing with query parameters.
        let keys = AwsKeys {
            id: "AKIAIOSFODNN7EXAMPLE".into(),
            secret: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            session: None,
        };
        let request = Presigned {
            method: "GET",
            host: "examplebucket.s3.amazonaws.com",
            path: "/test.txt",
            query: &[],
            region: "us-east-1",
            service: "s3",
            payload_hash: "UNSIGNED-PAYLOAD",
            time: 1_369_353_600,
            valid_for: 86_400,
        };
        let address = request.address(&keys);
        assert!(address.contains("X-Amz-Date=20130524T000000Z"), "{address}");
        assert!(
            address.ends_with("aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"),
            "{address}"
        );
        // From RFC 4231.
        let long = hmac(
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First",
        );
        assert!(hex(&long).starts_with("60e431591ee0b67f0d8a26aacbf5b77f"));
    }

    #[test]
    fn a_token_for_bedrock_is_a_signed_request() {
        let keys = AwsKeys {
            id: "AKIDEXAMPLE".into(),
            secret: "secret".into(),
            session: Some("a/b+c=".into()),
        };
        let token = bedrock_token(&keys, "eu-west-1", 1_798_227_063);
        let raw = token.strip_prefix("bedrock-api-key-").unwrap();
        let raw = base64::engine::general_purpose::STANDARD
            .decode(raw)
            .unwrap();
        let raw = String::from_utf8(raw).unwrap();
        let start =
            "bedrock.amazonaws.com/?Action=CallWithBearerToken&X-Amz-Algorithm=AWS4-HMAC-SHA256\
                     &X-Amz-Credential=AKIDEXAMPLE%2F20261225%2Feu-west-1%2Fbedrock%2Faws4_request\
                     &X-Amz-Date=20261225T";
        assert!(raw.starts_with(start), "{raw}");
        assert!(raw.contains("&X-Amz-Expires=43200&X-Amz-Security-Token=a%2Fb%2Bc%3D&"));
        assert!(raw.ends_with("&Version=1"));
    }

    #[test]
    fn only_addresses_of_the_cloud_get_the_sign_in() {
        use ProviderKind::{Azure, Bedrock, Vertex};
        for (provider, address) in [
            (Bedrock, "https://bedrock-runtime.eu-west-1.amazonaws.com"),
            (Bedrock, "https://bedrock-mantle.us-east-1.api.aws"),
            (Vertex, "https://aiplatform.googleapis.com/v1/projects/p"),
            (Vertex, "https://us-east5-aiplatform.googleapis.com/v1"),
            (Vertex, "https://aiplatform.eu.rep.googleapis.com/v1"),
            (Azure, "https://my-1.openai.azure.com"),
            (Azure, "https://my-1.services.ai.azure.com/anthropic"),
        ] {
            assert!(is_own_address(provider, address), "{address}");
        }
        for (provider, address) in [
            (Bedrock, "http://bedrock-runtime.eu-west-1.amazonaws.com"),
            (Bedrock, "https://bedrock-runtime.evil.com/.amazonaws.com"),
            (Bedrock, "https://bedrock-runtime.a.evil.amazonaws.com"),
            (Vertex, "https://aiplatform.googleapis.com.evil.com/v1"),
            (Vertex, "https://x@evil.com#-aiplatform.googleapis.com"),
            (Azure, "https://evil.com/?.openai.azure.com"),
            (Azure, "https://user@evil.openai.azure.com"),
            (Azure, "https://my-1.openai.azure.com:444"),
            (ProviderKind::OpenAi, "https://my-1.openai.azure.com"),
        ] {
            assert!(!is_own_address(provider, address), "{address}");
        }
    }

    #[test]
    fn each_format_has_its_address() {
        let of = |spec: &str, address: &str| {
            let spec = ModelSpec::parse(spec);
            address_for(&spec, &tidy(spec.provider, address.to_string()))
        };
        let aws = "https://bedrock-runtime.us-east-1.amazonaws.com";
        let google = "https://aiplatform.googleapis.com/v1/projects/p/locations/global";
        let azure = "https://r.openai.azure.com/openai/v1/responses";
        for (spec, address, place) in [
            (
                "bedrock/global.anthropic.claude-opus-5-6",
                aws,
                format!("{aws}/anthropic/v1"),
            ),
            (
                "bedrock/us.openai.gpt-6.3-astra",
                aws,
                format!("{aws}/openai/v1"),
            ),
            (
                "bedrock/openai.gpt-oss-120b",
                "https://bedrock-mantle.us-east-1.api.aws/",
                "https://bedrock-mantle.us-east-1.api.aws/v1".into(),
            ),
            (
                "vertex/claude-opus-5-6",
                google,
                format!("{google}/publishers/anthropic"),
            ),
            (
                "vertex/gemini-4-neon",
                google,
                format!("{google}/publishers/google"),
            ),
            (
                "vertex/openai/gpt-oss-120b-maas",
                google,
                format!("{google}/endpoints/openapi"),
            ),
            (
                "azure/gpt-6.2-sol@prod",
                azure,
                "https://r.openai.azure.com/openai/v1".into(),
            ),
            (
                "azure/claude-opus-5-6",
                azure,
                "https://r.services.ai.azure.com/anthropic/v1".into(),
            ),
            (
                "azure/claude-opus-5-6",
                "https://gateway.example/ai/",
                "https://gateway.example/ai/anthropic/v1".into(),
            ),
        ] {
            assert_eq!(of(spec, address), place, "{spec}");
        }
    }
}
