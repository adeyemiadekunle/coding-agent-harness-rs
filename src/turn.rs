//! Controls a running turn from another thread: stop it, or steer it with a new message.
//!
//! The stop signal of a turn is known to every thread that works for it, so that code which waits
//! (commands, model requests, scripts) can end early without having the signal passed to it.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Duration;

type Action = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Signal {
    stopped: bool,
    next_id: u64,
    actions: Vec<(u64, Action)>,
    project: Option<PathBuf>,
}

/// Set once, when the user stops the turn it belongs to.
#[derive(Clone, Default)]
pub struct StopSignal(
    Arc<(Mutex<Signal>, Condvar)>,
    /// Where the work with this signal belongs in the reports, if there are any.
    Option<crate::reports::Place>,
);

impl StopSignal {
    /// For work on this project, where one program works on several.
    pub fn for_project(root: Option<&Path>) -> Self {
        let signal = Self::default();
        let root = root.map(|root| root.canonicalize().unwrap_or_else(|_| root.to_path_buf()));
        signal.0 .0.lock().unwrap().project = root;
        signal
    }

    /// The same signal for a part of the work.
    pub(crate) fn within(&self, place: crate::reports::Place) -> Self {
        Self(self.0.clone(), Some(place))
    }

    pub(crate) fn place(&self) -> Option<&crate::reports::Place> {
        self.1.as_ref()
    }

    pub fn stop(&self) {
        let mut signal = self.0 .0.lock().unwrap();
        signal.stopped = true;
        for (_, action) in std::mem::take(&mut signal.actions) {
            action();
        }
        self.0 .1.notify_all();
    }

    pub fn is_stopped(&self) -> bool {
        self.0 .0.lock().unwrap().stopped
    }

    /// Waits this long, or until the turn is stopped.
    fn wait(&self, time: Duration) {
        let signal = self.0 .0.lock().unwrap();
        let _ = self.0 .1.wait_timeout_while(signal, time, |s| !s.stopped);
    }

    /// Runs `action` if the turn is stopped before the result is dropped, or was stopped already.
    /// The action must be quick, and must not use this signal.
    fn on_stop(&self, action: impl FnOnce() + Send + 'static) -> OnStop {
        let mut signal = self.0 .0.lock().unwrap();
        let id = signal.next_id;
        signal.next_id += 1;
        if signal.stopped {
            action();
        } else {
            signal.actions.push((id, Box::new(action)));
        }
        OnStop(Some((self.clone(), id)))
    }
}

/// Forgets the action of `on_stop` when dropped.
pub struct OnStop(Option<(StopSignal, u64)>);

impl Drop for OnStop {
    fn drop(&mut self) {
        if let Some((signal, id)) = self.0.take() {
            let mut signal = signal.0 .0.lock().unwrap();
            signal.actions.retain(|(other, _)| *other != id);
        }
    }
}

thread_local! {
    static CURRENT: RefCell<Option<StopSignal>> = const { RefCell::new(None) };
}

/// The signal of the turn this thread works for. Threads it starts have to `join` it themselves.
pub fn current() -> Option<StopSignal> {
    CURRENT.with_borrow(Clone::clone)
}

/// Makes this thread work for the turn of `signal` until the result is dropped.
pub fn join(signal: Option<StopSignal>) -> Joined {
    Joined(CURRENT.replace(signal))
}

pub struct Joined(Option<StopSignal>);

impl Drop for Joined {
    fn drop(&mut self) {
        CURRENT.set(self.0.take());
    }
}

/// The project this thread works on, if there are several.
pub(crate) fn project() -> Option<PathBuf> {
    current()?.0 .0.lock().unwrap().project.clone()
}

/// Whether the turn this thread works for was stopped.
pub fn stopped() -> bool {
    current().is_some_and(|signal| signal.is_stopped())
}

/// Sleeps, but not longer than the turn runs.
pub fn sleep(time: Duration) {
    match current() {
        Some(signal) => signal.wait(time),
        None => std::thread::sleep(time),
    }
}

/// See `StopSignal::on_stop`. Does nothing outside a turn.
pub fn on_stop(action: impl FnOnce() + Send + 'static) -> OnStop {
    match current() {
        Some(signal) => signal.on_stop(action),
        None => OnStop(None),
    }
}

/// Receives a message, or nothing if the turn is stopped, the time is up or the sender is gone.
pub fn receive<T>(from: &mpsc::Receiver<T>, limit: Option<Duration>) -> Option<T> {
    receive_unless(from, limit, || false)
}

/// The same, where the time only counts while `is_paused` says no.
pub(crate) fn receive_unless<T>(
    from: &mpsc::Receiver<T>,
    limit: Option<Duration>,
    is_paused: impl Fn() -> bool,
) -> Option<T> {
    const STEP: Duration = Duration::from_millis(50);
    let mut start = std::time::Instant::now();
    let mut counted = std::time::Instant::now();
    loop {
        let left = limit.map_or(STEP, |limit| limit.saturating_sub(start.elapsed()));
        match from.recv_timeout(left.min(STEP)) {
            Ok(message) => return Some(message),
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        let now = std::time::Instant::now();
        if is_paused() {
            start += now - counted;
        }
        counted = now;
        if stopped() || limit.is_some_and(|limit| start.elapsed() >= limit) {
            return None;
        }
    }
}

/// Runs work that cannot be interrupted. If the turn is stopped, returns nothing at once and
/// leaves the work to finish by itself.
pub fn run_or_leave<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    if current().is_none() {
        return Some(work());
    }
    let (done, result) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(work());
    });
    receive(&result, None)
}

#[derive(Default)]
struct State {
    /// Set while a turn runs.
    signal: Option<StopSignal>,
    /// Whether the turn will still look at new messages.
    accepts: bool,
    messages: Vec<String>,
    project: Option<PathBuf>,
    mode: Option<crate::policy::PermissionMode>,
}

/// Handle to the turn of one agent, usable from any thread.
#[derive(Clone, Default)]
pub struct TurnControl(Arc<Mutex<State>>);

impl TurnControl {
    pub(crate) fn set_project(&self, root: PathBuf) {
        self.0.lock().unwrap().project = Some(root);
    }

    /// Marks a turn as running. `run_prompt` does this too. Call it first if the turn runs on
    /// another thread, so that a stop cannot come too early.
    pub fn begin(&self) {
        let mut state = self.0.lock().unwrap();
        if state.signal.is_none() {
            // A subagent stops with the turn that started it.
            let project = state.project.as_deref();
            state.signal = Some(current().unwrap_or_else(|| StopSignal::for_project(project)));
            state.accepts = true;
        }
    }

    pub fn is_running(&self) -> bool {
        self.0.lock().unwrap().signal.is_some()
    }

    /// Stops the running turn. Returns whether there was one.
    pub fn stop(&self) -> bool {
        let signal = self.0.lock().unwrap().signal.clone();
        signal.map(|signal| signal.stop()).is_some()
    }

    /// Gives the running turn a message, which the model sees at its next step. Returns whether
    /// the turn takes it: if not, it is as good as over, and the message should start the next one.
    pub fn steer(&self, message: impl Into<String>) -> bool {
        let mut state = self.0.lock().unwrap();
        let accepts = state.accepts && !state.signal.as_ref().is_some_and(StopSignal::is_stopped);
        if accepts {
            state.messages.push(message.into());
        }
        accepts
    }

    /// Messages that the model never saw, because the turn was stopped or failed.
    pub fn take_unsent(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap().messages)
    }

    /// Changes what the running turn may do, from its next step on.
    pub fn set_mode(&self, mode: crate::policy::PermissionMode) {
        self.0.lock().unwrap().mode = Some(mode);
    }

    pub(crate) fn take_mode(&self) -> Option<crate::policy::PermissionMode> {
        self.0.lock().unwrap().mode.take()
    }

    /// Messages for the next step. If there are none and the turn is `ending`, it takes no more.
    pub(crate) fn take_messages(&self, ending: bool) -> Vec<String> {
        let mut state = self.0.lock().unwrap();
        if ending && state.messages.is_empty() {
            state.accepts = false;
        }
        std::mem::take(&mut state.messages)
    }

    pub(crate) fn run(&self) -> RunningTurn {
        self.begin();
        let signal = self.0.lock().unwrap().signal.clone().unwrap_or_default();
        RunningTurn {
            control: self.clone(),
            signal,
        }
    }
}

/// Marks the turn as over when dropped, also after a panic.
pub(crate) struct RunningTurn {
    control: TurnControl,
    pub signal: StopSignal,
}

impl Drop for RunningTurn {
    fn drop(&mut self) {
        let mut state = self.control.0.lock().unwrap();
        state.signal = None;
        state.accepts = false;
    }
}
