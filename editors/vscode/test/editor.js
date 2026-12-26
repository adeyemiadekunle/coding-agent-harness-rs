"use strict";

// Tries the extension in a real VS Code, or in another editor made from it (macOS and Linux):
//   VSCODE="/Applications/Visual Studio Code.app/Contents/MacOS/Electron" node test/editor.js
//
// The editor gets a home, a profile and a keychain of its own, so that nothing of the user is
// changed. More options for it can follow, such as --disable-extension=ID for one that is built in.

const { spawn } = require("node:child_process");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");

const home = fs.mkdtempSync(path.join(fs.realpathSync(os.tmpdir()), "kv-"));
const at = (...names) => path.join(home, ...names);
const program = process.env.KESTREL_BIN ?? path.resolve(__dirname, "../../../target/debug/kestrel");

const call = (name, args) => ({
  tool_calls: [{ index: 0, id: "c", type: "function", function: { name, arguments: JSON.stringify(args) } }],
});
const answers = [
  call("edit_file", { path: "a.txt", old_string: "two", new_string: "TWO" }),
  { content: "Changed." },
  call("bash", { command: "echo hello" }),
  { content: "Done." },
];
const model = http.createServer((request, response) => {
  request.resume().on("end", () => {
    if (request.url.endsWith("/fim/completions")) {
      response.end(JSON.stringify({ choices: [{ text: "ree + four" }] }));
      return;
    }
    const event = JSON.stringify({ choices: [{ delta: answers.shift() ?? {}, finish_reason: "stop" }] });
    response.writeHead(200, { "content-type": "text/event-stream" });
    response.end(`data: ${event}\n\ndata: [DONE]\n\n`);
  });
});

model.listen(0, "127.0.0.1", () => {
  for (const dir of ["project", "user/User", "home"]) fs.mkdirSync(at(dir), { recursive: true });
  fs.writeFileSync(at("project", "a.txt"), "one\ntwo\n");
  // Kestrel gets a home of its own, so that no keys or settings of the user count.
  const script = `#!/bin/sh\nexec env -i PATH=/usr/bin:/bin HOME='${at("home")}' KESTREL_CREDENTIAL_STORE=file '${program}' "$@"\n`;
  fs.writeFileSync(at("kestrel"), script, { mode: 0o755 });
  const url = `http://127.0.0.1:${model.address().port}/v1`;
  const small = `[profiles.small]\nprovider = "openai"\nmodel = "small"\nbase_url = "${url}"\napi_key = "k"\n`;
  fs.writeFileSync(at("own.toml"), `suggestion_model = "small"\n${small}`);
  const settings = {
    "kestrel.path": at("kestrel"),
    "kestrel.arguments": ["--model", "openai/made-up", "--base-url", url, "--api-key", "k", "--config", at("own.toml")],
    "kestrel.suggestions": true,
    "telemetry.telemetryLevel": "off",
    "update.mode": "none",
    "workbench.startupEditor": "none",
  };
  fs.writeFileSync(at("user/User/settings.json"), JSON.stringify(settings));
  const { ELECTRON_RUN_AS_NODE, VSCODE, ...env } = process.env;
  env.HOME = at("home");
  const args = [
    at("project"),
    `--extensionDevelopmentPath=${path.resolve(__dirname, "..")}`,
    `--extensionTestsPath=${path.join(__dirname, "in-editor")}`,
    `--user-data-dir=${at("user")}`,
    `--extensions-dir=${at("extensions")}`,
    "--disable-workspace-trust", "--skip-welcome", "--skip-release-notes",
    "--disable-updates", "--use-inmemory-secretstorage", "--use-mock-keychain",
    ...process.argv.slice(2),
  ];
  const editor = spawn(VSCODE ?? "code", args, { env, stdio: "inherit" });
  const timer = setTimeout(() => editor.kill(), 90_000);
  editor.on("error", (error) => console.error(error.message));
  editor.on("close", (code) => {
    clearTimeout(timer);
    model.closeAllConnections();
    model.close();
    if (!process.env.KEEP) fs.rmSync(home, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
    console.log(code === 0 ? "The extension works in the editor" : `Failed with code ${code}`);
    process.exitCode = code ?? 1;
  });
});
