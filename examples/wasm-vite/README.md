# Kestrel's website

The website of Kestrel, with a coding agent in the page that visitors can try. It is made with [Vite](https://vite.dev) and [`@kestrel-code/wasm`](https://www.npmjs.com/package/@kestrel-code/wasm). Its files and shell are in the page's memory, so nothing touches your computer.

```bash
npm install
npm run dev
```

Then open http://localhost:5199. You need Node.js 22.18 or newer.

## Models

Put a key in `.env` in this repository's main folder and start Vite. With `NVIDIA_API_KEY=…`, which is free from [build.nvidia.com](https://build.nvidia.com), the page starts with NVIDIA's Nemotron. `/models` lists what else you can use, and `/model <name>` chooses one. Ollama needs no key.

Without a key, the page uses a **demo model**. Its replies are written in advance for two tasks, but the tool calls really run.

Vite adds these keys to each request, so the page never gets them, and only answers this page on this computer.

### On a website

`npm run build` makes a page that needs no server. [pages.yml](../../.github/workflows/pages.yml) puts it on GitHub Pages when a change to it reaches `main`. Visitors choose **use your key** and sign in with [OpenRouter](https://openrouter.ai), which has free models, or paste a key from there. The key stays in their tab until they close it, and is only sent to OpenRouter. An account that never paid gets 50 free requests a day, and a task takes about ten.

Do not share a key of your own with visitors. They would use up your credit, and some terms forbid it: NVIDIA's free keys are only for your own testing.

### The other pages

[index.html](index.html) is the start page. The build adds the drawing, the size and start time from [release.json](release.json), and the news of the last release from `CHANGELOG.md`.

[site](site) makes the instructions, MCP, code, changelog and privacy pages. Most of their text comes from this repository's `README.md`, `CHANGELOG.md` and SDK guides, so change it there.

## What Kestrel does here

| In [src/agent.ts](src/agent.ts) | |
|---|---|
| `normalize_request` | Fits the conversation and the tools to the model |
| `stream_filter_push` | Separates text, thinking and tool calls while a reply arrives |
| `extract_xml` | Finds the tool calls in a finished reply |
| `execute_code` | Runs the model's scripts, which can only call the file tools |
| `list_models`, `inspect_model` | Know the models and their limits |

The agent's loop, the tools and the page are part of this example. The shell is [just-bash](https://justbash.dev).

To use the version in this checkout, run `./scripts/build-wasm-npm.sh` in the main folder (it needs `wasm-pack`) and restart Vite.

## Version, size and speed

The size and start time on the start page come from [release.json](release.json). After a release, measure the new program, on an Apple silicon Mac to keep the numbers comparable:

```bash
npm run measure -- /path/to/kestrel
```

## Test

```bash
npm test
npm run build
```
