use crate::policy::WorkspacePolicy;
use crate::sandbox::build_command;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static TASK_SEQ: AtomicU64 = AtomicU64::new(1);
const RING_CAP: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum BackgroundTaskState {
    Running,
    Completed,
    Stopped,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TaskSummary {
    pub id: String,
    pub label: Option<String>,
    pub command: String,
    pub pid: u32,
    pub state: BackgroundTaskState,
    pub exit_code: Option<i32>,
    pub log_path: PathBuf,
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub buffered_lines: usize,
}

struct ManagedTask {
    id: String,
    label: Option<String>,
    command: String,
    pid: u32,
    log_path: PathBuf,
    started_at: u64,
    child: Mutex<Child>,
    _group: crate::process::GroupRegistration,
    root: PathBuf,
    state: Mutex<(BackgroundTaskState, Option<i32>, Option<u64>)>,
    ring: Arc<Mutex<VecDeque<String>>>,
    /// The command has ended, but not everything it started.
    #[cfg(unix)]
    left_running: std::sync::atomic::AtomicBool,
}

impl ManagedTask {
    #[cfg(unix)]
    fn signal_group(&self, signal: libc::c_int) -> bool {
        // SAFETY: a plain syscall. The command was made the leader of its own group.
        unsafe { libc::kill(-(self.pid as libc::pid_t), signal) == 0 }
    }

    fn poll_state(&self) -> (BackgroundTaskState, Option<i32>, Option<u64>) {
        let mut st = self.state.lock().unwrap();
        if st.0 != BackgroundTaskState::Running {
            return *st;
        }
        if let Ok(mut child) = self.child.lock() {
            if let Ok(Some(exit)) = child.try_wait() {
                let code = exit.code();
                let now = epoch_secs();
                crate::sandbox::remove_git_redirect(&self.root);
                // Its number cannot belong to another group as long as someone is in this one.
                #[cfg(unix)]
                self.left_running
                    .store(self.signal_group(0), Ordering::Relaxed);
                *st = (BackgroundTaskState::Completed, code, Some(now));
            }
        }
        *st
    }

    fn summary(&self) -> TaskSummary {
        let (state, exit_code, finished_at) = self.poll_state();
        let buffered_lines = self.ring.lock().unwrap().len();
        TaskSummary {
            id: self.id.clone(),
            label: self.label.clone(),
            command: self.command.clone(),
            pid: self.pid,
            state,
            exit_code,
            log_path: self.log_path.clone(),
            started_at: self.started_at,
            finished_at,
            buffered_lines,
        }
    }

    fn tail(&self, lines: usize) -> String {
        let ring = self.ring.lock().unwrap();
        let n = lines.clamp(1, RING_CAP);
        let skip = ring.len().saturating_sub(n);
        ring.iter()
            .skip(skip)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn terminate(&self) {
        if self.poll_state().0 != BackgroundTaskState::Running {
            #[cfg(unix)]
            if self.left_running.swap(false, Ordering::Relaxed) && self.signal_group(libc::SIGTERM)
            {
                let start = Instant::now();
                while self.signal_group(0) && start.elapsed() < Duration::from_millis(300) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                self.signal_group(libc::SIGKILL);
            }
            crate::sandbox::remove_git_redirect(&self.root);
            return;
        }

        // Send SIGTERM to the entire process group first for graceful shutdown.
        #[cfg(unix)]
        self.signal_group(libc::SIGTERM);

        let start = Instant::now();
        let mut exited_code: Option<i32> = None;
        while start.elapsed() < Duration::from_millis(300) {
            if exited_code.is_none() {
                if let Ok(mut child) = self.child.lock() {
                    if let Ok(Some(status)) = child.try_wait() {
                        exited_code = status.code();
                    }
                }
            }
            #[cfg(unix)]
            let group_alive = self.signal_group(0);
            #[cfg(not(unix))]
            let group_alive = exited_code.is_none();

            if exited_code.is_some() && !group_alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        #[cfg(unix)]
        let needs_sigkill = exited_code.is_none() || self.signal_group(0);
        #[cfg(not(unix))]
        let needs_sigkill = exited_code.is_none();

        if needs_sigkill {
            #[cfg(unix)]
            self.signal_group(libc::SIGKILL);
            #[cfg(windows)]
            crate::process::kill_descendants(self.pid);
            if let Ok(mut child) = self.child.lock() {
                let _ = child.kill();
                if let Ok(status) = child.wait() {
                    exited_code = status.code();
                }
            }
        }

        crate::sandbox::remove_git_redirect(&self.root);
        let mut st = self.state.lock().unwrap();
        if st.0 == BackgroundTaskState::Running {
            *st = (
                BackgroundTaskState::Stopped,
                exited_code,
                Some(epoch_secs()),
            );
        }
    }
}

/// Managed concurrent background shell task controller with ring-buffered + file-backed logs
/// and automatic graceful `SIGTERM` -> `SIGKILL` cleanup on drop.
pub struct BackgroundTaskManager {
    workspace_root: PathBuf,
    tasks: Mutex<BTreeMap<String, Arc<ManagedTask>>>,
}

impl BackgroundTaskManager {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self {
            workspace_root,
            tasks: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn tasks_dir(&self) -> PathBuf {
        crate::config::workspace_data_dir(&self.workspace_root).join("tasks")
    }

    pub fn start(
        &self,
        policy: &WorkspacePolicy,
        command: &str,
        label: Option<&str>,
        working_dir: Option<&str>,
    ) -> Result<TaskSummary> {
        self.start_with(policy, command, label, working_dir, false)
    }

    /// The same, for a command that may need the network.
    pub fn start_with(
        &self,
        policy: &WorkspacePolicy,
        command: &str,
        label: Option<&str>,
        working_dir: Option<&str>,
        network: bool,
    ) -> Result<TaskSummary> {
        let trimmed = command.trim();
        if trimmed.is_empty() {
            bail!("background task command cannot be empty");
        }
        policy.check_command(trimmed, network)?;

        let cwd = match working_dir {
            Some(wd) => policy.resolve_workspace_path(wd)?,
            None => policy.canonical_root.clone(),
        };

        let mut cmd = build_command(
            trimmed,
            &cwd,
            &policy.canonical_root,
            policy.sandbox_mode,
            &policy.sandbox_passthrough_env,
            network,
        )?;
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        crate::process::isolate_process_group(&mut cmd);

        // Prepare task ID, directory, and log file BEFORE spawning the child so setup
        // failures can never leave behind an unmanaged orphan process.
        let now = epoch_secs();
        let seq = TASK_SEQ.fetch_add(1, Ordering::Relaxed);
        let id = format!("task-{now}-{seq}");

        let dir = self.tasks_dir();
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("failed creating tasks log dir {}", dir.display()))?;
        let log_path = dir.join(format!("{id}.log"));
        let log_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .with_context(|| format!("failed opening task log {}", log_path.display()))?;

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed spawning background task '{trimmed}'"))?;
        let pid = child.id();
        let log_sink = Arc::new(Mutex::new(log_file));
        let ring = Arc::new(Mutex::new(VecDeque::with_capacity(RING_CAP)));

        if let Some(stdout) = child.stdout.take() {
            spawn_log_reader(stdout, ring.clone(), log_sink.clone(), None);
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_log_reader(stderr, ring.clone(), log_sink.clone(), Some("[stderr] "));
        }

        let managed = Arc::new(ManagedTask {
            id: id.clone(),
            label: label.map(ToString::to_string),
            command: trimmed.to_string(),
            root: policy.canonical_root.clone(),
            pid,
            log_path,
            started_at: now,
            child: Mutex::new(child),
            _group: crate::process::register_group(pid),
            state: Mutex::new((BackgroundTaskState::Running, None, None)),
            ring,
            #[cfg(unix)]
            left_running: Default::default(),
        });
        let summary = managed.summary();
        self.tasks.lock().unwrap().insert(id, managed);
        Ok(summary)
    }

    pub fn list(&self) -> Vec<TaskSummary> {
        let tasks: Vec<Arc<ManagedTask>> = self.tasks.lock().unwrap().values().cloned().collect();
        tasks.iter().map(|t| t.summary()).collect()
    }

    pub fn running_count(&self) -> usize {
        self.list()
            .into_iter()
            .filter(|t| t.state == BackgroundTaskState::Running)
            .count()
    }

    pub fn status(&self, id: &str) -> Result<TaskSummary> {
        let task = self
            .tasks
            .lock()
            .unwrap()
            .get(id.trim())
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("background task '{id}' not found"))?;
        Ok(task.summary())
    }

    pub fn output(&self, id: &str, tail_lines: usize) -> Result<(TaskSummary, String)> {
        let task = self
            .tasks
            .lock()
            .unwrap()
            .get(id.trim())
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("background task '{id}' not found"))?;
        let summary = task.summary();
        let text = task.tail(tail_lines);
        Ok((summary, text))
    }

    pub fn stop(&self, id: &str) -> Result<TaskSummary> {
        let task = self
            .tasks
            .lock()
            .unwrap()
            .get(id.trim())
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("background task '{id}' not found"))?;
        task.terminate();
        Ok(task.summary())
    }

    pub fn stop_all(&self) {
        let tasks: Vec<Arc<ManagedTask>> = self.tasks.lock().unwrap().values().cloned().collect();
        for t in tasks {
            t.terminate();
        }
    }
}

impl Drop for BackgroundTaskManager {
    fn drop(&mut self) {
        self.stop_all();
    }
}

fn spawn_log_reader<R: std::io::Read + Send + 'static>(
    pipe: R,
    ring: Arc<Mutex<VecDeque<String>>>,
    log_file: Arc<Mutex<std::fs::File>>,
    prefix: Option<&'static str>,
) {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(pipe);
        let mut bytes = Vec::new();
        // By bytes, as programs may write something else than UTF-8.
        while reader.read_until(b'\n', &mut bytes).is_ok_and(|n| n > 0) {
            let line = String::from_utf8_lossy(&bytes);
            let clean = line.trim_end_matches(&['\r', '\n'][..]);
            let formatted = match prefix {
                Some(p) => format!("{p}{clean}"),
                None => clean.to_string(),
            };
            {
                let mut r = ring.lock().unwrap();
                if r.len() >= RING_CAP {
                    r.pop_front();
                }
                r.push_back(formatted.clone());
            }
            if let Ok(mut f) = log_file.lock() {
                let _ = writeln!(f, "{formatted}");
            }
            bytes.clear();
        }
    });
}

fn epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
