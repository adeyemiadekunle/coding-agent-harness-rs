Last changed on 26 December 2026.

In short: Kunemi Technology Limited, which makes Kestrel, receives nothing from this website or from the program. There are no accounts, no analytics and no advertising. What you type goes to the AI model you choose.

## This website

- **The demo** keeps its files, its shell and your conversation in the page's memory. They are gone when you close or reload the page.
- **With the demo model**, which is what you get at first, nothing you type leaves your browser.
- **With your own OpenRouter key**, your messages and what the model looks at in the demo's files go from your browser to [OpenRouter](https://openrouter.ai/privacy), and from there to the company that runs the model. Companies that offer free models may keep what you send and learn from it, so leave out anything private.
- **Your key** is kept in that browser tab only, is only sent to OpenRouter, and is removed when you close the tab or choose "Forget the key". The key still exists in your OpenRouter account until it expires or you delete it there.
- **Cookies**: the site sets none.
- **GitHub** hosts the site, and [records the IP addresses of visitors](https://docs.github.com/en/pages/getting-started-with-github-pages/what-is-github-pages#data-collection) for security.

## The program: what it sends

Kestrel talks straight to the services that you set up:

- **The model you choose** gets your messages, the parts of files that Kestrel reads, the output of commands, your project's instructions such as `AGENTS.md`, the full path of the project's folder, which can contain your user name, and its Git branch and list of changed files. The provider's own terms say what happens to it. With a model on your own computer, through Ollama, it stays there. With one in your company's cloud, it goes to your account at Amazon, Google or Microsoft.
- **The model for suggestions**, from version 0.11.0 on and only if you choose one, gets the code around the cursor each time you stop typing, and parts of up to three other files that you have open.
- **Web pages and web search** are only used if you set `web = true`. A search goes to the company of your model (Anthropic, OpenAI or Google), or to Brave if you give Kestrel a key for it. Google keeps what it needs for a search for 30 days. An address can carry text from your project, so Kestrel asks before it opens a website that you have not allowed. It does not ask before a search.
- **The browser** that Kestrel tries web apps with has an empty profile, and is not signed in to anything. It only loads your project's files, `localhost` if you allow it, and the websites you allow. What the pages show, screenshots included, goes to the model.
- **MCP servers, plugins, hooks and your own tools** get what they are called with. You choose which ones to add.
- **Commands** that Kestrel runs for you, such as `npm install`, can use the network only if you allow it, on macOS and on Linux with `bubblewrap`. On Windows this holds for most programs, but some get around it. Without a sandbox, they always can.

- **A collector of your company**, from version 0.11.0 on and only if you or your administrator set one, gets which models and tools Kestrel uses, when, how long they take, whether they fail and what they cost, with the ID of the session. It never gets a part of a conversation, a command or a file name. Kestrel tells you at each start if an administrator has set this.

Kestrel replaces the API keys it knows, and the values in `.env` files, before the model sees the output of a tool. This stops accidents, but it cannot find every secret.

It does not report to us how you use it, and sends no crash reports. It only looks for updates when you run `kestrel update`, or once a day if you set `update_check = true`. It then asks GitHub for the newest version, and GitHub sees your IP address and the version you have.

## The program: what it keeps on your computer

| What | Where |
|---|---|
| API keys | macOS Keychain, Windows Credential Manager or Linux Secret Service. If there is none, a file that only your user account can read. On Windows, they are also encrypted, with a secret in `credentials.key` in the settings folder |
| Conversations, with the text of files that the model read | `.kestrel/sessions/` in your project |
| A log of each tool call, with the start of what it was called with | `.kestrel/audit.jsonl` in your project |
| Copies of files that `/undo` replaced and that may have held your own work, for the last 20 times | `.kestrel/undone/` in your project |
| The whole output of the last 50 commands that printed too much to show, without the keys it knows | `.kestrel/output/` in your project |
| What the files held before Kestrel changed them, so that `/undo` works after a restart, for 30 days after you last used the session | `~/Library/Application Support/kestrel/undo` on macOS, `~/.local/share/kestrel/undo` on Linux, `%LOCALAPPDATA%\kestrel\undo` on Windows |
| What each request to a model used and cost, with the time, the model and the folder of the project, for 13 months. `usage_log = false` turns it off | `~/Library/Application Support/kestrel/usage` on macOS, `~/.local/share/kestrel/usage` on Linux, `%LOCALAPPDATA%\kestrel\usage` on Windows |
| Things you asked it to remember, and rules and preferences it noted when you corrected it. It tells you each time | `.kestrel/memory.json` in your project, or `memory.json` in the settings folder |
| Settings, and which projects and plugins you trust | The settings folder, which `kestrel doctor` shows |

From version 0.10.0 on, Kestrel keeps these out of Git by itself. With an older one, add `.kestrel/` to your project's `.gitignore`. To remove what Kestrel kept, delete that folder and those named `undo` and `usage` above, and use `kestrel auth logout <provider>` for a key.

## Questions

[Open an issue on GitHub](https://github.com/adeyemiadekunle/kestrel/issues), which is public, or find Kunemi Technology Limited at [kunemi.com](https://kunemi.com). If this page changes, its [history](https://github.com/adeyemiadekunle/kestrel/commits/main/examples/wasm-vite/site/privacy.md) shows how.
