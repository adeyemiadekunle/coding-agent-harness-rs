use crate::llm::types::ToolDefinition;
use crate::tools::search_tools::walk_files;
use crate::tools::{Tool, ToolContext, ToolOutput};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const MAX_FILES: usize = 3_000;
const MAX_TIME: Duration = Duration::from_secs(3);
const MAX_READ: u64 = 512 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SymbolKind {
    Function,
    Type,
    Trait,
    Module,
    Const,
}

impl SymbolKind {
    fn tag(self) -> &'static str {
        match self {
            Self::Function => "fn",
            Self::Type => "type",
            Self::Trait => "trait",
            Self::Module => "mod",
            Self::Const => "const",
        }
    }
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FileSymbols {
    pub rel_path: String,
    pub symbols: Vec<(usize, SymbolKind, String)>,
    pub score: f64,
}

fn is_supported_ext(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("rs" | "ts" | "tsx" | "js" | "jsx" | "py" | "go" | "c" | "h" | "cpp" | "hpp" | "java")
    )
}

fn rust_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(fn|struct|enum|trait|mod|const|type)\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap()
    })
}

fn ts_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*(?:export\s+(?:default\s+)?)?(?:async\s+)?(function|class|interface|type|enum|const)\s+([A-Za-z_$][A-Za-z0-9_$]*)").unwrap()
    })
}

fn py_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*(?:async\s+)?(def|class)\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap()
    })
}

fn go_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*(func|type)\s+(?:\([^)]*\)\s+)?([A-Za-z_][A-Za-z0-9_]*)").unwrap()
    })
}

fn extract_symbols(path: &Path, text: &str) -> Vec<(usize, SymbolKind, String)> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let re = match ext.as_str() {
        "rs" => rust_re(),
        "ts" | "tsx" | "js" | "jsx" | "java" => ts_re(),
        "py" => py_re(),
        "go" => go_re(),
        _ => ts_re(),
    };

    let mut out = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        if let Some(caps) = re.captures(line) {
            let kw = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let name = caps.get(2).map(|m| m.as_str()).unwrap_or("").to_string();
            if name.len() < 2 {
                continue;
            }
            let kind = match kw {
                "fn" | "function" | "def" | "func" => SymbolKind::Function,
                "trait" | "interface" => SymbolKind::Trait,
                "mod" => SymbolKind::Module,
                "const" => SymbolKind::Const,
                _ => SymbolKind::Type,
            };
            out.push((idx + 1, kind, name));
        }
    }
    out
}

type SymbolList = Vec<(usize, SymbolKind, String)>;
type FileRecord = (String, String, SymbolList);

pub fn build_repo_map(root: &Path, query: Option<&str>, max_tokens: usize) -> String {
    let mut file_records: Vec<FileRecord> = Vec::new();
    let query_terms: Vec<String> = query
        .unwrap_or("")
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect();

    // In a project with more files than can be read, those named in the query come first, then
    // those closest to the top.
    let mut entries: Vec<_> = walk_files(root, false, false)
        .filter(|entry| is_supported_ext(entry.path()))
        .collect();
    entries.sort_by_cached_key(|entry| {
        let path = entry.path().strip_prefix(root).unwrap_or(entry.path());
        let lower = path.to_string_lossy().to_ascii_lowercase();
        let is_named = query_terms.iter().any(|term| lower.contains(term));
        (!is_named, entry.depth(), lower)
    });
    let start = Instant::now();
    let mut unread = 0;
    for (at, entry) in entries.iter().enumerate() {
        if file_records.len() >= MAX_FILES || start.elapsed() > MAX_TIME {
            unread = entries.len() - at;
            break;
        }
        // Larger files are generated, as a rule.
        if entry.metadata().is_ok_and(|meta| meta.len() > MAX_READ) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let syms = extract_symbols(entry.path(), &text);
        if syms.is_empty() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(root)
            .unwrap_or(entry.path())
            .to_string_lossy()
            .replace('\\', "/");
        file_records.push((rel, text, syms));
    }

    if file_records.is_empty() {
        return "(no supported source symbols found)".into();
    }

    // Count cross-file identifier references for PageRank-lite symbol ranking.
    let mut word_sets: Vec<HashSet<&str>> = Vec::with_capacity(file_records.len());
    let mut ref_counts: HashMap<&str, usize> = HashMap::new();
    for (_, text, _) in &file_records {
        let words: HashSet<&str> = text
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .filter(|w| w.len() >= 3)
            .collect();
        for w in &words {
            *ref_counts.entry(*w).or_insert(0) += 1;
        }
        word_sets.push(words);
    }

    let mut ranked: Vec<FileSymbols> = file_records
        .iter()
        .enumerate()
        .map(|(i, (rel, _, syms))| {
            let mut score = syms.len() as f64 * 0.25;
            for (_, _, name) in syms {
                let refs = ref_counts
                    .get(name.as_str())
                    .copied()
                    .unwrap_or(1)
                    .saturating_sub(1);
                score += refs as f64 * 1.5;
            }
            if !query_terms.is_empty() {
                let rel_l = rel.to_ascii_lowercase();
                for qt in &query_terms {
                    if rel_l.contains(qt)
                        || syms
                            .iter()
                            .any(|(_, _, n)| n.to_ascii_lowercase().contains(qt))
                        || word_sets[i].iter().any(|w| w.eq_ignore_ascii_case(qt))
                    {
                        score += 5.0;
                    }
                }
            }
            FileSymbols {
                rel_path: rel.clone(),
                symbols: syms.clone(),
                score,
            }
        })
        .collect();

    ranked.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });

    let max_bytes = max_tokens.clamp(128, 16_384) * 4;
    let mut out = String::new();
    let count = ranked.len();
    let mut left_out = 0;
    for (at, fsym) in ranked.into_iter().enumerate() {
        let mut block = format!("{} (score {:.1}):\n", fsym.rel_path, fsym.score);
        for (line, kind, name) in fsym.symbols.iter().take(20) {
            block.push_str(&format!("  L{line}: {} {name}\n", kind.tag()));
        }
        if fsym.symbols.len() > 20 {
            block.push_str(&format!(
                "  ... (+{} more symbols)\n",
                fsym.symbols.len() - 20
            ));
        }
        if out.len() + block.len() > max_bytes {
            left_out = count - at;
            break;
        }
        out.push_str(&block);
    }

    if out.is_empty() {
        return "(repo_map budget too small)".into();
    }
    if left_out > 0 {
        out.push_str(&format!(
            "({left_out} more files did not fit: use a larger `max_tokens`, a `query` or a `path`)\n"
        ));
    }
    if unread > 0 {
        out.push_str(&format!(
            "({unread} source files were not looked at, as the project is large: name a folder with `path`)\n"
        ));
    }
    out
}

pub struct RepoMapTool;

impl Tool for RepoMapTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "repo_map".into(),
            description:
                "Build a reference-ranked, token-budgeted structural symbol map of the repository."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Subdirectory to index (default '.')" },
                    "query": { "type": "string", "description": "Optional query/symbol to boost relevant files" },
                    "max_tokens": { "type": "integer", "description": "Token budget for map output (default 1024)" }
                }
            }),
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn execute(&self, args: Value, ctx: &ToolContext) -> ToolOutput {
        let raw_path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
        let root = match ctx.policy.resolve_workspace_path(raw_path) {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e.to_string()),
        };
        let query = args.get("query").and_then(|v| v.as_str());
        let max_tokens = args
            .get("max_tokens")
            .and_then(|v| v.as_u64())
            .unwrap_or(1024) as usize;
        ToolOutput::ok(build_repo_map(&root, query, max_tokens))
    }
}
