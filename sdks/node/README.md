# `@kestrel-code/sdk` — Official Node.js / TypeScript / JavaScript SDK

Zero-dependency TypeScript/JavaScript SDK for [Kestrel](https://github.com/adeyemiadekunle/kestrel) (`Node.js >= 18`, ESM & CommonJS).

## Install

```bash
npm install @kestrel-code/sdk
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
    readOnly: true,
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
