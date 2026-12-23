# `@kestrel-code/sdk` — Official Node.js / TypeScript / JavaScript SDK

Zero-dependency TypeScript/JavaScript SDK for [Kestrel](https://github.com/adeyemiadekunle/kestrel) (`Node.js >= 18`, ESM & CommonJS).

## Install

```bash
git clone https://github.com/adeyemiadekunle/kestrel
npm install ./kestrel/sdks/node
```

Requires the `kestrel` CLI binary on your `PATH` (or pass `binaryPath`).

## Quick Start

```ts
import { KestrelClient } from "@kestrel-code/sdk";

const client = await KestrelClient.connect({
  workspace: ".",
  model: "gemini/gemini-3.5-flash",
  executionMode: "code",
});

// Register a native JS/TS tool callable by the LLM & inside Code Mode!
await client.registerTool(
  {
    name: "ticket_lookup",
    description: "Look up an internal ticket status by ID",
    parameters: {
      type: "object",
      properties: { id: { type: "string" } },
      required: ["id"],
    },
    readOnly: true, // changes nothing, so it runs without approval (default: false)
  },
  async ({ id }) => ({ content: `TICKET-${id}: open` })
);

// Stream live harness events
for await (const ev of client.streamPrompt("Inspect Cargo.toml and summarize the workspace")) {
  console.log(ev);
}

// Run Code Mode directly
const out = await client.execCode(`return tools.ticket_lookup({ id: "42" });`);
console.log(out.content);

await client.close();
```

## Steer, stop and queue

```ts
const running = client.prompt("Refactor the parser");
await client.steer("Leave the tests alone"); // the model sees it at its next step
const switched = client.switchModel("openai/gpt-6.2-sol", { queue: true }); // waits for the turn to end
await client.stop(); // ends the turn
console.log((await running).stopped, (await switched).model);
```

`client.prompt(text, { queue: true })` also waits for the running turn, and is dropped if that turn is stopped. Do not queue from inside a host tool: the turn waits for the tool, so neither would end.

## HTTP daemon

`kestrel serve --http` requires a bearer token. It prints one at startup unless `KESTREL_HTTP_TOKEN` is set, which this client also reads:

```ts
import { KestrelHttpClient } from "@kestrel-code/sdk";

const client = new KestrelHttpClient("http://127.0.0.1:7788", { token: "..." });
console.log((await client.prompt("Check diagnostics")).reply);
```
