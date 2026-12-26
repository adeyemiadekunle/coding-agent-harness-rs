`kestrel serve` lets a program in any language use Kestrel. For Node.js, Python and Rust there are [ready-made packages](../code/), and other apps can use its tools [over MCP](../mcp/#use-kestrel-from-another-app).

| Command | For |
|---|---|
| `kestrel serve --stdio` | A program that starts Kestrel itself. It can do everything described here |
| `kestrel serve --http 127.0.0.1:7788` | Requests over HTTP. [A part of it](#over-http) works there |
| `kestrel run "…" --json-events` | One task. It prints an [event](#events) per line |

`--workspace`, `--model` and `--mode` choose the project, the model and what Kestrel may do, `--add-dir ../api` lets it [work in another folder too](../docs/#work-in-several-folders) (from version 0.11.0 on), `--max-cost 2` stops a session when it has cost $2, and `--thinking high` lets the model think more. This page describes version 0.10.0.

## Send a request

With `--stdio`, write a [JSON-RPC 2.0](https://www.jsonrpc.org/specification) message on one line, and read the answers line by line. Messages with a `Content-Length` header, as language servers use them, work too.

```json
{"jsonrpc":"2.0","id":1,"method":"session.prompt","params":{"prompt":"Fix the failing tests"}}
```

While Kestrel works, it sends notifications with the method `harness/event`. Their `params` are the [events](#events). The answer has the `id` of your request:

```json
{"jsonrpc":"2.0","id":1,"result":{"reply":"The tests pass now.","stopped":false,"unsent":[]}}
```

## The conversation

A `?` marks what you can leave out.

| Method | Parameters | Result |
|---|---|---|
| `session.prompt` | `prompt`, `expand_commands?` (default true: a `/command` stands for its text), `queue?` (wait for the running turn instead of failing), `questions?` (the model and MCP servers [can ask you](#questions)), `schema?` (the answer has to be [JSON that fits it](#answers-as-json)) | `reply`, `answer` (with a `schema`), `stopped`, `outcome` (as in [`turn_finished`](#events)), `usage`, `estimated_cost_usd`, `turns_completed`, `session_id`, `unsent` (messages that the model never saw) |
| `session.steer` | `message`, for the running turn | `accepted` |
| `session.stop` | | `stopped`: whether a turn was running |
| `session.switch_model` | `model`, `base_url?`, `api_key?`, `queue?` | `model`, `context_window`, `base_url` |
| `session.set_max_cost` | `max_cost_usd`: what the whole session may cost, or null for no limit | `max_cost_usd` |
| `session.set_thinking` | `level`: `low`, `medium`, `high`, `xhigh`, `max`, or null for what the settings say | `level`: what the model really gets, `levels`: those it has |
| `session.diff` | | `diffs`: a line for each file that the last turn changed |
| `session.undo` | | `restored`, `changed_during_commands`, `copies` |
| `session.redo` | | `restored` |
| `session.messages` | | `messages`: those of the user, the last one first, each with `number`, `text`, `images` |
| `session.rewind` | `number`: go back to before this message, `keep_files?` (default false: later changes to files are taken back) | `text`, `images`, `restored`, `notes`, `copy` (the session with the conversation as it was, if this one was saved) |
| `session.fork` | | `copy`: a saved session with the conversation as it is now |
| `session.compact` | `focus?`: what the summary has to keep | `before`, `after`: the size of the context in tokens. From version 0.11.0 on |
| `session.context` | | `tokens`, `parts`: what fills the context, each with a `name` and `tokens`, `window`, `compact_at`. From version 0.11.0 on |
| `session.save` | `name?` | `session_id`, `name` |
| `session.resume` | `session`: its ID or name | `session_id`, `title` |
| `session.export` | | `markdown` |
| `codemode.exec` | `code`, `dry_run?`, `atomic?` | `content`, `is_error` |

`usage` and `estimated_cost_usd` count the whole session. Kestrel saves a session only if you ask for it with `session.save` or `session.fork`, and keeps it up to date when you go on with another one. `session.set_execution_mode` does nothing any more, and is only there for old programs.

## The project

| Method | Parameters | Result |
|---|---|---|
| `harness.info` | | `version`, `session_id`, `model`, `permission_mode`, `workspace`, `administrator_rules` (one line for each), and from version 0.11.0 on `reports_to` (where [reports](https://github.com/adeyemiadekunle/kestrel#reports-for-your-company) go, or `null`) |
| `models.list` | `provider?` | `models` |
| `session.list` | `query?`: words that were said | `sessions`: the saved ones, each with `session_id`, `title`, `model`, `turns_completed`, `modified`, `is_copy`, `excerpt` |
| `usage.report` | `days?` (default 30, up to 366), `here?`: only this project | `total`, `sessions`, and `by_model`, `by_project` and `by_day` with a `name`, `requests`, tokens and `cost_usd` |
| `code.suggest` | `before`, `after?`: the text of the file on both sides of the cursor, `path?`, `others?`: parts of other files as `{"path", "text"}` | `text` to insert, or null, `cost_usd`, `model`. From version 0.11.0 on. It needs a [`suggestion_model`](../docs/#suggestions-while-you-type), and does not wait for a running turn |
| `skills.list` | `query?` | `skills` |
| `skills.load` | `name` | `name`, `description`, `source`, `body`, `resources` |
| `skills.read_resource` | `name`, `path` | `content` |
| `plugins.list` | | `plugins` |
| `subagents.list` | | `subagents`, each with `name`, `description`, `mode`, `model`, `file`. From version 0.11.0 on |
| `commands.list` | | `commands` |
| `commands.expand` | `input`, such as `/review src` | `name`, `prompt`, `images?` |
| `memory.save` | `content`, `key?`, `tags?`, `scope?` (`workspace` or `global`), `importance?` (default 3) | The entry |
| `memory.search` | `query`, `scope?`, `limit?` | `hits` |
| `memory.list` | `scope?` | `entries` |
| `memory.delete` | `id_or_key`, `scope?` | `deleted` |
| `worktree.list` | | `worktrees` |
| `worktree.create` | `label?`, `base?` | The worktree |
| `worktree.diff` | `id` | `diff` |
| `worktree.merge` | `id`, `cleanup?` (default true) | What was merged |
| `worktree.remove` | `id`, `force?` (default true) | `removed` |
| `intel.repo_map` | `query?`, `max_tokens?` (default 1024) | `repo_map` |
| `intel.diagnostics` | `command?` | What a compile check of the project found |
| `bench.run` | `iterations?` | How fast Kestrel is on this computer |

These also work while a turn runs.

## Your own tools

`tools.register` gives the model a tool that runs in your program: `name`, `description`, `parameters?` (a JSON Schema) and `read_only?`. A tool that is `read_only` runs without approval.

When the model calls it, Kestrel sends you a request, `tool.invoke`. Answer it within 60 seconds:

```json
{"jsonrpc":"2.0","id":"cb-1","method":"tool.invoke","params":{"name":"ticket_lookup","arguments":{"id":"42"}}}
{"jsonrpc":"2.0","id":"cb-1","result":{"content":"Ticket 42 is open","is_error":false}}
```

## Answers as JSON

With a [JSON Schema](https://json-schema.org) as the `schema` of a `session.prompt`, the turn ends with an `answer` that fits it. The model can use its tools first, and Kestrel lets it correct an answer that does not fit:

```json
{"jsonrpc":"2.0","id":2,"method":"session.prompt","params":{"prompt":"How risky are my changes?","schema":{"type":"object","properties":{"risk":{"enum":["low","medium","high"]}},"required":["risk"]}}}
{"jsonrpc":"2.0","id":2,"result":{"answer":{"risk":"low"},"outcome":"finished","reply":"{\n  \"risk\": \"low\"\n}"}}
```

The result has more fields than shown here. `answer` is null if there is none, for example because the turn was stopped or the model gave up. The same `schema` works in `POST /v1/prompt`, and in the tool `agent_prompt` of `kestrel serve --mcp`.

On the command line, `--schema` takes a file or the schema itself. Only the JSON goes to the output, and everything else to the error output:

```bash
kestrel run "How risky are my changes?" --schema risk.json | jq -r .risk
```

This is new in version 0.10.0. Kestrel checks types, limits, choices, patterns, common formats, objects, lists and `$ref` inside the same schema. It ignores other keywords, such as `contains`.

## Questions

With `"questions": true` in a `session.prompt`, the model can ask your user to decide something. Kestrel then sends you a request, `question.ask`, and waits for the answer as long as it takes. Answer with one of the options, other words, or null for no answer:

```json
{"jsonrpc":"2.0","id":"cb-2","method":"question.ask","params":{"text":"Which color?","options":["Red","Blue"]}}
{"jsonrpc":"2.0","id":"cb-2","result":{"answer":"Blue"}}
```

An MCP server can also ask while one of its tools runs, for example which account to use. The question then has the name of the `server`. With a `url`, the server wants your user to open that page, such as one to sign in: open it in their browser only if they choose the first option, and answer with that option. What they answer goes to the server, and not to the model.

If the turn is stopped, the question is void. Without `questions`, and always over HTTP, the model decides by itself.

## Events

Each has a `type`. New versions can add types and fields, so skip what you do not know.

| `type` | Fields | |
|---|---|---|
| `step_started` | `step`, `max_steps`, `model` | The model is asked |
| `status` | `activity`, `detail` | What Kestrel is doing, such as `thinking` or `running_tool` |
| `text_delta`, `thinking_delta` | `text` | The next part of the reply, or of the model's thoughts |
| `reply_discarded` | | The text of this step so far is void, as it starts again |
| `tool_call_requested` | `id`, `name`, `arguments` | |
| `tool_call_completed` | `id`, `name`, `is_error`, `preview`, `duration_ms` | |
| `edits_checked` | `passed`, `report` | Whether the edited code compiles |
| `context_compacted` | `before_est_tokens`, `after_est_tokens` | Earlier messages were replaced by a summary |
| `retry_scheduled` | `attempt`, `wait_ms`, `reason` | A request failed and is sent again |
| `model_failover` | `from`, `to`, `reason` | Another model took over |
| `fallback_activated` | `reason` | |
| `architect_plan_generated` | `model`, `plan_preview` | The plan of the planner model |
| `steered`, `steering_blocked` | `text`, or `reason` | The model got your message, or a hook refused it |
| `notice` | `text` | Something you should know, such as a hook that failed |
| `subagent` | `id`, `role`, `event` | An event of a subagent |
| `turn_stopped` | | |
| `turn_finished` | `steps`, `usage`, `cost_usd`, `outcome`, `session_id`, `answer?` | `answer` is there with a [`schema`](#answers-as-json). `outcome` is `finished`, `step_limit`, `spending_limit`, `checks_failed` or `stopped` |

From version 0.11.0 on, `kestrel serve --stdio` also sends the notification `task.ended` when a background command of the model has ended by itself, which can be long after the prompt. Its `params` have the `id`, `label`, `command`, `exit_code` (null if a signal ended it), `log_path`, `started_at` and `finished_at`. The model hears of it with the next prompt.

`kestrel run` ends with code 0 when the task is done, 3 when it ran out of steps or reached the spending limit, and 1 when it failed. With `--schema`, 1 also stands for no answer that fits.

## Errors

| Code | |
|---|---|
| -32700 | Not JSON |
| -32601 | There is no such method |
| -32602 | A parameter is missing or wrong |
| -32000 | It failed; the message says why |
| -32004 | There is no such skill or command |
| -32009 | A turn is running |
| -32010 | Not run, because the turn it waited for was stopped |

## Over HTTP

Every request needs the header `Authorization: Bearer <token>`, except `/health`. Kestrel prints the token when it starts, or you set it in `KESTREL_HTTP_TOKEN`. Parameters go into a JSON body and are the same as above. An error has a status of 400 or more, and the body `{"error":"…"}`.

| Address | Like |
|---|---|
| `GET /health` | Whether it runs |
| `POST /v1/prompt` | `session.prompt`. With the header `Accept: text/event-stream`, it answers with the events, followed by one named `done` that has the result. They all come at the end |
| `POST /v1/codemode` | `codemode.exec` |
| `GET /v1/models` | `models.list`. With `?live=true`, it asks the providers that you have keys for |
| `GET /v1/usage` | `usage.report`, such as `?days=7&here=true` |
| `POST /v1/suggest` | `code.suggest`. Over HTTP, it waits for a running prompt |
| `POST /v1/completions` | The same in the format of OpenAI's completions, for editors such as Zed: `prompt`, with the marks of Qwen or StarCoder for the cursor, or with a `suffix`. The answer has one choice |
| `GET /v1/skills` | `skills.list` |
| `GET /v1/plugins` | `plugins.list` |
| `GET /v1/subagents` | `subagents.list` |
| `GET /v1/commands` | `commands.list` |
| `POST /v1/commands/expand` | `commands.expand` |
| `GET /v1/memory` | `memory.list` |
| `POST /v1/memory` | `memory.save` |
| `GET /v1/worktrees` | `worktree.list` |
| `POST /v1/repo-map` | `intel.repo_map` |

```bash
curl http://127.0.0.1:7788/v1/prompt \
  -H "Authorization: Bearer $KESTREL_HTTP_TOKEN" \
  -d '{"prompt":"What does this project do?"}'
```
