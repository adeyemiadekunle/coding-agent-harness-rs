import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { createRequire } from "node:module";
import { KestrelClient } from "../src/index.mjs";

const require = createRequire(import.meta.url);
const cjs = require("../src/index.cjs");

function resolveKestrelBinary() {
  if (process.env.KESTREL_BIN) return process.env.KESTREL_BIN;
  const repoRoot = path.resolve(import.meta.dirname, "../../..");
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
    executionMode: "code",
    binaryPath: resolveKestrelBinary(),
    env: { KESTREL_TRUST_STORE: trustFile },
  });

  try {
    // 1. Harness info & models
    const info = await client.info();
    assert.equal(info.model, "mock://echo");
    assert.equal(info.execution_mode, "code");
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
