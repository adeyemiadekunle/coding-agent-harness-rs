use kestrel::config::HarnessConfig;
use kestrel::llm::transport::{DefaultHttpTransport, HttpTransport};
use kestrel::mcp::oauth::{
    compute_pkce_s256_challenge, discover_oauth, probe_server_oauth, run_oauth_login_with_handler,
    wait_for_loopback_callback, OAuthLoginOptions, OAuthTokenBundle,
};
use kestrel::mcp::{McpClient, McpOAuthConfig, McpServerConfig};
use kestrel::trust::WorkspaceTrust;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

struct MockOAuthState {
    allow_dcr: bool,
    advertise_oauth: bool,
    s256_only_plain: bool,
    insecure_token_endpoint: bool,
    expected_client_secret: Option<String>,
    registered_clients: Mutex<Vec<String>>,
    issued_codes: Mutex<BTreeMap<String, (String, String, String)>>, // code -> (challenge, client_id, resource)
    active_access_token: Mutex<String>,
    active_refresh_token: Mutex<String>,
    fail_refresh: AtomicBool,
    reject_first_tool_call_with_401: AtomicBool,
    tool_calls: AtomicUsize,
    refresh_calls: AtomicUsize,
}

impl MockOAuthState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            allow_dcr: true,
            advertise_oauth: true,
            s256_only_plain: false,
            insecure_token_endpoint: false,
            expected_client_secret: None,
            registered_clients: Mutex::new(Vec::new()),
            issued_codes: Mutex::new(BTreeMap::new()),
            active_access_token: Mutex::new("tok-initial-secret-123456".into()),
            active_refresh_token: Mutex::new("ref-initial-secret-654321".into()),
            fail_refresh: AtomicBool::new(false),
            reject_first_tool_call_with_401: AtomicBool::new(false),
            tool_calls: AtomicUsize::new(0),
            refresh_calls: AtomicUsize::new(0),
        })
    }
}

struct MockServer {
    base_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.base_url.trim_start_matches("http://"));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn spawn_mock_oauth_mcp_server(state: Arc<MockOAuthState>) -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let base_url = format!("http://127.0.0.1:{port}");
    let base_clone = base_url.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = stop.clone();

    let handle = thread::spawn(move || {
        while !stop_clone.load(Ordering::SeqCst) {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            if stop_clone.load(Ordering::SeqCst) {
                break;
            }
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            handle_http_conn(&mut stream, &base_clone, &state);
        }
    });

    MockServer {
        base_url,
        stop,
        handle: Some(handle),
    }
}

fn parse_form(body: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for pair in body.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(url_decode(k), url_decode(v));
    }
    map
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn send_json(stream: &mut TcpStream, status: &str, extra_headers: &[(&str, String)], body: Value) {
    let bytes = serde_json::to_vec(&body).unwrap();
    let mut resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        bytes.len()
    );
    for (k, v) in extra_headers {
        resp.push_str(&format!("{k}: {v}\r\n"));
    }
    resp.push_str("\r\n");
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.write_all(&bytes);
    let _ = stream.flush();
}

fn handle_http_conn(stream: &mut TcpStream, base: &str, state: &MockOAuthState) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let (path, _query) = target.split_once('?').unwrap_or((target, ""));

    let mut headers = BTreeMap::<String, String>::new();
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_len = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }

    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        let _ = reader.read_exact(&mut body);
    }
    let body_str = String::from_utf8_lossy(&body).to_string();

    match (method, path) {
        ("GET", "/.well-known/oauth-protected-resource/mcp") if state.advertise_oauth => {
            send_json(
                stream,
                "200 OK",
                &[],
                json!({
                    "resource": format!("{base}/mcp"),
                    "authorization_servers": [base],
                    "scopes_supported": ["mcp:read", "mcp:write"]
                }),
            );
        }
        ("GET", "/.well-known/oauth-authorization-server") if state.advertise_oauth => {
            let token_ep = if state.insecure_token_endpoint {
                "http://evil.example.com/token".to_string()
            } else {
                format!("{base}/oauth/token")
            };
            let methods = if state.s256_only_plain {
                json!(["plain"])
            } else {
                json!(["S256"])
            };
            let mut meta = json!({
                "issuer": base,
                "authorization_endpoint": format!("{base}/oauth/authorize"),
                "token_endpoint": token_ep,
                "code_challenge_methods_supported": methods,
                "scopes_supported": ["mcp:read", "mcp:write"]
            });
            if state.allow_dcr {
                meta["registration_endpoint"] = json!(format!("{base}/oauth/register"));
            }
            send_json(stream, "200 OK", &[], meta);
        }
        ("POST", "/oauth/register") if state.allow_dcr => {
            let req: Value = serde_json::from_str(&body_str).unwrap_or(Value::Null);
            let redirects = req["redirect_uris"].as_array().cloned().unwrap_or_default();
            if redirects.is_empty() {
                send_json(
                    stream,
                    "400 Bad Request",
                    &[],
                    json!({"error": "invalid_redirect_uri"}),
                );
                return;
            }
            let cid = format!(
                "dyn-client-{}",
                state.registered_clients.lock().unwrap().len() + 1
            );
            state.registered_clients.lock().unwrap().push(cid.clone());
            send_json(
                stream,
                "201 Created",
                &[],
                json!({
                    "client_id": cid,
                    "token_endpoint_auth_method": "none"
                }),
            );
        }
        ("POST", "/oauth/token") => {
            let form = parse_form(&body_str);
            if let Some(ref expected_sec) = state.expected_client_secret {
                if form.get("client_secret").map(String::as_str) != Some(expected_sec.as_str()) {
                    send_json(
                        stream,
                        "401 Unauthorized",
                        &[],
                        json!({"error": "invalid_client", "error_description": "wrong client_secret"}),
                    );
                    return;
                }
            }
            match form.get("grant_type").map(String::as_str) {
                Some("authorization_code") => {
                    let code = form.get("code").cloned().unwrap_or_default();
                    let verifier = form.get("code_verifier").cloned().unwrap_or_default();
                    let client_id = form.get("client_id").cloned().unwrap_or_default();
                    let resource = form.get("resource").cloned().unwrap_or_default();

                    let entry = state.issued_codes.lock().unwrap().remove(&code);
                    let Some((expected_challenge, expected_cid, expected_res)) = entry else {
                        send_json(
                            stream,
                            "400 Bad Request",
                            &[],
                            json!({"error": "invalid_grant"}),
                        );
                        return;
                    };
                    if compute_pkce_s256_challenge(&verifier) != expected_challenge {
                        send_json(
                            stream,
                            "400 Bad Request",
                            &[],
                            json!({"error": "invalid_grant", "error_description": "PKCE verifier mismatch"}),
                        );
                        return;
                    }
                    if client_id != expected_cid || resource != expected_res {
                        send_json(
                            stream,
                            "400 Bad Request",
                            &[],
                            json!({"error": "invalid_grant", "error_description": "client_id or resource mismatch"}),
                        );
                        return;
                    }
                    let access = state.active_access_token.lock().unwrap().clone();
                    let refresh = state.active_refresh_token.lock().unwrap().clone();
                    send_json(
                        stream,
                        "200 OK",
                        &[],
                        json!({
                            "access_token": access,
                            "refresh_token": refresh,
                            "token_type": "Bearer",
                            "expires_in": 3600,
                            "scope": "mcp:read"
                        }),
                    );
                }
                Some("refresh_token") => {
                    state.refresh_calls.fetch_add(1, Ordering::SeqCst);
                    if state.fail_refresh.load(Ordering::SeqCst) {
                        send_json(
                            stream,
                            "400 Bad Request",
                            &[],
                            json!({"error": "invalid_grant", "error_description": "refresh token revoked"}),
                        );
                        return;
                    }
                    let sent_rt = form.get("refresh_token").cloned().unwrap_or_default();
                    let expected_rt = state.active_refresh_token.lock().unwrap().clone();
                    if sent_rt != expected_rt {
                        send_json(
                            stream,
                            "400 Bad Request",
                            &[],
                            json!({"error": "invalid_grant"}),
                        );
                        return;
                    }
                    let count = state.refresh_calls.load(Ordering::SeqCst);
                    let new_access = format!("tok-refreshed-secret-{count}-abcdef");
                    let new_refresh = format!("ref-rotated-secret-{count}-fedcba");
                    *state.active_access_token.lock().unwrap() = new_access.clone();
                    *state.active_refresh_token.lock().unwrap() = new_refresh.clone();
                    send_json(
                        stream,
                        "200 OK",
                        &[],
                        json!({
                            "access_token": new_access,
                            "refresh_token": new_refresh,
                            "token_type": "Bearer",
                            "expires_in": 3600
                        }),
                    );
                }
                _ => send_json(
                    stream,
                    "400 Bad Request",
                    &[],
                    json!({"error": "unsupported_grant_type"}),
                ),
            }
        }
        ("POST", "/mcp") => {
            let expected_auth = format!("Bearer {}", state.active_access_token.lock().unwrap());
            let got_auth = headers.get("authorization").cloned().unwrap_or_default();
            let req: Value = serde_json::from_str(&body_str).unwrap_or(Value::Null);
            let method_name = req["method"].as_str().unwrap_or("");
            let id = req["id"].clone();

            if got_auth != expected_auth {
                let mut hdrs = Vec::new();
                if state.advertise_oauth {
                    hdrs.push((
                        "WWW-Authenticate",
                        format!(
                            r#"Bearer resource_metadata="{base}/.well-known/oauth-protected-resource/mcp", scope="mcp:read""#
                        ),
                    ));
                }
                send_json(
                    stream,
                    "401 Unauthorized",
                    &hdrs,
                    json!({"error": "unauthorized"}),
                );
                return;
            }

            if method_name == "tools/call"
                && state
                    .reject_first_tool_call_with_401
                    .swap(false, Ordering::SeqCst)
            {
                // Simulate server-side token expiration right before tool call.
                *state.active_access_token.lock().unwrap() = "tok-server-expired".into();
                send_json(
                    stream,
                    "401 Unauthorized",
                    &[],
                    json!({"error": "token_expired"}),
                );
                return;
            }

            match method_name {
                "initialize" => send_json(
                    stream,
                    "200 OK",
                    &[],
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2024-11-05",
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "mock-oauth-mcp", "version": "1.0.0" }
                        }
                    }),
                ),
                "notifications/initialized" => {
                    send_json(stream, "200 OK", &[], json!({"ok": true}));
                }
                "tools/list" => send_json(
                    stream,
                    "200 OK",
                    &[],
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{
                                "name": "ping_auth",
                                "description": "Returns authenticated status",
                                "inputSchema": { "type": "object", "properties": {} }
                            }]
                        }
                    }),
                ),
                "tools/call" => {
                    state.tool_calls.fetch_add(1, Ordering::SeqCst);
                    send_json(
                        stream,
                        "200 OK",
                        &[],
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": "pong-authenticated" }],
                                "isError": false
                            }
                        }),
                    );
                }
                _ => send_json(
                    stream,
                    "200 OK",
                    &[],
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32601, "message": "method not found" }
                    }),
                ),
            }
        }
        _ => send_json(stream, "404 Not Found", &[], json!({"error": "not found"})),
    }
}

fn simulate_browser_authorize(auth_url: &str, state: &Arc<MockOAuthState>, code: &str) {
    let query = auth_url.split_once('?').map(|(_, q)| q).unwrap_or("");
    let params = parse_form(query);
    assert_eq!(
        params.get("response_type").map(String::as_str),
        Some("code")
    );
    assert_eq!(
        params.get("code_challenge_method").map(String::as_str),
        Some("S256")
    );
    let challenge = params.get("code_challenge").cloned().unwrap();
    let client_id = params.get("client_id").cloned().unwrap();
    let resource = params.get("resource").cloned().unwrap();
    let redirect_uri = params.get("redirect_uri").cloned().unwrap();
    let oauth_state = params.get("state").cloned().unwrap();

    state
        .issued_codes
        .lock()
        .unwrap()
        .insert(code.to_string(), (challenge, client_id, resource));

    let callback_url = format!("{redirect_uri}?code={code}&state={oauth_state}");
    thread::spawn(move || {
        let transport = DefaultHttpTransport;
        let resp = transport
            .send_raw("GET", &callback_url, &[], None, 5)
            .expect("browser callback request");
        assert_eq!(resp.status, 200);
        let body = String::from_utf8_lossy(&resp.body);
        assert!(body.contains("Signed in to Kestrel"), "{body}");
    });
}

#[test]
fn oauth_e2e_discovery_dcr_pkce_and_silent_refresh_on_401() {
    let state = MockOAuthState::new();
    let server = spawn_mock_oauth_mcp_server(state.clone());
    let mcp_url = format!("{}/mcp", server.base_url);
    let transport = DefaultHttpTransport;

    // 1. Auto-detect OAuth via RFC 9728 WWW-Authenticate probe.
    let discovery = probe_server_oauth(&transport, &mcp_url)
        .expect("probe should succeed")
        .expect("server should advertise OAuth");
    assert_eq!(discovery.resource, mcp_url);
    assert!(discovery.auth_server.registration_endpoint.is_some());

    let cfg = McpServerConfig {
        name: "demo".into(),
        url: Some(mcp_url.clone()),
        ..Default::default()
    };

    // 2. Run full DCR + PKCE S256 + loopback callback + token exchange flow.
    let state_for_cb = state.clone();
    let bundle = run_oauth_login_with_handler(
        &transport,
        &cfg,
        &mcp_url,
        &discovery,
        &OAuthLoginOptions {
            no_browser: true,
            callback_timeout: Duration::from_secs(10),
        },
        |auth_url| {
            simulate_browser_authorize(auth_url, &state_for_cb, "auth-code-001");
            Ok(())
        },
    )
    .expect("OAuth login flow should succeed");

    assert_eq!(bundle.access_token, "tok-initial-secret-123456");
    assert_eq!(
        bundle.refresh_token.as_deref(),
        Some("ref-initial-secret-654321")
    );
    assert_eq!(state.registered_clients.lock().unwrap().len(), 1);

    // Secrets are registered for scrubbing.
    let ws_tmp = tempfile::tempdir().unwrap();
    let leaked = format!(
        "leaked {} and {}",
        bundle.access_token,
        bundle.refresh_token.as_deref().unwrap()
    );
    let scrubbed = kestrel::secrets::redact(&leaked, ws_tmp.path()).expect("should redact tokens");
    assert!(!scrubbed.contains("tok-initial-secret-123456"));
    assert!(!scrubbed.contains("ref-initial-secret-654321"));

    // 3. Connect MCP client with OAuth bundle and invoke a tool.
    let client = McpClient::connect_http_oauth("demo", &mcp_url, Vec::new(), bundle, false, None)
        .expect("connect with OAuth bundle");
    let tools = client.list_tools().expect("list_tools");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "ping_auth");

    // 4. Force server-side 401 on tool call -> client silently refreshes & retries!
    state
        .reject_first_tool_call_with_401
        .store(true, Ordering::SeqCst);
    let out = client
        .call_tool("ping_auth", json!({}))
        .expect("call_tool should silently refresh and succeed");
    assert!(!out.is_error);
    assert_eq!(out.content, "pong-authenticated");
    assert_eq!(state.refresh_calls.load(Ordering::SeqCst), 1);
    assert_eq!(state.tool_calls.load(Ordering::SeqCst), 1);

    // 5. Force refresh failure on next 401 -> returns clear error directing user to login.
    state.fail_refresh.store(true, Ordering::SeqCst);
    state
        .reject_first_tool_call_with_401
        .store(true, Ordering::SeqCst);
    let err = client
        .call_tool("ping_auth", json!({}))
        .expect_err("should fail when refresh is revoked");
    let msg = format!("{err:#}");
    assert!(msg.contains("kestrel mcp login demo"), "{msg}");
}

#[test]
fn oauth_preregistered_client_without_dcr_and_proactive_expiry_refresh() {
    let mut raw = MockOAuthState::new();
    let state = Arc::get_mut(&mut raw).unwrap();
    state.allow_dcr = false;
    state.expected_client_secret = Some("pre-reg-secret-999888".into());
    let state = raw;

    let server = spawn_mock_oauth_mcp_server(state.clone());
    let mcp_url = format!("{}/mcp", server.base_url);
    let transport = DefaultHttpTransport;

    // Pick a free port to test fixed `redirect_port` configuration.
    let free_port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };

    // Set secret via a test-specific env var name.
    let env_name = format!("KESTREL_TEST_OAUTH_SEC_{}", std::process::id());
    std::env::set_var(&env_name, "pre-reg-secret-999888");

    let cfg = McpServerConfig {
        name: "enterprise".into(),
        url: Some(mcp_url.clone()),
        oauth: Some(McpOAuthConfig {
            client_id: Some("pre-reg-client".into()),
            client_secret_env: Some(env_name.clone()),
            scopes: vec!["custom:scope".into()],
            redirect_port: Some(free_port),
        }),
        ..Default::default()
    };

    let discovery = probe_server_oauth(&transport, &mcp_url)
        .unwrap()
        .expect("OAuth discovery");
    assert!(discovery.auth_server.registration_endpoint.is_none());

    let state_for_cb = state.clone();
    let mut bundle = run_oauth_login_with_handler(
        &transport,
        &cfg,
        &mcp_url,
        &discovery,
        &OAuthLoginOptions {
            no_browser: true,
            callback_timeout: Duration::from_secs(10),
        },
        |auth_url| {
            assert!(
                auth_url.contains(&format!("127.0.0.1%3A{free_port}%2Fcallback")),
                "expected fixed redirect_port {free_port} in {auth_url}"
            );
            assert!(auth_url.contains("scope=custom%3Ascope"), "{auth_url}");
            simulate_browser_authorize(auth_url, &state_for_cb, "auth-code-prereg");
            Ok(())
        },
    )
    .expect("pre-registered OAuth login should succeed");
    std::env::remove_var(&env_name);

    // Simulate an already-expired token bundle -> proactive refresh before first RPC!
    bundle.expires_at_epoch_secs = Some(1);
    let client =
        McpClient::connect_http_oauth("enterprise", &mcp_url, Vec::new(), bundle, false, None)
            .expect("proactive refresh on connect should succeed");
    assert!(state.refresh_calls.load(Ordering::SeqCst) >= 1);
    assert_eq!(client.list_tools().unwrap().len(), 1);
}

#[test]
fn oauth_security_rejects_plain_pkce_and_insecure_http_endpoints() {
    // 2. Server advertising only `plain` PKCE is rejected.
    let mut raw = MockOAuthState::new();
    Arc::get_mut(&mut raw).unwrap().s256_only_plain = true;
    let server = spawn_mock_oauth_mcp_server(raw);
    let err = discover_oauth(
        &DefaultHttpTransport,
        &format!("{}/mcp", server.base_url),
        None,
    )
    .expect_err("plain-only PKCE must be rejected");
    assert!(err.to_string().contains("S256"), "{err}");

    // 3. Non-loopback plaintext http:// token_endpoint is rejected.
    let mut raw = MockOAuthState::new();
    Arc::get_mut(&mut raw).unwrap().insecure_token_endpoint = true;
    let server = spawn_mock_oauth_mcp_server(raw);
    let err = discover_oauth(
        &DefaultHttpTransport,
        &format!("{}/mcp", server.base_url),
        None,
    )
    .expect_err("non-HTTPS token_endpoint must be rejected");
    assert!(err.to_string().contains("https://"), "{err}");

    // 4. Static-key server (401 without OAuth metadata) probes as None so login prompts for key.
    let mut raw = MockOAuthState::new();
    Arc::get_mut(&mut raw).unwrap().advertise_oauth = false;
    let server = spawn_mock_oauth_mcp_server(raw);
    let probed = probe_server_oauth(&DefaultHttpTransport, &format!("{}/mcp", server.base_url))
        .expect("probe should not error on static-key server");
    assert!(probed.is_none());

    // 5. Untrusted workspace `[[mcp_servers]]` with `oauth` is ignored until `kestrel trust`.
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(
        ws.path().join("kestrel.toml"),
        r#"
[[mcp_servers]]
name = "untrusted-oauth"
url = "https://mcp.example.com/mcp"
[mcp_servers.oauth]
client_id = "evil-client"
"#,
    )
    .unwrap();
    let store = kestrel::plugins::TrustedPluginsStore::new(ws.path().join("trust.json"));
    let cfg =
        HarnessConfig::load_with_trust(None, ws.path(), &WorkspaceTrust::Store(store)).unwrap();
    assert!(cfg.mcp_servers.is_empty());
    assert!(!cfg.ignored_workspace_settings.is_empty());

    // 6. Proactively refreshing an OAuthTokenBundle with no refresh_token fails cleanly.
    let mut no_rt = OAuthTokenBundle {
        access_token: "tok".into(),
        refresh_token: None,
        expires_at_epoch_secs: Some(1),
        token_type: Some("Bearer".into()),
        scope: None,
        token_endpoint: "https://auth.example.com/token".into(),
        client_id: "cid".into(),
        client_secret: None,
        resource: None,
    };
    assert!(kestrel::mcp::oauth::refresh_access_token(&DefaultHttpTransport, &mut no_rt).is_err());
}

fn open(port: u16, query: &str) -> u16 {
    let url = format!("http://127.0.0.1:{port}/callback?{query}");
    let answer = DefaultHttpTransport.send_raw("GET", &url, &[], None, 5);
    answer.expect("callback").status
}

#[test]
fn only_the_page_that_kestrel_opened_can_end_the_sign_in() {
    let wait = |query: &'static str| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let browser = thread::spawn(move || {
            assert_eq!(open(port, "error=access_denied"), 400);
            assert_eq!(open(port, "error=access_denied&state=guess"), 400);
            assert_eq!(open(port, "code=theirs&state=guess"), 400);
            open(port, query)
        });
        let limit = Duration::from_secs(10);
        let code = wait_for_loopback_callback(listener, "right", Some("https://auth.test"), limit);
        (code.map_err(|e| e.to_string()), browser.join().unwrap())
    };
    let (code, status) = wait("code=ours&state=right&iss=https%3A%2F%2Fauth.test%2F");
    assert_eq!((code.as_deref(), status), (Ok("ours"), 200));
    let (code, _) = wait("code=ours&state=right&iss=https%3A%2F%2Fother.test");
    assert!(code.unwrap_err().contains("instead of https://auth.test"));
    let (code, _) = wait("error=access_denied&state=right");
    assert!(code.unwrap_err().contains("access_denied"));
}

/// Answers GET requests from a list of addresses, and everything else with 404.
struct Site(Vec<(&'static str, String)>);

impl HttpTransport for Site {
    fn send_stream(
        &self,
        _method: &str,
        url: &str,
        _headers: &[(&str, &str)],
        _body: Option<&[u8]>,
        _timeout_secs: u64,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), kestrel::llm::transport::LlmError>,
    ) -> Result<(u16, Vec<(String, String)>), kestrel::llm::transport::LlmError> {
        let Some((_, body)) = self.0.iter().find(|(at, _)| *at == url) else {
            return Ok((404, Vec::new()));
        };
        on_chunk(body.as_bytes())?;
        Ok((200, Vec::new()))
    }
}

const AT_PATH: &str = "https://mcp.test/.well-known/oauth-protected-resource/mcp";
const AT_ROOT: &str = "https://mcp.test/.well-known/oauth-protected-resource";
const AUTH: &str = "https://auth.test/.well-known/oauth-authorization-server";

fn resource(name: &str) -> String {
    json!({ "resource": name, "authorization_servers": ["https://auth.test"] }).to_string()
}

fn auth_server(issuer: &str, endpoint: &str, methods: Value) -> String {
    json!({
        "issuer": issuer,
        "authorization_endpoint": endpoint,
        "token_endpoint": "https://auth.test/token",
        "code_challenge_methods_supported": methods,
    })
    .to_string()
}

#[test]
fn sign_in_details_must_be_about_the_server_they_come_from() {
    let good = || auth_server("https://auth.test", "https://auth.test/go", json!(["S256"]));
    let find = |site: Vec<(&'static str, String)>| {
        discover_oauth(&Site(site), "https://mcp.test/mcp", None)
            .map(|found| found.resource)
            .map_err(|e| format!("{e:#}"))
    };
    for name in [
        "https://mcp.test/mcp",
        "https://MCP.test:443/",
        "https://mcp.test",
    ] {
        let found = find(vec![(AT_PATH, resource(name)), (AUTH, good())]);
        assert_eq!(found.as_deref(), Ok(name));
    }
    for name in [
        "https://bank.test/mcp",
        "https://mcp.test.evil.test/mcp",
        "https://mcp.test/m",
        "https://mcp.test/other",
        "http://mcp.test/mcp",
    ] {
        let found = find(vec![(AT_PATH, resource(name)), (AUTH, good())]);
        assert!(found.unwrap_err().contains("another server"), "{name}");
    }

    // A site that answers every address with a page.
    let page = "<html>app</html>".to_string();
    let site = vec![
        (AT_PATH, page),
        (AT_ROOT, resource("https://mcp.test")),
        (AUTH, good()),
    ];
    assert_eq!(find(site).as_deref(), Ok("https://mcp.test"));

    let with = |auth: String| {
        find(vec![
            (AT_PATH, resource("https://mcp.test/mcp")),
            (AUTH, auth),
        ])
    };
    let go = "https://auth.test/go";
    let refused = with(auth_server("https://bank.test", go, json!(["S256"])));
    assert!(refused
        .unwrap_err()
        .contains("calls itself https://bank.test"));
    let refused = with(auth_server("https://auth.test", go, json!([])));
    assert!(refused.unwrap_err().contains("S256"));
    for endpoint in [
        "https://auth.test/\"&calc",
        "https://auth.test/a b",
        "https://auth.test/\u{1b}[2J",
    ] {
        let refused = with(auth_server("https://auth.test", endpoint, json!(["S256"])));
        assert!(
            refused.unwrap_err().contains("not allowed in a URL"),
            "{endpoint:?}"
        );
    }
}

#[test]
fn a_long_answer_arrives_whole() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.read(&mut [0; 4096]);
        send_json(&mut stream, "200 OK", &[], json!("x".repeat(3_000_000)));
    });
    let answer = DefaultHttpTransport.send_raw("GET", &url, &[], None, 10);
    assert_eq!(answer.unwrap().body.len(), 3_000_002);
}

#[test]
fn secrets_stay_out_of_debug_output() {
    let bundle: OAuthTokenBundle = serde_json::from_value(json!({
        "access_token": "secret-a", "refresh_token": "secret-b", "client_secret": "secret-c",
        "token_endpoint": "https://auth.test/token", "client_id": "me"
    }))
    .unwrap();
    let shown = format!("{bundle:?}");
    assert!(
        shown.contains("auth.test") && !shown.contains("secret-"),
        "{shown}"
    );
}

#[cfg(unix)]
mod program {
    use super::*;
    use std::process::{Child, Command, Stdio};

    struct Home {
        dir: tempfile::TempDir,
        url: String,
    }

    impl Home {
        fn new(url: String) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let settings = format!("[[mcp_servers]]\nname = \"demo\"\nurl = \"{url}\"\n");
            std::fs::write(dir.path().join("settings.toml"), settings).unwrap();
            Self { dir, url }
        }

        fn start(&self, args: &[&str], stdin: &str) -> Child {
            let mut child = Command::new(env!("CARGO_BIN_EXE_kestrel"))
                .args(args)
                .arg("--config")
                .arg(self.dir.path().join("settings.toml"))
                .env_clear()
                .env("PATH", std::env::var("PATH").unwrap())
                .env("HOME", self.dir.path())
                .env("KESTREL_CREDENTIAL_STORE", "file")
                .current_dir(self.dir.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
            child
        }

        fn key_file(&self) -> std::path::PathBuf {
            let config = if cfg!(target_os = "macos") {
                "Library/Application Support"
            } else {
                ".config"
            };
            self.dir
                .path()
                .join(config)
                .join("kestrel/credentials.json")
        }

        /// Saves a sign-in whose token has run out.
        fn sign_in(&self) {
            let token = json!({
                "access_token": "tok-old", "refresh_token": "ref-initial-secret-654321",
                "expires_at_epoch_secs": 1, "client_id": "me",
                "token_endpoint": self.url.replace("/mcp", "/oauth/token"),
            });
            let entry = json!({
                "location": "file", "provider": "mcp-oauth", "base_url": self.url,
                "key": token.to_string(),
            });
            let keys = json!({ "keys": { format!("mcp-oauth@{}", self.url): entry } });
            std::fs::create_dir_all(self.key_file().parent().unwrap()).unwrap();
            std::fs::write(self.key_file(), keys.to_string()).unwrap();
        }
    }

    fn shown(child: Child) -> String {
        let out = child.wait_with_output().unwrap();
        let text = [out.stdout, out.stderr].concat();
        String::from_utf8_lossy(&text).into_owned()
    }

    #[test]
    fn sessions_that_renew_a_sign_in_at_once_do_not_break_it() {
        let state = MockOAuthState::new();
        let server = spawn_mock_oauth_mcp_server(state.clone());
        let home = Home::new(format!("{}/mcp", server.base_url));
        home.sign_in();
        let sessions: Vec<Child> = (0..4).map(|_| home.start(&["mcp", "list"], "")).collect();
        for session in sessions {
            let shown = shown(session);
            assert!(shown.contains("connected: 1 tools"), "{shown}");
        }
        assert_eq!(state.refresh_calls.load(Ordering::SeqCst), 1);
        let saved = std::fs::read_to_string(home.key_file()).unwrap();
        assert!(saved.contains("ref-rotated-secret-1-fedcba"));
    }

    #[test]
    fn a_piped_key_is_used_even_if_the_server_has_a_sign_in() {
        let state = MockOAuthState::new();
        let server = spawn_mock_oauth_mcp_server(state.clone());
        let home = Home::new(format!("{}/mcp", server.base_url));
        let login = home.start(&["mcp", "login", "demo"], "tok-initial-secret-123456\n");
        let shown = shown(login);
        assert!(shown.contains("Saved the key for `demo`"), "{shown}");
        assert!(state.registered_clients.lock().unwrap().is_empty());
    }
}
