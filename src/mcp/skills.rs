//! Skills served by MCP servers, as defined by the `io.modelcontextprotocol/skills` extension
//! (SEP-2640).
//!
//! Such a skill was written by whoever runs the server. It is therefore named after its server,
//! never replaces another skill, cannot give itself tools, and needs the user's approval
//! (see [`crate::skills::SkillManager::approve`]). What is approved is the exact content: every
//! file is checked against the digest that was listed.

use super::McpClient;
use crate::plugins::sha256_hex;
use anyhow::{bail, Context, Result};
use base64::Engine;
use kestrel_core::skills::{parse_skill_markdown, SkillFrontmatter};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAX_FILES: usize = 512;
const MAX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SKILLS: usize = 128;
const MAX_PAGES: usize = 32;

struct File {
    uri: String,
    digest: String,
    size: u64,
}

/// A skill on an MCP server. Its files are fetched when they are needed.
#[non_exhaustive]
pub struct McpSkill {
    client: Arc<McpClient>,
    uri: String,
    /// By path inside the skill.
    files: BTreeMap<String, File>,
    fetched: Mutex<BTreeMap<String, Arc<Vec<u8>>>>,
}

impl std::fmt::Debug for McpSkill {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpSkill")
            .field("server", &self.client.server_name)
            .field("uri", &self.uri)
            .finish()
    }
}

impl McpSkill {
    /// The name the user gave the server, not the one it gives itself.
    pub fn server(&self) -> &str {
        &self.client.server_name
    }

    pub fn uri(&self) -> &str {
        &self.uri
    }

    /// The files that come with the skill, without `SKILL.md`.
    pub fn files(&self) -> Vec<String> {
        let files = self.files.keys().filter(|path| *path != "SKILL.md");
        files.cloned().collect()
    }

    /// Changes when the server, or anything in the skill, changes.
    pub fn fingerprint(&self) -> String {
        let mut all = format!("{:?} {:?}", self.server(), self.uri);
        for file in self.files.values() {
            all.push_str(&format!("\n{:?} {}", file.uri, file.digest));
        }
        sha256_hex(all.as_bytes())
    }

    /// Reads a file of the skill, and refuses it if it is not what was listed.
    pub fn read(&self, path: &str) -> Result<Arc<Vec<u8>>> {
        let file = self
            .files
            .get(path)
            .with_context(|| format!("the skill has no file '{path}'"))?;
        if let Some(bytes) = self.fetched.lock().unwrap().get(path) {
            return Ok(bytes.clone());
        }
        let bytes = Arc::new(self.client.read_skill_resource_bytes(&file.uri)?);
        if bytes.len() as u64 != file.size || sha256_hex(&bytes) != file.digest {
            bail!(
                "'{path}' is not what the MCP server `{}` listed: it changed since Kestrel \
                 started. Start Kestrel again to see the new version",
                self.server()
            );
        }
        let mut fetched = self.fetched.lock().unwrap();
        fetched.insert(path.to_string(), bytes.clone());
        Ok(bytes)
    }

    /// The instructions of the skill.
    pub fn body(&self) -> Result<String> {
        let bytes = self.read("SKILL.md")?;
        let text = std::str::from_utf8(&bytes).context("SKILL.md is not text")?;
        Ok(parse_skill_markdown(text, "").body)
    }

    fn parse(client: &Arc<McpClient>, entry: &Value) -> Result<(SkillFrontmatter, Self)> {
        let uri = entry["uri"].as_str().context("it has no uri")?;
        let root = uri
            .strip_suffix("SKILL.md")
            .filter(|root| root.ends_with('/'))
            .context("its uri does not end in /SKILL.md")?;
        let name = entry["frontmatter"]["name"].as_str().unwrap_or_default();
        let valid = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        if name.is_empty() || name.len() > 64 || !name.chars().all(valid) {
            bail!("its name is not valid");
        }
        if root.trim_end_matches('/').rsplit('/').next() != Some(name) {
            bail!("its uri and its name do not match");
        }
        let description = entry["frontmatter"]["description"]
            .as_str()
            .filter(|d| !d.trim().is_empty())
            .context("it has no description")?;
        let listed = match &entry["resources"] {
            Value::Array(listed) => listed,
            Value::String(s) if s == "dynamic" => {
                bail!("its content can change at any time, so it cannot be approved")
            }
            _ => bail!("its files are not listed"),
        };
        if listed.len() > MAX_FILES {
            bail!("it has more than {MAX_FILES} files");
        }
        let mut files = BTreeMap::new();
        let mut total = 0u64;
        for file in listed {
            let uri = file["uri"].as_str().unwrap_or_default();
            let path = uri.strip_prefix(root).unwrap_or_default();
            if path.is_empty() || path.split('/').any(|p| matches!(p, "" | "." | "..")) {
                bail!("one of its files is outside the skill");
            }
            let digest = file["digest"]
                .as_str()
                .and_then(|d| d.strip_prefix("sha256:"))
                .filter(|d| d.len() == 64)
                .context("a file has no sha256 digest")?;
            let size = file["size"].as_u64().context("a file has no size")?;
            total = total.saturating_add(size);
            let entry = File {
                uri: uri.to_string(),
                digest: digest.to_string(),
                size,
            };
            if files.insert(path.to_string(), entry).is_some() {
                bail!("a file is listed twice");
            }
        }
        if total > MAX_BYTES {
            bail!("it is larger than 16 MiB");
        }
        if !files.contains_key("SKILL.md") {
            bail!("SKILL.md is not among its files");
        }
        // Everything else a skill can set, such as its tools or when it starts by itself, would
        // let the server decide for the user.
        let meta = SkillFrontmatter {
            name: name.to_string(),
            description: description.to_string(),
            disable_model_invocation: entry["frontmatter"]["disable-model-invocation"] == true,
            ..Default::default()
        };
        let skill = Self {
            client: client.clone(),
            uri: uri.to_string(),
            files,
            fetched: Default::default(),
        };
        Ok((meta, skill))
    }
}

impl McpClient {
    fn read_skill_resource_bytes(&self, uri: &str) -> Result<Vec<u8>> {
        let limit = Some(Duration::from_secs(60));
        let result = self.rpc("resources/read", json!({ "uri": uri }), limit)?;
        let contents = result["contents"].as_array();
        let content = contents
            .and_then(|all| all.iter().find(|c| c["uri"] == uri).or(all.first()))
            .context("the MCP server sent no content")?;
        if let Some(text) = content["text"].as_str() {
            return Ok(text.as_bytes().to_vec());
        }
        let blob = content["blob"].as_str().unwrap_or_default();
        base64::engine::general_purpose::STANDARD
            .decode(blob)
            .context("the MCP server sent content that cannot be read")
    }

    /// The skills of the server, named `<server>:<skill>`, and why others were left out.
    #[allow(clippy::type_complexity)]
    pub fn list_skills(
        self: &Arc<Self>,
    ) -> Result<(Vec<(SkillFrontmatter, McpSkill)>, Vec<String>)> {
        let mut found = Vec::new();
        let mut problems = Vec::new();
        if !self.has_skills() {
            return Ok((found, problems));
        }
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let params = match &cursor {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let page = self.rpc("skills/list", params, Some(Duration::from_secs(30)))?;
            for entry in page["skills"].as_array().into_iter().flatten() {
                match McpSkill::parse(self, entry) {
                    Ok(skill) => found.push(skill),
                    Err(e) => problems.push(format!("skill {} not used: {e}", entry["uri"])),
                }
            }
            cursor = page["nextCursor"].as_str().map(str::to_string);
            if cursor.is_none() || found.len() > MAX_SKILLS {
                break;
            }
        }
        if found.len() > MAX_SKILLS {
            found.truncate(MAX_SKILLS);
            problems.push(format!("only the first {MAX_SKILLS} skills are used"));
        }
        // Two skills of a server may have the same name; their paths tell them apart.
        let mut seen = BTreeSet::new();
        let twice: BTreeSet<String> = found
            .iter()
            .filter(|(meta, _)| !seen.insert(meta.name.clone()))
            .map(|(meta, _)| meta.name.clone())
            .collect();
        for (meta, skill) in &mut found {
            if twice.contains(&meta.name) {
                let path = skill.uri.trim_end_matches("/SKILL.md");
                meta.name = path.split_once("://").map_or(path, |(_, p)| p).to_string();
            }
            meta.name = format!("{}:{}", self.server_name, meta.name);
        }
        Ok((found, problems))
    }
}
