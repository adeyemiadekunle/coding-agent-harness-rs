# Kestrel

A fast coding agent for your terminal. It reads and edits your code, runs commands and checks its own work, with the AI model you choose: Claude, GPT, Gemini, Grok, DeepSeek, NVIDIA, Meta, or one on your own computer through Ollama.

**[Try it in your browser](https://adeyemiadekunle.github.io/kestrel/)**, without installing anything.

## Install

**macOS and Linux**

```bash
curl -fsSL https://raw.githubusercontent.com/adeyemiadekunle/kestrel/main/scripts/install.sh | sh
```

**Homebrew**

```bash
brew tap adeyemiadekunle/kestrel https://github.com/adeyemiadekunle/kestrel
brew install adeyemiadekunle/kestrel/kestrel
```

**Windows**: download the `.zip` from the [latest release](https://github.com/adeyemiadekunle/kestrel/releases/latest). Commands need the shell of [Git for Windows](https://git-scm.com/download/win), so install that too.

**With Rust, on any system**

```bash
cargo install kestrel-code --locked
```

Kestrel uses `curl` to reach the models. macOS and Windows have it, and so do most Linux systems.

### Updates

From version 0.10.0 on, `kestrel update` looks for a newer version, and shows the command to install it. It installs nothing itself. To be told about new versions when you open Kestrel in a terminal, set `update_check = true` in your settings. It then asks GitHub at most once a day, and sends nothing but its own version.

### Complete commands with Tab

Also new in version 0.10.0: your shell can complete commands, flags, models and the names of your MCP servers. Homebrew sets this up for you if your shell uses its completions. Otherwise, add one line:

| Shell | File | Line |
|---|---|---|
| zsh | `~/.zshrc` | `eval "$(kestrel completions zsh)"` |
| bash | `~/.bashrc` | `eval "$(kestrel completions bash)"` |
| fish | `~/.config/fish/config.fish` | `kestrel completions fish \| source` |
| PowerShell | the one that `$PROFILE` names | `kestrel completions powershell \| Out-String \| Invoke-Expression` |

## Start

Go to your project and run:

```bash
kestrel
```

The first time, Kestrel asks for a provider and an API key. Then type what you want done. To do one task without the full-screen view:

```bash
kestrel run "Fix the failing tests"
```

For scripts, `kestrel run "How risky are my changes?" --schema risk.json` prints only JSON that fits your [JSON Schema](https://adeyemiadekunle.github.io/kestrel/api/#answers-as-json). This needs version 0.10.0.

It also reads what you pipe in: `cargo test 2>&1 | kestrel run "Explain these errors"`. Without a key, choose Ollama on the first start to use a model on your own computer.

Kestrel also reads PDFs and pictures in your project, and works on the cells of Jupyter notebooks: `kestrel run "Plot the prices from report.pdf in sales.ipynb"`.

Add `--json-events` for output that other programs can read, or `--image shot.png` to attach a picture. In a script, code 0 means that the task is done, 3 that it ran out of steps (`--max-steps`), and 1 that it failed.

### Keys and commands

| | |
|---|---|
| `F2` | Choose a model |
| `F3` | Skills and commands |
| `Enter` while it works | Send a message that the model sees at its next step |
| `Tab` while it works | Queue a message for when it is done |
| `Esc` while it works | Stop. Finished edits stay |
| `Ctrl+J` or `Alt+Enter` | Start a new line |
| `Tab` after `/…` or `@…` | Complete a command or the name of a file |
| `↑` and `↓` | Go through your earlier messages, from version 0.11.0 on also those of other sessions in the project |
| `Ctrl+R` | Search them. `Enter` puts the chosen one into the input box, from version 0.11.0 on |
| `Ctrl+C` | Stop, then clear the input, then quit |
| `Ctrl+O` | Show the commands that ran, and their output, in full |
| `Ctrl+V` | Attach the image in the clipboard. You can also drop an image file on the terminal, or use `/image <file>` |
| `/copy` | Copy the last reply to the clipboard, or only its last block of code with `/copy code` |
| `/diff`, `/undo`, `/redo` | Show the file changes of the last turn, take them back, or bring them back again |
| `/sessions`, `/resume <number>` | List earlier sessions, and go on with one. `/sessions <words>` finds those in which the words were said |
| `/rewind`, `/rewind <number>` | List your messages, and go back to before one. Its text is in the input box again, to change and send |
| `/fork`, `/rename <name>` | Keep a copy of the conversation as it is, or give the session a name |
| `/export <file>` | Write the conversation to a Markdown file |
| `Ctrl+G` or `/edit` | Write the message in your editor, the one in `$VISUAL` or `$EDITOR` |
| `!<command>` | Run a command yourself. The model sees it and its output with your next message |
| `/model <model> --default` | Change the model, and keep it for the next start |
| `/mode <mode>` | Change what Kestrel may do |
| `/add-dir <folder>` | [Work in another folder too](#work-in-several-folders), or list those you added, from version 0.11.0 on |
| `/limit <dollars>` | Stop when this session has cost that much; `/limit off` removes the limit |
| `/theme`, `/theme <name>` | List the [colors](#colors), or change them, from version 0.11.0 on |
| `/usage`, `/usage <days>` | Show what all sessions on this computer have used and cost |
| `/thinking <level>` | How much the model thinks: `low`, `medium`, `high`, `xhigh`, `max`, or `default` for what your settings say |
| `/plan`, `/diff`, `/tokens` | Show the plan, the changes, or the use of tokens, also while it works. From version 0.11.0 on, `/tokens` also shows what fills the context |
| `/compact`, `/compact <what to keep>` | Replace older messages by a summary, to make room. From version 0.11.0 on, you can say what the summary has to keep |
| `/agents` | List the [subagents](#subagents) that are set up, from version 0.11.0 on |
| `/memory`, `/memory delete <number>` | Show what Kestrel remembers between sessions, and delete some of it |
| `/tasks`, `/tasks stop <number>` | List what runs in the background, such as a server, and stop it |
| `/init` | Look at the project and write an `AGENTS.md` for it |
| `/review`, `/fix`, `/test`, `/refactor` | Common tasks |
| `/help` | Everything else |

When Kestrel asks for approval, `y` allows it once, `a` for this session, `s` saves a rule for this command, and `n` refuses.

`kestrel repl` is a plain, line-by-line version, which also suits screen readers. Set `NO_COLOR=1` for text without colors. `kestrel --continue` goes on with your last conversation in the project. `kestrel sessions` lists earlier ones, and `kestrel --resume <number>` continues one of them.

`/rewind` also takes back what was done to files since then, as `/undo` does, and `/rewind <number> keep-files` leaves them. The conversation as it was stays in `/sessions` as a copy. Messages that were replaced by a summary, because the conversation got too long, cannot be reached. In a session from an older version, only the conversation goes back, not the files. `kestrel sessions` also has `search`, `rename` and `export`.

`!<command>` runs as in your own terminal: without the sandbox, without a question, and with your keys. It cannot ask you anything while it runs, and `/undo` does not take back what it does. Kestrel hides the keys it knows from the model.

`/rewind`, `/fork`, `/rename`, `/export`, `/edit`, `kestrel sessions search` and `!<command>` are new in version 0.10.0.

### Colors

From version 0.11.0 on, Kestrel uses darker colors on a light background. It asks your terminal which one it has. Choose one yourself with `/theme <name>`, or `theme = "light"` in your settings:

| | |
|---|---|
| `auto` | Goes by your terminal, as without the setting |
| `dark` | The colors of your terminal, as in older versions |
| `light` | Darker ones |
| `dark-colorblind`, `light-colorblind` | Blue and orange instead of green and red |

On Windows, and in `kestrel repl` and `kestrel run`, Kestrel does not ask the terminal, so choose `light` there if your background is. `NO_COLOR=1` turns all colors off.

### Work in several folders

From version 0.11.0 on, one session can work in more folders than the project, such as a website and the service behind it:

```bash
kestrel --add-dir ../api --add-dir ~/shared
```

`/add-dir ../api` adds one while you work, and `folders = ["../api"]` in your settings adds it to every session. Kestrel then reads, searches and changes files there, runs commands, checks its edits and takes them back with `/undo`, with the same permissions as in the project.

- Settings, hooks, skills and MCP servers only come from the project. The `AGENTS.md` of an added folder counts when the model opens a file there.
- Your home folder and folders with keys, such as `~/.ssh`, cannot be added. A project's own `kestrel.toml` cannot add any until you run `kestrel trust` there.
- A session that you go on with later does not get its folders back by itself. Kestrel tells you which ones there were.
- Subagents that work in a Git worktree of their own only have the project.

In VS Code, a chat works in all folders of the window. Other editors can name more folders too, if they support it.

### In your editor

**VS Code**, and editors made from it: from version 0.10.0 on, there is [an extension](https://github.com/adeyemiadekunle/kestrel/tree/main/editors/vscode) with a chat beside your code. Download `kestrel-vscode-….vsix` from [the release](https://github.com/adeyemiadekunle/kestrel/releases/latest), and choose **Install from VSIX…** in the menu of the Extensions view.

`kestrel acp` works inside other editors that speak the [Agent Client Protocol](https://agentclientprotocol.com). Start `kestrel` once in a terminal first, to choose a model and save its key. Then add Kestrel to the settings of the editor.

**Zed**, in `settings.json`:

```json
{
  "agent_servers": {
    "Kestrel": { "type": "custom", "command": "kestrel", "args": ["acp"] }
  }
}
```

**JetBrains IDEs**, in the `acp.json` file that **Add Custom Agent** in the menu of AI Chat opens:

```json
{
  "agent_servers": {
    "Kestrel": { "command": "/full/path/to/kestrel", "args": ["acp"] }
  }
}
```

The editor shows each change and command, and asks you when Kestrel needs your approval. You can change the model and the mode there, see how full the context is if your editor shows that (from version 0.11.0 on), go on with earlier sessions, and use `/undo`, `/redo` and, from version 0.10.0 on, `/rewind`, `/fork`, `/rename` and `/export`.

#### Suggestions while you type

From version 0.11.0 on, Kestrel can suggest code at the cursor. This is off until you choose a model for it, as it sends the code around the cursor, and costs money, each time you stop typing. In [your settings](#settings):

```toml
suggestion_model = "deepseek/deepseek-flash"
```

- **A model made for it is the fastest**: DeepSeek, `ollama/qwen2.5-coder:1.5b-base` on your own computer, one of Mistral or Inception, or any other with llama.cpp or an OpenAI-compatible server, as a [profile](https://github.com/adeyemiadekunle/kestrel/blob/main/kestrel.example.toml). Others work too, but often take longer. Kestrel gives up after 10 seconds.
- **In VS Code**, also turn on `kestrel.suggestions` in the settings of the extension. `Tab` takes a suggestion.
- **In Zed**, start `kestrel serve --http 127.0.0.1:7788` in your project, and leave it open. Start Zed with the token that it prints in the variable `ZED_OPEN_AI_COMPATIBLE_EDIT_PREDICTION_API_KEY`, and add this to `settings.json`:

  ```json
  {
    "edit_predictions": {
      "provider": "open_ai_compatible_api",
      "open_ai_compatible_api": {
        "api_url": "http://127.0.0.1:7788/v1/completions",
        "model": "kestrel",
        "prompt_format": "qwen",
        "max_output_tokens": 256
      }
    }
  }
  ```

- **JetBrains IDEs** show no suggestions of Kestrel. They would need a plugin of their own for it.

Kestrel sends no `.env` files, and replaces the keys it knows. Zed does not tell which file you are in, and leaves such files out itself. `kestrel usage` shows what the suggestions cost, as a session of their own. `max_cost_usd` limits them too, apart from the conversation. A project cannot choose the model unless you trust it.

## Choose a model

Use `--model`, `/model`, or `default_model` in the settings:

| Provider | Example | Key |
|---|---|---|
| Anthropic | `anthropic/claude-sonnet-5-6` | `ANTHROPIC_API_KEY` |
| OpenAI | `openai/gpt-6.2-sol` | `OPENAI_API_KEY` |
| Google | `gemini/gemini-4-neon` | `GEMINI_API_KEY` |
| xAI | `grok/grok-4.7` | `XAI_API_KEY` |
| DeepSeek | `deepseek/deepseek-flash` | `DEEPSEEK_API_KEY` |
| Meta | `meta/muse-spark-1.3` | `META_API_KEY` |
| NVIDIA | `nvidia/nemotron-3.5-super-vl-120b-a12b` | `NVIDIA_API_KEY` |
| OpenRouter | `openrouter/z-ai/glm-5.4` | `OPENROUTER_API_KEY` |
| Amazon Bedrock | `bedrock/global.anthropic.claude-sonnet-5-6` | [your AWS account](#models-in-your-companys-cloud) |
| Google Vertex AI | `vertex/gemini-4-neon` | [your Google Cloud project](#models-in-your-companys-cloud) |
| Microsoft Azure | `azure/gpt-6.2-sol` | [your Azure resource](#models-in-your-companys-cloud) |
| Ollama | `ollama/qwen4:35b-a3b` | none |

`kestrel models` lists more.

OpenRouter offers hundreds of models from many companies with one key. `kestrel models --live openrouter` lists those that can use tools. The ones that end in `:free` cost nothing, but have a daily limit, and the companies that run them may keep what you send.

For any other server that speaks the OpenAI format:

```bash
kestrel models add my-model --spec compatible/<model> --base-url https://my.host/v1
```

You can also set a `--fast-model` for summaries and searches, a `--planner-model`, and a `--fallback-model` for when the main one fails.

### Models in your company's cloud

From version 0.10.0 on, Kestrel can use Claude, GPT, Gemini and others through your account at Amazon, Google or Microsoft. Say where your models are, and sign in with the cloud's own program, or set a key:

| | Where | Sign-in | Or a key |
|---|---|---|---|
| Amazon Bedrock | `AWS_REGION` | `aws sso login`, or the usual AWS keys | `AWS_BEARER_TOKEN_BEDROCK` |
| Google Vertex AI | `GOOGLE_CLOUD_PROJECT`, and `GOOGLE_CLOUD_LOCATION` if it is not `global` | `gcloud auth login` | `VERTEX_API_KEY`, only for Gemini |
| Microsoft Azure | `AZURE_OPENAI_ENDPOINT` | `az login` | `AZURE_OPENAI_API_KEY` |

```bash
export AWS_REGION=us-east-1
kestrel models --live bedrock
kestrel --model bedrock/global.anthropic.claude-sonnet-5-6
```

- **Bedrock** needs the full ID from that list. Its start says where requests may go: `global.` anywhere, `us.` or `eu.` only there, which costs 10% more for Claude.
- **Azure** needs a deployment of the model. If you gave it another name, write both: `azure/gpt-6.2-sol@our-deployment`.
- Your sign-in is only sent to the cloud it belongs to. For a gateway of your company, set `BEDROCK_BASE_URL`, `VERTEX_BASE_URL` or `AZURE_OPENAI_BASE_URL`, and a key.

### API keys

```bash
kestrel auth login anthropic    # asks for the key and checks it
kestrel auth list               # shows where each key comes from
kestrel auth logout anthropic
```

Keys are saved in the macOS Keychain, Windows Credential Manager or Linux Secret Service. If there is none, they go into an unencrypted file that only your user account can read. A key in an environment variable is used first, and so is one in the `.env` of a project that you trust. In other projects, a key in `.env` is only used when you have none of your own.

## What Kestrel may do

| Mode | |
|---|---|
| `read-only` | Reads files, and changes and runs nothing |
| `workspace-write` | Changes files in the project and runs commands, without asking (default). Asks before a command uses the network |
| `interactive` | Asks before each change and command |

On macOS, on Windows, and on Linux with `bubblewrap` installed, commands and language servers run in a sandbox: they can change files only in the project and in temporary folders, and have no network unless you allow it. [Windows cannot fully keep the last part](#the-sandbox-on-windows). If you start Kestrel in a subfolder or a linked worktree of a Git repository, they can also commit to it, but not change its settings and hooks. They can read most of your files, but not the keys in `~/.ssh`, `~/.aws`, `~/.azure`, `~/.config/gcloud`, `~/.kube`, `~/.gnupg` and the macOS Keychain, except for programs such as `git` and `aws` that you allow to use the network. `kestrel doctor` shows whether yours works. Commands do not get Kestrel's API keys, and neither do they get `GH_TOKEN` and `GITHUB_TOKEN`, except for `gh` when you allow it to use the network. Without a sandbox, sign in with `gh auth login` instead. Every tool call is logged in `.kestrel/audit.jsonl`.

When a command needs the network, such as `npm install`, Kestrel asks you. Without anyone to ask, as with `kestrel run` in a script, it is refused. You can decide in advance about individual commands:

```bash
kestrel rules add "npm install *" --network   # allow it, with network, in this project
kestrel rules add "git push *" --ask --everywhere
kestrel rules add "terraform destroy *" --deny
kestrel rules                                 # list them
kestrel rules remove "npm install *"
```

Rules catch accidents. They cannot stop a command that is written in another way on purpose, so use `read-only` or `interactive` where that matters.

If a command needs more, name it in your own settings: `sandbox_writable = ["~/.gradle"]` for a folder outside of the project, `sandbox_readable = ["~/.ssh"]` to sign commits with an SSH key, and `sandbox_localhost = true` for tests that start a server on macOS.

A command with network access can also save packages in the cache of the package manager, where other projects use them. It can send away what it can read, and reach other programs on your computer, so allow only those you know.

#### The sandbox on Windows

It needs no administrator, only [Git for Windows](https://git-scm.com/download/win) and a project on a disk with NTFS. There are differences to the other systems:

- **The network is not closed to every program.** Most programs, such as `npm`, `pip`, `git` and `curl`, have none until you allow it. But a program can get around that, and some do without meaning to, such as scripts for Node.js and PowerShell that open a website. If that matters, use `interactive`.
- **Passwords in Windows Credential Manager can be read** by every program that you run, and by commands too. Kestrel's own keys are there, but from version 0.10.0 on they are encrypted, and commands in the sandbox cannot decrypt them.
- A command that may read its keys, such as `git push` when you allow it, can read those of the other programs too.
- Kestrel marks the files of your project, so that commands may change them, which takes a moment in a large project. The marks change nothing for your other programs. To take them away, run `icacls . /setintegritylevel "(OI)(CI)M" /t` in the project.
- Commands use a copy of Git's shell, about 120 MB in `%LOCALAPPDATA%\kestrel\sandbox`.
- What a command leaves running ends with it. For a server, the model starts a background task.
- Commands do not run if you start Kestrel in your home folder, as they could then change everything in it.

A project's own `kestrel.toml` can start programs, so those settings stay off until you have read the file and run `kestrel trust` there.

### Rules for everyone on a computer

New in version 0.10.0: an administrator can limit what Kestrel does on a computer, for all of its users. The rules can only make things stricter. They are in a file that only an administrator can change:

| | |
|---|---|
| macOS | `/Library/Application Support/kestrel/managed.toml` |
| Linux | `/etc/kestrel/managed.toml` |
| Windows | `C:\Program Files\kestrel\managed.toml` |

Each line is optional:

```toml
contact = "it@example.com"             # shown when something is not allowed
most_permissive_mode = "interactive"   # users can still choose read-only
sandbox_mode = "os-enforced"           # the weakest sandbox: env-scrub, auto or os-enforced
max_cost_usd = 10                      # the most that one session may cost
models = ["anthropic/*", "openai/gpt-6*"]
base_urls = ["https://ai.example.com/v1"]  # a gateway of your own for these models
web = false                            # no web pages and no web search
web_hosts = ["docs.rs", "*.python.org"]    # or only these websites
browser = false
plugins = false
mcp_servers = ["https://mcp.example.com/*", "npx -y some-server *"]

[[command_rules]]
command = "git push *"
action = "deny"                        # or "ask"
```

- With `models`, requests only go to the companies' own addresses and those in `base_urls`. For Ollama and other local models, name them, such as `ollama/*`.
- `web_hosts` limits which websites can be opened. Kestrel still asks the user about each, unless the user allowed it.
- An empty list, such as `mcp_servers = []`, allows none.
- From version 0.11.0 on, a `[reports]` section sends [reports](#reports-for-your-company) to a collector of your company, instead of the one in the user's settings. This is the only thing here that does not make Kestrel stricter, and users are told about it at each start.
- If the file has a mistake, Kestrel does not start, so that a typing mistake does not lift the rules.
- `kestrel doctor` shows the rules. They count from the next start on, also in editors, for `kestrel serve`, and for programs that use one of the SDKs.

The rules guide Kestrel and its users. They do not stop someone who runs a different program, or an older Kestrel. For that, use the tools that manage the computer and its network.

### Trying web apps

From version 0.10.0 on, the model can open the web app it works on in a real browser: click, type, choose, take screenshots, change the size of the window to that of a phone, and read errors and failed requests. Ask for it, such as "add a dark mode and check it in the browser". It needs Chrome, Edge, Chromium or Brave on your computer.

- The browser has no window and an empty profile. It has none of your sign-ins, passwords or cookies.
- An HTML file of the project opens without a question, and without a server.
- Kestrel asks before it opens a server on your computer. Your answer counts for `localhost` with all of its ports. For scripts, and to not be asked, set `web_hosts = ["localhost"]`.
- Pages can only load from what you allowed. Kestrel names what is missing, such as fonts from another website. To allow that, set `web = true` and add the website to `web_hosts`.
- Downloads are not saved, and nothing works in `read-only` mode. In `interactive` mode, Kestrel asks before each click and key.

`browser = false` turns it off, and `browser_path` chooses another browser.

## Settings

Settings are in `kestrel.toml`, in the project or for all projects. `kestrel doctor` shows both places and what is set up. [kestrel.example.toml](https://github.com/adeyemiadekunle/kestrel/blob/main/kestrel.example.toml) explains them all; these are the ones you are most likely to want:

```toml
default_model = "anthropic/claude-sonnet-5-6"
default_mode = "interactive"
max_steps = 50                    # for one turn
max_cost_usd = 5                  # stop when a session has cost this much
thinking_level = "high"           # low, medium, high, xhigh or max
verify_command = "npm test"       # check edits with this, instead of only compiling them
web = true                        # let the model read web pages and search (off by default)
web_hosts = ["docs.rs"]           # websites it may open without asking
```

From version 0.10.0 on, `thinking_level`, or `--thinking high` for one start, sets how much the model thinks before it answers. More helps with hard problems, takes longer and costs more. Without it, the company behind the model decides. A model that does not have a level gets the nearest one below it, and Kestrel tells you. Changing the level in the middle of a long conversation makes the next request cost more, as companies keep their cache for one level.

`max_cost_usd`, or `--max-cost 5` for one start, counts subagents too. It goes by list prices, or by what the provider reports, so your bill can differ. Requests that are running when the limit is reached still end, and can go a little over it. A project can only lower your limit, unless you trust it.

To see what Kestrel has used and cost over time, run `kestrel usage`, new in version 0.10.0. It adds up the last 30 days by model, project and day:

```bash
kestrel usage --days 7        # or up to 366
kestrel usage --here          # only this project
kestrel usage --json          # for a script or a spreadsheet
```

This comes from a log on your computer, which is sent to nobody. It starts with version 0.10.0, and has numbers, the names of the models and the folders of the projects, but nothing of the conversations. `usage_log = false` turns it off. `kestrel eval` is not in it.

### Reports for your company

From version 0.11.0 on, Kestrel can report its work to systems such as Grafana, Datadog, Honeycomb or your own collector, in the format of [OpenTelemetry](https://opentelemetry.io). This is off until you set an address in your settings:

```toml
[reports]
endpoint = "https://collector.example.com"     # `/v1/traces` is added to it
headers = { Authorization = "Bearer ${REPORTS_KEY}" }
attributes = { team = "payments" }             # added to every report
```

`${REPORTS_KEY}` stands for the value of that variable. The collector has to take OTLP over HTTP as JSON. `kestrel doctor` sends an empty report to see whether it does.

Each turn is a trace, with a span for each request to a model, each tool and each subagent:

- **In a report**: the names of the model, its company and the tool, times, tokens, the estimated cost as `kestrel.cost_usd`, the mode, how it ended, and the ID of the session. This includes the names of your own tools and MCP servers.
- **Never in a report**: what you, the model or a tool said, commands, file names, the project, error messages, or who you are. Add that yourself with `attributes` if you want it, as in `"user.name" = "${USER}"`.

No work waits for a report. Those that cannot be delivered are tried again while Kestrel runs, and are then lost. For exact bills, use the figures of your provider.

An administrator can set the same `[reports]` in the [rules for everyone on a computer](#rules-for-everyone-on-a-computer). They then count instead of yours, and Kestrel says so at each start.

### Websites and rules for the model

With `web = true`, Kestrel asks before it opens a website, because an address can carry text from your project. You can allow one page, the website for this session, or the website from now on. When nobody can answer, as in a script, it only opens those in `web_hosts`; `"*.python.org"` includes all names below it, and `"*"` allows every website.

`web = true` also lets the model search the web, without asking you first. From version 0.10.0 on, `web_search` chooses who searches:

- `"auto"`, which you get without the setting, uses the search of the model's own company, with the key you have already: Claude (also through Google Cloud and Azure), GPT and Gemini (also through Google Cloud). For other models, or if that fails, it uses Brave Search, if `BRAVE_SEARCH_API_KEY` is set.
- `"brave"` only uses Brave Search.
- `"off"` leaves the search out. The model can still read pages.

Anthropic and OpenAI charge about $10 for 1,000 searches, and Google $14 after a free amount each month. The model may need up to three searches for one question, sometimes more with Gemini, and the tokens come on top of that. Expect a few cents for each question. Kestrel counts both toward `max_cost_usd`. Google has [its own rules](https://ai.google.dev/gemini-api/terms#grounding-with-google-search) for results of its search: they are for the person who asked, and not for collecting or passing on automatically.

Put instructions for the model, such as the rules of your project, in `AGENTS.md`, `CLAUDE.md` or `KESTREL.md`. If you start in a subfolder of a repository, those of the folders above count too. Kestrel reads up to 32,000 bytes of each file, and says so if there is more. From version 0.10.0 on:

- A folder in your project can have a file with rules of its own. The model gets it when it first opens or changes a file there. Folders that Git ignores and `node_modules` do not count.
- `@docs/style.md` in one of these files adds that file, as in Claude Code. The path starts at the folder of the file it is in. Linked files can link to more, up to four in a row, and add up to 32,000 bytes together. Links in code do not count, and neither do files outside of your repository, as a project could otherwise send your private files to the model. Kestrel tells you about those.

When you do something else while Kestrel works, it tells you when it is done after more than 10 seconds, or needs an answer: with the sound of your terminal and, from version 0.10.0 on, a notification on the desktop. That works on macOS, on Linux with `notify-send`, and in iTerm2, Ghostty, WezTerm, kitty and foot also over SSH. On Windows there is only the sound. `notify = "bell"` leaves the notification out, and `notify = "off"` the sound too.

## Add skills and tools

**Skills** teach the model how to do a kind of task, and are loaded when one comes up. Kestrel comes with eight: `debugging`, `code-review`, `testing`, `large-changes`, `security-review`, `commit-and-pr`, `skill-creator` and `kestrel-setup`. Skills written for Claude Code work too.

```bash
kestrel skill list
kestrel skill new my-skill          # add --global for all projects
kestrel skill disable testing
```

**Your own tools** are commands or web addresses that the model can call:

```bash
kestrel tools add deploy_preview --local \
  --description "Deploy a preview branch" \
  --command "./scripts/deploy.sh {{branch}}"
```

**MCP servers** bring tools and skills of other services:

```bash
kestrel mcp add files -- npx -y @modelcontextprotocol/server-filesystem .
kestrel mcp add github --url https://api.githubcopilot.com/mcp/
kestrel mcp remove files
```

This writes them to your settings for all projects, or with `--local` to the project's. In a project's own `kestrel.toml`, they stay off until you run `kestrel trust` there. `kestrel mcp login github` signs in to a server in your browser, or asks for a key if the server takes one. `kestrel mcp list` shows whether each server works. Kestrel can also read a server's resources, and its prompts are commands: `/mcp:<server>:<prompt>`. Signing in with a browser, resources and prompts need version 0.9.1 or newer. From version 0.10.0 on, a server can ask you something while it works, and Kestrel notices when its tools change. [More about MCP](https://adeyemiadekunle.github.io/kestrel/mcp/)

**Plugins** bundle skills, commands, tools, hooks and MCP servers. Install one from a folder or a Git address with `kestrel plugin install <source>`, and allow it to run programs with `kestrel plugin trust <name>`.

**Hooks** run a command of yours when something happens, such as formatting a file after each edit. [How to write one](#hooks).

**Memory:** When you correct how Kestrel works, or tell it a rule that also holds next time, it can remember that for this project or for all of them. It tells you each time. `/memory` shows what it remembers, and `/memory delete <number>` removes some of it.

Kestrel can also work in separate Git worktrees (`kestrel worktree`). Just ask it to.

### Hooks

A hook is a command in your settings that Kestrel runs at a certain moment:

```toml
[[hooks]]
event = "PostToolUse"
matcher = "edit_file|write_file"      # only for these tools
command = "./scripts/format.sh"
timeout_secs = 30                     # 15 without this, and at most 120
```

| Event | When | What the hook can do |
|---|---|---|
| `SessionStart` | With the first message of a session | |
| `PrePrompt` | Before each of your messages | Refuse it, or add to it |
| `PreToolUse` | Before a tool runs | Refuse it, or change its `args` |
| `PermissionRequest` * | Before Kestrel asks you to allow something | Answer for you |
| `PostToolUse` | After a tool | Tell the model more |
| `SubagentFinished` * | When a subagent has reported | Tell the model more |
| `PreCompact` * | Before older messages are replaced by a summary | Say what it has to keep |
| `TaskFinished` * | When a background command has ended by itself, also between messages | |
| `TurnFinished` | When the model is done with a message | |
| `SessionEnd` * | When Kestrel closes, or you start a new conversation | |

\* From version 0.11.0 on.

The command gets JSON as its input, with the `event`, the `workspace`, the `session_id` and what it is about: `tool`, `args`, `result`, `is_error`, `prompt`, `request` for what Kestrel would ask you, or `exit_code` and `log` of a background command. It answers with its exit code and what it prints:

- **Code 0** lets everything go on. It can print `{"additionalContext": "…"}` to add something, or `{"updatedInput": {…}}` to change the `args`.
- **Code 2** refuses it. The model sees what the hook wrote to its error output.
- Any other code is a mistake of the hook. Kestrel tells you, and goes on. With `required = true`, it refuses instead.

For `PermissionRequest`, print `{"decision": "allow"}`, or `{"decision": "deny", "reason": "…"}`. If the hook prints neither, Kestrel asks you. This one allows commands that only run tests:

```sh
#!/bin/sh
case "$(jq -r .request)" in
  'run command `npm test`') echo '{"decision": "allow"}' ;;
esac
```

A hook can allow only what you could allow yourself, and not what an administrator wants you to be asked about. Hooks run without the sandbox, so read those of others before you use them. In a project's own `kestrel.toml`, they stay off until you run `kestrel trust` there.

### Subagents

Kestrel can split work between subagents, each with a conversation of its own. Just ask it to. From version 0.11.0 on, you can also write your own ones, as Markdown files in `.kestrel/agents`, such as `.kestrel/agents/reviewer.md`:

```markdown
---
name: reviewer
description: Reviews changes for bugs. Use it after larger edits.
tools: read_file, grep_search, glob_files
---
You review code. Name each problem with its file and line, the worst one first.
```

Ask for it by name: "Use the reviewer on my changes". The model also sees the description and can choose a subagent itself, but often does small tasks without one. `/agents` lists all of them. Those for all of your projects go into the folder `agents` next to your settings file, and plugins can bring some in a folder `agents` too.

`tools` limits what it can use, and `disallowed_tools` takes some away. You can also set `mode` (`explore` only reads, `worker` can change files), `model`, `max_steps` and `isolation: worktree`. Without a `mode`, a subagent whose tools only read is an `explore` one. In a project that you do not trust yet, those that can change files stay off until you run `kestrel trust`.

### Projects set up for Claude Code

Kestrel also reads what a project already has for Claude Code. It never changes these files, and its own come first:

| File | What Kestrel does with it |
|---|---|
| `CLAUDE.md` | Follows it as instructions |
| `.claude/skills` | Skills |
| `.claude/agents` * | Subagents, with your model instead of the one in the file |
| `.claude/commands` * | Commands, such as `/deploy` for `deploy.md`. The model runs the shell commands in them, as far as it may |
| `.mcp.json` * | MCP servers, once you have run `kestrel trust` in the project. Other agents use this file too |

\* From version 0.11.0 on. Skills, subagents and commands in `~/.claude` count as well. Hooks and permissions of Claude Code do not.

## Use it from your own programs

| Language | Install | Guide |
|---|---|---|
| Node.js, TypeScript | `npm install @kestrel-code/sdk` | [README](https://github.com/adeyemiadekunle/kestrel/blob/main/sdks/node/README.md) |
| Python | `pip install kestrel-code-sdk` | [README](https://github.com/adeyemiadekunle/kestrel/blob/main/sdks/python/README.md) |
| Rust | `cargo add kestrel-sdk` | [Documentation](https://docs.rs/kestrel-sdk) |
| Browsers (WebAssembly) | `npm install @kestrel-code/wasm` | [Example](https://github.com/adeyemiadekunle/kestrel/tree/main/examples/wasm-vite) |
| GitHub Actions | from version 0.10.0 on | [Review pull requests](https://adeyemiadekunle.github.io/kestrel/code/#github-actions) |

```python
from kestrel_sdk import KestrelClient

with KestrelClient(workspace=".", model="gemini/gemini-4-neon") as client:
    for event in client.stream_prompt("Fix the failing tests"):
        print(event)
```

The Node.js and Python packages need the `kestrel` program. Other programs can connect to `kestrel serve`, with `--mcp`, `--stdio` (JSON-RPC) or `--http 127.0.0.1:7788`. [All methods, events and addresses](https://adeyemiadekunle.github.io/kestrel/api/)

## More

[Changelog](https://github.com/adeyemiadekunle/kestrel/blob/main/CHANGELOG.md) · [Contributing](https://github.com/adeyemiadekunle/kestrel/blob/main/CONTRIBUTING.md) · [MIT License](https://github.com/adeyemiadekunle/kestrel/blob/main/LICENSE)
