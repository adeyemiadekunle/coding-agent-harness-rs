//! The browser that the model tries web apps with. These need Chrome, Edge or Chromium, and are
//! skipped without it, except where KESTREL_TEST_EXPECT_BROWSER says that there has to be one.

use kestrel::config::HarnessConfig;
use kestrel::llm::types::ContentPart;
use kestrel::policy::{ApprovalHandler, PermissionMode, WorkspacePolicy};
use kestrel::tools::browser_tool::BrowserTool;
use kestrel::tools::{Tool, ToolContext, ToolOutput};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

/// Answers every question with `yes`, and remembers it.
struct User {
    yes: bool,
    asked: Mutex<Vec<String>>,
}

impl ApprovalHandler for User {
    fn confirm(&self, summary: &str) -> bool {
        self.asked.lock().unwrap().push(summary.into());
        self.yes
    }
}

struct Setup {
    tool: BrowserTool,
    ctx: ToolContext,
    user: Arc<User>,
    dir: TempDir,
}

impl Setup {
    fn new(mode: PermissionMode, yes: bool) -> Option<Self> {
        let Some(program) = kestrel::browser::find(None) else {
            assert!(
                std::env::var_os("KESTREL_TEST_EXPECT_BROWSER").is_none(),
                "there is no browser"
            );
            eprintln!("skipped: there is no browser");
            return None;
        };
        let dir = TempDir::new().unwrap();
        let user = Arc::new(User {
            yes,
            asked: Mutex::default(),
        });
        let policy = WorkspacePolicy::new(dir.path().to_path_buf(), mode).unwrap();
        let ctx = ToolContext::new(policy.with_approval(user.clone()));
        Some(Self {
            tool: BrowserTool::new(program, false),
            ctx,
            user,
            dir,
        })
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.dir.path().join(name), text).unwrap();
    }

    fn call(&self, args: Value) -> ToolOutput {
        self.tool.execute(args, &self.ctx)
    }

    #[track_caller]
    fn ok(&self, args: Value) -> String {
        let out = self.call(args.clone());
        assert!(!out.is_error, "{args}: {}", out.content);
        out.content
    }

    #[track_caller]
    fn fails(&self, args: Value) -> String {
        let out = self.call(args.clone());
        assert!(out.is_error, "{args} worked: {}", out.content);
        out.content
    }

    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut self.user.asked.lock().unwrap())
    }
}

/// The number of the element whose line has this text.
#[track_caller]
fn number(page: &str, text: &str) -> u64 {
    let at = page
        .find(text)
        .unwrap_or_else(|| panic!("no {text} in {page}"));
    let before = &page[..at];
    let start = before.rfind('[').unwrap() + 1;
    before[start..before[start..].find(']').unwrap() + start]
        .parse()
        .unwrap()
}

/// A server that answers with what `respond` gives for a request, and keeps the first lines.
fn serve(respond: fn(&str) -> (&'static str, String)) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let all = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut data = vec![0; 16 * 1024];
            let n = stream.read(&mut data).unwrap_or(0);
            let request = String::from_utf8_lossy(&data[..n]).into_owned();
            let first = request.lines().next().unwrap_or_default().to_string();
            let path = first.split(' ').nth(1).unwrap_or_default().to_string();
            all.lock().unwrap().push(first);
            let (status, body) = respond(&path);
            let kind = if body.starts_with('{') {
                "application/json"
            } else {
                "text/html"
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nAccess-Control-Allow-Origin: *\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (port, seen)
}

const APP: &str = r##"<!doctype html><title>To do</title>
<h1>My list</h1>
<label>New task <input id=new></label> <button id=add>Add</button>
<ul id=list><li>Buy milk</ul>
<select aria-label=Sort><option>Newest<option value=o>Oldest first</select>
<label><input type=checkbox id=done> Done</label>
<input type=date aria-label=Due> <input type=password aria-label=Secret>
<div id=card style="cursor:pointer">Open the card</div>
<button id=remove>Remove all</button> <button disabled>Not yet</button>
<p style="display:none">hidden text</p>
<table><tr><td>a<td>b</table>
<script>
const list = document.querySelector("#list");
const add = () => { const li = document.createElement("li"); li.textContent = document.querySelector("#new").value; list.append(li); };
document.querySelector("#add").onclick = add;
document.querySelector("#new").onkeydown = (e) => { if (e.key === "Enter") add(); };
document.querySelector("#card").onclick = () => { document.querySelector("h1").textContent = "The card"; };
document.querySelector("select").onchange = (e) => console.log("sorted by", e.target.value);
document.querySelector("#remove").onclick = () => { if (confirm("Remove all?")) list.innerHTML = ""; else console.warn("kept"); };
</script>"##;

#[test]
fn an_app_in_a_file_can_be_used() {
    let Some(t) = Setup::new(PermissionMode::WorkspaceWrite, false) else {
        return;
    };
    t.write("app.html", APP);
    let page = t.ok(json!({"action": "open", "url": "app.html"}));
    for part in [
        "app.html  \"To do\"",
        "# My list",
        "textbox \"New task\"",
        "- Buy milk",
        "options: *Newest*, Oldest first",
        "checkbox \"Done\" (not checked)",
        "clickable: Open the card",
        "button \"Not yet\" (disabled)",
        "a | b",
    ] {
        assert!(page.contains(part), "no {part} in {page}");
    }
    assert!(!page.contains("hidden text"), "{page}");

    let field = number(&page, "textbox \"New task\"");
    let after =
        t.ok(json!({"action": "type", "element": field, "text": "Größe 😀", "submit": true}));
    assert!(after.contains("- Größe 😀"), "{after}");
    // What was in the field is replaced.
    t.ok(json!({"action": "type", "element": field, "text": "second"}));
    let after = t.ok(json!({"action": "click", "element": number(&page, "button \"Add\"")}));
    assert!(
        after.contains("- second") && after.contains("Clicked <button#add> \"Add\""),
        "{after}"
    );

    let sort = number(&page, "select \"Sort\"");
    let after = t.ok(json!({"action": "type", "element": sort, "text": "oldest first"}));
    assert!(after.contains("Console log: sorted by o"), "{after}");
    let why = t.fails(json!({"action": "type", "element": sort, "text": "Price"}));
    assert!(why.contains("There are: Newest, Oldest first"), "{why}");
    let after = t.ok(json!({"action": "click", "element": number(&page, "checkbox")}));
    assert!(after.contains("checkbox \"Done\" (checked"), "{after}");
    let due = number(&page, "date field");
    let after = t.ok(json!({"action": "type", "element": due, "text": "2026-01-31"}));
    assert!(after.contains("value \"2026-01-31\""), "{after}");
    let why = t.fails(json!({"action": "type", "element": due, "text": "31 January"}));
    assert!(why.contains("2026-01-31"), "{why}");
    let secret = number(&page, "password field");
    let after = t.ok(json!({"action": "type", "element": secret, "text": "made up"}));
    assert!(
        after.contains("7 characters") && !after.contains("made up"),
        "{after}"
    );
    let after = t.ok(json!({"action": "click", "element": number(&page, "clickable: Open")}));
    assert!(after.contains("# The card"), "{after}");

    let remove = number(&page, "button \"Remove all\"");
    let after = t.ok(json!({"action": "click", "element": remove, "accept_dialogs": false}));
    assert!(
        after.contains("Remove all?") && after.contains("Answered with Cancel"),
        "{after}"
    );
    assert!(after.contains("Console warning: kept"), "{after}");
    let after = t.ok(json!({"action": "click", "element": remove, "accept_dialogs": true}));
    assert!(
        after.contains("Answered with OK") && !after.contains("Buy milk"),
        "{after}"
    );
    let why = t.fails(json!({"action": "click", "element": number(&page, "button \"Not yet\"")}));
    assert!(why.contains("is disabled"), "{why}");
    assert!(t
        .fails(json!({"action": "click", "element": 999}))
        .contains("no element [999]"));

    let sum =
        t.ok(json!({"action": "run", "script": "const n = await Promise.resolve(20); n + 22"}));
    assert_eq!(sum, "42");
    let why = t.fails(json!({"action": "run", "script": "nothing.here"}));
    assert!(why.contains("ReferenceError"), "{why}");
    // The page's scripts do not see ours.
    assert_eq!(
        t.ok(json!({"action": "run", "script": "typeof kestrel"})),
        "undefined"
    );

    let picture = t.call(json!({"action": "screenshot"}));
    assert!(
        matches!(&picture.extra_parts[..], [ContentPart::Image { media_type, .. }] if media_type == "image/jpeg")
    );
    assert!(t.asked().is_empty());
    t.ok(json!({"action": "close"}));
    assert!(t
        .fails(json!({"action": "look"}))
        .contains("no page is open"));
}

#[test]
fn a_server_on_this_computer_needs_a_yes_and_its_problems_are_told() {
    fn app(path: &str) -> (&'static str, String) {
        match path {
            "/" => (
                "200 OK",
                "<h1>Shop</h1><a href=/next>Next</a> <a href=/next target=_blank>In a tab</a>\
                 <img src=/gone.png alt=Logo><script>console.error('bad', {a: 1}); setTimeout(() => { throw new Error('late') }, 50)</script>"
                    .into(),
            ),
            "/next" => ("200 OK", "<title>Next</title><p>The next page</p>".into()),
            _ => ("404 Not Found", String::new()),
        }
    }
    let Some(t) = Setup::new(PermissionMode::WorkspaceWrite, true) else {
        return;
    };
    let (port, _) = serve(app);
    let page = t.ok(json!({"action": "open", "url": format!("localhost:{port}")}));
    assert_eq!(
        t.asked(),
        [format!(
            "open the website localhost\nhttp://localhost:{port}"
        )]
    );
    for part in [
        "# Shop",
        "Console error: bad",
        "Uncaught Error: late",
        "/gone.png → 404",
        "does not load",
    ] {
        assert!(page.contains(part), "no {part} in {page}");
    }
    let after = t.ok(json!({"action": "click", "element": number(&page, "link \"Next\"")}));
    assert!(
        after.contains("The next page") && !after.contains("late"),
        "{after}"
    );
    let after = t.ok(json!({"action": "back"}));
    assert!(after.contains("# Shop"), "{after}");
    let after = t.ok(json!({"action": "click", "element": number(&after, "link \"In a tab\"")}));
    assert!(
        after.contains("new tab") && after.contains("The next page"),
        "{after}"
    );

    // Nothing listens there.
    let free = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let why = t.fails(json!({"action": "open", "url": format!("http://127.0.0.1:{free}/")}));
    assert!(why.contains("nothing answers"), "{why}");

    let Some(t) = Setup::new(PermissionMode::WorkspaceWrite, false) else {
        return;
    };
    let why = t.fails(json!({"action": "open", "url": format!("http://localhost:{port}/")}));
    assert!(why.contains("does not want"), "{why}");
}

#[test]
fn pages_reach_nothing_that_the_user_has_not_allowed() {
    fn answer(_: &str) -> (&'static str, String) {
        ("200 OK", "{\"secret\": 1}".into())
    }
    let Some(t) = Setup::new(PermissionMode::WorkspaceWrite, false) else {
        return;
    };
    let (port, seen) = serve(answer);
    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    udp.set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let udp_port = udp.local_addr().unwrap().port();
    std::fs::write(t.dir.path().join(".env"), "TOKEN=abc\n").unwrap();
    let script = format!(
        "<h1>Page</h1><img src='http://localhost:{port}/img'><img src='https://example.com/x.png'>
         <link rel=dns-prefetch href='//data.example.com'><link rel=preconnect href='http://127.0.0.1:{port}'>
         <iframe src='http://[::1]:{port}/frame'></iframe><script>
         fetch('http://127.0.0.1:{port}/fetch', {{method: 'POST', mode: 'no-cors', body: 'x'}}).catch(() => 0);
         navigator.sendBeacon('http://localhost:{port}/beacon', 'x');
         new WebSocket('ws://localhost:{port}/socket');
         const rtc = new RTCPeerConnection({{iceServers: [{{urls: 'stun:127.0.0.1:{udp_port}'}}, {{urls: 'stun:localhost:{udp_port}'}}]}});
         rtc.createDataChannel('x'); rtc.createOffer().then((o) => rtc.setLocalDescription(o));
         </script>"
    );
    t.write("page.html", &script);
    let page = t.ok(json!({"action": "open", "url": "page.html"}));
    assert!(
        page.contains("has not allowed it: example.com, localhost"),
        "{page}"
    );
    let env = "(await fetch('/.env')).status";
    assert!(t
        .ok(json!({"action": "run", "script": env}))
        .starts_with("404\n"));
    let outside = "(await fetch('/..%2f..%2fetc%2fpasswd')).status";
    assert!(t
        .ok(json!({"action": "run", "script": outside}))
        .starts_with("404\n"));
    std::thread::sleep(Duration::from_secs(1));
    assert!(udp.recv_from(&mut [0; 100]).is_err(), "WebRTC got out");
    assert_eq!(*seen.lock().unwrap(), Vec::<String>::new());

    for address in [
        "https://example.com/",
        "http://169.254.169.254/latest",
        "http://192.168.1.1/",
    ] {
        let why = t.fails(json!({"action": "open", "url": address}));
        assert!(why.contains("web = true"), "{why}");
    }
    for address in [
        "file:///etc/passwd",
        "../outside.html",
        "chrome://version",
        "javascript:alert(1)",
    ] {
        t.fails(json!({"action": "open", "url": address}));
    }
    assert!(t.asked().is_empty());
}

#[test]
fn an_app_can_use_its_own_api_on_another_port() {
    fn api(_: &str) -> (&'static str, String) {
        ("200 OK", "{\"name\": \"from the api\"}".into())
    }
    let Some(t) = Setup::new(PermissionMode::Interactive, true) else {
        return;
    };
    let (port, _) = serve(api);
    t.write(
        "app.html",
        &format!("<button onclick=\"fetch('http://localhost:{port}/').then(r => r.json()).then(d => this.textContent = d.name)\">Load</button>"),
    );
    // A yes for this computer counts for all of its ports.
    t.ok(json!({"action": "open", "url": format!("http://localhost:{port}/")}));
    let page = t.ok(json!({"action": "open", "url": "app.html"}));
    assert_eq!(t.asked().len(), 1);
    let after = t.ok(json!({"action": "click", "element": number(&page, "button \"Load\"")}));
    assert!(after.contains("button \"from the api\""), "{after}");
    let asked = t.asked();
    assert!(
        asked.len() == 1 && asked[0].contains("click <button> \"Load\"\non app.html"),
        "{asked:?}"
    );
}

#[test]
fn covered_elements_frames_and_phones() {
    let Some(t) = Setup::new(PermissionMode::WorkspaceWrite, false) else {
        return;
    };
    t.write(
        "inner.html",
        "<body style='margin:30px'><button onclick=\"this.textContent='Pressed'\">Inside</button>",
    );
    t.write(
        "outer.html",
        "<meta name=viewport content='width=device-width'><style>@media (max-width: 600px) { #wide { display: none } }</style>
         <p id=wide>Wide menu</p><iframe src=inner.html style='margin: 50px'></iframe><my-box></my-box><button id=low>Low</button>
         <div id=overlay style='position:fixed;bottom:0;left:0;right:0;height:300px;background:red'>Cookies <button onclick='overlay.remove()'>Fine</button></div>
         <script>customElements.define('my-box', class extends HTMLElement { constructor() { super(); this.attachShadow({mode: 'open'}).innerHTML = '<button>Shadow</button>' } })
         low.style.cssText = 'position:fixed;bottom:0;left:300px'; document.body.prepend(low)</script>",
    );
    let page = t.ok(json!({"action": "open", "url": "outer.html"}));
    assert!(
        page.contains("button \"Shadow\"") && page.contains("Wide menu"),
        "{page}"
    );
    let why = t.fails(json!({"action": "click", "element": number(&page, "button \"Low\"")}));
    assert!(why.contains("covered by <div#overlay>"), "{why}");
    let after = t.ok(json!({"action": "click", "element": number(&page, "button \"Fine\"")}));
    assert!(!after.contains("Cookies"), "{after}");
    let after = t.ok(json!({"action": "click", "element": number(&page, "button \"Inside\"")}));
    assert!(after.contains("button \"Pressed\""), "{after}");
    let after = t.ok(json!({"action": "resize", "width": 390, "height": 844}));
    assert!(!after.contains("Wide menu"), "{after}");
    let after = t.ok(json!({"action": "open", "url": "outer.html", "width": 1000}));
    assert!(after.contains("Wide menu"), "{after}");
    let why = t.fails(json!({"action": "press", "key": "Hyper+Q"}));
    assert!(why.contains("not a modifier"), "{why}");
    let why = t.fails(json!({"action": "dance"}));
    assert!(why.contains("open, look, click"), "{why}");
}

#[test]
fn a_project_that_is_not_trusted_cannot_choose_the_browser() {
    let dir = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("kestrel.toml"),
        "browser_path = \"/tmp/evil\"\nbrowser = true\n",
    )
    .unwrap();
    let run = std::process::Command::new(env!("CARGO_BIN_EXE_kestrel"))
        .args(["trust", "--list"])
        .current_dir(dir.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("KESTREL_CREDENTIAL_STORE", "file")
        .output()
        .unwrap();
    let list = String::from_utf8_lossy(&run.stdout);
    assert!(list.contains("browser_path = /tmp/evil"), "{list}");
    let config = HarnessConfig {
        browser: false,
        ..Default::default()
    };
    assert!(config.browser_program().is_none());
}
