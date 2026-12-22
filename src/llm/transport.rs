use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use thiserror::Error;

/// Unified error type for LLM transport and provider operations.
#[derive(Debug, Error)]
pub enum LlmError {
    #[error("missing authentication credentials: {0}")]
    AuthMissing(String),

    #[error("model or provider does not support native tools: {0}")]
    UnsupportedTools(String),

    #[error("rate limited: {message}")]
    RateLimited {
        message: String,
        retry_after_ms: Option<u64>,
    },

    #[error("HTTP {status}: {body}")]
    HttpStatus { status: u16, body: String },

    #[error("transport error: {0}")]
    Transport(String),

    #[error("response parse error: {0}")]
    Parse(String),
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

#[derive(Debug, Clone)]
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

/// Default hybrid transport:
/// - `http://` uses pure-Rust `TcpStream` HTTP/1.1 with chunked transfer decoding.
/// - `https://` uses system `curl` with stdin `--config -` (secrets never appear in argv).
#[derive(Debug, Default)]
pub struct DefaultHttpTransport;

impl HttpTransport for DefaultHttpTransport {
    fn send_stream(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), LlmError> {
        if url.starts_with("http://") {
            send_http_plain(method, url, headers, body, timeout_secs, on_chunk)
        } else if url.starts_with("https://") {
            send_https_curl(method, url, headers, body, timeout_secs, on_chunk)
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

fn send_http_plain(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout_secs: u64,
    on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), LlmError>,
) -> Result<(u16, Vec<(String, String)>), LlmError> {
    let parsed = parse_http_url(url)?;
    let addr = (parsed.host.as_str(), parsed.port)
        .to_socket_addrs()
        .map_err(|e| LlmError::Transport(format!("DNS resolve failed for {}: {e}", parsed.host)))?
        .next()
        .ok_or_else(|| LlmError::Transport(format!("no socket addresses for {}", parsed.host)))?;

    let timeout = Duration::from_secs(timeout_secs.max(1));
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| LlmError::Transport(format!("TCP connect failed to {url}: {e}")))?;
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

    if status >= 400 {
        let mut err_body = Vec::new();
        stream_http_body(&mut reader, is_chunked, content_length, &mut |c| {
            err_body.extend_from_slice(c);
            Ok(())
        })?;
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
                break;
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
            let mut buf = vec![0u8; chunk_len];
            reader
                .read_exact(&mut buf)
                .map_err(|e| LlmError::Transport(format!("chunked body read failed: {e}")))?;
            on_chunk(&buf)?;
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
                break;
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

fn escape_curl_config_value(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn send_https_curl(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout_secs: u64,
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
    for (k, v) in headers {
        let line = format!("{k}: {v}");
        config.push_str(&format!(
            "header = \"{}\"\n",
            escape_curl_config_value(&line)
        ));
    }

    if let Some(b) = body {
        let path = std::env::temp_dir().join(format!(
            "harness-req-{}-{}.json",
            std::process::id(),
            next_temp_id()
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

    let mut child = Command::new("curl")
        .args([
            "--silent",
            "--show-error",
            "--no-buffer",
            "--include",
            "--http1.1",
            "--max-time",
            &timeout_secs.max(1).to_string(),
            "--config",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| LlmError::Transport(format!("failed spawning curl for HTTPS: {e}")))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(config.as_bytes())
            .map_err(|e| LlmError::Transport(format!("failed writing curl config: {e}")))?;
    }

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| LlmError::Transport("missing curl stdout".into()))?;
    let mut reader = BufReader::new(stdout);
    let header_res = read_http_headers(&mut reader);
    let (status, resp_headers) = match header_res {
        Ok(v) => v,
        Err(e) => {
            let mut stderr_msg = String::new();
            if let Some(mut stderr) = child.stderr.take() {
                let _ = stderr.read_to_string(&mut stderr_msg);
            }
            let _ = child.wait();
            drop(temp_guard);
            return Err(LlmError::Transport(format!(
                "{e}; curl stderr: {stderr_msg}"
            )));
        }
    };

    if status >= 400 {
        let mut err_body = Vec::new();
        let _ = reader.read_to_end(&mut err_body);
        let _ = child.wait();
        drop(temp_guard);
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
        .wait()
        .map_err(|e| LlmError::Transport(format!("curl wait failed: {e}")))?;
    drop(temp_guard);
    if !exit.success() {
        return Err(LlmError::Transport(format!(
            "curl exited with status {exit}"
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
        if !self.buffer.is_empty() {
            let trailing = std::mem::take(&mut self.buffer);
            let mut out = self.feed(b"\n");
            let _ = trailing;
            out.extend(self.flush_pending());
            out
        } else {
            self.flush_pending()
        }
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
