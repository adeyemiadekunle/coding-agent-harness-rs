//! Bounded child-process execution shared by every tool that shells out.
//!
//! Children run in their own process group with stdin detached, so a timeout reaps the whole
//! tree instead of only the immediate `sh`, and children can never consume the harness's own
//! stdin (which carries the REPL prompt or the JSON-RPC stream).

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// Bytes retained from the start and from the end of each output stream.
const CAPTURE_HALF_BYTES: usize = 2 * 1024 * 1024;
/// How long to wait for output pipes to close once the main process has exited.
const PIPE_GRACE: Duration = Duration::from_millis(750);

#[derive(Debug, Clone)]
pub struct ProcessOutcome {
    pub status: Option<ExitStatus>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    /// The user stopped the turn that ran this.
    pub stopped: bool,
    /// Background descendants still held the output pipes after exit and were terminated.
    pub killed_leftovers: bool,
}

impl ProcessOutcome {
    pub fn success(&self) -> bool {
        !self.timed_out && !self.stopped && self.status.is_some_and(|s| s.success())
    }

    pub fn code(&self) -> i32 {
        self.status.and_then(|s| s.code()).unwrap_or(-1)
    }
}

/// Keeps the first and last `CAPTURE_HALF_BYTES` of a stream so runaway output cannot exhaust memory.
#[derive(Default)]
struct CappedBuffer {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    dropped: usize,
}

impl CappedBuffer {
    fn push(&mut self, mut data: &[u8]) {
        let room = CAPTURE_HALF_BYTES - self.head.len();
        let take = room.min(data.len());
        self.head.extend_from_slice(&data[..take]);
        data = &data[take..];
        self.tail.extend(data);
        let excess = self.tail.len().saturating_sub(CAPTURE_HALF_BYTES);
        self.tail.drain(..excess);
        self.dropped += excess;
    }

    fn render(&self) -> String {
        let mut bytes = self.head.clone();
        if self.dropped > 0 {
            bytes.extend_from_slice(
                format!("\n[... {} bytes of output dropped ...]\n", self.dropped).as_bytes(),
            );
        }
        bytes.extend(self.tail.iter());
        String::from_utf8_lossy(&bytes).to_string()
    }
}

fn spawn_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
    done: mpsc::Sender<()>,
) -> Arc<Mutex<CappedBuffer>> {
    let buf = Arc::new(Mutex::new(CappedBuffer::default()));
    let sink = buf.clone();
    std::thread::spawn(move || {
        if let Some(mut pipe) = pipe {
            let mut chunk = [0u8; 16 * 1024];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => sink.lock().unwrap().push(&chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        }
        let _ = done.send(());
    });
    buf
}

/// Starts a program that goes on after the work that needed it, such as a background command.
///
/// The sandbox on Linux ends a program together with the thread that started it, and a turn can have
/// a thread of its own. So one that stays for as long as Kestrel starts all of them.
pub(crate) fn spawn_lasting(mut cmd: Command) -> io::Result<Child> {
    type Order = (Command, mpsc::Sender<io::Result<Child>>);
    static STARTER: Mutex<Option<mpsc::Sender<Order>>> = Mutex::new(None);
    if !cfg!(target_os = "linux") {
        return cmd.spawn();
    }
    let (tx, started) = mpsc::channel();
    {
        let mut starter = STARTER.lock().unwrap_or_else(|e| e.into_inner());
        if starter.is_none() {
            let (orders, todo) = mpsc::channel::<Order>();
            std::thread::Builder::new()
                .name("starter".into())
                .spawn(move || {
                    for (mut cmd, tx) in todo {
                        let _ = tx.send(cmd.spawn());
                    }
                })?;
            *starter = Some(orders);
        }
        if let Some(starter) = &*starter {
            let _ = starter.send((cmd, tx));
        }
    }
    let gone = |_| io::Error::other("the thread that starts programs is gone");
    started.recv().map_err(gone)?
}

/// Puts the command in its own process group so the whole tree can be signalled together.
pub fn isolate_process_group(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(not(unix))]
    let _ = cmd;
}

pub(crate) fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    // SAFETY: plain syscall; the child was made leader of its own group at spawn.
    unsafe {
        libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
    }
    #[cfg(windows)]
    kill_descendants(child.id());
    let _ = child.kill();
}

/// Ends a process with everything it started, if it was registered. Windows has no groups that a
/// signal could reach.
#[cfg(windows)]
pub(crate) fn kill_descendants(pid: u32) {
    if job::end(pid) {
        return;
    }
    // Misses programs whose parent has ended, as happens within the shell of Git.
    let _ = Command::new("taskkill")
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// A job holds a process and all that it starts, also after those in between have ended.
#[cfg(windows)]
mod job {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::sync::Mutex;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> *mut c_void;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn TerminateJobObject(job: *mut c_void, exit_code: u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    const PROCESS_TERMINATE: u32 = 0x0001;
    const PROCESS_SET_QUOTA: u32 = 0x0100;

    /// The job of each registered process. Handles are kept as numbers, as pointers cannot be shared.
    static JOBS: Mutex<Option<HashMap<u32, usize>>> = Mutex::new(None);

    /// Puts a process that has just been started into a job of its own.
    pub fn hold(pid: u32) {
        // SAFETY: plain system calls without pointers to our memory. Each handle is closed once:
        // the process here, and the job here or in `release`.
        unsafe {
            let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if process.is_null() {
                return;
            }
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if !job.is_null() {
                if AssignProcessToJobObject(job, process) != 0 {
                    let mut jobs = JOBS.lock().unwrap();
                    let old = jobs.get_or_insert_default().insert(pid, job as usize);
                    if let Some(old) = old {
                        CloseHandle(old as *mut c_void);
                    }
                } else {
                    CloseHandle(job);
                }
            }
            CloseHandle(process);
        }
    }

    /// Ends all that is in the job of this process. `false` if there is none.
    pub fn end(pid: u32) -> bool {
        let jobs = JOBS.lock().unwrap();
        let job = jobs.as_ref().and_then(|jobs| jobs.get(&pid));
        // SAFETY: the handle is open as long as it is in the list, which is locked.
        job.is_some_and(|job| unsafe { TerminateJobObject(*job as *mut c_void, 1) != 0 })
    }

    /// Forgets the job. What is still in it goes on.
    pub fn release(pid: u32) {
        let mut jobs = JOBS.lock().unwrap();
        if let Some(job) = jobs.as_mut().and_then(|jobs| jobs.remove(&pid)) {
            // SAFETY: it was open, and nobody else can find it any more.
            unsafe { CloseHandle(job as *mut c_void) };
        }
    }
}

/// Where a program is, by its name. On Windows, what npm installs is a `.cmd` file, which Windows
/// does not find by the name alone.
pub(crate) fn find_program(name: &str) -> Option<PathBuf> {
    find_in(&std::env::var_os("PATH")?, name, cfg!(windows))
}

fn find_in(folders: &OsStr, name: &str, is_windows: bool) -> Option<PathBuf> {
    let mut names = Vec::new();
    if !is_windows || Path::new(name).extension().is_some() {
        names.push(name.to_string());
    }
    if is_windows {
        names.extend([format!("{name}.exe"), format!("{name}.cmd")]);
    }
    std::env::split_paths(folders)
        .filter(|folder| folder.is_absolute())
        .flat_map(|folder| names.iter().map(move |name| folder.join(name)))
        .find(|path| path.is_file())
}

/// What to start for a program that the settings name. Only Windows needs more than the name.
pub(crate) fn to_start(name: &str) -> String {
    let is_name = Path::new(name).components().count() == 1;
    let found = (cfg!(windows) && is_name).then(|| find_program(name));
    let found = found.flatten().map(|path| path.display().to_string());
    found.unwrap_or_else(|| name.to_string())
}

/// The shell that runs commands. Windows has none that understands the same language, but Git
/// brings one.
pub fn shell() -> io::Result<Command> {
    #[cfg(not(windows))]
    return Ok(Command::new("sh"));
    #[cfg(windows)]
    {
        static FOUND: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
        let found = FOUND.get_or_init(|| {
            let path = std::env::var_os("PATH").unwrap_or_default();
            let on_path = std::env::split_paths(&path).map(|dir| dir.join("sh.exe"));
            let programs = ["ProgramFiles", "ProgramFiles(x86)", "LocalAppData"];
            let with_git = programs
                .iter()
                .filter_map(std::env::var_os)
                .map(PathBuf::from)
                .flat_map(|dir| {
                    [
                        dir.join("Git/bin/sh.exe"),
                        dir.join("Programs/Git/bin/sh.exe"),
                    ]
                });
            on_path.chain(with_git).find(|file| file.is_file())
        });
        match found {
            Some(program) => Ok(Command::new(program)),
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "there is no shell to run commands with: install Git for Windows \
                 (https://git-scm.com), which has one, and start Kestrel again",
            )),
        }
    }
}

/// Runs `cmd` to completion or until `timeout`, capturing bounded stdout/stderr.
pub fn run_captured(
    mut cmd: Command,
    stdin: Option<Vec<u8>>,
    timeout: Duration,
) -> io::Result<ProcessOutcome> {
    isolate_process_group(&mut cmd);
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let deadline = Instant::now() + timeout;
    let mut child = cmd.spawn()?;
    let _registration = register_group(child.id());

    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        std::thread::spawn(move || {
            let _ = pipe.write_all(&bytes);
        });
    }
    let (done_tx, done_rx) = mpsc::channel();
    let out = spawn_reader(child.stdout.take(), done_tx.clone());
    let err = spawn_reader(child.stderr.take(), done_tx);

    let mut timed_out = false;
    let mut stopped = false;
    let mut poll = Duration::from_millis(1);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if crate::turn::stopped() => {
                stopped = true;
                kill_tree(&mut child);
                break child.wait().ok();
            }
            Ok(None) if Instant::now() >= deadline => {
                timed_out = true;
                kill_tree(&mut child);
                break child.wait().ok();
            }
            Ok(None) => {
                std::thread::sleep(poll);
                poll = (poll * 2).min(Duration::from_millis(25));
            }
            Err(_) => {
                kill_tree(&mut child);
                break child.wait().ok();
            }
        }
    };

    let mut killed_leftovers = false;
    if !wait_for_readers(&done_rx, 2, PIPE_GRACE) {
        killed_leftovers = !timed_out && !stopped;
        kill_tree(&mut child);
        // A descendant that left the group may still hold a pipe; return what was captured.
        wait_for_readers(&done_rx, 1, PIPE_GRACE);
    }

    let stdout = out.lock().unwrap().render();
    let stderr = err.lock().unwrap().render();
    Ok(ProcessOutcome {
        status,
        stdout,
        stderr,
        timed_out,
        stopped,
        killed_leftovers,
    })
}

fn wait_for_readers(done: &mpsc::Receiver<()>, count: usize, grace: Duration) -> bool {
    let deadline = Instant::now() + grace;
    (0..count).all(|_| {
        done.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .is_ok()
    })
}

const MAX_GROUPS: usize = 256;
static ACTIVE_GROUPS: [AtomicI32; MAX_GROUPS] = [const { AtomicI32::new(0) }; MAX_GROUPS];

/// Removes a process group from the signal-forwarding table when dropped.
#[derive(Debug)]
pub struct GroupRegistration(Option<usize>);

impl Drop for GroupRegistration {
    fn drop(&mut self) {
        if let Some(slot) = self.0 {
            let _pid = ACTIVE_GROUPS[slot].swap(0, Ordering::SeqCst);
            #[cfg(windows)]
            job::release(_pid as u32);
        }
    }
}

/// Records a child process group so `install_signal_forwarding` can stop it on Ctrl-C, and so that
/// Windows knows what belongs to it. Call it right after the child was started.
pub fn register_group(pid: u32) -> GroupRegistration {
    let slot = ACTIVE_GROUPS.iter().position(|s| {
        s.compare_exchange(0, pid as i32, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    });
    #[cfg(windows)]
    if slot.is_some() {
        job::hold(pid);
    }
    GroupRegistration(slot)
}

/// 0: Ctrl-C ends the program. 1: the next Ctrl-C is only noted. 2: one was noted.
static INTERRUPT: AtomicI32 = AtomicI32::new(0);

/// While this lives, the first Ctrl-C does not end the program, so that it can stop a turn.
/// Needs `install_signal_forwarding`.
pub struct CatchInterrupt(());

impl CatchInterrupt {
    pub fn new() -> Self {
        INTERRUPT.store(1, Ordering::SeqCst);
        Self(())
    }

    pub fn interrupted(&self) -> bool {
        INTERRUPT.load(Ordering::SeqCst) == 2
    }
}

impl Default for CatchInterrupt {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for CatchInterrupt {
    fn drop(&mut self) {
        INTERRUPT.store(0, Ordering::SeqCst);
    }
}

/// Whether the input is a terminal. Asked for only once, as Windows does not answer while another
/// thread waits for input. So a program that reads its input has to call this first.
pub fn stdin_is_terminal() -> bool {
    static ANSWER: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ANSWER.get_or_init(|| std::io::IsTerminal::is_terminal(&std::io::stdin()))
}

/// Held by whoever reads what the user types, so that an answer to a question is not taken for a
/// message to the model.
pub(crate) static TERMINAL_INPUT: Mutex<()> = Mutex::new(());

/// Whether a line can be read from the terminal, waiting for one at most this long.
#[cfg(unix)]
pub(crate) fn line_ready(wait: Duration) -> bool {
    let mut input = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: a plain syscall on one valid `pollfd`.
    unsafe { libc::poll(&mut input, 1, wait.as_millis() as libc::c_int) > 0 }
}

/// Forwards SIGINT/SIGTERM/SIGHUP to running child groups before exiting. Children live in
/// their own groups, so without this a Ctrl-C in the terminal would orphan them.
/// Only the CLI binary installs this; embedding applications keep their own handlers.
pub fn install_signal_forwarding() {
    #[cfg(unix)]
    {
        extern "C" fn forward(sig: libc::c_int) {
            // SAFETY: atomics, kill, signal and raise are all async-signal-safe.
            unsafe {
                if sig == libc::SIGINT
                    && INTERRUPT
                        .compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                {
                    return;
                }
                for slot in &ACTIVE_GROUPS {
                    let pgid = slot.load(Ordering::SeqCst);
                    if pgid > 0 {
                        libc::kill(-pgid, libc::SIGTERM);
                    }
                }
                libc::signal(sig, libc::SIG_DFL);
                libc::raise(sig);
            }
        }
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: installs a handler that only performs async-signal-safe work.
            unsafe {
                let handler = forward as extern "C" fn(libc::c_int);
                if libc::signal(sig, handler as libc::sighandler_t) == libc::SIG_IGN {
                    libc::signal(sig, libc::SIG_IGN);
                }
            }
        }
    }
}

/// Moves the values of secret variables to where only this process can read them.
///
/// Other programs of the same user, also those in the macOS sandbox, can read the environment that a
/// process was started with. The variables keep working, for this process and those it starts.
///
/// Call it first in `main`, before there are other threads.
pub fn hide_secret_environment() {
    #[cfg(unix)]
    // SAFETY: there is only one thread, so nothing else uses the environment. Each pointer comes
    // from the list that the system made for this process, whose texts are writable and end in 0.
    unsafe {
        extern "C" {
            static environ: *const *mut libc::c_char;
        }
        let mut entries = Vec::new();
        let mut next = environ;
        while !next.is_null() && !(*next).is_null() {
            entries.push(*next);
            next = next.add(1);
        }
        for entry in entries {
            let text = std::ffi::CStr::from_ptr(entry).to_bytes().to_vec();
            let Some(at) = text.iter().position(|b| *b == b'=') else {
                continue;
            };
            use std::os::unix::ffi::OsStrExt;
            let (name, value) = (&text[..at], &text[at + 1..]);
            if !std::str::from_utf8(name).is_ok_and(crate::sandbox::is_secret_env_var) {
                continue;
            }
            let name = std::ffi::OsStr::from_bytes(name);
            // Removed first, or the new value could be put in the old place.
            std::env::remove_var(name);
            libc::memset(entry.add(at + 1).cast(), 0, value.len());
            std::env::set_var(name, std::ffi::OsStr::from_bytes(value));
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut c = Command::new("sh");
        c.arg("-c").arg(script);
        c
    }

    /// The sandbox asks for the same with `--die-with-parent`.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_lasting_program_outlives_the_thread_that_wanted_it() {
        use std::os::unix::process::CommandExt;
        let start = || {
            let mut cmd = sh("sleep 0.5; exit 4");
            // SAFETY: only a system call, which is allowed between fork and exec.
            unsafe {
                cmd.pre_exec(|| {
                    match libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) {
                        0 => Ok(()),
                        _ => Err(io::Error::last_os_error()),
                    }
                });
            }
            spawn_lasting(cmd).unwrap()
        };
        let mut child = std::thread::spawn(start).join().unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(4));
    }

    #[test]
    fn programs_of_npm_are_found_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        let folders = dir.path().as_os_str();
        for name in ["server", "server.cmd", "tool.exe", "node3.1.exe"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        let find = |name, is_windows| {
            let path = find_in(folders, name, is_windows)?;
            Some(path.file_name()?.to_str()?.to_string())
        };
        // The one without an ending is for other shells.
        assert_eq!(find("server", true).unwrap(), "server.cmd");
        assert_eq!(find("server.cmd", true).unwrap(), "server.cmd");
        assert_eq!(find("tool", true).unwrap(), "tool.exe");
        assert_eq!(find("node3.1", true).unwrap(), "node3.1.exe");
        assert_eq!(find("server", false).unwrap(), "server");
        assert!(find("tool", false).is_none() && find("other", true).is_none());
    }

    #[test]
    fn timeout_kills_grandchildren_promptly() {
        let start = Instant::now();
        let out = run_captured(
            sh("echo begin; sleep 30; echo end"),
            None,
            Duration::from_millis(300),
        )
        .unwrap();
        assert!(out.timed_out && !out.success());
        assert!(out.stdout.contains("begin") && !out.stdout.contains("end"));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn background_child_holding_pipe_does_not_hang() {
        let start = Instant::now();
        let out = run_captured(sh("sleep 30 & echo ok"), None, Duration::from_secs(20)).unwrap();
        assert!(out.success() && out.killed_leftovers);
        assert_eq!(out.stdout.trim(), "ok");
        assert!(start.elapsed() < Duration::from_secs(8));
    }

    #[test]
    fn output_is_capped_and_stdin_is_detached() {
        let out = run_captured(
            sh("cat; head -c 9000000 /dev/zero | tr '\\0' x; echo TAIL"),
            None,
            Duration::from_secs(30),
        )
        .unwrap();
        assert!(out.success());
        assert!(out.stdout.len() < 2 * CAPTURE_HALF_BYTES + 200);
        assert!(out.stdout.contains("bytes of output dropped") && out.stdout.ends_with("TAIL\n"));
    }
}
