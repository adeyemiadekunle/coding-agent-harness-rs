use crate::types::ToolDefinition;
use crate::vm::VmToolSearchHit;
use regex::Regex;
use std::collections::{BTreeMap, HashMap};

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
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase())
        .collect()
}

#[derive(Clone)]
struct PortableEntry {
    definition: ToolDefinition,
    lower_name: String,
    ts_signature: String,
    term_freqs: HashMap<String, f64>,
    doc_len: f64,
}

impl PortableEntry {
    fn hit(&self, score: f64) -> VmToolSearchHit {
        VmToolSearchHit {
            name: self.definition.name.clone(),
            score,
            signature: self.ts_signature.clone(),
            description: self.definition.description.clone(),
            parameters: self.definition.parameters.clone(),
        }
    }
}

/// WASM-portable Okapi BM25 + Regex inverted-index catalog over `ToolDefinition`s.
#[derive(Default)]
pub struct PortableToolCatalog {
    entries: Vec<PortableEntry>,
    by_name: BTreeMap<String, usize>,
    postings: HashMap<String, Vec<(usize, f64)>>,
}

impl PortableToolCatalog {
    /// Builds an inverted-index Okapi BM25 + regex tool catalog.
    ///
    /// ```rust
    /// use kestrel_core::tool_search::PortableToolCatalog;
    /// use kestrel_core::types::ToolDefinition;
    /// use serde_json::json;
    ///
    /// let catalog = PortableToolCatalog::build(vec![ToolDefinition {
    ///     name: "read_file".into(),
    ///     description: "Read a source file from disk".into(),
    ///     parameters: json!({"type": "object"}),
    /// }]);
    /// let hits = catalog.search("read source file", 3);
    /// assert_eq!(hits[0].name, "read_file");
    /// ```
    pub fn build(defs: Vec<ToolDefinition>) -> Self {
        let mut entries = Vec::with_capacity(defs.len());
        let mut by_name = BTreeMap::new();
        let mut df: HashMap<String, usize> = HashMap::new();
        let mut total_len = 0.0f64;

        for definition in defs {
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
            entries.push(PortableEntry {
                definition,
                lower_name,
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

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }

    /// The place of a tool in the list that the catalog was built from.
    pub fn position(&self, name: &str) -> Option<usize> {
        self.by_name.get(name).copied()
    }

    /// The tools a query lists by name, and nothing else.
    fn named(&self, query: &str) -> Option<Vec<VmToolSearchHit>> {
        let names = query.strip_prefix("select:").unwrap_or(query);
        names
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(|name| name.trim_matches(['`', '"', '\'']))
            .filter(|name| !name.is_empty())
            .map(|name| {
                let name = name.strip_prefix("tools.").unwrap_or(name);
                Some(self.entries[*self.by_name.get(name)?].hit(100.0))
            })
            .collect()
    }

    /// Finds tools by exact names, or with a regular expression (`regex:<pat>` or `/<pat>/`), or by
    /// keywords (Okapi BM25 with `k1=1.5, b=0.75`).
    pub fn search(&self, query: &str, limit: usize) -> Vec<VmToolSearchHit> {
        let trimmed = query.trim();
        let limit = limit.clamp(1, 50);

        if trimmed.is_empty() {
            return self
                .entries
                .iter()
                .take(limit)
                .map(|e| e.hit(1.0))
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
                    .map(|(idx, score)| self.entries[idx].hit(score))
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
            .map(|idx| self.entries[idx].hit(scores[idx]))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tools_are_found_by_name_and_in_any_script() {
        let tool = |name: &str, description: &str| ToolDefinition {
            name: name.into(),
            description: description.into(),
            parameters: json!({ "type": "object" }),
        };
        let catalog = PortableToolCatalog::build(vec![
            tool("read_file", "Read a file"),
            tool("write_file", "Write a file"),
            tool("погода", "Показывает прогноз погоды"),
        ]);
        let names = |query: &str| -> Vec<String> {
            let hits = catalog.search(query, 1).into_iter();
            hits.map(|hit| hit.name).collect()
        };
        assert_eq!(
            names("write_file, `tools.read_file`"),
            ["write_file", "read_file"]
        );
        assert_eq!(names("select:read_file"), ["read_file"]);
        assert_eq!(names("прогноз"), ["погода"]);
        assert_eq!(catalog.position("write_file"), Some(1));
    }
}
