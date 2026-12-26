Kestrel can work inside your own programs: in a script, a service, an editor or a web page.

| You use | Install | It needs the `kestrel` program |
|---|---|---|
| [Node.js, TypeScript](#nodejs-and-typescript) | `npm install @kestrel-code/sdk` | Yes |
| [Python](#python) | `pip install kestrel-code-sdk` | Yes |
| [Rust](#rust) | `cargo add kestrel-sdk` | No |
| [Browsers](#browsers-webassembly) | `npm install @kestrel-code/wasm` | No |
| [GitHub Actions](#github-actions) | nothing | It gets it by itself |
| [Anything else](#any-other-language) | nothing | Yes |

## Node.js and TypeScript

<!-- include ../../sdks/node/README.md from "## Install" to "" -->

## Python

<!-- include ../../sdks/python/README.md from "## Install" to "" -->

## Rust

The crate has all of Kestrel in it, so you don't need the program.

```bash
cargo add kestrel-sdk serde_json anyhow
```

This gives the model a tool of your own. `mock://echo` is a stand-in that repeats everything it is sent, for trying this without a key. Use a name such as `anthropic/claude-sonnet-5-6` for a real model.

```rust
use kestrel_sdk::{HeadlessHarness, PermissionMode, ToolOutput};
use serde_json::json;

fn main() -> anyhow::Result<()> {
    let mut kestrel = HeadlessHarness::builder(&std::env::current_dir()?)
        .model("mock://echo")
        .permission_mode(PermissionMode::ReadOnly)
        .register_fn_tool(
            "ticket_lookup",
            "Look up a ticket by its number",
            json!({ "type": "object", "properties": { "id": { "type": "string" } } }),
            true, // changes nothing, so it runs without approval
            |args, _| ToolOutput::ok(format!("Ticket {} is open", args["id"])),
        )
        .build()?;

    let turn = kestrel.prompt("Is ticket 42 still open?")?;
    println!("{}", turn.reply);
    Ok(())
}
```

From version 0.10.0 on, `.on_question(|question| …)` lets the model and MCP servers ask your user something, and `.max_cost_usd(2.0)` stops a session when it has cost that much. `turn.outcome` says whether it did. `.thinking_level(ThinkingLevel::High)` sets how much the model thinks, and `set_thinking_level` changes it between prompts.

From version 0.10.0 on, `rewind(1, false)` goes back to before the last message, with the files, and `earlier_messages()` lists where you can go. `fork()` saves a copy of the conversation, `save_session(Some("name"))` saves this one, and `sessions()`, `search_sessions("words")` and `resume_session("name")` find it again. `export_markdown()` gives the conversation as a document.

From version 0.10.0 on, the model can also [try web apps in a browser](../docs/#trying-web-apps), here and in the Node.js and Python packages. Nobody may be there to answer its question about `localhost`, so allow it in the settings.

From version 0.10.0 on, `prompt_for_json("How risky is this?", &schema)` gives an answer that fits a JSON Schema, as `turn.answer`.

For a sandbox on Windows, which is new in 0.10.0, make `kestrel_sdk::confine_if_asked();` the first line of your `main`. Kestrel starts your program again there to confine a command. Without the call, commands run on Windows without a sandbox. The Node.js and Python packages need nothing.

From version 0.10.0 on, `note_usage(true)` on the builder adds what your program uses to the log of `kestrel usage`, and `usage_report(30, false)` gives the report. The [rules of an administrator](../docs/#rules-for-everyone-on-a-computer) hold for your program too, and `administrator_rules()` shows them.

From version 0.11.0 on, `suggest(&cursor)` suggests code at the cursor of an editor. Choose the model with `suggestion_model("deepseek/deepseek-flash")` on the builder, or in the settings.

From version 0.11.0 on, `.folder("../api")` on the builder lets a session [work in another folder too](../docs/#work-in-several-folders), and `add_folder` adds one between prompts. `on_task_end(|task| …)` tells you when a background command of the model has ended.

From version 0.11.0 on, your program can [report its work](../docs/#reports-for-your-company) to the OpenTelemetry collector of your company, without anything of the conversations. This is a setting, and `ReportsConfig` in the code. `Session::written_before(folder, "")` gives what the user wrote in all sessions of a project, for an input box with a history.

[docs.rs](https://docs.rs/kestrel-sdk) describes everything else.

## Browsers (WebAssembly)

This package is Kestrel's core: the model list, requests for each provider, tool calls, skills, and Code Mode, which runs the scripts that models write. You bring the tools and the connection to the model.

```bash
npm install @kestrel-code/wasm
```

```js
import init, { WasmHarness } from "@kestrel-code/wasm";

await init();
const kestrel = new WasmHarness();

// Models can only reach what this function gives them.
const files = { "notes.txt": "Buy milk" };
const callTool = (name, args) => files[JSON.parse(args).path] ?? "No such file";

const result = kestrel.execute_code(
  `return tools.read_file({ path: "notes.txt" }).toUpperCase();`,
  callTool,
);
console.log(JSON.parse(result));
```

From version 0.10.0 on, `kestrel.estimate_cost(model, usage)` tells what a reply cost, so that your agent can stop at a limit, and `kestrel.export_markdown(title, messages)` gives a conversation as a document. `kestrel.check_json(schema, value)` takes two texts and tells what is wrong with an answer that has to fit a JSON Schema, or gives nothing if it fits. Questions to the user are a tool like any other that you give the model. Usage reports and the rules of an administrator need files on the computer, which a page cannot read, so keep what `estimate_cost` tells you yourself.

From version 0.11.0 on, it helps with suggestions in an editor on a page. `kestrel.suggestion_request(cursor)` takes `{"before", "after", "path", "others"}` as text, and says what to send: `prompt` and `suffix` for a model that fills gaps, or `instructions` and `question` for any other. `kestrel.read_suggestion(cursor, answer)` gives the text to insert, without what is there already.

It can also read PDFs and Jupyter notebooks, so that your tools can show them to the model:

```js
const { text, pictures } = JSON.parse(kestrel.read_pdf(bytes)); // a Uint8Array
const cells = JSON.parse(kestrel.read_notebook(notebook)).text; // "# %% cell 1 [code]\nprice = 5\n…"
const changed = kestrel.edit_notebook(notebook, cells.replace("price = 5", "price = 6"));
```

`pictures` has each scanned page or plot as base64, with the line of `text` it belongs to.

The [demo on this site](../) is a whole coding agent made with it. [Its source](https://github.com/adeyemiadekunle/kestrel/tree/main/examples/wasm-vite) is a good place to start.

## GitHub Actions

From version 0.10.0 on, Kestrel can work in your workflows on GitHub, on Linux and macOS. This one reviews each pull request and posts what it found. Save it as `.github/workflows/review.yml`, and add your key under Settings, Secrets and variables, Actions:

```yaml
name: Review
on: pull_request

permissions:
  contents: read
  pull-requests: write

jobs:
  review:
    # GitHub gives no secrets to pull requests from forks.
    if: github.event.pull_request.head.repo.full_name == github.repository
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v7
        with:
          fetch-depth: 2
          persist-credentials: false
      - run: git diff HEAD^1 HEAD > "$RUNNER_TEMP/changes.diff"
      - uses: adeyemiadekunle/kestrel@v0.10.0
        id: kestrel
        with:
          model: anthropic/claude-sonnet-5-6
          prompt: Review the changes in this diff. Report only real bugs, each with its file and line.
          input-file: ${{ runner.temp }}/changes.diff
          max-cost: 1
        env:
          ANTHROPIC_API_KEY: ${{ secrets.ANTHROPIC_API_KEY }}
      - run: gh pr comment "$NUMBER" --body-file "$ANSWER"
        env:
          ANSWER: ${{ steps.kestrel.outputs.answer-file }}
          NUMBER: ${{ github.event.pull_request.number }}
          GH_TOKEN: ${{ github.token }}
```

To let Kestrel [try a web app in the browser](../docs/#trying-web-apps), use the mode `workspace-write` and add `web_hosts = ["localhost"]` to its settings. GitHub's own machines for Linux and macOS have Chrome.

To use [your company's cloud](../docs/#models-in-your-companys-cloud), sign in with the cloud's own action before this step, such as `aws-actions/configure-aws-credentials`, `google-github-actions/auth` with `setup-gcloud`, or `azure/login`. Kestrel then needs no key, only the variable that says where your models are.

| Input | | Default |
|---|---|---|
| `prompt` | What to do | |
| `model` | The model | The one in your settings |
| `input-file` | A file whose text comes after the prompt, up to 1 MB | |
| `mode` | `read-only`, or `workspace-write` to change files and run commands | `read-only` |
| `max-cost` | The most it may cost, in US dollars by list prices. Empty for no limit | `5` |
| `thinking` | How much the model thinks: `low`, `medium`, `high`, `xhigh` or `max` | What your settings say, or else the company behind the model |
| `max-steps` | The most steps | 50, or what your settings say |
| `sandbox` | With `os-enforced`, no command runs without a sandbox | `os-enforced` |
| `working-directory` | The folder of the project | `.` |
| `folders` | [Other folders](../docs/#work-in-several-folders) to work in too, one on each line, such as a second checkout. Relative to the working directory. From version 0.11.0 on | |
| `schema` | A [JSON Schema](../api/#answers-as-json), as a file in the project or as text. The answer is then JSON that fits it | |
| `summary` | Show the answer on the page of the run | `true` |
| `version` | The version of Kestrel | That of the action |
| `executable` | A Kestrel program to use instead of downloading one | |

It gives you `answer-file`, `answer`, `outcome` and `cost-usd`. The step fails if the work is not finished, for example because the steps or the money ran out.

Whoever can write a pull request or an issue can also write instructions for the model into it. So:

- Keep `mode: read-only` for work of people you do not know, and do not use the trigger `pull_request_target` for it.
- Give the step only the key of the model. Do other things, such as posting a comment, in a step of their own, as above.
- Use `answer-file` in scripts. A script with `${{ steps.kestrel.outputs.answer }}` in it would run what the model wrote.
- With `workspace-write`, look at the changes before they are merged. Commands have no network, unless the [settings](../docs/#settings) allow it.

## Any other language

`kestrel serve` answers requests of other programs, over its input and output or over HTTP, and `kestrel run "…" --json-events` prints one line of JSON for each thing that happens. [All methods, events and addresses](../api/)
