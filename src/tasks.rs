use crate::policy::WorkspacePolicy;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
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

impl BackgroundTaskState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "ended",
            Self::Stopped => "stopped",
        }
    }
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
    /// Until it has ended. Its number may belong to another program later.
    group: Mutex<Option<crate::process::GroupRegistration>>,
    roots: Vec<PathBuf>,
    state: Mutex<(BackgroundTaskState, Option<i32>, Option<u64>)>,
    ring: Arc<Mutex<VecDeque<String>>>,
    /// The model knows that it has ended.
    is_end_known: std::sync::atomic::AtomicBool,
    /// Somebody stops it, so its end is not one of its own.
    is_stopping: std::sync::atomic::AtomicBool,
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

    fn remove_redirects(&self) {
        for root in &self.roots {
            crate::git_dirs::remove_redirects(root);
        }
    }

    fn poll_state(&self) -> (BackgroundTaskState, Option<i32>, Option<u64>) {
        let mut st = self.state.lock().unwrap();
        if st.0 != BackgroundTaskState::Running || self.is_stopping.load(Ordering::Relaxed) {
            return *st;
        }
        if let Ok(mut child) = self.child.lock() {
            if let Ok(Some(exit)) = child.try_wait() {
                let code = exit.code();
                let now = epoch_secs();
                self.remove_redirects();
                // Its number cannot belong to another group as long as someone is in this one.
                #[cfg(unix)]
                self.left_running
                    .store(self.signal_group(0), Ordering::Relaxed);
                #[cfg(unix)]
                let is_over = !self.left_running.load(Ordering::Relaxed);
                #[cfg(not(unix))]
                let is_over = true;
                if is_over {
                    self.group.lock().unwrap().take();
                }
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
            self.remove_redirects();
            return;
        }

        {
            // Nobody looks at how it ends while this is held, or after it.
            let _state = self.state.lock().unwrap();
            self.is_stopping.store(true, Ordering::Relaxed);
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

        self.remove_redirects();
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

/// Is told when a command has ended by itself.
pub(crate) type OnEnd = Arc<dyn Fn(&TaskSummary) + Send + Sync>;

impl TaskSummary {
    /// How a command ended that nobody stopped.
    pub(crate) fn how_it_ended(&self) -> String {
        match self.exit_code {
            Some(code) => format!("ended with exit code {code}"),
            None => "was ended by a signal".to_string(),
        }
    }

    /// The same as a message to the user.
    pub fn news(&self) -> String {
        const SHOWN: usize = 200;
        let command = self.label.as_ref().unwrap_or(&self.command);
        let mut shown: String = command.chars().take(SHOWN).collect();
        if shown.len() < command.len() {
            shown.push('…');
        }
        let shown = crate::policy::visible(&shown).replace('\n', " ");
        format!("The background command `{shown}` {}.", self.how_it_ended())
    }
}

/// Managed concurrent background shell task controller with ring-buffered + file-backed logs
/// and automatic graceful `SIGTERM` -> `SIGKILL` cleanup on drop.
pub struct BackgroundTaskManager {
    workspace_root: PathBuf,
    tasks: Mutex<BTreeMap<String, Arc<ManagedTask>>>,
    on_end: Arc<Mutex<Vec<OnEnd>>>,
}

impl BackgroundTaskManager {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self {
            workspace_root,
            tasks: Mutex::new(BTreeMap::new()),
            on_end: Arc::default(),
        }
    }

    /// Calls `tell` when a command has ended by itself, at any time and in a thread of its own. Not
    /// for those that somebody stopped.
    pub fn on_end(&self, tell: impl Fn(&TaskSummary) + Send + Sync + 'static) {
        self.on_end.lock().unwrap().push(Arc::new(tell));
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
        self.start_for(policy, command, label, working_dir, network, None)
    }

    /// `hook` is told of the end of this one, before the others.
    pub(crate) fn start_for(
        &self,
        policy: &WorkspacePolicy,
        command: &str,
        label: Option<&str>,
        working_dir: Option<&str>,
        network: bool,
        hook: Option<OnEnd>,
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

        let mut cmd = policy.shell(trimmed, &cwd, network)?;
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        crate::process::isolate_process_group(&mut cmd);

        // Prepare task ID, directory, and log file BEFORE spawning the child so setup
        // failures can never leave behind an unmanaged orphan process.
        let now = epoch_secs();
        let seq = TASK_SEQ.fetch_add(1, Ordering::Relaxed);
        let id = format!("task-{now}-{seq}");

        let dir = crate::own_files::dir(&self.workspace_root, "tasks")
            .context("failed creating the folder for task logs")?;
        let log_path = dir.join(format!("{id}.log"));
        // Not one that is there already, which could be a link that a command made.
        let log_file = crate::own_files::new_file(&log_path)
            .with_context(|| format!("failed opening task log {}", log_path.display()))?;

        let mut child = crate::process::spawn_lasting(cmd)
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
            roots: policy.roots().map(Path::to_path_buf).collect(),
            pid,
            log_path,
            started_at: now,
            child: Mutex::new(child),
            group: Mutex::new(Some(crate::process::register_group(pid))),
            state: Mutex::new((BackgroundTaskState::Running, None, None)),
            ring,
            is_end_known: Default::default(),
            is_stopping: Default::default(),
            #[cfg(unix)]
            left_running: Default::default(),
        });
        let summary = managed.summary();
        watch(&managed, hook, self.on_end.clone());
        self.tasks.lock().unwrap().insert(id, managed);
        Ok(summary)
    }

    pub fn list(&self) -> Vec<TaskSummary> {
        let tasks: Vec<Arc<ManagedTask>> = self.tasks.lock().unwrap().values().cloned().collect();
        tasks.iter().map(|t| t.summary()).collect()
    }

    /// Notes that whoever got this knows how the task is.
    fn told(&self, summary: &TaskSummary) {
        if summary.state != BackgroundTaskState::Running {
            if let Some(task) = self.tasks.lock().unwrap().get(&summary.id) {
                task.is_end_known.store(true, Ordering::Relaxed);
            }
        }
    }

    /// The tasks that have ended by themselves, each only once, and none that `status` or `output`
    /// has shown as ended.
    pub(crate) fn take_ended(&self) -> Vec<TaskSummary> {
        let mut tasks = self.list();
        tasks.retain(|task| {
            task.state == BackgroundTaskState::Completed
                && self
                    .tasks
                    .lock()
                    .unwrap()
                    .get(&task.id)
                    .is_some_and(|t| !t.is_end_known.swap(true, Ordering::Relaxed))
        });
        tasks
    }

    /// Waits until the task has ended, or the time is over, or the user stops the turn.
    pub(crate) fn wait(&self, id: &str, limit: Duration) {
        let start = Instant::now();
        let is_running = || {
            let state = self.status(id).map(|task| task.state);
            state.is_ok_and(|state| state == BackgroundTaskState::Running)
        };
        while start.elapsed() < limit && !crate::turn::stopped() && is_running() {
            crate::turn::sleep(Duration::from_millis(100));
        }
        // What it wrote last may still be on its way.
        std::thread::sleep(Duration::from_millis(50));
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
        let summary = task.summary();
        self.told(&summary);
        Ok(summary)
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
        self.told(&summary);
        let text = task.tail(tail_lines);
        Ok((summary, text))
    }

    /// The last lines for the user. The model still does not know of them.
    pub(crate) fn glance(&self, id: &str, lines: usize) -> String {
        let task = self.tasks.lock().unwrap().get(id).cloned();
        task.map(|task| task.tail(lines)).unwrap_or_default()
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

/// Notices the end of a command, whatever Kestrel does at that time.
fn watch(task: &Arc<ManagedTask>, hook: Option<OnEnd>, others: Arc<Mutex<Vec<OnEnd>>>) {
    const PAUSE: Duration = Duration::from_millis(250);
    /// Until the last output is in the log too.
    const LOG: Duration = Duration::from_millis(100);
    let task = Arc::downgrade(task);
    std::thread::spawn(move || {
        let summary = loop {
            std::thread::sleep(PAUSE);
            let Some(task) = task.upgrade() else { return };
            match task.poll_state().0 {
                BackgroundTaskState::Running => {}
                BackgroundTaskState::Completed => break task.summary(),
                _ => return,
            }
        };
        std::thread::sleep(LOG);
        let others = others.lock().unwrap().clone();
        for tell in hook.iter().chain(&others) {
            tell(&summary);
        }
    });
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
        // What the last `\r` ended. The next line replaces it, as on a screen.
        let mut progress: Option<String> = None;
        // By bytes, as programs may write something else than UTF-8.
        while let Some(ended_by) = read_line(&mut reader, &mut bytes) {
            let replaced = progress.take();
            if bytes.is_empty() && (ended_by == b'\r' || replaced.is_some()) {
                // The other half of `\r\n`, or nothing new.
                progress = replaced.filter(|_| ended_by == b'\r');
                continue;
            }
            let clean = String::from_utf8_lossy(&bytes);
            let formatted = match prefix {
                Some(p) => format!("{p}{clean}"),
                None => clean.to_string(),
            };
            {
                let mut r = ring.lock().unwrap();
                if replaced.is_some() && r.back() == replaced.as_ref() {
                    r.pop_back();
                }
                if r.len() >= RING_CAP {
                    r.pop_front();
                }
                r.push_back(formatted.clone());
            }
            if let Ok(mut f) = log_file.lock() {
                let _ = writeln!(f, "{formatted}");
            }
            progress = (ended_by == b'\r').then_some(formatted);
        }
    });
}

/// Reads up to the end of a line, which is also a `\r` as progress bars write it. Returns what ended
/// it, or `None` after the last one. A line without an end is cut into parts, so that it does not
/// grow without limit.
fn read_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> Option<u8> {
    const LONGEST: usize = 8 * 1024;
    line.clear();
    loop {
        let new = reader.fill_buf().unwrap_or_default();
        if new.is_empty() {
            return (!line.is_empty()).then_some(b'\n');
        }
        let end = new.iter().position(|b| matches!(b, b'\n' | b'\r'));
        line.extend_from_slice(&new[..end.unwrap_or(new.len())]);
        let ended_by = end.map(|at| new[at]);
        let count = end.map_or(new.len(), |at| at + 1);
        reader.consume(count);
        if ended_by.is_some() || line.len() >= LONGEST {
            return ended_by.or(Some(b'\n'));
        }
    }
}

fn epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
