use std::cell::{Cell, RefCell};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;

/// Unified error type for LLM transport and provider operations.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum LlmError {
    #[error("missing authentication credentials: {0}")]
    AuthMissing(String),

    #[error("model or provider does not support native tools: {0}")]
    UnsupportedTools(String),

    #[error("rate limited: {}", readable(message))]
    RateLimited {
        message: String,
        retry_after_ms: Option<u64>,
    },

    #[error("HTTP {status}: {}", readable(body))]
    HttpStatus { status: u16, body: String },

    #[error("transport error: {0}")]
    Transport(String),

    #[error("response parse error: {0}")]
    Parse(String),

    #[error("{0}")]
    NoModel(String),

    /// Something is missing on this computer.
    #[error("{0}")]
    Setup(String),
}

/// The message in the JSON of a provider, or the start of the text if there is none.
fn readable(body: &str) -> String {
    // A note about fallback models may follow the JSON.
    let mut values = serde_json::Deserializer::from_str(body).into_iter::<serde_json::Value>();
    let parsed = values.next().and_then(Result::ok);
    let rest = body.get(values.byte_offset()..).unwrap_or_default();
    let message = parsed.and_then(|v| {
        let v = v.get(0).unwrap_or(&v);
        let error = v.get("error").unwrap_or(v);
        let message = error.get("message").or(v.get("message")).unwrap_or(error);
        Some(format!("{}{rest}", message.as_str()?))
    });
    let text = message.unwrap_or_else(|| body.to_string());
    let text: String = text
        .chars()
        .filter(|c| !c.is_control())
        .take(1000)
        .collect();
    if text.trim().is_empty() {
        "no reason given".into()
    } else {
        text
    }
}

impl LlmError {
    fn mentions(&self, words: &[&str]) -> bool {
        let (Self::HttpStatus { body, .. } | Self::RateLimited { message: body, .. }) = self else {
            return false;
        };
        let body = body.to_ascii_lowercase();
        words.iter().any(|word| body.contains(word))
    }

    /// True when the provider did not accept the API key.
    pub fn is_key_refused(&self) -> bool {
        let is_refused = matches!(self, Self::HttpStatus { status: 401, .. });
        is_refused
            || self.mentions(&[
                "api key not valid",
                "invalid api key",
                "invalid x-api-key",
                "your api key is valid",       // Bedrock
                "the security token included", // Bedrock, for a sign-in that has ended
            ])
    }

    /// True when the user's account has nothing left to pay with.
    pub fn is_out_of_credit(&self) -> bool {
        matches!(self, Self::HttpStatus { status: 402, .. })
            || self.mentions(&[
                "insufficient_quota",
                "credit balance",
                "insufficient balance",
            ])
    }

    /// True when the provider has no model with this name.
    pub fn is_unknown_model(&self) -> bool {
        matches!(self, Self::HttpStatus { status: 404, .. })
            || matches!(self, Self::HttpStatus { status: 400, .. })
                && self.mentions(&["model_not_found", "not a valid model", "model not exist"])
    }

    /// True when the provider could not read a tool call that the model wrote. The request itself was
    /// fine, so another attempt can work.
    pub fn is_unreadable_tool_call(&self) -> bool {
        let Self::HttpStatus {
            status: 400 | 422 | 500,
            body,
        } = self
        else {
            return false;
        };
        let body = body.to_ascii_lowercase();
        [
            "xml syntax error",
            "error parsing tool call",
            "tool call parsing failed",
            "invalid arguments in call to tool", // Ollama
            "failed to call a function",
            "tool_use_failed",
        ]
        .iter()
        .any(|t| body.contains(t))
    }

    /// True when the provider was not reachable, down, or refused to serve more for now.
    pub fn is_unavailable(&self) -> bool {
        match self {
            Self::RateLimited { .. } | Self::Transport(_) => !self.is_context_overflow(),
            Self::HttpStatus { status, .. } => {
                matches!(*status, 408 | 429 | 500 | 502 | 503 | 504 | 529)
                    && !self.is_unreadable_tool_call()
            }
            _ => false,
        }
    }

    /// True when the provider refused the request for being larger than the model's window.
    pub fn is_context_overflow(&self) -> bool {
        let text = match self {
            Self::HttpStatus {
                status: 400 | 413 | 422,
                body,
            } => body,
            Self::Transport(body) => body,
            _ => return false,
        }
        .to_ascii_lowercase();
        [
            "prompt is too long",
            "context_length_exceeded",
            "maximum context length",
            "maximum prompt length",
            "context window",
            "input token count",
            "input tokens exceed",
            "exceeds the available context size",
        ]
        .iter()
        .any(|t| text.contains(t))
    }
}

pub fn classify_http_error(status: u16, headers: &[(String, String)], body: &str) -> LlmError {
    if status == 429 {
        let retry_after_ms = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
            .and_then(|(_, v)| v.trim().parse::<u64>().ok())
            .map(|secs| secs.saturating_mul(1000));
        return LlmError::RateLimited {
            message: body.to_string(),
            retry_after_ms,
        };
    }

    if matches!(status, 400 | 404 | 422) {
        let lower = body.to_ascii_lowercase();
        let unsupported = lower.contains("does not support tools")
            || lower.contains("support tool use")
            || lower.contains("tool_choice")
            || lower.contains("unknown field `tools`")
            || lower.contains("tools is not supported")
            || lower.contains("function calling is not enabled")
            || lower.contains("tool use is not supported");
        if unsupported {
            return LlmError::UnsupportedTools(body.to_string());
        }
    }

    LlmError::HttpStatus {
        status,
        body: body.to_string(),
    }
}

/// Extracts an error that a provider reported inside a successful (HTTP 200) response, which is
/// how every streaming API signals a failure after the headers have been sent.
pub fn provider_error(v: &serde_json::Value) -> Option<LlmError> {
    let err = v.get("error").filter(|e| !e.is_null())?;
    let text = |key: &str| err.get(key).and_then(|x| x.as_str()).unwrap_or("");
    let message = match err.as_str() {
        Some(s) => s.to_string(),
        None if !text("message").is_empty() => text("message").to_string(),
        None => err.to_string(),
    };
    let code = err
        .get("code")
        .and_then(|c| c.as_u64().or_else(|| c.as_str()?.parse().ok()))
        .and_then(|c| u16::try_from(c).ok())
        .filter(|c| (400..600).contains(c));
    let kind = format!("{} {} {}", text("type"), text("code"), text("status")).to_ascii_lowercase();
    let status = code.unwrap_or_else(|| {
        if kind.contains("rate_limit") || kind.contains("resource_exhausted") {
            429
        } else if [
            "overloaded",
            "server",
            "internal",
            "api_error",
            "unavailable",
            "timeout",
        ]
        .iter()
        .any(|k| kind.contains(k))
        {
            503
        } else {
            400
        }
    });
    Some(classify_http_error(status, &[], &message))
}

/// CR/LF in a URL or header would let its value add headers (or curl options) of its own.
fn reject_control_chars(method: &str, url: &str, headers: &[(&str, &str)]) -> Result<(), LlmError> {
    let bad = |s: &str| s.chars().any(|c| c.is_control() && c != '\t');
    if bad(method) || bad(url) {
        return Err(LlmError::Transport(
            "request URL contains control characters".into(),
        ));
    }
    if let Some((name, _)) = headers.iter().find(|(k, v)| bad(k) || bad(v)) {
        return Err(LlmError::Transport(format!(
            "header '{}' contains control characters (check for a stray newline in its value)",
            name.escape_debug()
        )));
    }
    Ok(())
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// The largest answer `send_raw` accepts. A larger one is an error: half of it would be useless.
pub(crate) const MAX_RAW_BODY: usize = 64 << 20;

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

pub trait HttpTransport: Send + Sync {
    fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout_secs: u64,
    ) -> Result<HttpResponse, LlmError> {
        let mut collected = Vec::new();
        let (status, resp_headers) =
            self.send_stream(method, url, headers, body, timeout_secs, &mut |chunk| {
                collected.extend_from_slice(chunk);
                Ok(())
            })?;
        Ok(HttpResponse {
            status,
            headers: resp_headers,
            body: collected,
        })
    }

    /// Sends an HTTP request and returns the raw status, headers, and body for any HTTP status
    /// code (including 4xx/5xx such as `401 Unauthorized` with `WWW-Authenticate` headers).
    fn send_raw(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout_secs: u64,
    ) -> Result<HttpResponse, LlmError> {
        match self.send(method, url, headers, body, timeout_secs) {
            Ok(resp) => Ok(resp),
            Err(LlmError::HttpStatus { status, body }) => Ok(HttpResponse {
                status,
                headers: Vec::new(),
                body: body.into_bytes(),
            }),
            Err(e) => Err(e),
        }
    }

    /// Like [`Self::send_raw`], but hands over the body as it comes.
    fn send_raw_stream(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        let answer = self.send_raw(method, url, headers, body, timeout_secs)?;
        on_chunk(&answer.body)?;
        Ok((answer.status, answer.headers))
    }

    fn send_stream(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError>;
}

/// How much of a streamed reply has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplyEnd {
    NotSeen,
    /// The reply is whole, but something about it, such as the tokens used, may still follow.
    Whole,
    /// Nothing follows.
    Last,
}

/// Takes each piece of a reply, and `None` after the last one.
type ReplyReader<'a> = dyn FnMut(Option<&[u8]>) -> Result<(), LlmError> + 'a;

/// Sends a request and hands each piece of the reply to `read`, and `None` after the last one.
/// `read` notes in `end` when the reply says that it is whole. A connection that breaks can look
/// like the regular end, so a reply that never said so is an error, which is tried again.
pub(crate) fn stream_reply(
    transport: &dyn HttpTransport,
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    end: &Cell<ReplyEnd>,
    read: &mut ReplyReader<'_>,
) -> Result<(), LlmError> {
    let sent = transport.send_stream("POST", url, headers, Some(body), 300, &mut |chunk| {
        read(Some(chunk))
    });
    match sent {
        // Some servers just hang up after the reply, which is an error over TLS.
        Err(LlmError::Transport(_)) if end.get() == ReplyEnd::Last => return Ok(()),
        sent => sent?,
    };
    read(None)?;
    if end.get() == ReplyEnd::NotSeen {
        return Err(LlmError::Transport(
            "the connection broke off in the middle of the reply".into(),
        ));
    }
    Ok(())
}

/// Redirects are not followed, so that callers can look at the target first.
fn is_redirect(method: &str, status: u16) -> bool {
    method == "GET" && matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Default hybrid transport:
/// - `http://` uses pure-Rust `TcpStream` HTTP/1.1 with chunked transfer decoding.
/// - `https://` uses system `curl` with stdin `--config -` (secrets never appear in argv).
#[derive(Debug, Default)]
pub struct DefaultHttpTransport;

impl HttpTransport for DefaultHttpTransport {
    fn send_raw(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout_secs: u64,
    ) -> Result<HttpResponse, LlmError> {
        let mut collected = Vec::new();
        let mut collect = |chunk: &[u8]| {
            if collected.len() + chunk.len() > MAX_RAW_BODY {
                return Err(LlmError::Transport(format!(
                    "the answer is larger than {} MiB",
                    MAX_RAW_BODY >> 20
                )));
            }
            collected.extend_from_slice(chunk);
            Ok(())
        };
        let (status, headers) =
            self.send_raw_stream(method, url, headers, body, timeout_secs, &mut collect)?;
        Ok(HttpResponse {
            status,
            headers,
            body: collected,
        })
    }

    fn send_raw_stream(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        reject_control_chars(method, url, headers)?;
        if crate::turn::stopped() {
            return Err(LlmError::Transport("the user stopped the turn".into()));
        }
        if url.starts_with("http://") {
            send_http_plain_inner(method, url, headers, body, timeout_secs, true, on_chunk)
        } else if url.starts_with("https://") {
            send_https_curl_inner(method, url, headers, body, timeout_secs, true, on_chunk)
        } else {
            Err(LlmError::Transport(format!(
                "unsupported URL scheme: {url}"
            )))
        }
    }

    fn send_stream(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        reject_control_chars(method, url, headers)?;
        if crate::turn::stopped() {
            return Err(LlmError::Transport("the user stopped the turn".into()));
        }
        if url.starts_with("http://") {
            send_http_plain_inner(method, url, headers, body, timeout_secs, false, on_chunk)
        } else if url.starts_with("https://") {
            send_https_curl_inner(method, url, headers, body, timeout_secs, false, on_chunk)
        } else {
            Err(LlmError::Transport(format!(
                "unsupported URL scheme: {url}"
            )))
        }
    }
}

struct ParsedHttpUrl {
    host: String,
    port: u16,
    path_and_query: String,
    host_header: String,
}

fn parse_http_url(url: &str) -> Result<ParsedHttpUrl, LlmError> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| LlmError::Transport(format!("invalid http:// URL: {url}")))?;
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = if let Some(bracket_end) = authority.rfind(']') {
        let host_part = &authority[..=bracket_end];
        let port = authority[bracket_end + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(80);
        (host_part.trim_matches(&['[', ']'][..]).to_string(), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| LlmError::Transport(format!("invalid port in URL: {url}")))?;
        (h.to_string(), port)
    } else {
        (authority.to_string(), 80)
    };

    Ok(ParsedHttpUrl {
        host,
        port,
        path_and_query: path_and_query.to_string(),
        host_header: authority.to_string(),
    })
}

thread_local! {
    /// A host with the addresses to use for it.
    static KNOWN: RefCell<Option<(String, Vec<SocketAddr>)>> = const { RefCell::new(None) };
}

/// Makes requests of this thread to `host` go to one of these addresses, without looking the name
/// up again, until the result is dropped.
pub(crate) fn connect_only_to(host: &str, addresses: Vec<SocketAddr>) -> OnlyTo {
    let known = (!addresses.is_empty()).then(|| (host.to_string(), addresses));
    OnlyTo(KNOWN.replace(known))
}

pub(crate) struct OnlyTo(Option<(String, Vec<SocketAddr>)>);

impl Drop for OnlyTo {
    fn drop(&mut self) {
        KNOWN.set(self.0.take());
    }
}

fn send_http_plain_inner(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout_secs: u64,
    allow_error_status: bool,
    on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
) -> Result<(u16, Vec<(String, String)>), LlmError> {
    let parsed = parse_http_url(url)?;
    let known = KNOWN.with_borrow(|known| {
        let known = known.as_ref().filter(|(host, _)| *host == parsed.host);
        known.map(|(_, addresses)| addresses.clone())
    });
    let addrs = match known {
        Some(addresses) => addresses,
        None => (parsed.host.as_str(), parsed.port)
            .to_socket_addrs()
            .map_err(|e| {
                LlmError::Transport(format!("DNS resolve failed for {}: {e}", parsed.host))
            })?
            .collect(),
    };

    let timeout = Duration::from_secs(timeout_secs.max(1));
    // `localhost` often resolves to `::1` first while the server listens on 127.0.0.1 only.
    let mut connected = Err(format!("no socket addresses for {}", parsed.host));
    for addr in addrs {
        connected = TcpStream::connect_timeout(&addr, timeout.min(CONNECT_TIMEOUT))
            .map_err(|e| format!("TCP connect failed to {url}: {e}"));
        if connected.is_ok() {
            break;
        }
    }
    let mut stream = connected.map_err(LlmError::Transport)?;
    // Ends reads and writes that are waiting.
    let _on_stop = stream.try_clone().ok().map(|stream| {
        crate::turn::on_stop(move || {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        })
    });
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let mut req_buf = format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept-Encoding: identity\r\n",
        parsed.path_and_query, parsed.host_header
    );
    let mut has_content_length = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-length") {
            has_content_length = true;
        }
        req_buf.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(b) = body {
        if !has_content_length {
            req_buf.push_str(&format!("Content-Length: {}\r\n", b.len()));
        }
    }
    req_buf.push_str("\r\n");

    stream
        .write_all(req_buf.as_bytes())
        .map_err(|e| LlmError::Transport(format!("failed writing request headers: {e}")))?;
    if let Some(b) = body {
        stream
            .write_all(b)
            .map_err(|e| LlmError::Transport(format!("failed writing request body: {e}")))?;
    }
    stream
        .flush()
        .map_err(|e| LlmError::Transport(format!("failed flushing request: {e}")))?;

    let mut reader = BufReader::new(stream);
    let (status, resp_headers) = read_http_headers(&mut reader)?;

    let is_chunked = resp_headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")
    });
    let content_length = resp_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok());

    if is_redirect(method, status) {
        return Ok((status, resp_headers));
    }
    if !(200..300).contains(&status) {
        if allow_error_status {
            let _ = stream_http_body(&mut reader, is_chunked, content_length, on_chunk);
            return Ok((status, resp_headers));
        }
        let mut err_body = Vec::new();
        // The status matters more than a truncated error page.
        let _ = stream_http_body(&mut reader, is_chunked, content_length, &mut |c| {
            err_body.extend_from_slice(c);
            Ok(())
        });
        let text = String::from_utf8_lossy(&err_body).to_string();
        return Err(classify_http_error(status, &resp_headers, &text));
    }

    stream_http_body(&mut reader, is_chunked, content_length, on_chunk)?;
    Ok((status, resp_headers))
}

fn read_http_headers<R: BufRead>(reader: &mut R) -> Result<(u16, Vec<(String, String)>), LlmError> {
    loop {
        let mut status_line = String::new();
        let n = reader
            .read_line(&mut status_line)
            .map_err(|e| LlmError::Transport(format!("failed reading HTTP status line: {e}")))?;
        if n == 0 {
            return Err(LlmError::Transport(
                "unexpected EOF before HTTP status line".into(),
            ));
        }
        let trimmed = status_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let status = trimmed
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or_else(|| LlmError::Transport(format!("invalid HTTP status line: {trimmed}")))?;

        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            let read_n = reader
                .read_line(&mut line)
                .map_err(|e| LlmError::Transport(format!("failed reading HTTP header: {e}")))?;
            if read_n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }

        // Skip informational 1xx or proxy CONNECT 200 headers.
        if (100..200).contains(&status)
            || trimmed
                .to_ascii_lowercase()
                .contains("connection established")
        {
            continue;
        }
        return Ok((status, headers));
    }
}

fn stream_http_body<R: BufRead>(
    reader: &mut R,
    is_chunked: bool,
    content_length: Option<usize>,
    on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
) -> Result<(), LlmError> {
    if is_chunked {
        loop {
            let mut size_line = String::new();
            let n = reader
                .read_line(&mut size_line)
                .map_err(|e| LlmError::Transport(format!("chunked size read failed: {e}")))?;
            if n == 0 {
                return Err(LlmError::Transport(
                    "connection closed before the response was complete".into(),
                ));
            }
            let size_hex = size_line.split(';').next().unwrap_or("").trim();
            if size_hex.is_empty() {
                continue;
            }
            let chunk_len = usize::from_str_radix(size_hex, 16).map_err(|e| {
                LlmError::Transport(format!("invalid chunk size '{size_hex}': {e}"))
            })?;
            if chunk_len == 0 {
                // Consume trailing headers/CRLF.
                let mut trailer = String::new();
                let _ = reader.read_line(&mut trailer);
                break;
            }
            // Read in pieces: the size is chosen by the server, so do not allocate it up front.
            let mut remaining = chunk_len;
            let mut buf = [0u8; 8192];
            while remaining > 0 {
                let take = remaining.min(buf.len());
                reader
                    .read_exact(&mut buf[..take])
                    .map_err(|e| LlmError::Transport(format!("chunked body read failed: {e}")))?;
                on_chunk(&buf[..take])?;
                remaining -= take;
            }
            // Consume CRLF after chunk.
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf);
        }
        return Ok(());
    }

    if let Some(mut remaining) = content_length {
        let mut buf = [0u8; 8192];
        while remaining > 0 {
            let to_read = remaining.min(buf.len());
            let n = reader
                .read(&mut buf[..to_read])
                .map_err(|e| LlmError::Transport(format!("body read failed: {e}")))?;
            if n == 0 {
                return Err(LlmError::Transport(format!(
                    "connection closed with {remaining} bytes of the response missing"
                )));
            }
            on_chunk(&buf[..n])?;
            remaining -= n;
        }
        return Ok(());
    }

    let mut buf = [0u8; 8192];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| LlmError::Transport(format!("stream read failed: {e}")))?;
        if n == 0 {
            break;
        }
        on_chunk(&buf[..n])?;
    }
    Ok(())
}

struct TempFileGuard {
    path: PathBuf,
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn next_temp_id() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// Stops curl if the caller gives up on the response early.
struct ChildGuard(Arc<Mutex<std::process::Child>>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let mut child = self.0.lock().unwrap();
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn escape_curl_config_value(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Reads with a limit for the time spent waiting. What happens between two reads does not count.
struct Timed {
    from: std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
    rest: std::io::Cursor<Vec<u8>>,
    limit: Option<Duration>,
    left: Duration,
    /// Whether the limit is for each piece, and not for all of them.
    limits_silence: bool,
    is_late: bool,
}

impl Timed {
    fn new(mut from: impl Read + Send + 'static, clock: Option<(Duration, bool)>) -> Self {
        let (sender, receiver) = std::sync::mpsc::sync_channel(16);
        std::thread::spawn(move || loop {
            let mut buf = vec![0; 8192];
            let piece = match from.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    buf.truncate(n);
                    Ok(buf)
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => Err(e),
            };
            let is_last = piece.is_err();
            if sender.send(piece).is_err() || is_last {
                break;
            }
        });
        Self {
            from: receiver,
            rest: Default::default(),
            limit: clock.map(|(limit, _)| limit),
            left: clock.map_or(Duration::ZERO, |(limit, _)| limit),
            limits_silence: clock.is_some_and(|(_, silence)| silence),
            is_late: false,
        }
    }
}

impl Read for Timed {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::sync::mpsc::RecvTimeoutError;
        if self.rest.position() == self.rest.get_ref().len() as u64 {
            let start = Instant::now();
            let next = match self.limit {
                Some(_) => self.from.recv_timeout(self.left),
                None => self.from.recv().map_err(Into::into),
            };
            match next {
                Ok(piece) => self.rest = std::io::Cursor::new(piece?),
                Err(RecvTimeoutError::Disconnected) => return Ok(0),
                Err(RecvTimeoutError::Timeout) => {
                    self.is_late = true;
                    let limit = self.limit.unwrap_or_default().as_secs();
                    let why = format!("no answer within {limit} seconds");
                    return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, why));
                }
            }
            self.left = match self.limits_silence {
                true => self.limit.unwrap_or_default(),
                false => self.left.saturating_sub(start.elapsed()),
            };
        }
        self.rest.read(buf)
    }
}

fn send_https_curl_inner(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout_secs: u64,
    allow_error_status: bool,
    on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
) -> Result<(u16, Vec<(String, String)>), LlmError> {
    let mut temp_guard: Option<TempFileGuard> = None;
    let mut config = String::new();
    config.push_str(&format!("url = \"{}\"\n", escape_curl_config_value(url)));
    config.push_str(&format!(
        "request = \"{}\"\n",
        escape_curl_config_value(method)
    ));
    config.push_str("header = \"Expect:\"\n");
    if let Some((host, addresses)) = KNOWN.with_borrow(Clone::clone) {
        let port = addresses.first().map_or(443, SocketAddr::port);
        let addresses: Vec<_> = addresses
            .iter()
            .map(|address| match address.ip() {
                IpAddr::V4(ip) => ip.to_string(),
                IpAddr::V6(ip) => format!("[{ip}]"),
            })
            .collect();
        let known = format!("{host}:{port}:{}", addresses.join(","));
        let known = escape_curl_config_value(&known);
        config.push_str(&format!("resolve = \"{known}\"\n"));
    }
    for (k, v) in headers {
        let line = format!("{k}: {v}");
        config.push_str(&format!(
            "header = \"{}\"\n",
            escape_curl_config_value(&line)
        ));
    }

    if let Some(b) = body {
        let path = std::env::temp_dir().join(format!(
            "kestrel-req-{}-{}-{}.json",
            std::process::id(),
            next_temp_id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&path)
                .map_err(|e| {
                    LlmError::Transport(format!("failed creating temp request file: {e}"))
                })?;
            f.write_all(b).map_err(|e| {
                LlmError::Transport(format!("failed writing temp request file: {e}"))
            })?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&path, b).map_err(|e| {
                LlmError::Transport(format!("failed writing temp request file: {e}"))
            })?;
        }
        config.push_str(&format!(
            "data-binary = \"@{}\"\n",
            escape_curl_config_value(&path.to_string_lossy())
        ));
        temp_guard = Some(TempFileGuard { path });
    }

    // Long model responses stream for many minutes, so long timeouts limit silence, not duration.
    let limits_silence = timeout_secs >= 120;
    let limit = Duration::from_secs(timeout_secs.max(1));
    // In a raw answer the server may ask the user something, and the time they need does not count.
    // Kestrel then keeps the time, and `curl` only ends by itself if Kestrel is gone.
    let has_own_clock = allow_error_status;
    let later = if has_own_clock { 3600 } else { 0 };
    let timeout_secs = (limit.as_secs() + later).to_string();
    let time_limit: &[&str] = if limits_silence {
        &["--speed-limit", "1", "--speed-time", &timeout_secs]
    } else {
        &["--max-time", &timeout_secs]
    };
    let mut curl = Command::new("curl")
        .args([
            "--silent",
            // Brackets in an address are a part of it.
            "--globoff",
            "--show-error",
            "--no-buffer",
            "--include",
            "--http1.1",
            "--connect-timeout",
            &CONNECT_TIMEOUT.as_secs().to_string(),
        ])
        .args(time_limit)
        .args(["--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            match e.kind() {
            // Trying again would not help.
            std::io::ErrorKind::NotFound => LlmError::Setup(
                "Kestrel needs the program `curl` for https addresses, and it is not installed here"
                    .into(),
            ),
            _ => LlmError::Transport(format!("failed spawning curl for HTTPS: {e}")),
        }
        })?;
    let (stdin, stdout, stderr) = (curl.stdin.take(), curl.stdout.take(), curl.stderr.take());
    let child = ChildGuard(Arc::new(Mutex::new(curl)));
    let running = child.0.clone();
    let _on_stop = crate::turn::on_stop(move || {
        let _ = running.lock().unwrap().kill();
    });
    let read_stderr = move || {
        let mut msg = String::new();
        if let Some(mut s) = stderr {
            let _ = s.read_to_string(&mut msg);
        }
        msg.trim().to_string()
    };

    if let Some(mut stdin) = stdin {
        stdin
            .write_all(config.as_bytes())
            .map_err(|e| LlmError::Transport(format!("failed writing curl config: {e}")))?;
    }

    let stdout = stdout.ok_or_else(|| LlmError::Transport("missing curl stdout".into()))?;
    let clock = has_own_clock.then_some((limit, limits_silence));
    let mut reader = BufReader::new(Timed::new(stdout, clock));
    let header_res = read_http_headers(&mut reader);
    let (status, resp_headers) = match header_res {
        Ok(v) => v,
        Err(e) => {
            if reader.get_ref().is_late {
                return Err(e);
            }
            return Err(LlmError::Transport(format!("{e}; {}", read_stderr())));
        }
    };

    if is_redirect(method, status) {
        return Ok((status, resp_headers));
    }
    if !(200..300).contains(&status) {
        if allow_error_status {
            let mut buf = [0u8; 8192];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                on_chunk(&buf[..n])?;
            }
            let _ = child.0.lock().unwrap().wait();
            drop(temp_guard);
            return Ok((status, resp_headers));
        }
        let mut err_body = Vec::new();
        let _ = reader.read_to_end(&mut err_body);
        let text = String::from_utf8_lossy(&err_body).to_string();
        return Err(classify_http_error(status, &resp_headers, &text));
    }

    let mut buf = [0u8; 8192];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| LlmError::Transport(format!("curl stdout read failed: {e}")))?;
        if n == 0 {
            break;
        }
        on_chunk(&buf[..n])?;
    }

    let exit = child
        .0
        .lock()
        .unwrap()
        .wait()
        .map_err(|e| LlmError::Transport(format!("curl wait failed: {e}")))?;
    drop(temp_guard);
    if !exit.success() {
        return Err(LlmError::Transport(format!(
            "response from {url} was cut off: {}",
            read_stderr()
        )));
    }
    Ok((status, resp_headers))
}

/// Incremental Server-Sent Events (SSE) parser handling arbitrary chunk boundaries.
#[derive(Debug, Default)]
pub struct SseReader {
    buffer: Vec<u8>,
    current_event: Option<String>,
    data_lines: Vec<String>,
}

impl SseReader {
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<(Option<String>, String)> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();

        while let Some(pos) = self.buffer.iter().position(|&b| b == b'\n') {
            let mut line_bytes = self.buffer.drain(..=pos).collect::<Vec<u8>>();
            if line_bytes.ends_with(b"\n") {
                line_bytes.pop();
            }
            if line_bytes.ends_with(b"\r") {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes).to_string();
            if line.is_empty() {
                if !self.data_lines.is_empty() || self.current_event.is_some() {
                    let data = self.data_lines.join("\n");
                    events.push((self.current_event.take(), data));
                    self.data_lines.clear();
                }
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            if let Some(ev) = line.strip_prefix("event:") {
                self.current_event = Some(ev.trim().to_string());
            } else if let Some(data) = line.strip_prefix("data:") {
                let trimmed = data.strip_prefix(' ').unwrap_or(data);
                self.data_lines.push(trimmed.to_string());
            }
        }

        events
    }

    pub fn finish(&mut self) -> Vec<(Option<String>, String)> {
        // Terminate a last line that arrived without its newline.
        let mut out = if self.buffer.is_empty() {
            Vec::new()
        } else {
            self.feed(b"\n")
        };
        out.extend(self.flush_pending());
        out
    }

    fn flush_pending(&mut self) -> Vec<(Option<String>, String)> {
        if !self.data_lines.is_empty() || self.current_event.is_some() {
            let data = self.data_lines.join("\n");
            self.data_lines.clear();
            vec![(self.current_event.take(), data)]
        } else {
            Vec::new()
        }
    }
}

/// Incremental newline-delimited JSON (NDJSON) reader for Ollama streaming.
#[derive(Debug, Default)]
pub struct NdjsonReader {
    buffer: Vec<u8>,
}

impl NdjsonReader {
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buffer.extend_from_slice(chunk);
        let mut lines = Vec::new();
        while let Some(pos) = self.buffer.iter().position(|&b| b == b'\n') {
            let mut line_bytes = self.buffer.drain(..=pos).collect::<Vec<u8>>();
            if line_bytes.ends_with(b"\n") {
                line_bytes.pop();
            }
            if line_bytes.ends_with(b"\r") {
                line_bytes.pop();
            }
            let s = String::from_utf8_lossy(&line_bytes).trim().to_string();
            if !s.is_empty() {
                lines.push(s);
            }
        }
        lines
    }

    pub fn finish(&mut self) -> Vec<String> {
        if self.buffer.is_empty() {
            return Vec::new();
        }
        let s = String::from_utf8_lossy(&self.buffer).trim().to_string();
        self.buffer.clear();
        if s.is_empty() {
            Vec::new()
        } else {
            vec![s]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_waiting_counts_as_time() {
        /// Has a piece ready after each of these many milliseconds.
        struct Slow(Vec<u64>);
        impl Read for Slow {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let Some(wait) = self.0.pop() else {
                    return Ok(0);
                };
                std::thread::sleep(Duration::from_millis(wait));
                buf[0] = b'x';
                Ok(1)
            }
        }
        let read = |waits: &[u64], limits_silence: bool, thinks_for: u64| {
            let clock = Some((Duration::from_millis(1000), limits_silence));
            let mut timed = Timed::new(Slow(waits.to_vec()), clock);
            let mut pieces = 0;
            loop {
                match timed.read(&mut [0; 10]) {
                    Ok(0) => return Ok(pieces),
                    Ok(n) => pieces += n,
                    Err(e) => return Err(e.to_string()),
                }
                std::thread::sleep(Duration::from_millis(thinks_for));
            }
        };
        // Whoever reads takes longer than the limit.
        assert_eq!(read(&[10, 10], false, 1200), Ok(2));
        // Together too long, but never silent for that long.
        assert_eq!(read(&[600, 600], true, 0), Ok(2));
        let late = read(&[600, 600], false, 0).unwrap_err();
        assert!(late.contains("no answer within 1 seconds"), "{late}");
        assert!(read(&[1500], true, 0).is_err());
    }

    #[test]
    fn a_known_address_is_used_instead_of_looking_up_the_name() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in server.incoming() {
                let mut stream = stream.unwrap();
                let _ = stream.read(&mut [0; 1000]);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi");
            }
        });
        // A name that is never there.
        let url = format!("http://nowhere.invalid:{}/", address.port());
        let get = || DefaultHttpTransport.send("GET", &url, &[], None, 5);
        {
            let _only = connect_only_to("nowhere.invalid", vec![address]);
            assert_eq!(get().unwrap().body, b"hi");
        }
        assert!(get().is_err());
    }
    use std::io::Cursor;

    #[test]
    fn parses_http_urls_and_chunked_streams() {
        let p = parse_http_url("http://127.0.0.1:8080/v1/chat?x=1").unwrap();
        assert_eq!(p.host, "127.0.0.1");
        assert_eq!(p.port, 8080);
        assert_eq!(p.path_and_query, "/v1/chat?x=1");

        let raw = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        let mut cursor = Cursor::new(&raw[..]);
        let (status, headers) = read_http_headers(&mut cursor).unwrap();
        assert_eq!(status, 200);
        assert!(headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v == "chunked"));
        let mut body = Vec::new();
        stream_http_body(&mut cursor, true, None, &mut |c| {
            body.extend_from_slice(c);
            Ok(())
        })
        .unwrap();
        assert_eq!(String::from_utf8(body).unwrap(), "hello world");
    }

    #[test]
    fn sse_and_ndjson_handle_arbitrary_chunk_boundaries() {
        let mut sse = SseReader::default();
        let payload = b"event: delta\ndata: {\"a\":1}\n\ndata: [DONE]\n\n";
        let mut events = Vec::new();
        for ch in payload.chunks(5) {
            events.extend(sse.feed(ch));
        }
        events.extend(sse.finish());
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].0.as_deref(), Some("delta"));
        assert_eq!(events[0].1, "{\"a\":1}");
        assert_eq!(events[1].1, "[DONE]");

        let mut nd = NdjsonReader::default();
        let nd_payload = b"{\"n\":1}\n{\"n\":2}\n";
        let mut lines = Vec::new();
        for ch in nd_payload.chunks(4) {
            lines.extend(nd.feed(ch));
        }
        lines.extend(nd.finish());
        assert_eq!(lines, vec!["{\"n\":1}", "{\"n\":2}"]);
    }
}
