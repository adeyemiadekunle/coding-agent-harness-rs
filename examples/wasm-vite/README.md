# Kestrel in the browser

A coding agent in a web page, made with [Vite](https://vite.dev) and [`@kestrel-code/wasm`](https://www.npmjs.com/package/@kestrel-code/wasm). Its files and shell are in the page's memory, so nothing touches your computer.

```bash
npm install
npm run dev
```

Then open http://localhost:5199. You need Node.js 22.18 or newer.

## Models

Put a key in `.env` in this repository's main folder and start Vite. With `NVIDIA_API_KEY=…`, which is free from [build.nvidia.com](https://build.nvidia.com), the page starts with NVIDIA's Nemotron. `/models` lists what else you can use, and `/model <name>` chooses one. Ollama needs no key.

Without a key, the page uses a **demo model**. Its replies are written in advance for two tasks, but the tool calls really run.

Vite adds the key to each request, so the page never gets it, and only answers this page on this computer. If you put the built page on a website, it only has the demo model: real ones need a server of your own that does what [model-proxy.ts](model-proxy.ts) does, and that checks who may use it. Read the provider's terms first: NVIDIA's free keys are only for your own testing, not for visitors.

## What Kestrel does here

| In [src/agent.ts](src/agent.ts) | |
|---|---|
| `normalize_request` | Fits the conversation and the tools to the model |
| `stream_filter_push` | Separates text, thinking and tool calls while a reply arrives |
| `extract_xml` | Finds the tool calls in a finished reply |
| `execute_code` | Runs the model's scripts, which can only call the file tools |
| `list_models`, `inspect_model` | Know the models and their limits |

The agent's loop, the tools and the page are part of this example. The shell is [just-bash](https://justbash.dev).

With `@kestrel-code/wasm` 0.8.0, text the model writes around its tool calls appears when the reply is finished, not word by word. Later versions show it as it arrives. To use the version in this checkout, run `./scripts/build-wasm-npm.sh` in the main folder (it needs `wasm-pack`) and restart Vite.

## Test

```bash
npm test
npm run build
```
