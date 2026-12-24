//! What OpenRouter says about its models. It offers hundreds from many companies, so their sizes
//! and abilities come from its public model list instead of from their names.

use super::capabilities::{ModelCapabilities, ProviderKind, ToolCallMode};
use super::transport::{DefaultHttpTransport, HttpTransport};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long a copy of the list on disk is used before it is fetched again.
const KEEP_FOR: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ModelFacts {
    pub context_window: usize,
    pub max_output: Option<u32>,
    pub images: bool,
    pub tools: bool,
    pub temperature: bool,
    pub reasoning: bool,
}

type Facts = BTreeMap<String, ModelFacts>;

fn has(list: Option<&Value>, name: &str) -> bool {
    list.and_then(Value::as_array)
        .is_some_and(|l| l.iter().any(|x| x.as_str() == Some(name)))
}

/// Reads one entry of the model list. `None` if it leaves out what is needed.
pub(crate) fn model_facts(item: &Value) -> Option<ModelFacts> {
    let number = |v: Option<&Value>| v.and_then(Value::as_u64).filter(|n| *n > 0);
    let top = item.get("top_provider");
    // The provider that requests normally go to may accept less than the model itself can.
    let window = [
        number(item.get("context_length")),
        number(top.and_then(|t| t.get("context_length"))),
    ]
    .into_iter()
    .flatten()
    .min()?;
    let params = item.get("supported_parameters");
    params?.as_array()?;
    Some(ModelFacts {
        context_window: window as usize,
        max_output: number(top.and_then(|t| t.get("max_completion_tokens")))
            .and_then(|n| u32::try_from(n).ok()),
        images: has(item.pointer("/architecture/input_modalities"), "image"),
        tools: has(params, "tools"),
        temperature: has(params, "temperature"),
        reasoning: has(params, "reasoning"),
    })
}

/// Corrects capabilities guessed from the model's name.
pub(crate) fn apply(facts: &ModelFacts, caps: &mut ModelCapabilities) {
    caps.context_window = facts.context_window;
    caps.supports_vision = facts.images;
    caps.supports_temperature = facts.temperature;
    caps.supports_thinking = facts.reasoning;
    caps.is_reasoning_model = facts.reasoning;
    if !facts.tools {
        caps.tool_call_mode = ToolCallMode::PromptXml;
    }
    // The reply shares the window with the conversation, so it may not claim most of a small one.
    let most = u32::try_from(facts.context_window / 4).unwrap_or(u32::MAX);
    caps.default_max_tokens = caps
        .default_max_tokens
        .min(facts.max_output.unwrap_or(u32::MAX))
        .min(most.max(1));
}

fn fetch(base_url: &str, transport: &dyn HttpTransport) -> Option<Facts> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let resp = transport.send("GET", &url, &[], None, 10).ok()?;
    if resp.status >= 400 {
        return None;
    }
    let list: Value = serde_json::from_slice(&resp.body).ok()?;
    let facts: Facts = list
        .get("data")?
        .as_array()?
        .iter()
        .filter_map(|m| Some((m.get("id")?.as_str()?.to_string(), model_facts(m)?)))
        .collect();
    (!facts.is_empty()).then_some(facts)
}

fn read_copy(path: &Path) -> Option<(Facts, bool)> {
    let facts = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let age = std::fs::metadata(path).ok()?.modified().ok()?.elapsed();
    Some((facts, age.is_ok_and(|a| a < KEEP_FOR)))
}

fn write_copy(path: &Path, facts: &Facts) {
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        std::fs::write(&tmp, serde_json::to_vec(facts)?)?;
        std::fs::rename(&tmp, path).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
    };
    // Without a copy the list is only fetched more often.
    let _ = write();
}

/// The list, from a recent copy, from OpenRouter, or from an old copy when it cannot be reached.
fn load(base_url: &str, transport: &dyn HttpTransport, copy: Option<&Path>) -> Facts {
    let saved = copy.and_then(read_copy);
    if let Some((facts, true)) = saved {
        return facts;
    }
    if let Some(facts) = fetch(base_url, transport) {
        if let Some(path) = copy {
            write_copy(path, &facts);
        }
        return facts;
    }
    saved.map(|(facts, _)| facts).unwrap_or_default()
}

/// Looks a model up. `None` when it is not listed or the list is out of reach; the guess from its
/// name then stands.
pub(crate) fn lookup(
    model: &str,
    base_url: &str,
    transport: Option<&Arc<dyn HttpTransport>>,
) -> Option<ModelFacts> {
    // The caller's own transport may lead anywhere, so nothing from it is kept.
    if let Some(transport) = transport {
        return load(base_url, transport.as_ref(), None).remove(model);
    }
    static LISTS: Mutex<BTreeMap<String, Facts>> = Mutex::new(BTreeMap::new());
    let mut lists = LISTS.lock().unwrap();
    lists
        .entry(base_url.to_string())
        .or_insert_with(|| {
            let official = ProviderKind::OpenRouter.default_base_url() == Some(base_url);
            let copy: Option<PathBuf> = dirs::cache_dir()
                .filter(|_| official)
                .map(|d| d.join("kestrel").join("openrouter-models.json"));
            load(base_url, &DefaultHttpTransport, copy.as_deref())
        })
        .get(model)
        .cloned()
}

/// Joins the pieces of `reasoning_details` that arrive in a stream. The whole list goes back to the
/// model unchanged, because some companies sign or encrypt it.
pub(crate) fn add_reasoning_details(all: &mut Vec<Value>, pieces: &[Value]) {
    for piece in pieces {
        let same = |last: &Value, key: &str| last.get(key) == piece.get(key);
        match (all.last_mut(), piece.as_object()) {
            (Some(last), Some(new))
                if same(last, "type")
                    && same(last, "index")
                    && ["text", "summary"].iter().any(|k| last.get(k).is_some()) =>
            {
                let Some(last) = last.as_object_mut() else {
                    continue;
                };
                for (key, value) in new {
                    match (last.get_mut(key), value) {
                        (_, Value::Null) => {}
                        (Some(Value::String(old)), Value::String(more))
                            if key == "text" || key == "summary" =>
                        {
                            old.push_str(more)
                        }
                        _ => {
                            last.insert(key.clone(), value.clone());
                        }
                    }
                }
            }
            (_, Some(_)) => all.push(piece.clone()),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::transport::LlmError;
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Server {
        body: Option<String>,
        asked: AtomicUsize,
    }

    impl HttpTransport for Server {
        fn send_stream(
            &self,
            _: &str,
            url: &str,
            _: &[(&str, &str)],
            _: Option<&[u8]>,
            _: u64,
            on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
        ) -> Result<(u16, Vec<(String, String)>), LlmError> {
            assert_eq!(url, "http://or/models");
            self.asked.fetch_add(1, Ordering::Relaxed);
            let body = self.body.as_ref();
            on_chunk(
                body.ok_or_else(|| LlmError::Transport("offline".into()))?
                    .as_bytes(),
            )?;
            Ok((200, Vec::new()))
        }
    }

    fn server(body: Option<&str>) -> Server {
        Server {
            body: body.map(ToString::to_string),
            asked: AtomicUsize::new(0),
        }
    }

    const LIST: &str = r#"{"data":[{"id":"a/b","context_length":1000,
        "top_provider":{"context_length":800},"supported_parameters":["tools"]},
        {"id":"no/size","supported_parameters":[]}]}"#;

    #[test]
    fn a_recent_copy_saves_the_request_and_an_old_one_helps_offline() {
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("sub").join("models.json");
        let online = server(Some(LIST));
        let first = load("http://or/", &online, Some(&copy));
        assert_eq!(first["a/b"].context_window, 800);
        assert_eq!(first.len(), 1);
        assert_eq!(load("http://or", &online, Some(&copy)), first);
        assert_eq!(online.asked.load(Ordering::Relaxed), 1);

        let old = std::time::SystemTime::now() - KEEP_FOR * 2;
        let file = std::fs::File::options().write(true).open(&copy).unwrap();
        file.set_modified(old).unwrap();
        drop(file);
        let offline = server(None);
        assert_eq!(load("http://or", &offline, Some(&copy)), first);
        assert_eq!(offline.asked.load(Ordering::Relaxed), 1);
        load("http://or", &online, Some(&copy));
        assert_eq!(online.asked.load(Ordering::Relaxed), 2);

        std::fs::write(&copy, "damaged").unwrap();
        assert!(load("http://or", &server(Some("<html>")), Some(&copy)).is_empty());
    }

    #[test]
    fn streamed_reasoning_is_joined_and_keeps_signatures() {
        let mut all = Vec::new();
        for piece in [
            json!({"type":"reasoning.text","index":0,"text":"Look ","signature":null,"format":"f"}),
            json!({"type":"reasoning.text","index":0,"text":"first.","signature":null}),
            json!({"type":"reasoning.text","index":0,"text":"","signature":"sig"}),
            json!({"type":"reasoning.encrypted","index":1,"data":"AAA"}),
            json!({"type":"reasoning.encrypted","index":1,"data":"BBB"}),
            json!("not an object"),
        ] {
            add_reasoning_details(&mut all, &[piece]);
        }
        assert_eq!(
            Value::Array(all),
            json!([
                {"type":"reasoning.text","index":0,"text":"Look first.","signature":"sig","format":"f"},
                {"type":"reasoning.encrypted","index":1,"data":"AAA"},
                {"type":"reasoning.encrypted","index":1,"data":"BBB"}
            ])
        );
    }
}
