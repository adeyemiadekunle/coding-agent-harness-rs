use crate::paths::PathExt;
use anyhow::{bail, Context, Result};
use kestrel_core::skills::{
    parse_skill_markdown, PortableSkillCatalog, SkillFrontmatter, SkillSummary,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};

const MAX_DISCOVERED_SKILLS: usize = 128;
const MAX_EXAMINED_SKILL_DIRS: usize = 256;
const MAX_DISCOVERED_TOTAL_BYTES: usize = 2 * 1024 * 1024;
const MAX_SKILL_MD_BYTES: u64 = 128 * 1024;
const MAX_SKILL_RESOURCE_BYTES: usize = 64 * 1024;
const MAX_AUTO_ACTIVATED_SKILLS: usize = 2;
const MAX_AUTO_ACTIVATED_CHARS: usize = 12_000;

/// Origin of a discovered skill, ordered by discovery precedence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillSource {
    WorkspaceKestrel,
    WorkspaceAgents,
    WorkspaceClaude,
    Plugin(String),
    ExtraDir,
    UserKestrel,
    UserAgents,
    UserClaude,
    Builtin,
}

impl SkillSource {
    pub fn label(&self) -> String {
        match self {
            Self::WorkspaceKestrel => "workspace(.kestrel)".into(),
            Self::WorkspaceAgents => "workspace(.agents)".into(),
            Self::WorkspaceClaude => "workspace(.claude)".into(),
            Self::Plugin(name) => format!("plugin:{name}"),
            Self::ExtraDir => "extra".into(),
            Self::UserKestrel => "user(.kestrel)".into(),
            Self::UserAgents => "user(.agents)".into(),
            Self::UserClaude => "user(.claude)".into(),
            Self::Builtin => "built-in".into(),
        }
    }

    pub fn is_read_only_compat(&self) -> bool {
        matches!(
            self,
            Self::WorkspaceAgents | Self::WorkspaceClaude | Self::UserAgents | Self::UserClaude
        )
    }
}

/// Discovered skill loaded from disk or embedded as a built-in.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillRecord {
    pub meta: SkillFrontmatter,
    pub body: String,
    pub root_dir: PathBuf,
    pub skill_file: PathBuf,
    pub source: SkillSource,
}

impl SkillRecord {
    /// The tools the skill asks for, by the names they have here.
    pub fn tools(&self) -> Vec<&str> {
        let mut tools: Vec<&str> = Vec::new();
        for name in &self.meta.allowed_tools {
            // Claude Code can limit a tool to some commands: `Bash(git diff:*)`.
            let name = name.split('(').next().unwrap_or_default().trim();
            let name = match name {
                "Read" => "read_file",
                "Write" => "write_file",
                "Edit" | "MultiEdit" => "edit_file",
                "Bash" => "bash",
                "Glob" => "glob_files",
                "Grep" => "grep_search",
                "LS" => "list_dir",
                "Task" | "Agent" => "subagent",
                "TodoWrite" => "task_plan",
                "WebFetch" => "web_fetch",
                "WebSearch" => "web_search",
                other => other,
            };
            if !name.is_empty() && !tools.contains(&name) {
                tools.push(name);
            }
        }
        tools
    }
}

/// Multi-root `SKILL.md` discovery manager with progressive-disclosure rendering
/// and symlink-confined bundled resource reading.
#[derive(Debug, Clone, Default)]
pub struct SkillManager {
    skills: BTreeMap<String, SkillRecord>,
    catalog: PortableSkillCatalog,
}

impl SkillManager {
    /// Creates an empty skill manager with zero filesystem I/O (ideal for benchmarks/unit tests).
    pub fn empty() -> Self {
        Self::default()
    }

    /// Discovers skills across workspace, extra/plugin directories, and user config roots.
    ///
    /// Precedence (highest wins on duplicate skill name):
    /// 1. `<workspace>/.kestrel/skills/`
    /// 2. `<workspace>/.agents/skills/` (read-only cross-agent compat)
    /// 3. `<workspace>/.claude/skills/` (read-only cross-agent compat)
    /// 4. Extra/plugin directories in provided order
    /// 5. `~/.config/kestrel/skills/`
    /// 6. `~/.agents/skills/` (read-only cross-agent compat)
    /// 7. `~/.claude/skills/` (read-only cross-agent compat)
    pub fn discover(workspace_root: &Path, extra_dirs: &[(PathBuf, SkillSource)]) -> Self {
        let mut roots: Vec<(PathBuf, SkillSource)> = vec![
            (
                workspace_root.join(".kestrel").join("skills"),
                SkillSource::WorkspaceKestrel,
            ),
            (
                workspace_root.join(".agents").join("skills"),
                SkillSource::WorkspaceAgents,
            ),
            (
                workspace_root.join(".claude").join("skills"),
                SkillSource::WorkspaceClaude,
            ),
        ];
        roots.extend(extra_dirs.iter().cloned());
        if let Some(conf_dir) = dirs::config_dir() {
            roots.push((
                conf_dir.join("kestrel").join("skills"),
                SkillSource::UserKestrel,
            ));
        }
        if let Some(home_dir) = dirs::home_dir() {
            roots.push((
                home_dir.join(".agents").join("skills"),
                SkillSource::UserAgents,
            ));
            roots.push((
                home_dir.join(".claude").join("skills"),
                SkillSource::UserClaude,
            ));
        }
        Self::discover_from_roots(&roots)
    }

    /// Discovers skills strictly from the specified `(directory, source)` list (in priority order).
    /// Useful for isolated tests and SDK `skill_dir(...)` customization.
    pub fn discover_from_roots(roots: &[(PathBuf, SkillSource)]) -> Self {
        let mut skills: BTreeMap<String, SkillRecord> = BTreeMap::new();
        let mut examined_dirs = 0usize;
        let mut total_bytes = 0usize;
        'roots: for (root, source) in roots {
            if skills.len() >= MAX_DISCOVERED_SKILLS
                || examined_dirs >= MAX_EXAMINED_SKILL_DIRS
                || total_bytes >= MAX_DISCOVERED_TOTAL_BYTES
            {
                break;
            }
            if !root.is_dir() {
                continue;
            }
            let Ok(root_canon) = root.canonical() else {
                continue;
            };
            let Ok(entries) = std::fs::read_dir(&root_canon) else {
                continue;
            };
            let mut dirs: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            dirs.sort();

            for dir in dirs {
                if skills.len() >= MAX_DISCOVERED_SKILLS
                    || examined_dirs >= MAX_EXAMINED_SKILL_DIRS
                    || total_bytes >= MAX_DISCOVERED_TOTAL_BYTES
                {
                    break 'roots;
                }
                examined_dirs += 1;
                let Ok(dir_canon) = dir.canonical() else {
                    continue;
                };
                if !dir_canon.starts_with(&root_canon) {
                    // Reject symlinked skill directories escaping the root.
                    continue;
                }
                let skill_file = dir_canon.join("SKILL.md");
                if !skill_file.is_file() {
                    continue;
                }
                let Ok(file_canon) = skill_file.canonical() else {
                    continue;
                };
                if !file_canon.starts_with(&dir_canon) {
                    continue;
                }
                let Ok(file_meta) = std::fs::metadata(&file_canon) else {
                    continue;
                };
                if file_meta.len() > MAX_SKILL_MD_BYTES {
                    continue;
                }
                let Ok(file) = std::fs::File::open(&file_canon) else {
                    continue;
                };
                let mut raw_bytes = Vec::with_capacity((file_meta.len() as usize).min(16 * 1024));
                if std::io::Read::read_to_end(
                    &mut std::io::Read::take(file, MAX_SKILL_MD_BYTES + 1),
                    &mut raw_bytes,
                )
                .is_err()
                    || (raw_bytes.len() as u64) > MAX_SKILL_MD_BYTES
                {
                    continue;
                }
                // Charge examined bytes against the aggregate discovery budget BEFORE duplicate
                // checks so repeated duplicate-name files cannot force unbounded I/O.
                total_bytes = total_bytes.saturating_add(raw_bytes.len());
                if total_bytes > MAX_DISCOVERED_TOTAL_BYTES {
                    break 'roots;
                }
                let Ok(raw) = String::from_utf8(raw_bytes) else {
                    continue;
                };
                let fallback_name = dir_canon
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("skill");
                let parsed = parse_skill_markdown(&raw, fallback_name);
                let key = parsed.frontmatter.name.trim().to_ascii_lowercase();
                if key.is_empty() || skills.contains_key(&key) {
                    continue;
                }
                skills.insert(
                    key,
                    SkillRecord {
                        meta: parsed.frontmatter,
                        body: parsed.body,
                        root_dir: dir_canon,
                        skill_file: file_canon,
                        source: source.clone(),
                    },
                );
            }
        }
        Self::from_records(skills)
    }

    fn from_records(skills: BTreeMap<String, SkillRecord>) -> Self {
        let summaries: Vec<SkillSummary> = skills
            .values()
            .map(|r| SkillSummary::from(&r.meta))
            .collect();
        let catalog = PortableSkillCatalog::from_summaries(summaries);
        Self { skills, catalog }
    }

    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    pub fn len(&self) -> usize {
        self.skills.len()
    }

    pub fn list(&self) -> Vec<&SkillRecord> {
        self.skills.values().collect()
    }

    pub fn get(&self, name: &str) -> Option<&SkillRecord> {
        let key = name.trim().trim_start_matches('/').to_ascii_lowercase();
        self.skills.get(&key)
    }

    pub fn search(&self, query: &str, limit: usize) -> Vec<&SkillRecord> {
        self.catalog
            .search(query, limit)
            .into_iter()
            .filter_map(|s| self.get(&s.name))
            .collect()
    }

    /// Renders the compact `<available_skills>` progressive-disclosure index for the system prompt.
    pub fn render_prompt_index(&self) -> Option<String> {
        self.catalog.render_prompt_index()
    }

    /// Extracts file-like tokens from a prompt and returns skills auto-activated by frontmatter
    /// `triggers` or `globs`, excluding already-activated skills in the session and enforcing a
    /// strict context budget.
    pub fn select_auto_activated(
        &self,
        prompt: &str,
        extra_paths: &[String],
        already_activated: &HashSet<String>,
    ) -> Vec<&SkillRecord> {
        let mut candidate_paths: Vec<String> = extra_paths.to_vec();
        for tok in prompt.split_whitespace() {
            let cleaned = tok
                .trim_start_matches(['`', '"', '\'', '(', '[', '{', '<'])
                .trim_end_matches([
                    '.', '?', '!', ',', ';', ':', '`', '"', '\'', ')', ']', '}', '>',
                ]);
            if (cleaned.contains('/') || cleaned.contains('.')) && cleaned.len() <= 200 {
                candidate_paths.push(cleaned.to_string());
            }
        }
        let matched = self.catalog.match_triggers(prompt, &candidate_paths);
        let mut selected = Vec::new();
        let mut total_chars = 0usize;
        for name in matched {
            let key = name.to_ascii_lowercase();
            if already_activated.contains(&key) {
                continue;
            }
            if let Some(rec) = self.skills.get(&key) {
                if selected.len() >= MAX_AUTO_ACTIVATED_SKILLS {
                    break;
                }
                if total_chars + rec.body.len() > MAX_AUTO_ACTIVATED_CHARS {
                    continue;
                }
                total_chars += rec.body.len();
                selected.push(rec);
            }
        }
        selected
    }

    /// What the model needs besides the instructions of a skill: where it is, the files that come
    /// with it, and what its tools are called here.
    pub fn details(&self, skill: &SkillRecord) -> String {
        const SHOWN: usize = 32;
        let files = self.list_resources(&skill.meta.name).unwrap_or_default();
        let mut out = String::new();
        if !files.is_empty() {
            let more = files.len().saturating_sub(SHOWN);
            let mut list = files[..files.len().min(SHOWN)].join(", ");
            if more > 0 {
                list.push_str(&format!(" (+{more} more)"));
            }
            out.push_str(&format!(
                "Folder: {}\nFiles in it (read them with `skill_load({{ name, path }})`): {list}\n",
                skill.root_dir.display()
            ));
        }
        let tools = skill.tools();
        if !tools.is_empty() {
            out.push_str(&format!("Tools it uses: {}\n", tools.join(", ")));
        }
        if skill.source.is_read_only_compat() {
            out.push_str(
                "It may name tools of another agent: Read is read_file, Write is write_file, Edit \
                 is edit_file, Glob is glob_files, Grep is grep_search, Bash is bash and Task or \
                 Agent is subagent.\n",
            );
        }
        out
    }

    /// Lists bundled resource files (excluding `SKILL.md`) confined inside the skill's root dir.
    pub fn list_resources(&self, name: &str) -> Result<Vec<String>> {
        let rec = self
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("skill '{}' not found", name))?;
        if !rec.root_dir.is_dir() {
            return Ok(Vec::new());
        }
        let root_canon = rec.root_dir.canonical().with_context(|| {
            format!(
                "failed canonicalizing skill root {}",
                rec.root_dir.display()
            )
        })?;
        let mut out = Vec::new();
        collect_confined_files(&root_canon, &root_canon, 0, &mut out);
        out.sort();
        Ok(out)
    }

    /// Safely reads a bundled resource file inside a skill's root directory, blocking any
    /// absolute path, `..` traversal, or symlink escape outside `skill.root_dir`.
    pub fn read_resource(&self, name: &str, rel_path: &str) -> Result<String> {
        let rec = self
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("skill '{}' not found", name))?;
        let rel = Path::new(rel_path.trim());
        if rel.as_os_str().is_empty() || rel.is_absolute() {
            bail!(
                "resource path must be a relative path inside skill '{}'",
                rec.meta.name
            );
        }
        for comp in rel.components() {
            if matches!(
                comp,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            ) {
                bail!(
                    "path traversal rejected for skill '{}' resource '{}'",
                    rec.meta.name,
                    rel_path
                );
            }
        }

        let root_canon = rec
            .root_dir
            .canonical()
            .with_context(|| format!("skill root unavailable: {}", rec.root_dir.display()))?;
        let candidate = root_canon.join(rel);
        let target_canon = candidate.canonical().with_context(|| {
            format!(
                "resource '{}' not found in skill '{}'",
                rel_path, rec.meta.name
            )
        })?;
        if !target_canon.starts_with(&root_canon) {
            bail!(
                "symlink escape blocked: '{}' resolves outside skill '{}' root",
                rel_path,
                rec.meta.name
            );
        }
        if !target_canon.is_file() {
            bail!("resource '{}' is not a regular file", rel_path);
        }

        use std::io::Read;
        let file = std::fs::File::open(&target_canon)
            .with_context(|| format!("failed opening resource {}", target_canon.display()))?;
        let mut bytes = Vec::with_capacity(MAX_SKILL_RESOURCE_BYTES.min(8192) + 1);
        file.take((MAX_SKILL_RESOURCE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .with_context(|| format!("failed reading resource {}", target_canon.display()))?;
        let truncated = bytes.len() > MAX_SKILL_RESOURCE_BYTES;
        if truncated {
            bytes.truncate(MAX_SKILL_RESOURCE_BYTES);
        }
        let mut text = String::from_utf8_lossy(&bytes).to_string();
        if truncated {
            text.push_str("\n...[resource truncated at 64 KiB]");
        }
        Ok(text)
    }

    /// Scaffolds a new skill directory `<base_dir>/<name>/SKILL.md` + `references/`.
    pub fn scaffold_skill(base_dir: &Path, name: &str, description: &str) -> Result<PathBuf> {
        let clean = name.trim();
        if clean.is_empty()
            || clean.len() > 64
            || !clean
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!("invalid skill name '{name}': use 1-64 ASCII letters, digits, '-' or '_'");
        }
        std::fs::create_dir_all(base_dir)
            .with_context(|| format!("failed creating skills root {}", base_dir.display()))?;
        let base_canon = base_dir
            .canonical()
            .with_context(|| format!("failed canonicalizing skills root {}", base_dir.display()))?;
        let skill_dir = base_canon.join(clean);
        if let Ok(meta) = std::fs::symlink_metadata(&skill_dir) {
            if meta.file_type().is_symlink() {
                bail!(
                    "refusing to scaffold skill into symlinked destination {}",
                    skill_dir.display()
                );
            }
            if let Ok(dir_canon) = skill_dir.canonical() {
                if !dir_canon.starts_with(&base_canon) {
                    bail!(
                        "refusing to scaffold skill outside root {}",
                        base_canon.display()
                    );
                }
            }
        }
        let skill_file = skill_dir.join("SKILL.md");
        if std::fs::symlink_metadata(&skill_file).is_ok() {
            bail!("skill already exists at {}", skill_file.display());
        }
        let refs_dir = skill_dir.join("references");
        if let Ok(meta) = std::fs::symlink_metadata(&refs_dir) {
            if meta.file_type().is_symlink() {
                bail!(
                    "refusing to scaffold skill into symlinked references dir {}",
                    refs_dir.display()
                );
            }
        }
        std::fs::create_dir_all(&refs_dir)
            .with_context(|| format!("failed creating skill dir {}", skill_dir.display()))?;
        let skill_dir_canon = skill_dir
            .canonical()
            .with_context(|| format!("failed canonicalizing {}", skill_dir.display()))?;
        if !skill_dir_canon.starts_with(&base_canon) {
            bail!(
                "refusing to scaffold skill outside root {}",
                base_canon.display()
            );
        }
        let desc = if description.trim().is_empty() {
            format!("Specialized workflow instructions for {clean}")
        } else {
            description.trim().to_string()
        };
        let desc_quoted = serde_json::to_string(&desc).unwrap_or_else(|_| format!("\"{desc}\""));
        let content = format!(
            "---\n\
name: {clean}\n\
description: {desc_quoted}\n\
# Optional automatic activation filters:\n\
# globs: [\"**/*.rs\"]\n\
# triggers: [\"{clean}\"]\n\
tags: [custom]\n\
---\n\n\
# {clean}\n\n\
Describe the exact step-by-step workflow, verification checklist, and edge cases Kestrel should follow when this skill is active.\n"
        );
        std::fs::write(&skill_file, content)
            .with_context(|| format!("failed writing {}", skill_file.display()))?;
        Ok(skill_file)
    }
}

fn collect_confined_files(root_canon: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) {
    if depth > 4 || out.len() >= 100 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= 100 {
            break;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let Ok(canon) = path.canonical() else {
            continue;
        };
        if !canon.starts_with(root_canon) {
            continue;
        }
        if canon.is_dir() {
            if meta.file_type().is_symlink() {
                continue;
            }
            collect_confined_files(root_canon, &canon, depth + 1, out);
        } else if canon.is_file() {
            if let Ok(rel) = canon.strip_prefix(root_canon) {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                if rel_str != "SKILL.md" {
                    out.push(rel_str);
                }
            }
        }
    }
}
