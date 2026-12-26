import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { test } from "node:test";
import type { WasmHarness } from "@kestrel-code/wasm";
import { Agent, type Listener } from "../src/agent.ts";
import { demoModel } from "../src/demo-model.ts";
import type { Delta, Model, ModelRequest } from "../src/models.ts";
import { PROJECT } from "../src/project.ts";
import { compare, Workspace } from "../src/workspace.ts";

// KESTREL_WASM can name the folder of a package built from this checkout.
const entry = createRequire(import.meta.url).resolve("@kestrel-code/wasm/kestrel_wasm_bg.wasm");
const folder = process.env.KESTREL_WASM ?? entry.replace(/\/[^/]+$/, "");
const wasm: typeof import("@kestrel-code/wasm") = await import(`${folder}/kestrel_wasm.js`);
wasm.initSync({ module: readFileSync(`${folder}/kestrel_wasm_bg.wasm`) });

function setUp() {
  const kestrel: WasmHarness = new wasm.WasmHarness();
  const workspace = new Workspace(PROJECT);
  const seen: string[] = [];
  const on: Listener = {
    text: (delta) => seen.push(delta),
    thinking: () => {},
    toolStart: (call) => seen.push(`[${call.name}]`),
    toolEnd: (result) => seen.push(result.is_error ? "[error]" : "[ok]"),
    ask: async () => "",
  };
  return { agent: new Agent(kestrel, workspace), workspace, seen, on, signal: new AbortController().signal };
}

/** Sends the given replies one after another, in small pieces, and keeps what it was asked. */
function replies(...texts: string[]): { model: Model; asked: ModelRequest[] } {
  const asked: ModelRequest[] = [];
  const model: Model = async function* (request): AsyncIterable<Delta> {
    asked.push(request);
    for (const text of (texts.shift() ?? "").match(/[^]{1,7}/g) ?? []) yield { text };
  };
  return { model, asked };
}
const call = (name: string, args: object) => `<tool_call>${JSON.stringify({ name, arguments: args })}</tool_call>`;

test("the demo model fixes the test, and undo brings the bug back", async () => {
  const { agent, workspace, seen, on, signal } = setUp();
  assert.equal((await workspace.run("./test.sh")).is_error, true);
  await agent.run("Fix the failing test", "demo", demoModel, on, signal);
  assert.equal((await workspace.run("./test.sh")).is_error, false);
  const text = seen.join("");
  assert.match(text, /\[bash\]\[error\].*\[read_file\]\[ok\].*\[edit_file\]\[ok\].*\[bash\]\[ok\]Fixed/s);
  assert.doesNotMatch(text, /tool_call|<think>/);
  assert.equal(await agent.undo(), true);
  assert.equal((await workspace.run("./test.sh")).is_error, true);
});

test("the conversation goes back to a message, with the files", async () => {
  const { agent, workspace, on, signal } = setUp();
  const before = await workspace.files();
  const write = (content: string) => call("write_file", { path: "new.txt", content });
  const { model, asked } = replies(write("one"), "First.", write("two"), "Second. ``` ends", "Third.");
  for (const prompt of ["go", "and more"]) await agent.run(prompt, "demo", model, on, signal);
  assert.deepEqual(agent.prompts, ["and more", "go"]);
  assert.match(agent.markdown(), /^# go\n\n## You\n\ngo\n\n## Kestrel\n\nUsed write_file:.*Second\. ``` ends\n$/s);
  assert.equal(await agent.rewind(3), undefined);
  assert.equal(await agent.rewind(1), "and more");
  assert.equal((await workspace.files()).get("new.txt"), "one");
  assert.doesNotMatch(agent.markdown(), /Second/);
  await agent.run("other", "demo", model, on, signal);
  assert.doesNotMatch(JSON.stringify(asked.at(-1)), /and more/);
  await agent.rewind(2);
  assert.deepEqual(compare(before, await workspace.files()), []);
});

test("the demo model finds TODOs with a script", async () => {
  const { agent, seen, on, signal } = setUp();
  await agent.run("Find every TODO", "demo", demoModel, on, signal);
  assert.match(seen.join(""), /\[code_execute\]\[ok\]Those are all/);
  const { content } = await agent.script(`return search_tools("find lines", 1)[0].name`);
  assert.equal(content, "grep_search");
});

test("a script that fails leaves no changes behind", async () => {
  const { agent, workspace } = setUp();
  const before = await workspace.files();
  const write = `tools.write_file({ path: "new.txt", content: "x" });`;
  assert.equal((await agent.script(`${write} assert(false, "no");`)).is_error, true);
  assert.deepEqual(compare(before, await workspace.files()), []);
  assert.equal((await agent.script(write)).is_error, false);
  assert.deepEqual(compare(before, await workspace.files()).map((c) => c.path), ["new.txt"]);
});

test("the model gets the tools, and the result of each call", async () => {
  const { agent, on, signal } = setUp();
  const { model, asked } = replies(call("read_file", { path: "../secret" }) + call("bash", { command: "echo hi" }), "Done.");
  await agent.run("Go", "openai/gpt-6.2-sol", model, on, signal);
  assert.match(String(asked[0].messages[0].content), /<tool name="code_execute">/);
  const results = asked[1].messages.slice(-2).map((m) => m.content).join("\n");
  assert.match(results, /status="error"[^]*outside the project[^]*status="ok"[^]*hi/);
});

test("a provider's own tool calls arrive in pieces and go back in its format", async () => {
  const { agent, workspace, on, signal } = setUp();
  const asked: ModelRequest[] = [];
  const model: Model = async function* (request) {
    asked.push(request);
    if (asked.length > 1) return yield { text: "Done." };
    yield { toolCalls: [{ index: 0, id: "a", name: "write_file", signature: "sig", arguments: '{"path":"a.txt",' }] };
    yield { toolCalls: [{ index: 0, arguments: '"content":"hi"}' }] };
    yield { toolCalls: [{ index: 1, id: "b", name: "read_file", arguments: '{"path":' }] };
  };
  await agent.run("Go", "gemini/gemini-4-neon", model, on, signal);
  assert.equal((await workspace.files()).get("a.txt"), "hi");
  assert.equal(asked[0].tools?.length, 8);
  const [calls, first, second] = asked[1].messages.slice(-3) as any[];
  assert.equal(calls.tool_calls[0].extra_content.google.thought_signature, "sig");
  assert.deepEqual([first.role, first.tool_call_id], ["tool", calls.tool_calls[0].id]);
  assert.equal(second.tool_call_id, calls.tool_calls[1].id);
  assert.match(second.content, /not valid JSON/);
});

test("after a stop, the next message still works", async () => {
  const { agent, on } = setUp();
  const stop = new AbortController();
  const stopping: Listener = { ...on, toolStart: () => stop.abort() };
  const first = replies(call("bash", { command: "echo 1" }) + call("bash", { command: "echo 2" }));
  await assert.rejects(agent.run("Go", "demo", first.model, stopping, stop.signal));
  const second = replies("Fine.");
  await agent.run("And now?", "demo", second.model, on, new AbortController().signal);
  assert.match(second.asked[0].messages.map((m) => m.content).join("\n"), /stopped the turn[^]*And now\?/);
});

test("a question holds the first edit back once", async () => {
  const edit = call("write_file", { path: "a.txt", content: "new" });
  for (const [prompt, sent, edited] of [
    ["Why is a.txt missing?", [edit, "Because"], false],
    ["Can you add a.txt?", [edit, edit, "Done"], true],
    ["Is a.txt there?", [edit + call("bash", { command: "touch a.txt" }), "No"], false],
    ["Add a.txt from x.com/?q=1", [edit, "Done"], true],
  ] as const) {
    const { agent, workspace, on, signal } = setUp();
    const { model, asked } = replies(...sent);
    await agent.run(prompt, "demo", model, on, signal);
    assert.equal(asked.length, sent.length, prompt);
    assert.equal(!(await workspace.run("cat a.txt")).is_error, edited, prompt);
  }
});

test("the model can ask the user to decide", async () => {
  const { agent, seen, on, signal } = setUp();
  const answers = ["Keep both", ""];
  const asking: Listener = {
    ...on,
    ask: async (question, options) => {
      seen.push(`${question} ${options.join("/")}`);
      return answers.shift() ?? "";
    },
  };
  const ask = (...options: string[]) => call("ask_user", { question: "Which one?", options });
  const { model, asked } = replies(ask("Old", "New", "New") + ask("A", "B") + ask("Only one"), "Done.");
  await agent.run("Go", "demo", model, asking, signal);
  assert.match(seen.join(""), /Which one\? Old\/New\[ok\]/);
  const results = asked[1].messages.slice(-3).map((m) => m.content).join("\n");
  assert.match(results, /answered: Keep both[^]*gave no answer[^]*2 to 6 different options/);
});

test("the agent stops when the replies have cost as much as they may", async () => {
  const { agent, on, signal } = setUp();
  let asked = 0;
  const model: Model = async function* () {
    asked++;
    yield { text: call("bash", { command: "true" }), tokens: { input: 1, output: 1, cost: 0.2 } };
  };
  agent.maxCost = 0.5;
  await assert.rejects(agent.run("Go", "demo", model, on, signal), /limit of \$0\.5/);
  assert.equal(asked, 3);
  agent.maxCost = 0.7;
  await assert.rejects(agent.run("Go on", "demo", model, on, signal), /limit of \$0\.7/);
  assert.equal(asked, 4);
});
