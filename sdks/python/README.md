# `kestrel-code-sdk` — Official Python SDK for Kestrel

Zero-dependency Python 3.9+ SDK (sync & async) for [Kestrel](https://github.com/adeyemiadekunle/kestrel).

## Install

```bash
pip install kestrel-code-sdk
```

Requires the [`kestrel` program](https://github.com/adeyemiadekunle/kestrel#install) on your `PATH` (or pass `binary_path=...`).

## Quick Start

```python
from kestrel_sdk import KestrelClient

with KestrelClient(workspace=".", model="gemini/gemini-4-neon") as client:
    # read_only=True: changes nothing, so it runs without approval (the default is False).
    @client.tool(description="Look up internal ticket status by ID", read_only=True)
    def ticket_lookup(args: dict) -> str:
        return f"TICKET-{args['id']}: open"

    for ev in client.stream_prompt("Inspect Cargo.toml and summarize the workspace"):
        print(ev)

    out = client.exec_code('return tools.ticket_lookup({ id: "42" });')
    print(out.content)
```

Prompts and Code Mode runs have no time limit unless you pass `timeout=<seconds>`; other calls use the client's `timeout` (120 s).

## Steer, stop and queue

While a prompt runs, call these from another thread, or use `AsyncKestrelClient`:

```python
client.steer("Leave the tests alone")           # the model sees it at its next step
client.switch_model("openai/gpt-6.2-sol", queue=True)  # waits for the turn to end
client.stop()                                   # ends the turn; its result has stopped=True
```

`client.prompt(..., queue=True)` also waits for the running turn, and is dropped if that turn is stopped. Do not queue from inside a host tool: the turn waits for the tool, so neither would end.

## Questions and a spending limit

These need Kestrel 0.10.0. With `on_question`, the model can ask the user something while it works, such as which of two behaviours they want:

```python
def ask(question):
    print(question.text, question.options)
    return input("> ") or None  # one of the options, other words, or None for no answer

with KestrelClient(workspace=".", max_cost_usd=2.00, on_question=ask) as client:
    result = client.prompt("Add a dark mode")
    if result.outcome == "spending_limit":
        client.set_max_cost(5.00)       # for the whole session; None removes the limit
        client.prompt("Go on")
```

The turn waits for the answer as long as it takes. `AsyncKestrelClient` also takes an `async def`. Without `on_question`, the model decides by itself.

MCP servers can ask too. `question.server` then has the name of the server. With a `question.url`, it wants the user to open that page: open it only if they choose the first option, and return that option.

## Answers as JSON

With a JSON Schema, the result has an `answer` that fits it. This needs Kestrel 0.10.0:

```python
schema = {
    "type": "object",
    "properties": {"risk": {"enum": ["low", "medium", "high"]}},
    "required": ["risk"],
}
result = client.prompt("How risky are my changes?", schema=schema)
print(result.answer["risk"] if result.answer else "no answer")
```

`answer` is None if there is none, for example because the turn was stopped. `stream_prompt`, `AsyncKestrelClient` and the HTTP client take `schema` as well.

`outcome` is `finished`, `step_limit`, `spending_limit`, `checks_failed` or `stopped`. Costs are estimated from list prices.

## How much the model thinks

This needs Kestrel 0.10.0. `KestrelClient(thinking="high")` takes `low`, `medium`, `high`, `xhigh` or `max`. `client.set_thinking("low")` changes it between prompts and returns the level that the model really gets, as not every model has all of them. None goes back to the settings of the user.

## Go back, and keep sessions

This needs Kestrel 0.10.0.

```python
client.prompt("Add a dark mode")
back = client.rewind(1)             # before the last message, with the files; back["text"] is the message
client.compact("the API design")    # summarizes older messages, and keeps what you name (from 0.11.0 on)
client.context()["parts"]           # what fills the context (from 0.11.0 on)
copy = client.fork()                # saves the conversation as it is now, and returns the ID of the copy
client.save("dark mode")            # Kestrel saves a session only if you ask for it

client.sessions("dark")             # the saved ones in which this was said; without words, all of them
client.resume("dark mode")          # by ID or name, also in another program
print(client.export_markdown())     # the conversation as a document
```

`client.messages()` lists the messages you can go back to. `rewind(1, keep_files=True)` leaves the files as they are.

## What it has used and cost

This needs Kestrel 0.10.0. `client.usage_report(days=7)` adds up what Kestrel has used on this computer, by model, project and day, with your own programs. `only_here=True` leaves the other projects out:

```python
for row in client.usage_report()["by_model"]:
    print(row["name"], row["requests"], row["cost_usd"])
```

If an administrator has set rules for the computer, they hold for your program too, and `client.info()["administrator_rules"]` lists them.

From version 0.11.0 on, Kestrel can [report its work](https://github.com/adeyemiadekunle/kestrel#reports-for-your-company) to the OpenTelemetry collector of your company, without anything of the conversations. This is a setting, so your program does not change. `client.info()["reports_to"]` is the address, or `None`.

## Several folders, and background commands

This needs Kestrel 0.11.0. `folders` lets the model work in other folders too, with the same permissions as in the workspace. `on_task_end` is called when a background command of the model has ended by itself, which can be long after the prompt:

```python
def ended(task):
    print(task["command"], "ended with", task["exit_code"])    # None if a signal ended it

client = KestrelClient(workspace=".", folders=["../api"], on_task_end=ended)
```

The model hears of it with the next prompt. Over HTTP, start the daemon with `--add-dir ../api`. It cannot tell you when a command ends.

## Suggest code at a cursor

This needs Kestrel 0.11.0, for an editor or a tool of your own:

```python
client = KestrelClient(workspace=".", suggestion_model="deepseek/deepseek-flash")
found = client.suggest("total = sum(", ")\n", path="cart.py", others={"item.py": "class Item: ..."})
print(found["text"], found["cost_usd"])     # the text is None if there is nothing to add
```

It works during a prompt too, and is no part of the conversation. Without `suggestion_model`, the one in the settings counts.

## HTTP daemon

`kestrel serve --http` requires a bearer token. It prints one at startup unless `KESTREL_HTTP_TOKEN` is set, which this client also reads:

```python
from kestrel_sdk import KestrelHttpClient

client = KestrelHttpClient("http://127.0.0.1:7788", token="...")
print(client.prompt("Check diagnostics").reply)
```

Set a spending limit when you start it: `kestrel --max-cost 2 serve --http 127.0.0.1:7788`. The model cannot ask questions over HTTP.
