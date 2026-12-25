use crate::paths::PathExt;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

static WT_SEQ: AtomicU64 = AtomicU64::new(1);
static GIT_WORKTREE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct WorktreeInfo {
    pub id: String,
    pub branch: String,
    pub path: PathBuf,
    pub base_ref: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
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
        crate::git::look(workspace_root, &["rev-parse", "--is-inside-work-tree"])
            .is_ok_and(|o| o.status.success())
    }

    fn git_run(dir: &Path, args: &[&str]) -> Result<(bool, String, String)> {
        let only_looks = matches!(args[0], "rev-parse" | "rev-list" | "diff")
            || matches!(args, ["worktree", "list", ..] | ["config", "--get", ..]);
        let out = if only_looks {
            crate::git::look(dir, args)?
        } else {
            crate::git::work(dir, args, &[])?
        };
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        Ok((out.status.success(), stdout, stderr))
    }

    /// For merges and commits that Kestrel makes for itself.
    const OWN_COMMIT: [&'static str; 4] =
        ["-c", "user.name=kestrel", "-c", "user.email=kestrel@local"];

    /// Like [`Self::git_run`], for commands that have to succeed. Returns what was printed.
    fn git_ok(dir: &Path, args: &[&str]) -> Result<String> {
        let (ok, stdout, stderr) = Self::git_run(dir, args)?;
        if !ok {
            bail!("git {} failed: {}", args.join(" "), stderr.trim());
        }
        Ok(stdout.trim().to_string())
    }

    fn index_path(root: &Path) -> Result<PathBuf> {
        Ok(root.join(Self::git_ok(root, &["rev-parse", "--git-path", "index"])?))
    }

    /// A new name for a temporary file, where Git keeps its own.
    fn own_file(root: &Path, kind: &str) -> Result<PathBuf> {
        let seq = WT_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!("kestrel-{kind}-{}-{seq}", std::process::id());
        Ok(Self::index_path(root)?.with_file_name(name))
    }

    /// Commits the files as they are now, with new ones but without ignored ones, on no branch and
    /// without touching the index or the files.
    fn snapshot(root: &Path, parents: &[&str]) -> Result<String> {
        let index = Self::index_path(root)?;
        let own_index = Self::own_file(root, "index")?;
        // A copy, because it tells Git which files it need not read again.
        if index.exists() {
            std::fs::copy(&index, &own_index).context("could not copy the Git index")?;
        }
        let with_own_index = |args: &[&str]| -> Result<String> {
            let out = crate::git::work(root, args, &[("GIT_INDEX_FILE", &own_index)])?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                bail!("could not record uncommitted work: {stderr}");
            }
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        };
        let tree = with_own_index(&["add", "-A"]).and_then(|_| with_own_index(&["write-tree"]));
        let _ = std::fs::remove_file(&own_index);
        let tree = tree?;
        let mut args = Self::OWN_COMMIT.to_vec();
        args.extend(["commit-tree", &tree, "-m", "uncommitted work"]);
        for parent in parents {
            args.extend(["-p", parent]);
        }
        Self::git_ok(root, &args)
    }

    /// Like [`Self::create`], but starts with the uncommitted work of the workspace, if there is
    /// any. Returns whether there was.
    pub fn create_with_current_work(
        workspace_root: &Path,
        label: Option<&str>,
    ) -> Result<(WorktreeInfo, bool)> {
        let root = workspace_root
            .canonical()
            .unwrap_or_else(|_| workspace_root.to_path_buf());
        if !Self::is_git_repo(&root) {
            return Ok((Self::create(&root, label, None)?, false));
        }
        let snapshot = {
            let _guard = GIT_WORKTREE_LOCK.lock().unwrap();
            Self::ensure_local_git_exclude(&root);
            if Self::git_ok(&root, &["status", "--porcelain"])?.is_empty() {
                None
            } else {
                let head = Self::git_ok(&root, &["rev-parse", "--verify", "HEAD"])
                    .context("a worktree needs a repository with at least one commit")?;
                Some(Self::snapshot(&root, &[&head])?)
            }
        };
        let info = Self::create(&root, label, snapshot.as_deref())?;
        if let Some(base) = &snapshot {
            let _guard = GIT_WORKTREE_LOCK.lock().unwrap();
            // Git removes this together with the branch.
            Self::git_ok(&root, &["config", &Self::base_key(&info.branch), base])?;
        }
        Ok((info, snapshot.is_some()))
    }

    fn base_key(branch: &str) -> String {
        format!("branch.{branch}.kestrelBase")
    }

    /// The commit holding the user's uncommitted work that this worktree started with.
    fn uncommitted_base(root: &Path, branch: &str) -> Option<String> {
        Self::git_ok(root, &["config", "--get", &Self::base_key(branch)]).ok()
    }

    /// Returns the workspace's relative path inside the Git repository root, if nested.
    pub fn repo_relative_subdir(workspace_root: &Path) -> Option<PathBuf> {
        let canon = workspace_root
            .canonical()
            .unwrap_or_else(|_| workspace_root.to_path_buf());
        let (true, top_raw, _) = Self::git_run(&canon, &["rev-parse", "--show-toplevel"]).ok()?
        else {
            return None;
        };
        let top = PathBuf::from(top_raw.trim());
        let top_canon = top.canonical().unwrap_or(top);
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
            let mut updated = match std::fs::read_to_string(&exclude_path) {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
                // Such as one that is not UTF-8. Better not to replace what the user wrote.
                Err(_) => return,
            };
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
            .canonical()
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

        let canonical_wt = wt_path.canonical().unwrap_or(wt_path);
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
            .canonical()
            .unwrap_or_else(|_| workspace_root.to_path_buf());
        if !Self::is_git_repo(&canon_root) {
            return Ok(Vec::new());
        }
        let [kestrel_dir, legacy_dir] = Self::managed_worktrees_dirs(&canon_root);
        let kestrel_dir_canon = kestrel_dir
            .canonical()
            .unwrap_or_else(|_| kestrel_dir.clone());
        let legacy_dir_canon = legacy_dir
            .canonical()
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
                let cp = p.canonical().unwrap_or(p);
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
                    "worktree '{needle}' not found (use `worktree_list` to inspect active worktrees)"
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
            .canonical()
            .unwrap_or_else(|_| workspace_root.to_path_buf());
        let wt = Self::resolve(&canon_root, id_or_branch)?;

        let mut sections = Vec::new();
        sections.push(format!(
            "Worktree: {} (branch: {}, path: {})",
            wt.id,
            wt.branch,
            wt.path.display()
        ));
        let base = Self::uncommitted_base(&canon_root, &wt.branch).unwrap_or("HEAD".into());
        let range = format!("{base}...{}", wt.branch);

        if let Ok((true, stat, _)) = Self::git_run(&canon_root, &["diff", "--stat", &range]) {
            if !stat.trim().is_empty() {
                sections.push(format!(
                    "--- Committed Diff Stat (HEAD...{}) ---\n{}",
                    wt.branch,
                    stat.trim()
                ));
            }
        }
        if let Ok((true, committed, _)) = Self::git_run(&canon_root, &["diff", &range]) {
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
    ///
    /// A worktree that started with uncommitted work is merged into the files only, as further
    /// uncommitted changes.
    pub fn merge_into_workspace(
        workspace_root: &Path,
        id_or_branch: &str,
        cleanup_on_success: bool,
    ) -> Result<WorktreeMergeOutcome> {
        Self::merge_recording(
            workspace_root,
            id_or_branch,
            cleanup_on_success,
            &|_| Ok(()),
        )
    }

    /// Like [`Self::merge_into_workspace`]. Calls `before_write` for each file it is about to change
    /// without a commit, because Git could not bring back what was there.
    pub fn merge_recording(
        workspace_root: &Path,
        id_or_branch: &str,
        cleanup_on_success: bool,
        before_write: &dyn Fn(&Path) -> Result<()>,
    ) -> Result<WorktreeMergeOutcome> {
        let _guard = GIT_WORKTREE_LOCK.lock().unwrap();
        let canon_root = workspace_root
            .canonical()
            .unwrap_or_else(|_| workspace_root.to_path_buf());
        let wt = Self::resolve(&canon_root, id_or_branch)?;

        let _ =
            Self::commit_all_if_dirty(&wt.path, &format!("kestrel worktree changes ({})", wt.id))?;

        let uncommitted_base = Self::uncommitted_base(&canon_root, &wt.branch);
        let base = uncommitted_base.as_deref().unwrap_or("HEAD");
        let (cnt_ok, cnt_out, cnt_err) = Self::git_run(
            &canon_root,
            &["rev-list", "--count", &format!("{base}..{}", wt.branch)],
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
                summary: "The worktree has no changes to merge.".into(),
                diff: String::new(),
            });
        }

        let diff_stat = Self::git_run(
            &canon_root,
            &["diff", "--stat", &format!("{base}...{}", wt.branch)],
        )
        .map(|(_, s, _)| s.trim().to_string())
        .unwrap_or_default();

        if let Some(base) = &uncommitted_base {
            // Merged inside the worktree first, so a conflict never touches the user's files.
            let now = Self::snapshot(&canon_root, &["HEAD", base])?;
            let mut args = Self::OWN_COMMIT.to_vec();
            args.extend(["merge", "--no-ff", "--no-edit", &now]);
            let (ok, stdout, stderr) = Self::git_run(&wt.path, &args)?;
            if !ok {
                return Ok(Self::abort_merge(&wt.path, &wt, &stdout, &stderr));
            }
            Self::apply_to_files(&canon_root, &wt, &now, before_write).with_context(|| {
                format!(
                    "nothing was changed, and the work is kept on branch '{}'",
                    wt.branch
                )
            })?;
            let cleaned_up =
                cleanup_on_success && Self::remove_unlocked(&canon_root, &wt, true).is_ok();
            return Ok(WorktreeMergeOutcome {
                summary: format!(
                    "Applied the changes of '{}' to the workspace without committing them, because \
                     the workspace had uncommitted work.",
                    wt.branch
                ),
                id: wt.id,
                branch: wt.branch,
                path: wt.path,
                merged: true,
                had_changes: true,
                cleaned_up,
                conflicts: Vec::new(),
                diff: diff_stat,
            });
        }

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

        Ok(Self::abort_merge(
            &canon_root,
            &wt,
            &merge_stdout,
            &merge_stderr,
        ))
    }

    /// Changes the user's files from the snapshot `now` to what the worktree's branch holds.
    fn apply_to_files(
        root: &Path,
        wt: &WorktreeInfo,
        now: &str,
        before_write: &dyn Fn(&Path) -> Result<()>,
    ) -> Result<()> {
        let top = PathBuf::from(Self::git_ok(root, &["rev-parse", "--show-toplevel"])?);
        let top = top.canonical().unwrap_or(top);
        let changed = ["diff-tree", "-r", "--no-renames", "--name-only", "-z"];
        let names = Self::git_ok(&top, &[&changed[..], &[now, &wt.branch]].concat())?;
        for name in names.split('\0').filter(|n| !n.is_empty()) {
            before_write(&top.join(name))?;
        }
        let patch = Self::own_file(&top, "patch")?;
        let output = format!("--output={}", patch.display());
        let as_patch = [
            "diff-tree",
            "-r",
            "-p",
            "--binary",
            "--full-index",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            &output,
        ];
        // Applies all of it or nothing, for instance when a file changed since the snapshot.
        let result = Self::git_ok(&top, &[&as_patch[..], &[now, &wt.branch]].concat())
            .and_then(|_| Ok(patch.metadata()?.len() > 0))
            .and_then(|any| {
                let file = patch.to_string_lossy();
                let apply = ["apply", "--whitespace=nowarn", &file];
                any.then(|| Self::git_ok(&top, &apply)).transpose()
            });
        let _ = std::fs::remove_file(&patch);
        result.map(|_| ())
    }

    /// Notes what a failed merge in `dir` ran into, and undoes it.
    fn abort_merge(
        dir: &Path,
        wt: &WorktreeInfo,
        merge_stdout: &str,
        merge_stderr: &str,
    ) -> WorktreeMergeOutcome {
        // Capture conflict details, then abort cleanly so parent workspace is never left dirty/half-merged.
        let conflicts: Vec<String> =
            Self::git_run(dir, &["diff", "--name-only", "--diff-filter=U"])
                .map(|(_, out, _)| {
                    out.lines()
                        .map(|l| l.trim().to_string())
                        .filter(|l| !l.is_empty())
                        .collect()
                })
                .unwrap_or_default();

        let conflict_diff = Self::git_run(dir, &["diff"])
            .map(|(_, out, _)| out)
            .unwrap_or_default();

        let _ = Self::git_run(dir, &["merge", "--abort"]);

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

        WorktreeMergeOutcome {
            id: wt.id.clone(),
            branch: wt.branch.clone(),
            path: wt.path.clone(),
            merged: false,
            had_changes: true,
            cleaned_up: false,
            conflicts,
            summary,
            diff: conflict_diff,
        }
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

    /// Removes a worktree in which nothing was done. Returns false, and keeps it, if something was.
    pub fn remove_if_unchanged(workspace_root: &Path, id_or_branch: &str) -> Result<bool> {
        let _guard = GIT_WORKTREE_LOCK.lock().unwrap();
        let root = workspace_root
            .canonical()
            .unwrap_or_else(|_| workspace_root.to_path_buf());
        let wt = Self::resolve(&root, id_or_branch)?;
        let base = Self::uncommitted_base(&root, &wt.branch).unwrap_or("HEAD".into());
        let new_commits = format!("{base}..{}", wt.branch);
        if Self::git_ok(&root, &["rev-list", "--count", &new_commits])? != "0"
            || !Self::git_ok(&wt.path, &["status", "--porcelain"])?.is_empty()
        {
            return Ok(false);
        }
        Self::remove_unlocked(&root, &wt, true)?;
        Ok(true)
    }

    /// Removes a harness-managed worktree and deletes its ephemeral `harness/*` branch.
    pub fn remove(workspace_root: &Path, id_or_branch: &str, force: bool) -> Result<()> {
        let _guard = GIT_WORKTREE_LOCK.lock().unwrap();
        let canon_root = workspace_root
            .canonical()
            .unwrap_or_else(|_| workspace_root.to_path_buf());
        let wt = Self::resolve(&canon_root, id_or_branch)?;
        Self::remove_unlocked(&canon_root, &wt, force)
    }
}
