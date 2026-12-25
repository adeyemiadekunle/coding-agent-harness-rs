import assert from "node:assert/strict";
import { beforeEach, test } from "node:test";
import * as openRouter from "../src/openrouter.ts";

// The parts of a browser that the module uses.
const page = { origin: "https://demo.example", pathname: "/kestrel/", search: "" };
let sent: { url: string; body: any; key: string | null }[] = [];
let answer: () => Response;
const stored = new Map<string, string>();
Object.assign(globalThis, {
  location: page,
  history: { replaceState: () => (page.search = "") },
  fetch: async (url: string, init: RequestInit = {}) => {
    sent.push({
      url,
      body: init.body ? JSON.parse(String(init.body)) : undefined,
      key: new Headers(init.headers).get("authorization"),
    });
    return answer();
  },
});
Object.defineProperty(globalThis, "sessionStorage", {
  value: {
    getItem: (name: string) => stored.get(name) ?? null,
    setItem: (name: string, value: string) => void stored.set(name, value),
    removeItem: (name: string) => void stored.delete(name),
  },
});
beforeEach(() => {
  sent = [];
  page.search = "";
  stored.clear();
});

test("the sign-in address has the hash of the secret, and not the secret", async () => {
  // The example of RFC 7636.
  const verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
  const url = new URL(await openRouter.signInUrl(verifier, "https://demo.example/kestrel/"));
  assert.equal(url.searchParams.get("code_challenge"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
  assert.equal(url.searchParams.get("callback_url"), "https://demo.example/kestrel/");
  assert.ok(!url.href.includes(verifier));
});

test("coming back from OpenRouter gives a key, and clears the address", async () => {
  stored.set("openrouter-verifier", "secret");
  page.search = "?code=abc";
  answer = () => Response.json({ key: "sk-or-test" });
  assert.equal(await openRouter.finishSignIn(), true);
  assert.deepEqual(sent[0].body, { code: "abc", code_verifier: "secret", code_challenge_method: "S256" });
  assert.equal(openRouter.savedKey(), "sk-or-test");
  assert.equal(page.search, "");
  assert.equal(stored.has("openrouter-verifier"), false);
});

test("a code that this tab did not ask for is ignored", async () => {
  page.search = "?code=abc";
  assert.equal(await openRouter.finishSignIn(), false);
  assert.deepEqual([sent.length, page.search], [0, ""]);
});

test("a pasted key is only kept if OpenRouter knows it", async () => {
  answer = () => new Response("", { status: 401 });
  await assert.rejects(openRouter.useKey("wrong"), /does not know this key/);
  assert.equal(openRouter.savedKey(), "");
  answer = () => Response.json({ data: {} });
  await openRouter.useKey("right");
  assert.equal(openRouter.savedKey(), "right");
});

test("requests go to OpenRouter with the key and its name for the model", async () => {
  answer = () => new Response('data: {"choices":[{"delta":{"content":"Hi"}}]}\n\n: OPENROUTER PROCESSING\n\ndata: [DONE]\n');
  for (const [name, id] of [
    [openRouter.FREE_MODEL, "nvidia/nemotron-3.5-super-vl:free"],
    ["openrouter/openrouter/free", "openrouter/free"],
  ]) {
    const texts = [];
    const model = openRouter.openRouterModel(name, "sk-or-test");
    for await (const { text } of model({ messages: [] }, new AbortController().signal)) texts.push(text);
    assert.deepEqual(texts, ["Hi"]);
    const { url, key, body } = sent.at(-1)!;
    assert.deepEqual([url, key, body.model], ["https://openrouter.ai/api/v1/chat/completions", "Bearer sk-or-test", id]);
  }
});

test("a thinking level goes to OpenRouter in its own words", async () => {
  answer = () => new Response("data: [DONE]\n");
  const model = openRouter.openRouterModel(openRouter.FREE_MODEL, "sk-or-test");
  for (const thinking of ["high", undefined] as const) {
    for await (const _ of model({ messages: [], thinking }, new AbortController().signal));
    assert.deepEqual(sent.at(-1)!.body.reasoning, thinking && { effort: thinking });
  }
});

test("only free models that can call tools are listed", async () => {
  const model = (id: string, price: string, tools: boolean) => ({
    id,
    pricing: { prompt: price, completion: price },
    supported_parameters: tools ? ["tools"] : [],
  });
  answer = () => Response.json({ data: [model("a/free", "0", true), model("b/paid", "0.1", true), model("c/no-tools", "0", false)] });
  assert.deepEqual(await openRouter.freeModels(), ["openrouter/a/free"]);
});
