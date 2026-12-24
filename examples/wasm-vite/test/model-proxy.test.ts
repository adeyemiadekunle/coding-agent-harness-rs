import assert from "node:assert/strict";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { request } from "node:http";
import { after, before, test } from "node:test";
import { handle } from "../model-proxy.ts";
import { readEvents } from "../src/models.ts";

const server = createServer((req, res) => void handle(req, res, { NVIDIA_API_KEY: "test-key" }));
let port = 0;
before(async () => {
  await new Promise<void>((done) => server.listen(0, "127.0.0.1", done));
  port = (server.address() as AddressInfo).port;
});
after(() => server.close());

function send(method: string, path: string, headers: Record<string, string> = {}) {
  return new Promise<{ status?: number; body: string }>((resolve, reject) => {
    const req = request({ port, host: "127.0.0.1", method, path, headers }, (res) => {
      let body = "";
      res.on("data", (chunk) => (body += chunk)).on("end", () => resolve({ status: res.statusCode, body }));
    });
    req.on("error", reject).end();
  });
}

test("the page learns which providers are ready, and never sees a key", async () => {
  const { status, body } = await send("GET", "/api/providers");
  assert.equal(status, 200);
  assert.deepEqual(JSON.parse(body), ["nvidia", "ollama"]);
});

test("other websites cannot use the keys", async () => {
  const path = "/api/nvidia/chat/completions";
  assert.equal((await send("POST", path, { origin: "https://evil.example" })).status, 403);
  assert.equal((await send("POST", path)).status, 403);
  assert.equal((await send("GET", "/api/providers", { host: "evil.example" })).status, 403);
});

test("only the chat address of a known provider with a key is reachable", async () => {
  const origin = `http://127.0.0.1:${port}`;
  assert.equal((await send("POST", "/api/nvidia/files", { origin })).status, 404);
  assert.equal((await send("POST", "/api/constructor/chat/completions", { origin })).status, 404);
  assert.equal((await send("POST", "/api/openai/chat/completions", { origin })).status, 401);
});

test("a streamed reply is read across uneven pieces", async () => {
  const raw = `data: {"choices":[{"delta":{"content":"é"}}]}\r\n\r\ndata: {"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":1}}\n\ndata: [DONE]\n`;
  const bytes = new TextEncoder().encode(raw);
  const body = new ReadableStream<Uint8Array>({
    start(controller) {
      for (const byte of bytes) controller.enqueue(new Uint8Array([byte]));
      controller.close();
    },
  });
  const deltas = [];
  for await (const delta of readEvents(body)) deltas.push(delta);
  assert.equal(deltas[0].text, "é");
  assert.deepEqual(deltas[1].tokens, { input: 3, output: 1 });
});
