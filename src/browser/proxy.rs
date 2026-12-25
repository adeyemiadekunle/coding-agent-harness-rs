//! What the browser may reach. All of its traffic goes through this proxy, which only lets it reach
//! the websites that the user allows, and hands out the files of the project.

use crate::paths::PathExt;
use crate::policy::{ActionKind, WorkspacePolicy};
use crate::tools::web_tools::{host_and_port, public_addresses};
use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Pages from the project's files are at this address. Names below `localhost` never lead to
/// another computer.
pub(super) const FILES: &str = "project.kestrel.localhost";
/// Says why the proxy itself answered.
pub(super) const REASON: &str = "X-Kestrel-Reason";
const MAX_HEAD: usize = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Which websites can be reached, and which were refused since the last look.
pub(super) struct Reach {
    pub policy: WorkspacePolicy,
    /// Whether pages of other computers may be opened at all.
    pub web: bool,
    pub allowed: Mutex<BTreeSet<String>>,
    pub refused: Mutex<BTreeSet<String>>,
}

/// The name that the user is asked about. All names of this computer are one.
pub(super) fn website(host: &str) -> String {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    match is_this_computer(&host) {
        true => "localhost".into(),
        false => host,
    }
}

pub(super) fn is_this_computer(host: &str) -> bool {
    let ip = host.parse::<std::net::IpAddr>();
    host == "localhost" || host.ends_with(".localhost") || ip.is_ok_and(|ip| ip.is_loopback())
}

impl Reach {
    fn is_allowed(&self, host: &str) -> bool {
        let site = website(host);
        let is_local = site == "localhost";
        (is_local || self.web)
            && (self.allowed.lock().unwrap().contains(&site) || self.policy.allows_website(&site))
    }

    fn connect(&self, host: &str, port: u16) -> Result<TcpStream, String> {
        if !self.is_allowed(host) {
            self.refused.lock().unwrap().insert(website(host));
            return Err(format!("{host} is not allowed"));
        }
        let addresses = match is_this_computer(host) {
            // A development server may only listen on one of them.
            true => ["127.0.0.1", "::1"]
                .map(|ip| SocketAddr::new(ip.parse().unwrap(), port))
                .to_vec(),
            false => public_addresses(&(host.to_string(), port))?,
        };
        let mut why = format!("{host} has no address");
        for address in addresses {
            match TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
                Ok(stream) => return Ok(stream),
                Err(e) => why = format!("nothing answers at {host}:{port} ({e})"),
            }
        }
        Err(why)
    }
}

pub(super) struct Proxy {
    pub port: u16,
    ended: Arc<AtomicBool>,
}

impl Proxy {
    pub fn start(reach: Arc<Reach>) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        let ended = Arc::new(AtomicBool::new(false));
        let has_ended = ended.clone();
        std::thread::spawn(move || {
            for client in listener.incoming() {
                if has_ended.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(client) = client else { continue };
                let reach = reach.clone();
                std::thread::spawn(move || {
                    let _ = serve(client, &reach);
                });
            }
        });
        Ok(Self { port, ended })
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.ended.store(true, Ordering::SeqCst);
        // Wakes the thread, so that it sees that.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

fn answer(mut to: &TcpStream, status: &str, kind: &str, body: &[u8]) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    to.write_all(head.as_bytes())?;
    to.write_all(body)
}

fn serve(mut client: TcpStream, reach: &Reach) -> io::Result<()> {
    client.set_read_timeout(Some(Duration::from_secs(60)))?;
    let mut head = Vec::new();
    let mut chunk = [0; 4096];
    let end = loop {
        if let Some(at) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
        let n = client.read(&mut chunk)?;
        if n == 0 || head.len() > MAX_HEAD {
            return Ok(());
        }
        head.extend_from_slice(&chunk[..n]);
    };
    client.set_read_timeout(None)?;
    let rest = head.split_off(end);
    let head = String::from_utf8_lossy(&head).into_owned();
    let (first, headers) = head.split_once("\r\n").unwrap_or_default();
    let mut first = first.split(' ');
    let (method, target) = (
        first.next().unwrap_or_default(),
        first.next().unwrap_or_default(),
    );
    let refuse = |why: String| {
        let line: String = why.chars().filter(|c| !c.is_control()).collect();
        let status = format!("502 Bad Gateway\r\n{REASON}: {line}");
        answer(&client, &status, "text/plain", why.as_bytes())
    };

    if method == "CONNECT" {
        let place = match host_and_port(&format!("https://{target}")) {
            Ok(place) => place,
            Err(why) => return refuse(why),
        };
        let server = match reach.connect(&place.0, place.1) {
            Ok(server) => server,
            Err(why) => return refuse(why),
        };
        client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?;
        return pass_on(client, server, &rest);
    }
    let place = match host_and_port(target) {
        Ok(place) => place,
        Err(why) => return refuse(why),
    };
    let after = target.split_once("://").map_or("", |(_, rest)| rest);
    let path = after.find(['/', '?']).map_or("/", |at| &after[at..]);
    if place.0.eq_ignore_ascii_case(FILES) {
        return match project_file(path, &reach.policy) {
            Some((kind, bytes)) => answer(&client, "200 OK", kind, &bytes),
            None => answer(&client, "404 Not Found", "text/plain", b"no such file"),
        };
    }
    let server = match reach.connect(&place.0, place.1) {
        Ok(server) => server,
        Err(why) => return refuse(why),
    };
    // One request for each connection, as the next one could be for another website.
    let is_ours = |line: &&str| {
        let name = line.split(':').next().unwrap_or_default();
        !["connection", "proxy-connection", "keep-alive"]
            .iter()
            .any(|own| name.eq_ignore_ascii_case(own))
    };
    let slash = if path.starts_with('/') { "" } else { "/" };
    let mut request = format!("{method} {slash}{path} HTTP/1.1\r\n");
    for line in headers
        .split("\r\n")
        .filter(|l| !l.is_empty())
        .filter(is_ours)
    {
        request.push_str(line);
        request.push_str("\r\n");
    }
    request.push_str("Connection: close\r\n\r\n");
    let mut start = request.into_bytes();
    start.extend_from_slice(&rest);
    pass_on(client, server, &start)
}

/// Copies both ways until both sides are done.
fn pass_on(client: TcpStream, mut server: TcpStream, start: &[u8]) -> io::Result<()> {
    server.write_all(start)?;
    let (mut from_client, mut to_server) = (client.try_clone()?, server.try_clone()?);
    let up = std::thread::spawn(move || {
        let _ = io::copy(&mut from_client, &mut to_server);
        let _ = to_server.shutdown(Shutdown::Write);
    });
    let _ = io::copy(&mut server, &mut &client);
    let _ = client.shutdown(Shutdown::Both);
    let _ = server.shutdown(Shutdown::Both);
    let _ = up.join();
    Ok(())
}

/// A file of the project with its type, or the `index.html` of a folder.
fn project_file(path: &str, policy: &WorkspacePolicy) -> Option<(&'static str, Vec<u8>)> {
    let path = path.split(['?', '#']).next()?;
    let mut bytes = Vec::new();
    let mut rest = path.trim_start_matches('/').bytes();
    while let Some(b) = rest.next() {
        bytes.push(match b {
            b'%' => {
                let digits = [rest.next()?, rest.next()?];
                u8::from_str_radix(std::str::from_utf8(&digits).ok()?, 16).ok()?
            }
            b => b,
        });
    }
    let name = String::from_utf8(bytes).ok()?;
    let mut file = policy
        .resolve_workspace_path(if name.is_empty() { "." } else { &name })
        .ok()?;
    if file.is_dir() {
        let index = file.join("index.html");
        file = policy
            .resolve_workspace_path(&index.to_string_lossy())
            .ok()?;
    }
    // Such as `.env` and `.git`, which no page needs.
    let inside = file.strip_prefix(&policy.canonical_root).ok()?;
    if inside
        .components()
        .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
    {
        return None;
    }
    let action = ActionKind::ReadFile(file.clone());
    policy.check_action(&action).ok()?;
    let kind = match file.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "wasm" => "application/wasm",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "txt" | "md" | "csv" => "text/plain; charset=utf-8",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        _ => "application/octet-stream",
    };
    Some((kind, std::fs::read(file).ok()?))
}

/// The address of a file of the project.
pub(super) fn address_of(file: &str, policy: &WorkspacePolicy) -> Result<String, String> {
    // What follows is for the page, as in `index.html?tab=2#top`.
    let end = file.find(['?', '#']).unwrap_or(file.len());
    let (name, rest) = file.split_at(end);
    let path = policy
        .resolve_workspace_path(name)
        .map_err(|e| e.to_string())?;
    if !path.exists() {
        return Err(format!(
            "there is no file {name} in the project. For a website, write http:// or https:// before it"
        ));
    }
    let inside = path.strip_prefix(&policy.canonical_root).unwrap_or(&path);
    let mut address = format!("http://{FILES}/");
    for b in inside.slashed().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'.' | b'-' | b'_' | b'~' => {
                address.push(char::from(b))
            }
            _ => address.push_str(&format!("%{b:02X}")),
        }
    }
    if path.is_dir() && !address.ends_with('/') {
        address.push('/');
    }
    Ok(address + rest)
}
