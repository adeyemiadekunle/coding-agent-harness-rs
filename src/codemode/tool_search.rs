use crate::llm::types::ToolDefinition;
use crate::tools::{Tool, ToolContext, ToolOutput};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

#[derive(Clone)]
pub struct CatalogToolEntry {
    pub tool: Arc<dyn Tool>,
    pub definition: ToolDefinition,
    pub defer_loading: bool,
    pub ts_signature: String,
    pub term_freqs: HashMap<String, f64>,
    pub doc_len: f64,
}

#[derive(Debug, Clone)]
pub struct ToolSearchHit {
    pub name: String,
    pub score: f64,
    pub signature: String,
    pub description: String,
    pub parameters: Value,
}

/// Generates a compact TypeScript call signature from a tool's JSON Schema.
pub fn signature_for_tool(def: &ToolDefinition) -> String {
    let required: Vec<&str> = def
        .parameters
        .get("required")
        .and_then(|r| r.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();

    let mut fields = Vec::new();
    if let Some(props) = def.parameters.get("properties").and_then(|p| p.as_object()) {
        for (k, v) in props {
            let ty = match v.get("type").and_then(|t| t.as_str()) {
                Some("string") => "string",
                Some("integer") | Some("number") => "number",
                Some("boolean") => "boolean",
                Some("array") => "any[]",
                Some("object") => "Record<string, any>",
                _ => "any",
            };
            let opt = if required.contains(&k.as_str()) {
                ""
            } else {
                "?"
            };
            fields.push(format!("{k}{opt}: {ty}"));
        }
    }

    if fields.is_empty() {
        format!("{}(args?: Record<string, any>)", def.name)
    } else {
        format!("{}(args: {{ {} }})", def.name, fields.join(", "))
    }
}

fn tokenize(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect()
}

/// Indexed registry of all host tools (active + deferred) supporting Okapi BM25
/// and regex discovery.
pub struct ToolCatalog {
    entries: Vec<CatalogToolEntry>,
    by_name: BTreeMap<String, usize>,
    idf: HashMap<String, f64>,
    avg_doc_len: f64,
}

impl ToolCatalog {
    pub fn build(tools: Vec<(Arc<dyn Tool>, bool)>) -> Self {
        let mut entries = Vec::with_capacity(tools.len());
        let mut by_name = BTreeMap::new();
        let mut df: HashMap<String, usize> = HashMap::new();
        let mut total_len = 0.0f64;

        for (tool, defer_loading) in tools {
            let definition = tool.definition();
            let ts_signature = signature_for_tool(&definition);

            let mut tf: HashMap<String, f64> = HashMap::new();
            for tok in tokenize(&definition.name) {
                *tf.entry(tok).or_insert(0.0) += 3.0;
            }
            if let Some(props) = definition
                .parameters
                .get("properties")
                .and_then(|p| p.as_object())
            {
                for k in props.keys() {
                    for tok in tokenize(k) {
                        *tf.entry(tok).or_insert(0.0) += 2.0;
                    }
                }
            }
            for tok in tokenize(&definition.description) {
                *tf.entry(tok).or_insert(0.0) += 1.0;
            }

            let doc_len: f64 = tf.values().sum();
            total_len += doc_len;
            for term in tf.keys() {
                *df.entry(term.clone()).or_insert(0) += 1;
            }

            let idx = entries.len();
            by_name.insert(definition.name.clone(), idx);
            entries.push(CatalogToolEntry {
                tool,
                definition,
                defer_loading,
                ts_signature,
                term_freqs: tf,
                doc_len,
            });
        }

        let n = entries.len().max(1) as f64;
        let avg_doc_len = (total_len / n).max(1.0);
        let mut idf = HashMap::with_capacity(df.len());
        for (term, doc_freq) in df {
            let df_f = doc_freq as f64;
            let val = ((n - df_f + 0.5) / (df_f + 0.5) + 1.0).ln();
            idf.insert(term, val);
        }

        Self {
            entries,
            by_name,
            idf,
            avg_doc_len,
        }
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.by_name.get(name).map(|&idx| &self.entries[idx].tool)
    }

    pub fn entries(&self) -> &[CatalogToolEntry] {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Searches tools using Regex (`regex:<pat>` or `/<pat>/`) or Okapi BM25 (`k1=1.5, b=0.75`).
    pub fn search(&self, query: &str, limit: usize) -> Vec<ToolSearchHit> {
        let trimmed = query.trim();
        let limit = limit.clamp(1, 50);

        if trimmed.is_empty() {
            return self
                .entries
                .iter()
                .take(limit)
                .map(|e| ToolSearchHit {
                    name: e.definition.name.clone(),
                    score: 1.0,
                    signature: e.ts_signature.clone(),
                    description: e.definition.description.clone(),
                    parameters: e.definition.parameters.clone(),
                })
                .collect();
        }

        let regex_pat = trimmed
            .strip_prefix("regex:")
            .or_else(|| trimmed.strip_prefix('/').and_then(|s| s.strip_suffix('/')));

        if let Some(pat) = regex_pat {
            if let Ok(re) = Regex::new(&format!("(?i){pat}")) {
                let mut hits: Vec<ToolSearchHit> = self
                    .entries
                    .iter()
                    .filter(|e| {
                        re.is_match(&e.definition.name) || re.is_match(&e.definition.description)
                    })
                    .map(|e| ToolSearchHit {
                        name: e.definition.name.clone(),
                        score: if re.is_match(&e.definition.name) {
                            2.0
                        } else {
                            1.0
                        },
                        signature: e.ts_signature.clone(),
                        description: e.definition.description.clone(),
                        parameters: e.definition.parameters.clone(),
                    })
                    .collect();
                hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.name.cmp(&b.name)));
                hits.truncate(limit);
                return hits;
            }
        }

        let query_terms = tokenize(trimmed);
        let lower_raw = trimmed.to_ascii_lowercase();
        let k1 = 1.5;
        let b = 0.75;

        let mut scored: Vec<ToolSearchHit> = Vec::new();
        for entry in &self.entries {
            let mut score = 0.0f64;
            for term in &query_terms {
                if let Some(&tf) = entry.term_freqs.get(term) {
                    let idf = self.idf.get(term).copied().unwrap_or(0.0);
                    let denom = tf + k1 * (1.0 - b + b * (entry.doc_len / self.avg_doc_len));
                    score += idf * ((tf * (k1 + 1.0)) / denom);
                }
            }
            if entry.definition.name.to_ascii_lowercase().contains(&lower_raw) {
                score += 2.5;
            }
            if score > 0.0 {
                scored.push(ToolSearchHit {
                    name: entry.definition.name.clone(),
                    score,
                    signature: entry.ts_signature.clone(),
                    description: entry.definition.description.clone(),
                    parameters: entry.definition.parameters.clone(),
                });
            }
        }

        scored.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.name.cmp(&b.name)));
        scored.truncate(limit);
        scored
    }
}

pub struct ToolSearchTool;

impl Tool for ToolSearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "tool_search".into(),
            description: "Discover available tools and their TypeScript signatures using BM25 keyword search or `regex:<pattern>`.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Keyword query or regex:<pattern>" },
                    "limit": { "type": "integer", "description": "Max tools to return (default 8)" },
                    "include_schema": { "type": "boolean", "description": "Include full JSON Schema parameters (default false)" }
                },
                "required": ["query"]
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(query) = args.get("query").and_then(|v| v.as_str()) else {
            return ToolOutput::err("missing required argument: query");
        };
        let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(8) as usize;
        let include_schema = args
            .get("include_schema")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let Some(ref catalog) = ctx.catalog else {
            return ToolOutput::err("tool catalog is not initialized");
        };

        let hits = catalog.search(query, limit);
        if hits.is_empty() {
            return ToolOutput::ok(format!("No tools matched '{query}'."));
        }

        let mut lines = Vec::with_capacity(hits.len());
        for h in hits {
            if include_schema {
                lines.push(format!(
                    "- {} (score {:.2}): {}\n  schema: {}",
                    h.signature, h.score, h.description, h.parameters
                ));
            } else {
                lines.push(format!("- tools.{}: {}", h.signature, h.description));
            }
        }
        ToolOutput::ok(lines.join("\n"))
    }
}
