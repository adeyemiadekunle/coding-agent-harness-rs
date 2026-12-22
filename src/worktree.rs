use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

static WT_SEQ: AtomicU64 = AtomicU64::new(1);
static GIT_WORKTREE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeInfo {
    pub id: String,
    pub branch: String,
    pub path: PathBuf,
    pub base_ref: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeMergeOutcome {
    pub id: String,
    pub branch: String,
    pub path: PathBuf,
    pub merged: bool,
    pub had_changes: bool,
    pub cleaned_up: bool,
    pub conflicts: Vec<String>,
    pub summary: String,
    pub diff: String,
}

/// Manages ephemeral isolated Git worktrees under `<workspace>/.kestrel/worktrees/<id>`
/// (or legacy `.harness/worktrees/<id>`) on branches `kestrel/<id>`, enabling conflict-safe
/// parallel write subagents.
pub struct WorktreeManager;

impl WorktreeManager {
    pub fn worktrees_dir(workspace_root: &Path) -> PathBuf {
        crate::config::workspace_data_dir(workspace_root).join("worktrees")
    }

    /// Returns both primary (`.kestrel/worktrees`) and legacy (`.harness/worktrees`) roots so
    /// active legacy worktrees remain discoverable after a workspace switches to `.kestrel`.
    pub fn managed_worktrees_dirs(workspace_root: &Path) -> [PathBuf; 2] {
        [
            workspace_root.join(".kestrel").join("worktrees"),
            workspace_root.join(".harness").join("worktrees"),
        ]
    }

    pub fn is_git_repo(workspace_root: &Path) -> bool {
        Command::new("git")
            .args(["rev-parse", "--is-inside-work-tree"])
            .current_dir(workspace_root)
            .output()
            .is_ok_and(|o| o.status.success())
    }

    fn git_run(dir: &Path, args: &[&str]) -> Result<(bool, String, String)> {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .with_context(|| format!("failed spawning git {:?}", args))?;
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        Ok((out.status.success(), stdout, stderr))
    }

    /// Returns the workspace's relative path inside the Git repository root, if nested.
    pub fn repo_relative_subdir(workspace_root: &Path) -> Option<PathBuf> {
        let canon = workspace_root
            .canonicalize()
            .unwrap_or_else(|_| workspace_root.to_path_buf());
        let (true, top_raw, _) = Self::git_run(&canon, &["rev-parse", "--show-toplevel"]).ok()?
        else {
            return None;
        };
        let top = PathBuf::from(top_raw.trim());
        let top_canon = top.canonicalize().unwrap_or(top);
        let rel = canon.strip_prefix(&top_canon).ok()?;
        if rel.as_os_str().is_empty() {
            None
        } else {
            Some(rel.to_path_buf())
        }
    }

    /// Ensures the workspace's `.kestrel/` (and legacy `.harness/`) directories are listed in the
    /// repo's local `.git/info/exclude` (anchored relative to the Git toplevel, including nested
    /// workspaces) so ephemeral worktrees never show up as untracked files in `git status`.
    fn ensure_local_git_exclude(workspace_root: &Path) {
        if let Ok((true, git_dir_raw, _)) =
            Self::git_run(workspace_root, &["rev-parse", "--git-common-dir"])
        {
            let git_dir_str = git_dir_raw.trim();
            if git_dir_str.is_empty() {
                return;
            }
            let git_dir = PathBuf::from(git_dir_str);
            let resolved = if git_dir.is_absolute() {
                git_dir
            } else {
                workspace_root.join(git_dir)
            };
            let exclude_path = resolved.join("info").join("exclude");
            if let Some(parent) = exclude_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let rel_opt = Self::repo_relative_subdir(workspace_root);
            let mut updated = std::fs::read_to_string(&exclude_path).unwrap_or_default();
            let mut changed = false;
            for dir_name in [".kestrel", ".harness"] {
                let pattern = match &rel_opt {
                    Some(rel) => {
                        format!("/{}/{dir_name}/", rel.to_string_lossy().replace('\\', "/"))
                    }
                    None => format!("/{dir_name}/"),
                };
                let unanchored = format!("{dir_name}/");
                let already = updated
                    .lines()
                    .any(|l| l.trim() == pattern || (rel_opt.is_none() && l.trim() == unanchored));
                if !already {
                    if !updated.is_empty() && !updated.ends_with('\n') {
                        updated.push('\n');
                    }
                    updated.push_str(&pattern);
                    updated.push('\n');
                    changed = true;
                }
            }
            if changed {
                let _ = std::fs::write(&exclude_path, updated);
            }
        }
    }

    fn sanitize_label(label: &str) -> String {
        let mut out = String::new();
        let mut last_dash = false;
        for ch in label.chars() {
            if ch.is_ascii_alphanumeric() {
                out.push(ch.to_ascii_lowercase());
                last_dash = false;
            } else if !last_dash && !out.is_empty() {
                out.push('-');
                last_dash = true;
            }
            if out.len() >= 24 {
                break;
            }
        }
        out.trim_matches('-').to_string()
    }

    /// Creates a new isolated git worktree under `.harness/worktrees/<id>` on branch `harness/<id>`.
    pub fn create(
        workspace_root: &Path,
        label: Option<&str>,
        base_ref: Option<&str>,
    ) -> Result<WorktreeInfo> {
        let _guard = GIT_WORKTREE_LOCK.lock().unwrap();
        let canon_root = workspace_root
            .canonicalize()
            .unwrap_or_else(|_| workspace_root.to_path_buf());
        if !Self::is_git_repo(&canon_root) {
            bail!(
                "workspace '{}' is not a git repository; git worktrees require a git repo",
                canon_root.display()
            );
        }

        let base = base_ref.unwrap_or("HEAD").trim();
        let (ok, rev_out, rev_err) = Self::git_run(&canon_root, &["rev-parse", "--verify", base])?;
        if !ok {
            bail!(
                "base ref '{base}' could not be resolved (ensure the repository has at least one commit): {}",
                rev_err.trim()
            );
        }
        let resolved_base = rev_out.trim().to_string();

        Self::ensure_local_git_exclude(&canon_root);
        let wt_dir = Self::worktrees_dir(&canon_root);
        std::fs::create_dir_all(&wt_dir)
            .with_context(|| format!("failed creating worktrees dir {}", wt_dir.display()))?;

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let seq = WT_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let suffix = label
            .map(Self::sanitize_label)
            .filter(|s| !s.is_empty())
            .map(|s| format!("-{s}"))
            .unwrap_or_default();
        let id = format!("wt-{now}-{pid}-{seq}{suffix}");
        let branch = format!("kestrel/{id}");
        let wt_path = wt_dir.join(&id);
        let wt_path_str = wt_path.to_string_lossy().to_string();

        let (ok, _stdout, stderr) = Self::git_run(
            &canon_root,
            &[
                "worktree",
                "add",
                "-b",
                &branch,
                &wt_path_str,
                &resolved_base,
            ],
        )?;
        if !ok {
            bail!("git worktree add failed: {}", stderr.trim());
        }

        let canonical_wt = wt_path.canonicalize().unwrap_or(wt_path);
        Ok(WorktreeInfo {
            id,
            branch,
            path: canonical_wt,
            base_ref: resolved_base,
        })
    }

    /// Lists all managed worktrees under both `<workspace>/.kestrel/worktrees/` and legacy
    /// `<workspace>/.harness/worktrees/` so in-flight legacy worktrees remain discoverable.
    pub fn list(workspace_root: &Path) -> Result<Vec<WorktreeInfo>> {
        let canon_root = workspace_root
            .canonicalize()
            .unwrap_or_else(|_| workspace_root.to_path_buf());
        if !Self::is_git_repo(&canon_root) {
            return Ok(Vec::new());
        }
        let [kestrel_dir, legacy_dir] = Self::managed_worktrees_dirs(&canon_root);
        let kestrel_dir_canon = kestrel_dir
            .canonicalize()
            .unwrap_or_else(|_| kestrel_dir.clone());
        let legacy_dir_canon = legacy_dir
            .canonicalize()
            .unwrap_or_else(|_| legacy_dir.clone());

        let (ok, stdout, stderr) =
            Self::git_run(&canon_root, &["worktree", "list", "--porcelain"])?;
        if !ok {
            bail!("git worktree list failed: {}", stderr.trim());
        }

        let mut results = Vec::new();
        let mut cur_path: Option<PathBuf> = None;
        let mut cur_head = String::new();
        let mut cur_branch = String::new();

        let flush = |cur_path: &mut Option<PathBuf>,
                     cur_head: &mut String,
                     cur_branch: &mut String,
                     out: &mut Vec<WorktreeInfo>| {
            if let Some(p) = cur_path.take() {
                let cp = p.canonicalize().unwrap_or(p);
                let in_kestrel = cp.starts_with(&kestrel_dir_canon) || cp.starts_with(&kestrel_dir);
                let in_legacy = cp.starts_with(&legacy_dir_canon) || cp.starts_with(&legacy_dir);
                if in_kestrel || in_legacy {
                    let id = cp
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("unknown")
                        .to_string();
                    let branch = if cur_branch.is_empty() {
                        if in_legacy {
                            format!("harness/{id}")
                        } else {
                            format!("kestrel/{id}")
                        }
                    } else {
                        cur_branch.clone()
                    };
                    out.push(WorktreeInfo {
                        id,
                        branch,
                        path: cp,
                        base_ref: cur_head.clone(),
                    });
                }
            }
            cur_head.clear();
            cur_branch.clear();
        };

        for line in stdout.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                flush(&mut cur_path, &mut cur_head, &mut cur_branch, &mut results);
            } else if let Some(rest) = trimmed.strip_prefix("worktree ") {
                cur_path = Some(PathBuf::from(rest.trim()));
            } else if let Some(rest) = trimmed.strip_prefix("HEAD ") {
                cur_head = rest.trim().to_string();
            } else if let Some(rest) = trimmed.strip_prefix("branch ") {
                let b = rest.trim();
                cur_branch = b.strip_prefix("refs/heads/").unwrap_or(b).to_string();
            }
        }
        flush(&mut cur_path, &mut cur_head, &mut cur_branch, &mut results);
        Ok(results)
    }

    pub fn resolve(workspace_root: &Path, id_or_branch: &str) -> Result<WorktreeInfo> {
        let needle = id_or_branch.trim();
        let all = Self::list(workspace_root)?;
        all.into_iter()
            .find(|w| w.id == needle || w.branch == needle)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "harness worktree '{needle}' not found (use `worktree_list` to inspect active worktrees)"
                )
            })
    }

    /// Commits any staged, unstaged, or untracked changes inside a harness worktree so
    /// git merge can cleanly bring them into the parent workspace.
    pub fn commit_all_if_dirty(wt_path: &Path, message: &str) -> Result<bool> {
        let (ok, status_out, stderr) = Self::git_run(wt_path, &["status", "--porcelain"])?;
        if !ok {
            bail!("git status failed in worktree: {}", stderr.trim());
        }
        if status_out.trim().is_empty() {
            return Ok(false);
        }
        let (add_ok, _, add_err) = Self::git_run(wt_path, &["add", "-A"])?;
        if !add_ok {
            bail!("git add -A failed in worktree: {}", add_err.trim());
        }
        let (c_ok, _, c_err) = Self::git_run(
            wt_path,
            &[
                "-c",
                "user.name=kestrel",
                "-c",
                "user.email=kestrel@local",
                "commit",
                "-m",
                message,
            ],
        )?;
        if !c_ok {
            bail!("git commit failed in worktree: {}", c_err.trim());
        }
        Ok(true)
    }

    /// Returns a human-readable diff summary of committed + uncommitted changes in a harness worktree
    /// relative to the parent workspace's current `HEAD`.
    pub fn diff(workspace_root: &Path, id_or_branch: &str) -> Result<String> {
        let canon_root = workspace_root
            .canonicalize()
            .unwrap_or_else(|_| workspace_root.to_path_buf());
        let wt = Self::resolve(&canon_root, id_or_branch)?;

        let mut sections = Vec::new();
        sections.push(format!(
            "Worktree: {} (branch: {}, path: {})",
            wt.id,
            wt.branch,
            wt.path.display()
        ));

        if let Ok((true, stat, _)) = Self::git_run(
            &canon_root,
            &["diff", "--stat", &format!("HEAD...{}", wt.branch)],
        ) {
            if !stat.trim().is_empty() {
                sections.push(format!(
                    "--- Committed Diff Stat (HEAD...{}) ---\n{}",
                    wt.branch,
                    stat.trim()
                ));
            }
        }
        if let Ok((true, committed, _)) =
            Self::git_run(&canon_root, &["diff", &format!("HEAD...{}", wt.branch)])
        {
            if !committed.trim().is_empty() {
                sections.push(format!("--- Committed Diff ---\n{}", committed.trim()));
            }
        }
        if let Ok((true, st, _)) = Self::git_run(&wt.path, &["status", "--short"]) {
            if !st.trim().is_empty() {
                sections.push(format!("--- Uncommitted Status ---\n{}", st.trim()));
            }
        }
        if let Ok((true, unstaged, _)) = Self::git_run(&wt.path, &["diff", "HEAD"]) {
            if !unstaged.trim().is_empty() {
                sections.push(format!("--- Uncommitted Diff ---\n{}", unstaged.trim()));
            }
        }

        if sections.len() == 1 {
            sections.push("(no changes relative to HEAD)".into());
        }
        Ok(sections.join("\n\n"))
    }

    /// Merges a harness worktree branch back into the parent workspace.
    /// - Serialized across threads with `MERGE_LOCK` so parallel workers never race on the parent index.
    /// - If conflict-free, completes the merge and optionally cleans up the worktree and branch.
    /// - If conflicts occur, aborts the merge cleanly so the parent workspace stays intact,
    ///   and preserves the worktree + branch while returning the conflicted files and diff.
    pub fn merge_into_workspace(
        workspace_root: &Path,
        id_or_branch: &str,
        cleanup_on_success: bool,
    ) -> Result<WorktreeMergeOutcome> {
        let _guard = GIT_WORKTREE_LOCK.lock().unwrap();
        let canon_root = workspace_root
            .canonicalize()
            .unwrap_or_else(|_| workspace_root.to_path_buf());
        let wt = Self::resolve(&canon_root, id_or_branch)?;

        let _ =
            Self::commit_all_if_dirty(&wt.path, &format!("harness worktree changes ({})", wt.id))?;

        let (cnt_ok, cnt_out, cnt_err) = Self::git_run(
            &canon_root,
            &["rev-list", "--count", &format!("HEAD..{}", wt.branch)],
        )?;
        if !cnt_ok {
            bail!("git rev-list failed: {}", cnt_err.trim());
        }
        let ahead: usize = cnt_out.trim().parse().unwrap_or(0);
        if ahead == 0 {
            let mut cleaned = false;
            if cleanup_on_success && Self::remove_unlocked(&canon_root, &wt, true).is_ok() {
                cleaned = true;
            }
            return Ok(WorktreeMergeOutcome {
                id: wt.id,
                branch: wt.branch,
                path: wt.path,
                merged: true,
                had_changes: false,
                cleaned_up: cleaned,
                conflicts: Vec::new(),
                summary: "Worktree had no new commits relative to HEAD.".into(),
                diff: String::new(),
            });
        }

        let diff_stat = Self::git_run(
            &canon_root,
            &["diff", "--stat", &format!("HEAD...{}", wt.branch)],
        )
        .map(|(_, s, _)| s.trim().to_string())
        .unwrap_or_default();

        let (merge_ok, merge_stdout, merge_stderr) = Self::git_run(
            &canon_root,
            &[
                "-c",
                "user.name=kestrel",
                "-c",
                "user.email=kestrel@local",
                "merge",
                "--no-ff",
                "--no-edit",
                &wt.branch,
            ],
        )?;

        if merge_ok {
            let mut cleaned = false;
            if cleanup_on_success && Self::remove_unlocked(&canon_root, &wt, true).is_ok() {
                cleaned = true;
            }
            let summary = format!(
                "Merged branch '{}' cleanly into workspace ({ahead} commit(s)).{}",
                wt.branch,
                if cleaned {
                    " Ephemeral worktree cleaned up."
                } else {
                    ""
                }
            );
            return Ok(WorktreeMergeOutcome {
                id: wt.id,
                branch: wt.branch,
                path: wt.path,
                merged: true,
                had_changes: true,
                cleaned_up: cleaned,
                conflicts: Vec::new(),
                summary,
                diff: diff_stat,
            });
        }

        // Capture conflict details, then abort cleanly so parent workspace is never left dirty/half-merged.
        let conflicts: Vec<String> =
            Self::git_run(&canon_root, &["diff", "--name-only", "--diff-filter=U"])
                .map(|(_, out, _)| {
                    out.lines()
                        .map(|l| l.trim().to_string())
                        .filter(|l| !l.is_empty())
                        .collect()
                })
                .unwrap_or_default();

        let conflict_diff = Self::git_run(&canon_root, &["diff"])
            .map(|(_, out, _)| out)
            .unwrap_or_default();

        let _ = Self::git_run(&canon_root, &["merge", "--abort"]);

        let summary = if conflicts.is_empty() {
            format!(
                "Merge of '{}' failed and was aborted; worktree preserved at {} ({} {}).",
                wt.branch,
                wt.path.display(),
                merge_stdout.trim(),
                merge_stderr.trim()
            )
        } else {
            format!(
                "Merge conflict in {} file(s) ({}); merge aborted cleanly and worktree preserved at {} on branch '{}'.",
                conflicts.len(),
                conflicts.join(", "),
                wt.path.display(),
                wt.branch
            )
        };

        Ok(WorktreeMergeOutcome {
            id: wt.id,
            branch: wt.branch,
            path: wt.path,
            merged: false,
            had_changes: true,
            cleaned_up: false,
            conflicts,
            summary,
            diff: conflict_diff,
        })
    }

    fn remove_unlocked(canon_root: &Path, wt: &WorktreeInfo, force: bool) -> Result<()> {
        let wt_str = wt.path.to_string_lossy().to_string();
        let args: Vec<&str> = if force {
            vec!["worktree", "remove", "--force", &wt_str]
        } else {
            vec!["worktree", "remove", &wt_str]
        };
        let (ok, _, stderr) = Self::git_run(canon_root, &args)?;
        if !ok {
            bail!("git worktree remove failed: {}", stderr.trim());
        }
        let branch_flag = if force { "-D" } else { "-d" };
        let _ = Self::git_run(canon_root, &["branch", branch_flag, &wt.branch]);
        let _ = Self::git_run(canon_root, &["worktree", "prune"]);
        Ok(())
    }

    /// Removes a harness-managed worktree and deletes its ephemeral `harness/*` branch.
    pub fn remove(workspace_root: &Path, id_or_branch: &str, force: bool) -> Result<()> {
        let _guard = GIT_WORKTREE_LOCK.lock().unwrap();
        let canon_root = workspace_root
            .canonicalize()
            .unwrap_or_else(|_| workspace_root.to_path_buf());
        let wt = Self::resolve(&canon_root, id_or_branch)?;
        Self::remove_unlocked(&canon_root, &wt, force)
    }
}
