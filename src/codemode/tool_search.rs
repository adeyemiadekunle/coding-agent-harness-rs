use crate::llm::types::ToolDefinition;
use crate::tools::{Tool, ToolContext, ToolOutput};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

#[derive(Clone)]
#[non_exhaustive]
pub struct CatalogToolEntry {
    pub tool: Arc<dyn Tool>,
    pub definition: ToolDefinition,
    pub lower_name: String,
    pub defer_loading: bool,
    pub ts_signature: String,
    pub term_freqs: HashMap<String, f64>,
    pub doc_len: f64,
}

#[derive(Debug, Clone)]
#[non_exhaustive]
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
    postings: HashMap<String, Vec<(usize, f64)>>,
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
            let lower_name = definition.name.to_ascii_lowercase();
            by_name.insert(definition.name.clone(), idx);
            entries.push(CatalogToolEntry {
                tool,
                definition,
                lower_name,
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

        let k1 = 1.5;
        let b = 0.75;
        let mut postings: HashMap<String, Vec<(usize, f64)>> = HashMap::with_capacity(idf.len());
        for (doc_idx, entry) in entries.iter().enumerate() {
            let norm = k1 * (1.0 - b + b * (entry.doc_len / avg_doc_len));
            for (term, &tf) in &entry.term_freqs {
                let idf_val = idf.get(term).copied().unwrap_or(0.0);
                let weight = idf_val * ((tf * (k1 + 1.0)) / (tf + norm));
                if weight > 0.0 {
                    postings
                        .entry(term.clone())
                        .or_default()
                        .push((doc_idx, weight));
                }
            }
        }

        Self {
            entries,
            by_name,
            postings,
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

    /// The tools a query lists by name, and nothing else.
    fn named(&self, query: &str) -> Option<Vec<ToolSearchHit>> {
        let names = query.strip_prefix("select:").unwrap_or(query);
        names
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(|name| name.trim_matches(['`', '"', '\'']))
            .filter(|name| !name.is_empty())
            .map(|name| {
                let name = name.strip_prefix("tools.").unwrap_or(name);
                let e = &self.entries[*self.by_name.get(name)?];
                Some(ToolSearchHit {
                    name: e.definition.name.clone(),
                    score: 100.0,
                    signature: e.ts_signature.clone(),
                    description: e.definition.description.clone(),
                    parameters: e.definition.parameters.clone(),
                })
            })
            .collect()
    }

    /// Searches tools by exact names, or using Regex (`regex:<pat>` or `/<pat>/`) or Okapi BM25 (`k1=1.5, b=0.75`).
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

        if let Some(hits) = self.named(trimmed) {
            return hits;
        }

        let regex_pat = trimmed
            .strip_prefix("regex:")
            .or_else(|| trimmed.strip_prefix('/').and_then(|s| s.strip_suffix('/')));

        if let Some(pat) = regex_pat {
            if let Ok(re) = Regex::new(&format!("(?i){pat}")) {
                let mut hits: Vec<(usize, f64)> = self
                    .entries
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, e)| {
                        if re.is_match(&e.definition.name) {
                            Some((idx, 2.0))
                        } else if re.is_match(&e.definition.description) {
                            Some((idx, 1.0))
                        } else {
                            None
                        }
                    })
                    .collect();
                hits.sort_by(|a, b| {
                    b.1.total_cmp(&a.1).then_with(|| {
                        self.entries[a.0]
                            .definition
                            .name
                            .cmp(&self.entries[b.0].definition.name)
                    })
                });
                hits.truncate(limit);
                return hits
                    .into_iter()
                    .map(|(idx, score)| {
                        let e = &self.entries[idx];
                        ToolSearchHit {
                            name: e.definition.name.clone(),
                            score,
                            signature: e.ts_signature.clone(),
                            description: e.definition.description.clone(),
                            parameters: e.definition.parameters.clone(),
                        }
                    })
                    .collect();
            }
        }

        let query_terms = tokenize(trimmed);
        let lower_raw = trimmed.to_ascii_lowercase();

        let mut scores = vec![0.0f64; self.entries.len()];
        let mut touched: Vec<usize> = Vec::new();
        for term in &query_terms {
            if let Some(list) = self.postings.get(term) {
                for &(doc_idx, weight) in list {
                    if scores[doc_idx] == 0.0 {
                        touched.push(doc_idx);
                    }
                    scores[doc_idx] += weight;
                }
            }
        }

        if !lower_raw.is_empty() {
            for (idx, entry) in self.entries.iter().enumerate() {
                if entry.lower_name.contains(&lower_raw) {
                    if scores[idx] == 0.0 {
                        touched.push(idx);
                    }
                    scores[idx] += 2.5;
                }
            }
        }

        touched.sort_by(|&a, &b| {
            scores[b].total_cmp(&scores[a]).then_with(|| {
                self.entries[a]
                    .definition
                    .name
                    .cmp(&self.entries[b].definition.name)
            })
        });
        touched.truncate(limit);

        touched
            .into_iter()
            .map(|idx| {
                let e = &self.entries[idx];
                ToolSearchHit {
                    name: e.definition.name.clone(),
                    score: scores[idx],
                    signature: e.ts_signature.clone(),
                    description: e.definition.description.clone(),
                    parameters: e.definition.parameters.clone(),
                }
            })
            .collect()
    }
}

pub struct ToolSearchTool;

impl Tool for ToolSearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "tool_search".into(),
            description: "Load more tools, so that you can call them. Give the names you know, such as `task_plan, subagent`, or keywords to search for.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Tool names separated by commas, keywords, or regex:<pattern>" },
                    "limit": { "type": "integer", "description": "Most tools to load in a keyword search (default 5)" },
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
        let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(5) as usize;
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
