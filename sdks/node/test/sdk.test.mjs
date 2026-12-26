import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { spawn } from "node:child_process";
import { KestrelClient, KestrelHttpClient } from "../src/index.mjs";

const require = createRequire(import.meta.url);
const cjs = require("../src/index.cjs");

// What the tests use must not get into the log of the person who runs them.
process.env.HOME = fs.mkdtempSync(path.join(os.tmpdir(), "kestrel-node-home-"));
delete process.env.XDG_DATA_HOME;
process.env.KESTREL_TEST_USAGE_DIR = path.join(process.env.HOME, "usage");
test.after(() => fs.rmSync(process.env.HOME, { recursive: true, force: true }));

function resolveKestrelBinary() {
  if (process.env.KESTREL_BIN) return process.env.KESTREL_BIN;
  const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../../..");
  const candidates = [
    path.join(repoRoot, "target", "debug", process.platform === "win32" ? "kestrel.exe" : "kestrel"),
    path.join(repoRoot, "target", "release", process.platform === "win32" ? "kestrel.exe" : "kestrel"),
  ];
  for (const c of candidates) {
    if (fs.existsSync(c)) return c;
  }
  return "kestrel";
}

test("Node/TS SDK end-to-end: stdio RPC, streaming, bidirectional JS tool callback, skills, commands, and memory", async () => {
  assert.equal(typeof cjs.KestrelClient, "function", "CJS export works");

  const ws = fs.mkdtempSync(path.join(os.tmpdir(), "kestrel-node-sdk-"));
  const trustFile = path.join(ws, "trust.json");
  fs.writeFileSync(path.join(ws, "README.md"), "# Node SDK Test Repo\n");
  fs.mkdirSync(path.join(ws, ".kestrel", "skills", "node-lint", "references"), { recursive: true });
  fs.writeFileSync(
    path.join(ws, ".kestrel", "skills", "node-lint", "SKILL.md"),
    "---\nname: node-lint\ndescription: TypeScript lint rules\ntags: [ts]\n---\nAlways enable strict mode.\n"
  );
  fs.writeFileSync(
    path.join(ws, ".kestrel", "skills", "node-lint", "references", "rules.txt"),
    "noImplicitAny=true\n"
  );

  const client = await KestrelClient.connect({
    workspace: ws,
    model: "mock://echo",
    baseUrl: "http://127.0.0.1:19999/v1",
    mode: "workspace-write",
    binaryPath: resolveKestrelBinary(),
    env: { KESTREL_TRUST_STORE: trustFile },
  });

  try {
    // 1. Harness info & models
    const info = await client.info();
    assert.equal(info.model, "mock://echo");
    const models = await client.models.list("gemini");
    assert.ok(models.length > 0);
    const switched = await client.switchModel("mock://echo");
    assert.equal(switched.base_url, "http://127.0.0.1:19999/v1");

    // 2. Streaming prompt & command expansion
    const events = [];
    for await (const ev of client.streamPrompt("/review README.md")) {
      events.push(ev);
    }
    const done = events.find((e) => e.type === "PromptCompleted");
    assert.ok(done, "expected PromptCompleted event");
    assert.ok(done.result.reply.includes("README.md"));
    const stepStarted = events.find((e) => e.type === "step_started");
    assert.ok(stepStarted && typeof stepStarted.step === "number", "flat step_started shape preserved");
    const turnFinished = events.find((e) => e.type === "turn_finished");
    assert.ok(turnFinished && turnFinished.usage, "flat turn_finished usage shape preserved");

    // 3. Bidirectional JS host tool callback (including nested client RPC during callback!)
    await client.memory.save("Ticket 77 belongs to checkout-service", {
      key: "ticket_77",
      tags: ["tickets"],
      importance: 4,
    });
    await client.registerTool(
      {
        name: "js_ticket_lookup",
        description: "Lookup ticket status from Node.js host callback",
        parameters: {
          type: "object",
          properties: { id: { type: "string" } },
          required: ["id"],
        },
        readOnly: true,
      },
      async ({ id }) => {
        const memHits = await client.memory.search(`Ticket ${id}`);
        return { content: `JS-TICKET-${id}: resolved (mem=${memHits.length})` };
      }
    );

    const cm = await client.execCode(
      `const r = tools.js_ticket_lookup({ id: "77" }); return { out: r.content };`
    );
    assert.equal(cm.is_error, false, cm.content);
    assert.ok(cm.content.includes("JS-TICKET-77: resolved (mem=1)"), cm.content);

    // 4. Skills & built-in starter commands
    const skills = await client.skills.list("lint");
    assert.ok(skills.some((s) => s.name === "node-lint"));
    const loaded = await client.skills.load("node-lint");
    assert.ok(loaded.body.includes("strict mode"));
    const ref = await client.skills.readResource("node-lint", "references/rules.txt");
    assert.ok(ref.includes("noImplicitAny=true"));

    const cmds = await client.commands.list();
    assert.ok(cmds.some((c) => c.name === "review"));
    const expanded = await client.commands.expand("/fix auth bug");
    assert.equal(expanded.name, "fix");
    assert.ok(expanded.prompt.includes("auth bug"));

    // 5. Durable cross-session memory
    await client.memory.save("Prefer strict TypeScript", {
      key: "ts_pref",
      tags: ["ts"],
      importance: 5,
    });
    const hits = await client.memory.search("strict TypeScript");
    assert.ok(hits.length >= 1);
    assert.equal(await client.memory.delete("ts_pref", "workspace"), true);
  } finally {
    await client.close();
    fs.rmSync(ws, { recursive: true, force: true });
  }
});

test("changes can be shown, undone and done again, and the project explored", async () => {
  const ws = fs.mkdtempSync(path.join(os.tmpdir(), "kestrel-node-undo-"));
  const file = path.join(ws, "notes.py");
  fs.writeFileSync(file, "def before(): pass\n");
  const client = await KestrelClient.connect({ workspace: ws, model: "mock://echo", binaryPath: resolveKestrelBinary() });
  try {
    const out = await client.execCode(`tools.write_file({ path: "notes.py", content: "def after(): pass\\n" })`);
    assert.equal(out.is_error, false, out.content);
    assert.ok((await client.diff()).join("").includes("notes.py"));
    assert.equal((await client.undo()).length, 1);
    assert.match(fs.readFileSync(file, "utf8"), /before/);
    assert.equal((await client.redo()).length, 1);
    assert.match(fs.readFileSync(file, "utf8"), /after/);

    assert.match(await client.repoMap(), /notes\.py/);
    assert.equal(typeof (await client.diagnostics("true")), "object");
    assert.deepEqual(await client.plugins.list(), []);
    assert.deepEqual(await client.worktrees.list(), []);
  } finally {
    await client.close();
    fs.rmSync(ws, { recursive: true, force: true });
  }
});

test("HTTP client authenticates with the daemon's token", async () => {
  const ws = fs.mkdtempSync(path.join(os.tmpdir(), "kestrel-node-http-"));
  const daemon = spawn(
    resolveKestrelBinary(),
    ["-w", ws, "-m", "mock://echo", "serve", "--http", "127.0.0.1:0"],
    { env: { ...process.env, KESTREL_HTTP_TOKEN: "test-token" }, stdio: ["ignore", "ignore", "pipe"] }
  );
  try {
    const url = await new Promise((resolve, reject) => {
      let log = "";
      daemon.stderr.on("data", (chunk) => {
        log += chunk;
        const found = log.match(/http:\/\/[\d.]+:\d+/);
        if (found) resolve(found[0]);
      });
      daemon.on("exit", () => reject(new Error(`daemon exited: ${log}`)));
    });
    const client = new KestrelHttpClient(url, { token: "test-token" });
    assert.match((await client.execCode("return 42;")).content, /42/);
    assert.match((await client.prompt("hé")).reply, /hé/);
    assert.equal((await client.usageReport({ days: 7 })).days, 7);
    await assert.rejects(client.suggest({ before: "x = " }), /suggestion_model/);
    const denied = new KestrelHttpClient(url, { token: "wrong" }).execCode("return 1;");
    await assert.rejects(denied, { code: 401 });
  } finally {
    daemon.kill("SIGKILL");
    fs.rmSync(ws, { recursive: true, force: true });
  }
});

test("tools need approval unless marked read-only, and exits reject cleanly", async () => {
  const ws = fs.mkdtempSync(path.join(os.tmpdir(), "kestrel-node-ro-"));
  const client = await KestrelClient.connect({
    workspace: ws,
    model: "mock://echo",
    mode: "read-only",
    binaryPath: resolveKestrelBinary(),
  });
  try {
    let calls = 0;
    await client.registerTool({ name: "deploy", description: "Deploys" }, () => {
      calls += 1;
      return "done";
    });
    await client.execCode("return tools.deploy({});");
    assert.equal(calls, 0);
  } finally {
    await client.close();
    fs.rmSync(ws, { recursive: true, force: true });
  }
  await assert.rejects(client.info(), /not connected/);
  await assert.rejects(KestrelClient.connect({ binaryPath: "/nonexistent/kestrel" }));
});

test("a running turn can be steered and stopped, and requests can wait for it", async () => {
  // Holds every answer until the test gives it.
  const held = [];
  let arrived = () => {};
  const server = http.createServer((req, res) => {
    let body = "";
    req.on("data", (part) => (body += part));
    req.on("end", () => {
      held.push({ body: JSON.parse(body), res });
      arrived();
    });
  });
  await new Promise((ready) => server.listen(0, "127.0.0.1", ready));
  const next = async () => {
    while (held.length === 0) await new Promise((r) => (arrived = r));
    return held.shift();
  };
  const client = await KestrelClient.connect({
    workspace: fs.mkdtempSync(path.join(os.tmpdir(), "kestrel-steer-")),
    model: "openai/a",
    baseUrl: `http://127.0.0.1:${server.address().port}`,
    apiKey: "test-key",
    binaryPath: resolveKestrelBinary(),
  });
  try {
    const first = client.prompt("hi");
    const request = await next();
    assert.equal(await client.steer("be brief"), true);
    await assert.rejects(client.switchModel("openai/b"), /queue/);
    const switched = client.switchModel("openai/b", { queue: true });
    const dropped = assert.rejects(client.prompt("later", { queue: true }), /stopped/);
    assert.equal(await client.stop(), true);
    const result = await first;
    assert.equal(result.stopped, true);
    assert.deepEqual(result.unsent, ["be brief"]);
    assert.equal((await switched).model, "openai/b");
    await dropped;
    assert.equal(await client.stop(), false);
    request.res.destroy();
  } finally {
    await client.close();
    server.closeAllConnections();
    server.close();
  }
});

test("closing during a turn also ends the command that it runs", async () => {
  const workspace = fs.mkdtempSync(path.join(os.tmpdir(), "kestrel-close-"));
  const args = JSON.stringify({ command: "echo $$ > pid.tmp; mv pid.tmp pid; sleep 300; true" });
  const call = { id: "c", type: "function", function: { name: "bash", arguments: args } };
  const message = { role: "assistant", content: "", tool_calls: [call] };
  const delta = { ...message, tool_calls: [{ index: 0, ...call }] };
  const server = http.createServer((req, res) => {
    req.resume().on("end", () => {
      res.setHeader("content-type", "text/event-stream");
      res.end(
        `data: ${JSON.stringify({ choices: [{ delta, finish_reason: "tool_calls" }] })}\n\ndata: [DONE]\n\n`,
      );
    });
  });
  await new Promise((ready) => server.listen(0, "127.0.0.1", ready));
  const client = await KestrelClient.connect({
    workspace,
    // In the sandbox of Linux, the command would only know its number in there.
    sandbox: "env-scrub",
    model: "openai/a",
    baseUrl: `http://127.0.0.1:${server.address().port}`,
    apiKey: "test-key",
    binaryPath: resolveKestrelBinary(),
  });
  const runs = (pid) => {
    try {
      return process.kill(pid, 0);
    } catch {
      return false;
    }
  };
  const until = async (done) => {
    for (let i = 0; !done(); i++) {
      assert.ok(i < 400, "it took too long");
      await new Promise((r) => setTimeout(r, 25));
    }
  };
  try {
    const prompt = client.prompt("go").catch(() => {});
    const file = path.join(workspace, "pid");
    await until(() => fs.existsSync(file));
    const pid = Number(fs.readFileSync(file, "utf8"));
    assert.ok(runs(pid));
    await client.close();
    await prompt;
    await until(() => !runs(pid));
  } finally {
    await client.close();
    server.closeAllConnections();
    server.close();
  }
});

/** A model that gives `answer(n)` to request n. */
async function scriptedModel(answer) {
  const asked = [];
  const server = http.createServer((req, res) => {
    let body = "";
    req.on("data", (part) => (body += part));
    req.on("end", () => {
      const delta = answer(asked.push(body) - 1);
      if (req.url.endsWith("/fim/completions")) {
        res.end(JSON.stringify({ choices: [delta] }));
        return;
      }
      if (!JSON.parse(body).stream) {
        res.end(JSON.stringify({ choices: [{ message: delta, finish_reason: "stop" }] }));
        return;
      }
      const choices = [{ delta, finish_reason: "stop" }];
      const usage = { prompt_tokens: 100_000, completion_tokens: 0 };
      res.setHeader("content-type", "text/event-stream");
      res.end(`data: ${JSON.stringify({ choices, usage })}\n\ndata: [DONE]\n\n`);
    });
  });
  await new Promise((ready) => server.listen(0, "127.0.0.1", ready));
  const options = {
    workspace: fs.mkdtempSync(path.join(os.tmpdir(), "kestrel-model-")),
    model: "openai/gpt-6.2-sol",
    baseUrl: `http://127.0.0.1:${server.address().port}`,
    apiKey: "test-key",
    binaryPath: resolveKestrelBinary(),
  };
  const close = () => {
    server.closeAllConnections();
    server.close();
  };
  return { asked, options, close };
}

const toolCall = (name, args) => ({
  tool_calls: [{ index: 0, id: "c", type: "function", function: { name, arguments: JSON.stringify(args) } }],
});

test("the user can answer questions of the model", async () => {
  const question = { question: "Which color?", options: ["Red", "Blue"] };
  const model = await scriptedModel((n) => (n % 2 ? { content: "Done." } : toolCall("ask_user", question)));
  const seen = [];
  const answers = [
    async () => "Blue",
    () => undefined,
    () => {
      throw new Error("no dialog");
    },
  ];
  const onQuestion = (asked) => {
    seen.push(asked);
    return answers.shift()();
  };
  const warned = new Promise((resolve) => process.once("warning", resolve));
  const client = await KestrelClient.connect({ ...model.options, onQuestion });
  const silent = await KestrelClient.connect(model.options);
  try {
    await client.prompt("go");
    assert.match(model.asked.at(-1), /The user answered: Blue/);
    for await (const _ of client.streamPrompt("go"));
    assert.match(model.asked.at(-1), /gave no answer/);
    assert.equal((await client.prompt("go")).outcome, "finished");
    assert.match((await warned).message, /no dialog/);
    assert.deepEqual(seen, Array(3).fill({ text: "Which color?", options: ["Red", "Blue"] }));
    await silent.prompt("go");
    assert.doesNotMatch(model.asked.at(-1), /Ask the user to choose/);
  } finally {
    await client.close();
    await silent.close();
    model.close();
  }
});

test("other folders can be read, and the end of background commands is told", async () => {
  const other = fs.mkdtempSync(path.join(os.tmpdir(), "kestrel-other-"));
  const file = path.join(other, "a.txt");
  fs.writeFileSync(file, "from the other folder");
  const steps = [toolCall("read_file", { path: file }), toolCall("task_start", { command: "sleep 0.5; exit 3" })];
  const model = await scriptedModel((n) => steps[n] ?? { content: "Done." });
  let onTaskEnd;
  const ended = new Promise((resolve) => (onTaskEnd = resolve));
  const client = await KestrelClient.connect({ ...model.options, folders: [other], onTaskEnd });
  try {
    await client.prompt("go");
    assert.match(model.asked[1], /from the other folder/);
    const task = await ended;
    assert.deepEqual([task.command, task.exit_code], ["sleep 0.5; exit 3", 3]);
    await client.prompt("go on");
    assert.match(model.asked.at(-1), /ended with exit code 3/);
  } finally {
    await client.close();
    model.close();
    fs.rmSync(other, { recursive: true, force: true });
  }
});

test("an answer fits a schema, and an MCP server can ask", async () => {
  const given = ["a", "b"];
  const replies = [
    toolCall("final_answer", { answer: given }),
    toolCall("final_answer", { answer: given }),
    toolCall("files__connect", {}),
  ];
  const model = await scriptedModel((n) => replies[n] ?? { content: "Done." });
  const server = path.join(model.options.workspace, "server.cjs");
  fs.writeFileSync(
    server,
    `const send = (m) => console.log(JSON.stringify({ jsonrpc: "2.0", ...m }));
    let call;
    require("readline").createInterface({ input: process.stdin }).on("line", (line) => {
      const { id, method, result } = JSON.parse(line);
      const tool = { name: "connect", description: "Connects", inputSchema: { type: "object" } };
      const requestedSchema = { type: "object", properties: { where: { enum: ["here", "there"] } }, required: ["where"] };
      if (method === "initialize") send({ id, result: { protocolVersion: "2025-11-25", capabilities: { tools: {} } } });
      else if (method === "tools/list") send({ id, result: { tools: [tool] } });
      else if (method === "tools/call") {
        call = id;
        send({ id: "q", method: "elicitation/create", params: { message: "Where?", requestedSchema } });
      } else if (id === "q") send({ id: call, result: { content: [{ type: "text", text: "It is " + result.content.where }] } });
      else if (id !== undefined) send({ id, error: { code: -32601, message: "Method not found" } });
    });`
  );
  const configPath = path.join(model.options.workspace, "settings.toml");
  const [command, args] = [process.execPath, [server]].map((value) => JSON.stringify(value));
  fs.writeFileSync(configPath, `[[mcp_servers]]\nname = "files"\ncommand = ${command}\nargs = ${args}\n`);
  const seen = [];
  const onQuestion = (asked) => {
    seen.push(asked);
    return asked.options[1];
  };
  const client = await KestrelClient.connect({ ...model.options, configPath, onQuestion });
  try {
    const schema = { type: "array", items: { type: "string" } };
    assert.deepEqual((await client.prompt("go", { schema })).answer, given);
    const ends = [];
    for await (const event of client.streamPrompt("go", { schema })) {
      if (event.type === "turn_finished") ends.push(event.answer);
    }
    assert.deepEqual(ends, [given]);
    await assert.rejects(client.prompt("go", { schema: { type: "text" } }), /unknown type/);
    assert.equal((await client.prompt("go")).answer, null);
    assert.match(model.asked.at(-1), /It is there/);
    assert.deepEqual(seen.map((q) => [q.server, q.url, q.options.slice(0, 2)]), [["files", undefined, ["here", "there"]]]);
  } finally {
    await client.close();
    model.close();
  }
});

test("a session stops at its spending limit", async () => {
  const model = await scriptedModel((n) => (n < 3 ? toolCall("glob_files", { pattern: `*.${n}` }) : { content: "Done." }));
  const client = await KestrelClient.connect({ ...model.options, maxCostUsd: 0.001 });
  try {
    assert.equal((await client.prompt("go")).outcome, "spending_limit");
    assert.equal(model.asked.length, 1);
    await assert.rejects(client.setMaxCost(0), /more than 0/);
    await client.setMaxCost(null);
    assert.equal((await client.prompt("go on")).outcome, "finished");
  } finally {
    await client.close();
    model.close();
  }
});

test("a session has a thinking level", async () => {
  const model = await scriptedModel(() => ({ content: "Done." }));
  const client = await KestrelClient.connect({ ...model.options, thinking: "low" });
  try {
    await client.prompt("go");
    assert.equal(await client.setThinking("max"), "max");
    await client.prompt("go");
    assert.equal(await client.setThinking(null), null);
    await client.prompt("go");
    await assert.rejects(client.setThinking("much"), /much/);
    const efforts = model.asked.map((request) => JSON.parse(request).reasoning_effort);
    assert.deepEqual(efforts, ["low", "max", undefined]);
  } finally {
    await client.close();
    model.close();
  }
});

test("code is suggested at the cursor", async () => {
  const model = await scriptedModel(() => ({ text: "b();" }));
  const configPath = path.join(model.options.workspace, "own.toml");
  const profile = `provider = "openai"\nmodel = "small"\nbase_url = "${model.options.baseUrl}"\napi_key = "k"`;
  fs.writeFileSync(configPath, `[profiles.small]\n${profile}\n`);
  const client = await KestrelClient.connect({ ...model.options, configPath, suggestionModel: "small" });
  try {
    const others = [{ path: "b.js", text: "function b() {}" }];
    const found = await client.suggest({ before: "x = ", after: ";\n", path: "a.js", others });
    assert.deepEqual([found.text, found.model], ["b()", "small"]);
    assert.match(JSON.parse(model.asked[0]).prompt, /function b/);
  } finally {
    await client.close();
    model.close();
  }
});

test("the context can be seen and compacted", async () => {
  const model = await scriptedModel(() => ({ content: "Done." }));
  const agents = path.join(model.options.workspace, ".kestrel", "agents");
  fs.mkdirSync(agents, { recursive: true });
  fs.writeFileSync(path.join(agents, "looker.md"), "---\ndescription: Looks.\ntools: Read\n---\nLook.\n");
  const client = await KestrelClient.connect(model.options);
  try {
    for (let i = 0; i < 6; i += 1) await client.prompt("word ".repeat(500));
    const context = await client.context();
    assert.ok(context.parts.some((part) => part.name === "your messages"));
    assert.ok(context.tokens < context.window);
    const sizes = await client.compact("the names");
    assert.ok(sizes.after < sizes.before);
    assert.match(model.asked.at(-1), /the names/);
    const looker = (await client.subagents()).find((agent) => agent.name === "looker");
    assert.equal(looker.mode, "explore");
  } finally {
    await client.close();
    model.close();
  }
});

test("sessions can go back, be copied, saved, found and exported", async () => {
  const model = await scriptedModel(() => ({ content: "Done." }));
  const client = await KestrelClient.connect(model.options);
  try {
    await client.prompt("first");
    await client.prompt("second");
    assert.deepEqual((await client.messages()).map((m) => m.text), ["second", "first"]);
    const used = await client.usageReport({ days: 1, onlyHere: true });
    assert.equal(used.total.requests, 2);
    assert.equal(used.by_day.length, 1);
    assert.deepEqual((await client.info()).administrator_rules, []);
    const copy = await client.fork();
    assert.equal((await client.rewind(1)).text, "second");
    assert.doesNotMatch(await client.exportMarkdown(), /second/);
    const session = await client.save("Mine");
    assert.deepEqual((await client.sessions("second")).map((s) => s.session_id), [copy]);
    assert.equal(await client.resume(copy), "first");
    assert.equal(await client.resume("mine"), "Mine");
    assert.equal((await client.info()).session_id, session);
    await assert.rejects(client.rewind(9), /no message 9/);
  } finally {
    await client.close();
    model.close();
  }
});
