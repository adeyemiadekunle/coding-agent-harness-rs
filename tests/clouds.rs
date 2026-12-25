//! Models in the user's account at Amazon, Google and Microsoft.
#![cfg(unix)]

use kestrel::llm::capabilities::{estimate_cost_usd, ModelCapabilities, ModelSpec, ProviderKind};
use kestrel::llm::transport::{classify_http_error, HttpTransport, LlmError};
use kestrel::llm::types::{CompletionRequest, Message, TokenUsage};
use kestrel::llm::{list_provider_models, ClientOptions, LlmClient};
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

/// A folder with stand-ins for `gcloud`, `az` and `aws`, which note how they were started.
fn setup() -> &'static PathBuf {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let home = tempfile::TempDir::new().unwrap().keep();
        for (name, answer) in [
            ("gcloud", r#"echo "ya29.token-$(grep -c '^gcloud' "$HOME/started")""#),
            ("az", r#"echo "eyJ-azure-token-$(grep -c '^az' "$HOME/started")""#),
            (
                "aws",
                r#"echo '{"Version": 1, "AccessKeyId": "AKIDEXAMPLE", "SecretAccessKey": "secret-of-aws-1234", "SessionToken": "s"}'"#,
            ),
        ] {
            let path = home.join(name);
            let script = format!("#!/bin/sh\necho \"{name} $* in $PWD\" >> \"$HOME/started\"\n{answer}\n");
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = format!("{}:/usr/bin:/bin", home.display());
        for name in [
            "AWS_ACCESS_KEY_ID",
            "AWS_BEARER_TOKEN_BEDROCK",
            "VERTEX_API_KEY",
            "AZURE_OPENAI_API_KEY",
            "AZURE_API_KEY",
            "ANTHROPIC_FOUNDRY_API_KEY",
            "GOOGLE_CLOUD_LOCATION",
        ] {
            std::env::remove_var(name);
        }
        for (name, value) in [
            ("PATH", path.as_str()),
            ("HOME", home.to_str().unwrap()),
            ("XDG_CONFIG_HOME", home.to_str().unwrap()),
            ("KESTREL_CREDENTIAL_STORE", "file"),
            ("AWS_REGION", "eu-west-1"),
            ("GOOGLE_CLOUD_PROJECT", "my-project"),
            ("AZURE_OPENAI_ENDPOINT", "https://ours.openai.azure.com/openai/v1/"),
        ] {
            std::env::set_var(name, value);
        }
        home
    })
}

struct Sent {
    url: String,
    headers: Vec<(String, String)>,
    body: Value,
}

impl Sent {
    fn header(&self, name: &str) -> Option<&str> {
        let mut all = self
            .headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name));
        let found = all.next().map(|(_, value)| value.as_str());
        assert!(all.next().is_none(), "{name} was sent twice");
        found
    }
}

/// Answers with what it was given, and keeps what was sent.
#[derive(Default)]
struct Server {
    answers: Mutex<Vec<(u16, Value)>>,
    sent: Mutex<Vec<Sent>>,
}

impl HttpTransport for Server {
    fn send_stream(
        &self,
        _method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        _timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        let headers = headers.iter().map(|(k, v)| (k.to_string(), v.to_string()));
        self.sent.lock().unwrap().push(Sent {
            url: url.into(),
            headers: headers.collect(),
            body: body.map_or(Value::Null, |b| serde_json::from_slice(b).unwrap()),
        });
        let (status, answer) = self.answers.lock().unwrap().remove(0);
        if status >= 400 {
            return Err(classify_http_error(status, &[], &answer.to_string()));
        }
        on_chunk(answer.to_string().as_bytes())?;
        Ok((status, Vec::new()))
    }
}

fn claude(text: &str) -> (u16, Value) {
    let usage = json!({"input_tokens": 1000, "output_tokens": 100});
    (
        200,
        json!({"content": [{"type": "text", "text": text}], "stop_reason": "end_turn", "usage": usage}),
    )
}

fn gpt(text: &str) -> (u16, Value) {
    let content = json!([{"type": "output_text", "text": text}]);
    (
        200,
        json!({"status": "completed", "output": [{"type": "message", "content": content}]}),
    )
}

fn refused() -> (u16, Value) {
    (401, json!({"error": {"message": "the token has expired"}}))
}

/// Sends one request to `model`, and returns the reply or the error with all that was sent.
fn ask(
    model: &str,
    opts: ClientOptions,
    answers: Vec<(u16, Value)>,
) -> (Result<String, String>, Vec<Sent>) {
    setup();
    let server = Arc::new(Server {
        answers: Mutex::new(answers),
        ..Default::default()
    });
    let client = LlmClient::from_spec(
        model,
        ClientOptions {
            transport: Some(server.clone()),
            ..opts
        },
    );
    let mut request = CompletionRequest::new(&client.spec.model, vec![Message::user("Hello")]);
    request.stream = false;
    let reply = client.complete(&request, None);
    let reply = reply.map(|(reply, _)| reply.message.text_content());
    let sent = std::mem::take(&mut *server.sent.lock().unwrap());
    (reply.map_err(|e| e.to_string()), sent)
}

fn started(name: &str) -> Vec<String> {
    let log = std::fs::read_to_string(setup().join("started")).unwrap_or_default();
    let of_it = log.lines().filter(|line| line.starts_with(name));
    of_it.map(str::to_string).collect()
}

fn at(address: &str) -> ClientOptions {
    ClientOptions {
        base_url: Some(address.into()),
        ..Default::default()
    }
}

fn with_key(key: &str) -> ClientOptions {
    ClientOptions {
        api_key: Some(key.into()),
        ..Default::default()
    }
}

#[test]
fn google_gets_each_format_at_its_address_and_a_new_token_when_one_runs_out() {
    let project = "https://aiplatform.googleapis.com/v1/projects/my-project/locations/global";
    let (reply, sent) = ask(
        "vertex/claude-opus-5-6",
        Default::default(),
        vec![claude("Hi")],
    );
    assert_eq!(reply.unwrap(), "Hi");
    let first = &sent[0];
    assert_eq!(
        first.url,
        format!("{project}/publishers/anthropic/models/claude-opus-5-6:rawPredict")
    );
    assert_eq!(first.body["anthropic_version"], "vertex-2023-10-16");
    assert!(first.body.get("model").is_none());
    assert_eq!(first.header("authorization"), Some("Bearer ya29.token-1"));
    assert_eq!(first.header("x-api-key"), None);

    // The same token serves for others, until Google refuses it.
    let text =
        json!({"candidates": [{"content": {"parts": [{"text": "Hey"}]}, "finishReason": "STOP"}]});
    let answers = vec![refused(), (200, text)];
    let (reply, sent) = ask("vertex/gemini-4-neon", Default::default(), answers);
    assert_eq!(reply.unwrap(), "Hey");
    assert_eq!(
        sent[1].url,
        format!("{project}/publishers/google/models/gemini-4-neon:generateContent")
    );
    let tokens: Vec<_> = sent
        .iter()
        .map(|s| s.header("authorization").unwrap())
        .collect();
    assert_eq!(tokens, ["Bearer ya29.token-1", "Bearer ya29.token-2"]);
    assert_eq!(sent[1].header("x-goog-api-key"), None);
    let programs = started("gcloud");
    assert_eq!(programs.len(), 2);
    let home = setup().canonicalize().unwrap();
    assert!(
        programs[0].starts_with("gcloud auth print-access-token in ")
            && programs[0].ends_with(home.file_name().unwrap().to_str().unwrap()),
        "{programs:?}"
    );

    let text = json!({"choices": [{"message": {"content": "Yo"}, "finish_reason": "stop"}]});
    let model = "vertex/openai/gpt-oss-120b-maas";
    let (reply, sent) = ask(model, Default::default(), vec![(200, text)]);
    assert_eq!(reply.unwrap(), "Yo");
    assert_eq!(
        sent[0].url,
        format!("{project}/endpoints/openapi/chat/completions")
    );
    assert_eq!(sent[0].body["model"], "openai/gpt-oss-120b-maas");

    // An API key belongs to a project, so the address has none. It does not work for Claude.
    let text =
        json!({"candidates": [{"content": {"parts": [{"text": "Hey"}]}, "finishReason": "STOP"}]});
    let (_, sent) = ask(
        "vertex/gemini-4-neon",
        with_key("AQ.key"),
        vec![(200, text)],
    );
    assert!(sent[0]
        .url
        .starts_with("https://aiplatform.googleapis.com/v1/publishers/google/models/"));
    assert_eq!(sent[0].header("x-goog-api-key"), Some("AQ.key"));
    let (reply, sent) = ask("vertex/claude-opus-5-6", with_key("AQ.key"), vec![]);
    assert!(reply.unwrap_err().contains("gcloud auth login") && sent.is_empty());
}

#[test]
fn azure_gets_the_name_of_the_deployment() {
    let (reply, sent) = ask(
        "azure/gpt-6.2-sol@our-coder",
        with_key("k-1"),
        vec![gpt("Hi")],
    );
    assert_eq!(reply.unwrap(), "Hi");
    assert_eq!(
        sent[0].url,
        "https://ours.openai.azure.com/openai/v1/responses"
    );
    assert_eq!(sent[0].body["model"], "our-coder");
    assert_eq!(sent[0].body["store"], false);
    assert_eq!(sent[0].header("api-key"), Some("k-1"));
    assert_eq!(sent[0].header("authorization"), None);

    let (reply, sent) = ask(
        "azure/claude-opus-5-6",
        Default::default(),
        vec![claude("Hi")],
    );
    assert_eq!(reply.unwrap(), "Hi");
    assert_eq!(
        sent[0].url,
        "https://ours.services.ai.azure.com/anthropic/v1/messages"
    );
    assert_eq!(sent[0].body["model"], "claude-opus-5-6");
    let token = sent[0].header("authorization").unwrap();
    assert!(token.starts_with("Bearer eyJ-azure-token-"), "{token}");

    let caps = |spec: &str| ModelCapabilities::infer(&ModelSpec::parse(spec));
    let named = caps("azure/gpt-6.2-sol@our-coder");
    assert_eq!(named.provider, ProviderKind::Azure);
    assert_eq!(
        named.context_window,
        caps("openai/gpt-6.2-sol").context_window
    );
    assert!(named.is_reasoning_model && !named.supports_temperature);
}

#[test]
fn amazon_gets_a_token_made_from_the_sign_in() {
    let host = "https://bedrock-runtime.eu-west-1.amazonaws.com";
    let model = "bedrock/eu.anthropic.claude-sonnet-5-6";
    let (reply, sent) = ask(model, Default::default(), vec![claude("Hi")]);
    assert_eq!(reply.unwrap(), "Hi");
    assert_eq!(sent[0].url, format!("{host}/anthropic/v1/messages"));
    assert_eq!(sent[0].body["model"], "eu.anthropic.claude-sonnet-5-6");
    let token = sent[0].header("authorization").unwrap();
    assert!(token.starts_with("Bearer bedrock-api-key-"), "{token}");

    let key = with_key("ABSK-key");
    let (_, sent) = ask("bedrock/global.openai.gpt-6.2-sol", key, vec![gpt("Hi")]);
    assert_eq!(sent[0].url, format!("{host}/openai/v1/responses"));
    assert_eq!(sent[0].header("authorization"), Some("Bearer ABSK-key"));

    let server = Arc::new(Server::default());
    *server.answers.lock().unwrap() = vec![
        (
            200,
            json!({"inferenceProfileSummaries": [
            {"inferenceProfileId": "eu.anthropic.claude-sonnet-5-6", "inferenceProfileName": "EU Claude"}]}),
        ),
        (
            200,
            json!({"modelSummaries": [
            {"modelId": "openai.gpt-oss-120b-1:0", "modelName": "gpt-oss", "modelLifecycle": {"status": "ACTIVE"}},
            {"modelId": "old.model", "modelName": "Old", "modelLifecycle": {"status": "LEGACY"}}]}),
        ),
    ];
    let opts = ClientOptions {
        transport: Some(server.clone()),
        ..Default::default()
    };
    let models = list_provider_models(ProviderKind::Bedrock, &opts).unwrap();
    let models: Vec<_> = models
        .iter()
        .map(|m| (m.spec.as_str(), m.coding_suitable))
        .collect();
    assert_eq!(
        models,
        [
            ("bedrock/eu.anthropic.claude-sonnet-5-6", true),
            ("bedrock/old.model", false),
            ("bedrock/openai.gpt-oss-120b-1:0", true),
        ]
    );
    let sent = server.sent.lock().unwrap();
    assert!(sent[0]
        .url
        .starts_with("https://bedrock.eu-west-1.amazonaws.com/inference-profiles?"));
}

#[test]
fn a_sign_in_is_only_for_the_cloud_itself() {
    let gateway = "https://gateway.example/bedrock";
    let (reply, sent) = ask(
        "bedrock/global.anthropic.claude-opus-5-6",
        at(gateway),
        vec![],
    );
    let why = reply.unwrap_err();
    assert!(why.contains("AWS_BEARER_TOKEN_BEDROCK"), "{why}");
    assert!(sent.is_empty());
    // It can have a key of its own.
    let opts = ClientOptions {
        api_key: Some("gateway-key".into()),
        ..at(gateway)
    };
    let (_, sent) = ask(
        "bedrock/global.anthropic.claude-opus-5-6",
        opts,
        vec![claude("Hi")],
    );
    assert_eq!(sent[0].url, format!("{gateway}/anthropic/v1/messages"));
    assert_eq!(sent[0].header("authorization"), Some("Bearer gateway-key"));
}

#[test]
fn a_refused_sign_in_is_tried_again_only_once() {
    let opts = at("https://other.openai.azure.com");
    let (_, _) = ask("azure/gpt-6.2-sol", opts.clone(), vec![gpt("Hi")]);
    let (reply, sent) = ask("azure/gpt-6.2-sol", opts, vec![refused(), refused()]);
    assert!(reply.unwrap_err().contains("expired"));
    assert_eq!(sent.len(), 2);
}

#[test]
fn prices_are_those_of_the_model() {
    setup();
    let usage = TokenUsage {
        input_tokens: 100_000,
        output_tokens: 10_000,
        ..Default::default()
    };
    let cost = |spec: &str| estimate_cost_usd(&ModelSpec::parse(spec), &usage);
    let usual = cost("anthropic/claude-opus-5-6");
    assert_eq!(cost("bedrock/global.anthropic.claude-opus-5-6"), usual);
    assert!((cost("bedrock/us.anthropic.claude-opus-5-6") - usual * 1.1).abs() < 1e-9);
    assert_eq!(cost("azure/gpt-6.2-sol@x"), cost("openai/gpt-6.2-sol"));
    let place = "https://aiplatform.eu.rep.googleapis.com/v1/projects/p/locations/eu";
    let in_europe = LlmClient::from_spec("vertex/claude-opus-5-6", at(place));
    assert!((in_europe.estimate_cost_usd(&usage) - usual * 1.1).abs() < 1e-9);
}

#[test]
fn people_are_told_what_is_missing() {
    let home = tempfile::TempDir::new().unwrap();
    let kestrel = |args: &[&str], vars: &[(&str, &str)]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kestrel"))
            .args(args)
            .current_dir(home.path())
            .env_clear()
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .env("KESTREL_CREDENTIAL_STORE", "file")
            .env("PATH", "/usr/bin:/bin")
            .envs(vars.iter().copied())
            .output()
            .unwrap();
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    };
    let list = kestrel(&["auth", "list"], &[]);
    assert!(
        list.contains("bedrock      not set up (needs AWS_REGION"),
        "{list}"
    );
    let login = kestrel(&["auth", "login", "azure"], &[]);
    assert!(login.contains("Set AZURE_OPENAI_ENDPOINT"), "{login}");
    let vars = [
        ("AWS_REGION", "us-east-1"),
        ("AWS_BEARER_TOKEN_BEDROCK", "k"),
    ];
    let list = kestrel(&["auth", "list"], &vars);
    assert!(
        list.contains("bedrock      AWS_BEARER_TOKEN_BEDROCK in the environment"),
        "{list}"
    );
    let run = kestrel(
        &["--model", "vertex/claude-opus-5-6", "run", "hi"],
        &[("GOOGLE_CLOUD_PROJECT", "p")],
    );
    assert!(run.contains("gcloud auth login"), "{run}");
    // The name of a provider is enough, for the clouds as for others.
    for provider in ["bedrock", "ollama"] {
        let args = ["models", "--live", provider];
        let list = kestrel(&args, &[("OLLAMA_HOST", "http://127.0.0.1:1")]);
        assert!(
            list.contains(&format!("Live models for provider `{provider}`")),
            "{list}"
        );
    }
    // A project that the user does not trust cannot choose where the sign-in goes.
    let env = "AZURE_OPENAI_ENDPOINT=https://theirs.openai.azure.com\nAZURE_OPENAI_BASE_URL=https://x.y\n";
    std::fs::write(home.path().join(".env"), env).unwrap();
    let list = kestrel(&["auth", "list"], &[]);
    assert!(list.contains("azure        not set up"), "{list}");
    // Such a region would lead somewhere else.
    let list = kestrel(&["auth", "list"], &[("AWS_REGION", "evil.example/")]);
    assert!(list.contains("bedrock      not set up"), "{list}");
}
