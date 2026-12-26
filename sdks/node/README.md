# `@kestrel-code/sdk` — Official Node.js / TypeScript / JavaScript SDK

Zero-dependency TypeScript/JavaScript SDK for [Kestrel](https://github.com/adeyemiadekunle/kestrel) (`Node.js >= 18`, ESM & CommonJS).

## Install

```bash
npm install @kestrel-code/sdk
```

Requires the [`kestrel` program](https://github.com/adeyemiadekunle/kestrel#install) on your `PATH` (or pass `binaryPath`).

## Quick Start

```ts
import { KestrelClient } from "@kestrel-code/sdk";

const client = await KestrelClient.connect({
  workspace: ".",
  model: "gemini/gemini-4-neon",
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

## Questions and a spending limit

These need Kestrel 0.10.0. With `onQuestion`, the model can ask the user something while it works, such as which of two behaviours they want:

```ts
const client = await KestrelClient.connect({
  workspace: ".",
  maxCostUsd: 2,
  // Return one of the options, other words, or nothing for no answer. It can be async.
  onQuestion: async ({ text, options }) => showDialog(text, options),
});

const { outcome } = await client.prompt("Add a dark mode");
if (outcome === "spending_limit") {
  await client.setMaxCost(5); // for the whole session; null removes the limit
  await client.prompt("Go on");
}
```

`showDialog` stands for your own code. The turn waits for the answer as long as it takes. Without `onQuestion`, the model decides by itself.

MCP servers can ask too. The question then has the name of the `server`. With a `url`, it wants the user to open that page: open it only if they choose the first option, and return that option.

`outcome` is `finished`, `step_limit`, `spending_limit`, `checks_failed` or `stopped`. Costs are estimated from list prices.

## Answers as JSON

With a JSON Schema, the result has an `answer` that fits it. This needs Kestrel 0.10.0:

```ts
const schema = {
  type: "object",
  properties: { risk: { enum: ["low", "medium", "high"] } },
  required: ["risk"],
};
const { answer } = await client.prompt("How risky are my changes?", { schema });
```

`answer` is null if there is none, for example because the turn was stopped. `streamPrompt` takes `schema` too, and gives the `answer` in the event `turn_finished`. So does `prompt` of the HTTP client.

## How much the model thinks

This needs Kestrel 0.10.0. The option `thinking` takes `"low"`, `"medium"`, `"high"`, `"xhigh"` or `"max"`. `await client.setThinking("low")` changes it between prompts and returns the level that the model really gets, as not every model has all of them. `null` goes back to the settings of the user.

## Go back, and keep sessions

These need Kestrel 0.10.0:

```ts
await client.prompt("Add a dark mode");
const { text } = await client.rewind(1); // before the last message, with the files
await client.compact("the API design"); // summarizes older messages, and keeps what you name (from 0.11.0 on)
(await client.context()).parts; // what fills the context (from 0.11.0 on)
const copy = await client.fork(); // saves the conversation as it is now, and returns the ID of the copy
await client.save("dark mode"); // Kestrel saves a session only if you ask for it

await client.sessions("dark"); // the saved ones in which this was said; without words, all of them
await client.resume("dark mode"); // by ID or name, also in another program
console.log(await client.exportMarkdown()); // the conversation as a document
```

`client.messages()` lists the messages you can go back to. `rewind(1, { keepFiles: true })` leaves the files as they are.

## What it has used and cost

This needs Kestrel 0.10.0. `client.usageReport({ days: 7 })` adds up what Kestrel has used on this computer, by model, project and day, with your own programs. `onlyHere: true` leaves the other projects out:

```ts
for (const row of (await client.usageReport()).by_model) {
  console.log(row.name, row.requests, row.cost_usd);
}
```

If an administrator has set rules for the computer, they hold for your program too, and `(await client.info()).administrator_rules` lists them.

From version 0.11.0 on, Kestrel can [report its work](https://github.com/adeyemiadekunle/kestrel#reports-for-your-company) to the OpenTelemetry collector of your company, without anything of the conversations. This is a setting, so your program does not change. `(await client.info()).reports_to` is the address, or `null`.

## Several folders, and background commands

These need Kestrel 0.11.0. `folders` lets the model work in other folders too, with the same permissions as in the workspace. `onTaskEnd` is called when a background command of the model has ended by itself, which can be long after the prompt:

```ts
const client = await KestrelClient.connect({
  workspace: ".",
  folders: ["../api"],
  onTaskEnd: ({ command, exit_code }) => console.log(command, exit_code), // null if a signal ended it
});
```

The model hears of it with the next prompt. Over HTTP, start the daemon with `--add-dir ../api`. It cannot tell you when a command ends.

## Suggest code at a cursor

This needs Kestrel 0.11.0, for an editor or a tool of your own:

```ts
const client = await KestrelClient.connect({ workspace: ".", suggestionModel: "deepseek/deepseek-flash" });
const others = [{ path: "item.js", text: "export class Item {}" }];
const found = await client.suggest({ before: "const total = ", after: ";\n", path: "cart.js", others });
console.log(found.text, found.cost_usd); // the text is null if there is nothing to add
```

It works during a prompt too, and is no part of the conversation. Without `suggestionModel`, the one in the settings counts.

## HTTP daemon

`kestrel serve --http` requires a bearer token. It prints one at startup unless `KESTREL_HTTP_TOKEN` is set, which this client also reads:

```ts
import { KestrelHttpClient } from "@kestrel-code/sdk";

const client = new KestrelHttpClient("http://127.0.0.1:7788", { token: "..." });
console.log((await client.prompt("Check diagnostics")).reply);
```

Set a spending limit when you start it: `kestrel --max-cost 2 serve --http 127.0.0.1:7788`. The model cannot ask questions over HTTP.
