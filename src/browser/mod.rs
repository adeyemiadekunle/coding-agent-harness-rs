//! A browser for the model, to try the web app it works on. Kestrel starts the user's Chrome, Edge
//! or Chromium without a window and with an empty profile, so nothing that the user is signed in to
//! is within reach. It is controlled through pipes instead of a port that others could use.

mod proxy;

use crate::policy::WorkspacePolicy;
use crate::process::{isolate_process_group, kill_tree, register_group, GroupRegistration};
use proxy::{Proxy, Reach, FILES};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::time::{Duration, Instant};

const START_LIMIT: Duration = Duration::from_secs(30);
const CALL_LIMIT: Duration = Duration::from_secs(30);
/// How long to wait for a page that keeps loading.
const LOAD_LIMIT: Duration = Duration::from_secs(20);
const ACTION_LIMIT: Duration = Duration::from_secs(6);
/// A page is ready when it has loaded nothing for this long.
const QUIET: Duration = Duration::from_millis(400);
/// Requests that take longer are often meant to stay open, so they are not waited for.
const SLOW_REQUEST: Duration = Duration::from_secs(3);
/// An unused browser is closed after this time. The next call starts another one.
const IDLE_LIMIT: Duration = Duration::from_secs(600);
/// Events that nobody has read yet, before more are dropped.
const MAX_WAITING: usize = 5000;
const MAX_NOTES: usize = 40;
const PAGE_SCRIPT: &str = include_str!("page.js");

/// Where the browser is on this computer: the one in the settings, or a common one.
pub fn find(own: Option<&str>) -> Option<PathBuf> {
    if let Some(own) = own {
        let path = match own.strip_prefix("~/").zip(dirs::home_dir()) {
            Some((rest, home)) => home.join(rest),
            None => PathBuf::from(own),
        };
        return Some(path).filter(|path| path.is_absolute() && path.is_file());
    }
    let mut places: Vec<PathBuf> = Vec::new();
    if cfg!(target_os = "macos") {
        let home = dirs::home_dir().map(|home| home.join("Applications"));
        for folder in [Some(PathBuf::from("/Applications")), home]
            .into_iter()
            .flatten()
        {
            for name in [
                "Google Chrome",
                "Chromium",
                "Microsoft Edge",
                "Brave Browser",
            ] {
                places.push(folder.join(format!("{name}.app/Contents/MacOS/{name}")));
            }
        }
    } else if cfg!(windows) {
        for name in [
            "Google/Chrome/Application/chrome.exe",
            "Microsoft/Edge/Application/msedge.exe",
            "Chromium/Application/chrome.exe",
            "BraveSoftware/Brave-Browser/Application/brave.exe",
        ] {
            let folders = ["ProgramFiles", "ProgramFiles(x86)", "LocalAppData"];
            let folders = folders.iter().filter_map(std::env::var_os);
            places.extend(folders.map(|folder| PathBuf::from(folder).join(name)));
        }
    } else {
        let path = std::env::var_os("PATH").unwrap_or_default();
        for name in [
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
            "microsoft-edge",
            "brave-browser",
        ] {
            let folders = std::env::split_paths(&path).filter(|folder| folder.is_absolute());
            places.extend(folders.map(|folder| folder.join(name)));
        }
    }
    places.into_iter().find(|path| path.is_file())
}

/// The browser of one agent, which starts when it is first used.
#[derive(Default)]
pub struct BrowserSlot(Arc<Mutex<Option<Browser>>>);

impl BrowserSlot {
    /// Runs `use_it` with the browser, which is started if there is none.
    pub(crate) fn with<T>(
        &self,
        program: &Path,
        policy: &WorkspacePolicy,
        web: bool,
        use_it: impl FnOnce(&mut Browser) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_mut().is_some_and(|browser| browser.has_ended()) {
            *slot = None;
        }
        if slot.is_none() {
            *slot = Some(Browser::start(program, policy.clone(), web)?);
            close_when_idle(Arc::downgrade(&self.0));
        }
        let browser = slot.as_mut().unwrap();
        let result = use_it(browser);
        browser.last_used = Instant::now();
        result
    }

    pub(crate) fn is_open(&self) -> bool {
        self.0.lock().is_ok_and(|slot| slot.is_some())
    }

    pub(crate) fn close(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

fn close_when_idle(slot: Weak<Mutex<Option<Browser>>>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(30));
        let Some(slot) = slot.upgrade() else { return };
        // Not while it is in use.
        let Ok(mut browser) = slot.try_lock() else {
            continue;
        };
        let is_idle = |b: &Browser| b.last_used.elapsed() > IDLE_LIMIT;
        if browser.as_ref().is_none_or(is_idle) {
            *browser = None;
            return;
        }
    });
}

pub(crate) struct Browser {
    child: Child,
    _group: GroupRegistration,
    to: std::io::PipeWriter,
    from: mpsc::Receiver<Value>,
    waiting: Arc<AtomicUsize>,
    next_id: u64,
    reach: Arc<Reach>,
    _proxy: Proxy,
    profile: PathBuf,
    last_used: Instant,
    size: Option<(u64, u64)>,

    /// The tab in use, and how to address it.
    tab: String,
    session: String,
    /// Tabs that the page has opened.
    new_tab: Option<String>,
    /// Where our own script runs. It is another one after each page load.
    world: Option<i64>,
    is_loading: bool,
    /// What is on its way, with its address and since when.
    requests: HashMap<String, (String, Instant)>,
    last_traffic: Instant,
    /// Websites that the page has asked for. The browser asks for some by itself.
    wanted: BTreeSet<String>,
    /// Why the last page did not open.
    no_answer: Option<String>,
    pub accept_dialogs: bool,
    /// What happened in the page, and how often.
    notes: Vec<(String, usize)>,
    last_look: String,
}

/// What the model sees of a page.
pub(crate) struct Look {
    pub text: String,
    pub is_same: bool,
}

impl Browser {
    fn start(program: &Path, policy: WorkspacePolicy, web: bool) -> Result<Self, String> {
        let reach = Arc::new(Reach {
            policy,
            web,
            allowed: Mutex::new(BTreeSet::new()),
            refused: Mutex::new(BTreeSet::new()),
        });
        let proxy = Proxy::start(reach.clone()).map_err(|e| e.to_string())?;
        let profile = new_profile().map_err(|e| format!("no folder for the browser: {e}"))?;
        let log = profile.join("log.txt");
        let start = || -> std::io::Result<_> {
            let (commands, to) = std::io::pipe()?;
            let (from, events) = std::io::pipe()?;
            let mut cmd = Command::new(program);
            cmd.args(arguments(proxy.port))
                .arg(format!("--user-data-dir={}", profile.display()))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(&log)?)
                .current_dir(&profile);
            for (name, _) in std::env::vars_os() {
                if crate::sandbox::is_secret_env_var(&name.to_string_lossy()) {
                    cmd.env_remove(name);
                }
            }
            isolate_process_group(&mut cmd);
            give_pipes(&mut cmd, &commands, &events)?;
            let child = cmd.spawn()?;
            Ok((child, to, from))
        };
        let (child, to, mut from) = match start() {
            Ok(started) => started,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&profile);
                return Err(format!("{} does not start: {e}", program.display()));
            }
        };
        let group = register_group(child.id());
        let (tx, rx) = mpsc::channel();
        let waiting = Arc::new(AtomicUsize::new(0));
        let count = waiting.clone();
        std::thread::spawn(move || {
            let mut chunk = vec![0; 64 * 1024];
            let mut message = Vec::new();
            while let Ok(n @ 1..) = from.read(&mut chunk) {
                for part in chunk[..n].split_inclusive(|b| *b == 0) {
                    message.extend_from_slice(part);
                    if message.last() != Some(&0) {
                        continue;
                    }
                    message.pop();
                    let value: Value = serde_json::from_slice(&message).unwrap_or_default();
                    message.clear();
                    // A page that nobody looks at may still log without end.
                    let is_answer = value.get("id").is_some();
                    if is_answer || count.load(Ordering::Relaxed) < MAX_WAITING {
                        count.fetch_add(1, Ordering::Relaxed);
                        if tx.send(value).is_err() {
                            return;
                        }
                    }
                }
            }
        });
        let mut browser = Self {
            child,
            _group: group,
            to,
            from: rx,
            waiting,
            next_id: 0,
            reach,
            _proxy: proxy,
            profile,
            last_used: Instant::now(),
            size: None,
            tab: String::new(),
            session: String::new(),
            new_tab: None,
            world: None,
            is_loading: false,
            requests: HashMap::new(),
            last_traffic: Instant::now(),
            wanted: BTreeSet::new(),
            no_answer: None,
            accept_dialogs: true,
            notes: Vec::new(),
            last_look: String::new(),
        };
        let began = browser.begin();
        began.map_err(|why| {
            let log = std::fs::read_to_string(&log).unwrap_or_default();
            let last = log.lines().rev().find(|line| !line.trim().is_empty());
            let last: String = last.unwrap_or_default().chars().take(300).collect();
            format!(
                "the browser {} does not work here: {why}. {last}",
                program.display()
            )
        })?;
        Ok(browser)
    }

    fn begin(&mut self) -> Result<(), String> {
        self.send_and_wait(
            "",
            "Target.setDiscoverTargets",
            json!({"discover": true}),
            START_LIMIT,
        )?;
        let deny = json!({"behavior": "deny", "eventsEnabled": true});
        self.send_and_wait("", "Browser.setDownloadBehavior", deny, CALL_LIMIT)?;
        let blank = json!({"url": "about:blank"});
        let tab = self.send_and_wait("", "Target.createTarget", blank, CALL_LIMIT)?;
        self.use_tab(tab["targetId"].as_str().unwrap_or_default().to_string())
    }

    fn use_tab(&mut self, tab: String) -> Result<(), String> {
        let how = json!({"targetId": tab, "flatten": true});
        let attached = self.send_and_wait("", "Target.attachToTarget", how, CALL_LIMIT)?;
        self.session = attached["sessionId"].as_str().unwrap_or_default().into();
        self.tab = tab;
        self.world = None;
        self.is_loading = false;
        self.requests.clear();
        for domain in ["Page", "Runtime", "Network", "Log", "Inspector"] {
            self.call(&format!("{domain}.enable"), json!({}))?;
        }
        match self.size {
            Some((width, height)) => self.resize(width, height),
            None => self.resize(1280, 800),
        }
    }

    fn has_ended(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let session = self.session.clone();
        self.send_and_wait(&session, method, params, CALL_LIMIT)
    }

    fn send(&mut self, session: &str, method: &str, params: Value) -> Result<u64, String> {
        self.next_id += 1;
        let mut message = json!({"id": self.next_id, "method": method, "params": params});
        if !session.is_empty() {
            message["sessionId"] = session.into();
        }
        let mut bytes = message.to_string().into_bytes();
        bytes.push(0);
        let sent = self.to.write_all(&bytes);
        sent.map_err(|_| "the browser has ended".to_string())?;
        Ok(self.next_id)
    }

    fn send_and_wait(
        &mut self,
        session: &str,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> Result<Value, String> {
        let id = self.send(session, method, params)?;
        let end = Instant::now() + limit;
        while Instant::now() < end {
            let Some(mut message) = self.next_message()? else {
                continue;
            };
            if message["id"] == id {
                return match message["error"]["message"].as_str() {
                    Some(why) => Err(why.to_string()),
                    None => Ok(message["result"].take()),
                };
            }
        }
        Err(format!(
            "the page did not answer within {} seconds",
            limit.as_secs()
        ))
    }

    /// The next message, or `None` if there is none yet. Events are dealt with here.
    fn next_message(&mut self) -> Result<Option<Value>, String> {
        if crate::turn::stopped() {
            return Err("the user stopped the turn".into());
        }
        match self.from.recv_timeout(Duration::from_millis(50)) {
            Ok(message) => {
                self.waiting.fetch_sub(1, Ordering::Relaxed);
                if message.get("id").is_none() {
                    self.note_event(&message)?;
                }
                Ok(Some(message))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("the browser has ended".into()),
        }
    }

    fn note(&mut self, text: String) {
        let text: String = text.chars().take(500).collect();
        if let Some((_, times)) = self.notes.iter_mut().find(|(known, _)| *known == text) {
            *times += 1;
        } else if self.notes.len() < MAX_NOTES {
            self.notes.push((text, 1));
        }
    }

    fn note_event(&mut self, event: &Value) -> Result<(), String> {
        let about = &event["params"];
        let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let method = event["method"].as_str().unwrap_or_default();
        if method == "Target.targetCreated" {
            let tab = &about["targetInfo"];
            if tab["type"] == "page" && tab["openerId"] == self.tab.as_str() {
                self.new_tab = tab["targetId"].as_str().map(str::to_string);
            }
            return Ok(());
        }
        if method == "Browser.downloadWillBegin" {
            self.note(format!(
                "The page started a download, which was not saved: {}",
                text(&about["suggestedFilename"])
            ));
            return Ok(());
        }
        if event["sessionId"] != self.session.as_str() {
            return Ok(());
        }
        // The page itself, and not a frame in it, has the same name as the tab.
        let is_page = about["frameId"] == self.tab.as_str();
        match method {
            "Page.frameStartedLoading" if is_page => self.is_loading = true,
            "Page.frameStoppedLoading" if is_page => self.is_loading = false,
            "Page.frameNavigated" if about["frame"]["id"] == self.tab.as_str() => self.world = None,
            "Inspector.targetCrashed" => {
                self.session.clear();
                return Err("the page has crashed. Open it again".into());
            }
            "Page.javascriptDialogOpening" => {
                let kind = text(&about["type"]);
                let accept = self.accept_dialogs || kind == "alert" || kind == "beforeunload";
                let session = self.session.clone();
                let how = json!({"accept": accept, "promptText": about["defaultPrompt"]});
                self.send(&session, "Page.handleJavaScriptDialog", how)?;
                if kind != "beforeunload" {
                    let did = if accept { "OK" } else { "Cancel" };
                    self.note(format!(
                        "The page asked ({kind}): \"{}\". Answered with {did}",
                        text(&about["message"])
                    ));
                }
            }
            "Network.webSocketCreated" => self.want(&text(&about["url"])),
            "Network.requestWillBeSent" => {
                self.want(&text(&about["request"]["url"]));
                // Such connections stay open.
                if about["type"] != "EventSource" {
                    let address = text(&about["request"]["url"]);
                    let request = (address, Instant::now());
                    self.requests.insert(text(&about["requestId"]), request);
                    self.last_traffic = Instant::now();
                }
            }
            "Network.responseReceived" => {
                let answer = &about["response"];
                let address = text(&answer["url"]);
                let status = answer["status"].as_u64().unwrap_or(0);
                let from_proxy = answer["headers"][proxy::REASON].as_str();
                if let Some(why) = from_proxy.map(str::to_string) {
                    if is_page && about["type"] == "Document" {
                        self.no_answer = Some(why);
                    } else if !self.is_refused(&address) {
                        self.note(format!("Request failed: {} ({why})", shown(&address)));
                    }
                } else if status >= 400
                    && !address.ends_with("/favicon.ico")
                    && !self.is_refused(&address)
                {
                    self.note(format!("Request failed: {} → {status}", shown(&address)));
                }
            }
            "Network.loadingFinished" => {
                self.requests.remove(&text(&about["requestId"]));
                self.last_traffic = Instant::now();
            }
            "Network.loadingFailed" => {
                let address = self.requests.remove(&text(&about["requestId"]));
                self.last_traffic = Instant::now();
                let address = address.map(|(address, _)| address).unwrap_or_default();
                if about["canceled"] != true && !self.is_refused(&address) {
                    let why = text(&about["errorText"]);
                    self.note(format!("Request failed: {} ({why})", shown(&address)));
                }
            }
            "Runtime.consoleAPICalled" => {
                let words: Vec<String> = about["args"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|arg| match (&arg["value"], &arg["description"]) {
                        (Value::String(s), _) => s.clone(),
                        (Value::Null, Value::String(s)) => s.clone(),
                        (value, _) => value.to_string(),
                    })
                    .collect();
                self.note(format!(
                    "Console {}: {}",
                    text(&about["type"]),
                    words.join(" ")
                ));
            }
            "Runtime.exceptionThrown" => {
                let why = &about["exceptionDetails"];
                self.note(format!("Uncaught {}", problem(why)));
            }
            // Those of the network are known from above.
            "Log.entryAdded"
                if about["entry"]["level"] == "error" && about["entry"]["source"] != "network" =>
            {
                self.note(format!("Browser error: {}", text(&about["entry"]["text"])));
            }
            _ => {}
        }
        Ok(())
    }

    fn want(&mut self, address: &str) {
        self.wanted.extend(site_of(address));
    }

    fn is_refused(&self, address: &str) -> bool {
        let refused = self.reach.refused.lock().unwrap();
        site_of(address).is_some_and(|site| refused.contains(&site))
    }

    /// Waits until the page has loaded and shows what it has got.
    fn settle(&mut self, limit: Duration) -> Result<(), String> {
        let end = Instant::now() + limit;
        self.last_traffic = Instant::now();
        while Instant::now() < end {
            self.next_message()?;
            let mut requests = self.requests.values();
            let is_quiet =
                !self.is_loading && requests.all(|(_, start)| start.elapsed() > SLOW_REQUEST);
            if is_quiet && self.last_traffic.elapsed() > QUIET {
                match self.new_tab.take() {
                    Some(tab) => {
                        self.note("The page opened a new tab, which you see now".into());
                        self.use_tab(tab)?;
                        self.last_traffic = Instant::now();
                    }
                    None => return Ok(()),
                }
            }
        }
        // It is still loading. What there is may be enough.
        Ok(())
    }

    /// Calls a function of our own script in the page.
    fn ask_page(&mut self, call: &str) -> Result<Value, String> {
        for is_last in [false, true] {
            if self.world.is_none() {
                let frame = json!({"frameId": self.tab, "worldName": "kestrel"});
                let world = self.call("Page.createIsolatedWorld", frame)?;
                self.world = world["executionContextId"].as_i64();
                self.evaluate(PAGE_SCRIPT, self.world)?;
            }
            match self.evaluate(&format!("kestrel.{call}"), self.world) {
                // The page went on to another one in the meantime.
                Err(why) if !is_last && why.contains("context") => self.world = None,
                answer => return answer,
            }
        }
        unreachable!("the last attempt returns")
    }

    fn evaluate(&mut self, script: &str, world: Option<i64>) -> Result<Value, String> {
        let mut how = json!({
            "expression": script, "awaitPromise": true, "returnByValue": true, "userGesture": true
        });
        match world {
            Some(world) => how["contextId"] = world.into(),
            None => {
                how["replMode"] = true.into();
                // Ends a loop that would keep the page busy for good.
                how["timeout"] = 10_000.into();
            }
        }
        let mut answer = self.call("Runtime.evaluate", how)?;
        if answer.get("exceptionDetails").is_some() {
            return Err(problem(&answer["exceptionDetails"]));
        }
        let result = &mut answer["result"];
        Ok(
            match (
                result.get("value").is_some(),
                result["description"].as_str(),
            ) {
                (false, Some(text)) => text.into(),
                _ => result["value"].take(),
            },
        )
    }

    /// The address that `target` stands for, and what the user has to allow for it: the name of a
    /// website, or `None` for a file of the project.
    pub fn address(
        target: &str,
        policy: &WorkspacePolicy,
        web: bool,
    ) -> Result<(String, Option<String>), String> {
        let target = target.trim();
        let start = target.split(['/', '?', '#']).next().unwrap_or_default();
        let name = start.rsplit_once(':').map_or(start, |(name, _)| name);
        let address = if target.starts_with("http://") || target.starts_with("https://") {
            target.to_string()
        } else if proxy::is_this_computer(name) {
            format!("http://{target}")
        } else {
            let file = target.strip_prefix("file://").unwrap_or(target);
            return Ok((proxy::address_of(file, policy)?, None));
        };
        let host = crate::tools::web_tools::host_and_port(&address)?.0;
        if host.eq_ignore_ascii_case(FILES) {
            return Ok((address, None));
        }
        let site = proxy::website(&host);
        if site != "localhost" && !web {
            return Err(format!(
                "only files of the project and servers on this computer can be opened. The user can \
                 allow other websites, such as {site}, with `web = true` in their settings"
            ));
        }
        Ok((address, Some(site)))
    }

    /// Opens an address that the user has allowed.
    pub fn open(&mut self, address: &str, site: Option<String>) -> Result<(), String> {
        if let Some(site) = site {
            self.reach.allowed.lock().unwrap().insert(site);
        }
        if self.session.is_empty() {
            let blank = json!({"url": "about:blank"});
            let tab = self.send_and_wait("", "Target.createTarget", blank, CALL_LIMIT)?;
            self.use_tab(tab["targetId"].as_str().unwrap_or_default().to_string())?;
        }
        self.notes.clear();
        self.last_look.clear();
        self.no_answer = None;
        let went = self.call("Page.navigate", json!({"url": address}))?;
        let why = went["errorText"].as_str().filter(|why| !why.is_empty());
        if let Some(why) = why {
            return Err(format!("{} does not open: {why}", shown(address)));
        }
        self.settle(LOAD_LIMIT)?;
        match self.no_answer.take() {
            Some(why) => Err(format!("{} does not open: {why}", shown(address))),
            None => Ok(()),
        }
    }

    /// What an element is, for the question to the user.
    pub fn name_of(&mut self, n: u64) -> Result<String, String> {
        let name = self.ask_page(&format!("name({n})"))?;
        Ok(name.as_str().unwrap_or_default().into())
    }

    pub fn click(&mut self, n: u64) -> Result<String, String> {
        let place = self.ask_page(&format!("place({n})"))?;
        let mut at = json!({"x": place["x"], "y": place["y"], "button": "none"});
        for (kind, count) in [("mouseMoved", 0), ("mousePressed", 1), ("mouseReleased", 1)] {
            at["type"] = kind.into();
            if count > 0 {
                at["button"] = "left".into();
                at["clickCount"] = count.into();
            }
            self.call("Input.dispatchMouseEvent", at.clone())?;
        }
        self.settle(ACTION_LIMIT)?;
        Ok(place["what"].as_str().unwrap_or_default().into())
    }

    /// Puts text into a field in place of what is there.
    pub fn fill(&mut self, n: u64, text: &str) -> Result<(), String> {
        let must_type = self.ask_page(&format!("prepare({n}, {})", json!(text)))?;
        if must_type == true {
            if text.is_empty() {
                self.key("Backspace")?;
            } else {
                self.call("Input.insertText", json!({"text": text}))?;
            }
        }
        self.settle(ACTION_LIMIT)
    }

    pub fn press(&mut self, key: &str) -> Result<(), String> {
        self.key(key)?;
        self.settle(ACTION_LIMIT)
    }

    /// One key, such as `Enter`, `a` or `Control+Shift+K`.
    fn key(&mut self, name: &str) -> Result<(), String> {
        let (before, key) = match name.rsplit_once('+') {
            Some((before, key)) if !key.is_empty() => (before, key),
            // The key can be `+` itself.
            Some((before, _)) => (before.trim_end_matches('+'), "+"),
            None => ("", name),
        };
        let mut modifiers = 0;
        for modifier in before.split('+').filter(|m| !m.is_empty()) {
            modifiers |= match modifier.to_ascii_lowercase().as_str() {
                "alt" | "option" => 1,
                "control" | "ctrl" => 2,
                "meta" | "cmd" | "command" => 4,
                "shift" => 8,
                "controlormeta" => 2 << u8::from(cfg!(target_os = "macos")),
                other => return Err(format!("{other} is not a modifier key")),
            };
        }
        let known = [
            ("Enter", 13, "\r"),
            ("Tab", 9, ""),
            ("Escape", 27, ""),
            ("Backspace", 8, ""),
            ("Delete", 46, ""),
            ("Space", 32, " "),
            ("ArrowLeft", 37, ""),
            ("ArrowUp", 38, ""),
            ("ArrowRight", 39, ""),
            ("ArrowDown", 40, ""),
            ("Home", 36, ""),
            ("End", 35, ""),
            ("PageUp", 33, ""),
            ("PageDown", 34, ""),
        ];
        let found = known
            .iter()
            .find(|(name, ..)| name.eq_ignore_ascii_case(key));
        let mut one = key.chars();
        let (name, code, number, text) = match (found, one.next(), one.next()) {
            (Some(("Space", number, text)), ..) => {
                (" ".into(), "Space".to_string(), *number, text.to_string())
            }
            (Some((name, number, text)), ..) => (
                name.to_string(),
                name.to_string(),
                *number,
                text.to_string(),
            ),
            (None, Some(c), None) => {
                let upper = c.to_ascii_uppercase();
                let code = match upper {
                    'A'..='Z' => format!("Key{upper}"),
                    '0'..='9' => format!("Digit{upper}"),
                    _ => String::new(),
                };
                let number = if upper.is_ascii_alphanumeric() {
                    upper as u32
                } else {
                    0
                };
                (c.to_string(), code, number, c.to_string())
            }
            _ => {
                let names: Vec<_> = known.iter().map(|(name, ..)| *name).collect();
                return Err(format!(
                    "{key} is not a key. Write one character, or one of {}",
                    names.join(", ")
                ));
            }
        };
        let mut event = json!({
            "type": "keyDown", "key": name, "code": code, "modifiers": modifiers,
            "windowsVirtualKeyCode": number, "nativeVirtualKeyCode": number
        });
        // With one of these held, a key gives a command instead of a character.
        if !text.is_empty() && modifiers & 7 == 0 {
            event["text"] = text.into();
        }
        self.call("Input.dispatchKeyEvent", event.clone())?;
        event["type"] = "keyUp".into();
        event.as_object_mut().unwrap().remove("text");
        self.call("Input.dispatchKeyEvent", event)?;
        Ok(())
    }

    pub fn run(&mut self, script: &str) -> Result<String, String> {
        let value = self
            .evaluate(script, None)
            .map_err(|why| match why.as_str() {
                // This is all that the browser says about it.
                "Internal error" => {
                    "the script was stopped, as it ran for more than 10 seconds".into()
                }
                _ => why,
            })?;
        self.settle(ACTION_LIMIT)?;
        Ok(match value {
            Value::String(text) => text,
            Value::Null => "(no value)".into(),
            value => serde_json::to_string_pretty(&value).unwrap_or_default(),
        })
    }

    pub fn resize(&mut self, width: u64, height: u64) -> Result<(), String> {
        self.size = Some((width, height));
        let size = json!({
            "width": width, "height": height, "deviceScaleFactor": 1, "mobile": width < 600
        });
        self.call("Emulation.setDeviceMetricsOverride", size)?;
        self.settle(ACTION_LIMIT)
    }

    pub fn reload(&mut self) -> Result<(), String> {
        self.notes.clear();
        self.call("Page.reload", json!({}))?;
        self.settle(LOAD_LIMIT)
    }

    pub fn back(&mut self) -> Result<(), String> {
        let history = self.call("Page.getNavigationHistory", json!({}))?;
        let at = history["currentIndex"].as_u64().unwrap_or(0) as usize;
        let before = at.checked_sub(1).map(|i| &history["entries"][i]);
        let Some(before) = before.filter(|entry| entry["url"] != "about:blank") else {
            return Err("there is no earlier page".into());
        };
        let entry = json!({"entryId": before["id"]});
        self.call("Page.navigateToHistoryEntry", entry)?;
        self.settle(LOAD_LIMIT)
    }

    /// Waits until the page shows this text.
    pub fn wait_for(&mut self, text: &str, limit: Duration) -> Result<(), String> {
        let end = Instant::now() + limit;
        let wanted = text.to_lowercase();
        loop {
            let page = self.ask_page("look()")?;
            let shown = page["text"].as_str().unwrap_or_default().to_lowercase();
            if shown.contains(&wanted) {
                return Ok(());
            }
            if Instant::now() > end {
                return Err(format!(
                    "\"{text}\" did not appear within {} seconds",
                    limit.as_secs()
                ));
            }
            self.settle(Duration::from_millis(500))?;
        }
    }

    /// A picture of what is in the window, or of the whole page, as base64.
    pub fn picture(&mut self, whole: bool) -> Result<String, String> {
        let mut how = json!({"format": "jpeg", "quality": 80});
        if whole {
            let page = self.ask_page("look()")?;
            let (width, _) = self.size.unwrap_or((1280, 800));
            // More than that is refused by some providers.
            let height = page["height"].as_u64().unwrap_or(800).clamp(1, 7000);
            how["captureBeyondViewport"] = true.into();
            how["clip"] = json!({"x": 0, "y": 0, "width": width, "height": height, "scale": 1});
        }
        let mut picture = self.call("Page.captureScreenshot", how)?;
        match picture["data"].take() {
            Value::String(data) => Ok(data),
            _ => Err("the browser gave no picture".into()),
        }
    }

    /// The page as text, with what happened in it since the last time.
    pub fn look(&mut self) -> Result<Look, String> {
        let page = self.ask_page("look()")?;
        let mut head = shown(page["url"].as_str().unwrap_or_default());
        if let Some(title) = page["title"].as_str().filter(|title| !title.is_empty()) {
            head.push_str(&format!("  \"{title}\""));
        }
        let text = page["text"].as_str().unwrap_or_default();
        let page = match text.is_empty() {
            true => format!("{head}\n(The page shows no text.)"),
            false => format!("{head}\n\n{text}"),
        };
        let is_same = page == self.last_look;
        self.last_look.clone_from(&page);
        Ok(Look {
            text: page,
            is_same,
        })
    }

    /// What the page is called in a question to the user.
    pub fn page(&mut self) -> String {
        let history = self.call("Page.getNavigationHistory", json!({}));
        let history = history.unwrap_or_default();
        let at = history["currentIndex"].as_u64().unwrap_or(0) as usize;
        shown(history["entries"][at]["url"].as_str().unwrap_or_default())
    }

    /// Errors, console lines, and websites that were not allowed, since the last time.
    pub fn take_notes(&mut self) -> Vec<String> {
        let mut notes: Vec<String> = std::mem::take(&mut self.notes)
            .into_iter()
            .map(|(text, times)| match times {
                1 => text,
                _ => format!("{text} ({times} times)"),
            })
            .collect();
        let refused = std::mem::take(&mut *self.reach.refused.lock().unwrap());
        let names: Vec<_> = refused.intersection(&self.wanted).cloned().collect();
        self.wanted.clear();
        if !names.is_empty() {
            let how = match self.reach.web {
                true => "`web_hosts`",
                false => "`web = true` and `web_hosts`",
            };
            notes.push(format!(
                "Not loaded, as the user has not allowed it: {}. They can do so with {how} in their settings",
                names.join(", ")
            ));
        }
        notes
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        // Lets it end its helpers by itself, which `kill_tree` could miss.
        let _ = self.send("", "Browser.close", json!({}));
        let end = Instant::now() + Duration::from_secs(2);
        while Instant::now() < end && !self.has_ended() {
            std::thread::sleep(Duration::from_millis(20));
        }
        kill_tree(&mut self.child);
        let _ = self.child.wait();
        for _ in 0..20 {
            // Its helpers can still write a moment longer.
            if std::fs::remove_dir_all(&self.profile).is_ok() || !self.profile.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// The website of an address, as the user is asked about it.
fn site_of(address: &str) -> Option<String> {
    let http = address.replacen("ws", "http", usize::from(address.starts_with("ws")));
    let (host, _) = crate::tools::web_tools::host_and_port(&http).ok()?;
    Some(proxy::website(&host))
}

/// An address without the long parts, and with the path of a file instead of our own address.
fn shown(address: &str) -> String {
    let own = format!("http://{FILES}/");
    let address = address.strip_prefix(&own).unwrap_or(address);
    let is_long = address.chars().count() > 200;
    let start: String = address.chars().take(200).collect();
    if is_long {
        start + "…"
    } else {
        start
    }
}

/// The error in a script, with where it happened.
fn problem(details: &Value) -> String {
    let thrown = &details["exception"];
    let text = thrown["description"].as_str().or(thrown["value"].as_str());
    let text = text.or(details["text"].as_str()).unwrap_or("error");
    text.replace(&format!("http://{FILES}/"), "")
}

/// An empty folder for the browser's own files. Those of programs that were killed are removed.
fn new_profile() -> std::io::Result<PathBuf> {
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let temp = std::env::temp_dir();
    for old in std::fs::read_dir(&temp)?.flatten() {
        let is_ours = old
            .file_name()
            .to_string_lossy()
            .starts_with("kestrel-browser-");
        let age = old.metadata().and_then(|m| m.modified());
        let age = age.ok().and_then(|time| time.elapsed().ok());
        if is_ours && age.is_some_and(|age| age > Duration::from_secs(24 * 3600)) {
            let _ = std::fs::remove_dir_all(old.path());
        }
    }
    let number = COUNT.fetch_add(1, Ordering::Relaxed);
    let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let time = time.unwrap_or_default().as_nanos();
    let name = format!("kestrel-browser-{}-{number}-{time}", std::process::id());
    let path = temp.join(name);
    let mut folder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
    // Fails if somebody else has made it before.
    folder.create(&path)?;
    Ok(path)
}

fn arguments(proxy: u16) -> Vec<String> {
    let mut all: Vec<String> = [
        "--headless=new",
        "--remote-debugging-pipe",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-background-networking",
        "--disable-component-update",
        "--disable-default-apps",
        "--disable-extensions",
        "--disable-sync",
        "--disable-breakpad",
        "--metrics-recording-only",
        "--mute-audio",
        "--hide-scrollbars",
        // A page in a window that nobody sees would be slowed down.
        "--disable-background-timer-throttling",
        "--disable-renderer-backgrounding",
        "--disable-backgrounding-occluded-windows",
        // The user's saved passwords are not for this browser, and it must not ask for them.
        "--use-mock-keychain",
        "--password-store=basic",
        // Nothing may leave by a way other than the proxy.
        "--proxy-bypass-list=<-loopback>",
        "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1",
        "--disable-quic",
        "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
        "--webrtc-ip-handling-policy=disable_non_proxied_udp",
        // The proxy decides what may be reached, and nobody could answer the browser's own question.
        // WebRTC would look for devices on the network, which macOS asks the user about.
        "--disable-features=LocalNetworkAccessChecks,WebRtcHideLocalIpsWithMdns,Translate,MediaRouter,\
         OptimizationHints",
    ]
    .map(String::from)
    .to_vec();
    all.push(format!("--proxy-server=http://127.0.0.1:{proxy}"));
    all
}

/// Chrome reads its commands from file 3, and writes to file 4.
#[cfg(unix)]
fn give_pipes(
    cmd: &mut Command,
    commands: &std::io::PipeReader,
    events: &std::io::PipeWriter,
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let (commands, events) = (commands.as_raw_fd(), events.as_raw_fd());
    // SAFETY: only calls that are allowed between fork and exec. Both files are open until then.
    unsafe {
        cmd.pre_exec(move || {
            // Out of the way first, as one of them could be 3 or 4 already.
            let commands = libc::fcntl(commands, libc::F_DUPFD_CLOEXEC, 10);
            let events = libc::fcntl(events, libc::F_DUPFD_CLOEXEC, 10);
            if commands < 0
                || events < 0
                || libc::dup2(commands, 3) < 0
                || libc::dup2(events, 4) < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

#[cfg(windows)]
fn give_pipes(
    cmd: &mut Command,
    commands: &std::io::PipeReader,
    events: &std::io::PipeWriter,
) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    extern "system" {
        fn SetHandleInformation(handle: *mut std::ffi::c_void, mask: u32, flags: u32) -> i32;
    }
    const INHERIT: u32 = 1;
    let handles = [commands.as_raw_handle(), events.as_raw_handle()];
    for handle in handles {
        // SAFETY: a plain system call on a handle that is open.
        if unsafe { SetHandleInformation(handle.cast(), INHERIT, INHERIT) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    let [commands, events] = handles.map(|handle| handle as usize);
    cmd.arg(format!("--remote-debugging-io-pipes={commands},{events}"));
    Ok(())
}
