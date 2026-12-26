//! What only shows with the real programs: HTTPS through curl, and the installer.
#![cfg(unix)]

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use tempfile::TempDir;

struct Server(Child, u16);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Answers like a provider that streams, and writes down what it was asked.
const SERVER: &str = r#"
import http.server, json, ssl, sys
class Handler(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        with open("asked.json", "w") as f:
            json.dump({"key": self.headers["Authorization"], "body": json.loads(body)}, f)
        if self.headers["Authorization"] != "Bearer key-\"1\"\\2":
            reply = b'{"error":{"message":"wrong key"}}'
            self.send_response(401)
            self.send_header("Content-Length", str(len(reply)))
            self.end_headers()
            self.wfile.write(reply)
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for delta, end in (("It ", None), ("worked \u00e9", "stop")):
            part = {"choices": [{"index": 0, "delta": {"content": delta}, "finish_reason": end}]}
            self.wfile.write(b"data: " + json.dumps(part, ensure_ascii=False).encode() + b"\n\n")
        self.wfile.write(b"data: [DONE]\n\n")
    def log_message(self, *args): pass
server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain("cert.pem", "key.pem")
# In the thread of the request, so that a client that refuses the certificate stops nothing.
server.socket = context.wrap_socket(server.socket, server_side=True)
print(server.server_port, flush=True)
server.serve_forever()
"#;

fn https_server(dir: &Path) -> Server {
    let mut openssl = Command::new("openssl");
    openssl
        .args([
            "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
        ])
        .args([
            "-subj",
            "/CN=127.0.0.1",
            "-addext",
            "subjectAltName=IP:127.0.0.1",
        ])
        .args(["-keyout", "key.pem", "-out", "cert.pem"])
        .current_dir(dir);
    let made = openssl.output().expect("these tests need openssl");
    assert!(made.status.success(), "{made:?}");
    let mut child = Command::new("python3")
        .args(["-c", SERVER])
        .current_dir(dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut port = String::new();
    let mut said = BufReader::new(child.stdout.take().unwrap());
    said.read_line(&mut port).unwrap();
    Server(child, port.trim().parse().unwrap())
}

fn all(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
}

#[test]
fn a_model_is_asked_over_https() {
    let (dir, home) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let ws = TempDir::new().unwrap();
    let server = https_server(dir.path());
    let ask = |key: &str, trusts_it: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kestrel"));
        command
            .args(["-m", "openai/test", "--base-url"])
            .arg(format!("https://127.0.0.1:{}", server.1))
            .args(["run", "Say \"hi\" \\ é"])
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", home.path())
            .env("KESTREL_CREDENTIAL_STORE", "file")
            .env("OPENAI_API_KEY", key)
            .current_dir(ws.path())
            .stdin(Stdio::null());
        if trusts_it {
            command.env("CURL_CA_BUNDLE", dir.path().join("cert.pem"));
        }
        command.output().unwrap()
    };
    let out = ask("key-\"1\"\\2", true);
    assert!(out.status.success(), "{}", all(&out));
    assert!(all(&out).contains("It worked é"), "{}", all(&out));
    let asked = std::fs::read(dir.path().join("asked.json")).unwrap();
    let asked: serde_json::Value = serde_json::from_slice(&asked).unwrap();
    assert_eq!(asked["key"], "Bearer key-\"1\"\\2");
    assert!(asked["body"].to_string().contains(r#"Say \"hi\" \\ é"#));

    let refused = ask("other", true);
    assert!(!refused.status.success());
    assert!(all(&refused).contains("wrong key"), "{}", all(&refused));

    std::fs::remove_file(dir.path().join("asked.json")).unwrap();
    let unknown = ask("key-\"1\"\\2", false);
    assert!(!unknown.status.success(), "{}", all(&unknown));
    assert!(!dir.path().join("asked.json").exists());
}

/// Runs the installer with a `curl` that takes the files from a folder.
#[test]
fn the_installer_checks_what_it_installs() {
    let dir = TempDir::new().unwrap();
    let path = |name: &str| dir.path().join(name);
    let sh = |script: &str| {
        let mut command = Command::new("sh");
        command.args(["-eu", "-c", script]).current_dir(dir.path());
        command
    };
    let made = sh(r#"
        case "$(uname -s)" in Darwin) os=apple-darwin ;; *) os=unknown-linux-gnu ;; esac
        case "$(uname -m)" in arm64 | aarch64) cpu=aarch64 ;; *) cpu=x86_64 ;; esac
        name=kestrel-v1.2.3-$cpu-$os
        mkdir -p bin files $name
        printf '#!/bin/sh\necho "kestrel 1.2.3"\n' > $name/kestrel
        tar -czf files/$name.tar.gz $name
        cd files
        if command -v sha256sum > /dev/null; then sum=sha256sum; else sum="shasum -a 256"; fi
        $sum $name.tar.gz > SHA256SUMS.txt
        cat > ../bin/curl << 'END'
#!/bin/sh
for arg in "$@"; do
  case "$arg" in
    */releases/latest) printf 'https://github.com/x/releases/tag/v1.2.3'; exit ;;
    https://*) url="$arg" ;;
  esac
  out="$arg"
done
cp "$FILES/${url##*/}" "$out"
END
        chmod +x ../bin/curl
    "#)
    .output()
    .unwrap();
    assert!(made.status.success(), "{}", all(&made));

    let install = || {
        let search = std::env::var("PATH").unwrap();
        Command::new("sh")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/install.sh"))
            .env_clear()
            .env("PATH", format!("{}:{search}", path("bin").display()))
            .env("HOME", path("home"))
            .env("FILES", path("files"))
            .env("KESTREL_INSTALL_DIR", path("installed"))
            .output()
            .unwrap()
    };
    let out = install();
    assert!(out.status.success(), "{}", all(&out));
    assert!(all(&out).contains("kestrel 1.2.3") && all(&out).contains("PATH"));
    let program = path("installed").join("kestrel");
    std::fs::remove_file(&program).unwrap();

    let changed = sh("for f in files/*.tar.gz; do printf x >> $f; done").status();
    assert!(changed.unwrap().success());
    let out = install();
    assert!(!out.status.success() && !program.exists());
    assert!(
        all(&out).contains("SHA-256 verification failed"),
        "{}",
        all(&out)
    );
}

/// Every setting is shown in the example, and the example has no unknown ones.
#[test]
fn the_example_settings_are_complete() {
    let example = include_str!("../kestrel.example.toml");
    let settings = toml::to_string(&kestrel::config::HarnessConfig::default()).unwrap();
    let settings: toml::Table = settings.parse().unwrap();
    let mut names: Vec<_> = settings.keys().map(String::as_str).collect();
    // Without a value, these are not written.
    names.extend([
        "compact_at_tokens",
        "verify_command",
        "thinking_budget_tokens",
    ]);
    for name in names {
        let is_shown = example.lines().any(|line| {
            let line = line.trim_start_matches(['#', ' ', '[']);
            line.strip_prefix(name)
                .is_some_and(|rest| rest.starts_with([' ', ']', '.', '=']))
        });
        assert!(is_shown, "{name}");
    }
    let (home, ws) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    std::fs::write(ws.path().join("kestrel.toml"), example).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_kestrel"))
        .arg("doctor")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap())
        .env("HOME", home.path())
        .env("KESTREL_CREDENTIAL_STORE", "file")
        .current_dir(ws.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let said = all(&out).to_lowercase();
    assert!(!said.contains("unknown setting"), "{said}");
}

/// CI skips jobs that a change cannot affect.
#[test]
fn ci_runs_what_a_change_can_affect() {
    use std::io::Write;
    let jobs = |paths: &str| {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/ci-changes.sh");
        let mut child = Command::new("sh")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        input.write_all(paths.as_bytes()).unwrap();
        drop(input);
        let out = all(&child.wait_with_output().unwrap());
        let run = out.lines().filter_map(|line| line.strip_suffix("=true"));
        run.collect::<Vec<_>>().join(" ")
    };
    assert_eq!(jobs("CONTRIBUTING.md"), "");
    assert_eq!(jobs("CHANGELOG.md\nREADME.md"), "wasm");
    assert_eq!(
        jobs("scripts/install.sh\nkestrel.example.toml"),
        "integration"
    );
    assert_eq!(jobs("action.yml\nscripts/action.sh"), "integration");
    assert_eq!(jobs("examples/wasm-vite/README.md"), "");
    assert_eq!(jobs("examples/wasm-vite/site/mcp.md"), "wasm");
    assert_eq!(jobs("examples/wasm-vite/site/api.md"), "integration wasm");
    assert_eq!(jobs("sdks/node/src/index.d.ts"), "integration sdk");
    assert_eq!(jobs("editors/vscode/src/chat.js"), "sdk");
    assert_eq!(jobs("src/tui.rs"), "lint unit integration bench sdk");
    assert_eq!(
        jobs("something/new"),
        "lint unit integration wasm bench sdk"
    );
}
