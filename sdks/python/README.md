# `kestrel-code-sdk` — Official Python SDK for Kestrel

Zero-dependency Python 3.9+ SDK (sync & async) for [Kestrel](https://github.com/adeyemiadekunle/kestrel).

## Install

```bash
pip install kestrel-code-sdk
```

Requires the [`kestrel` program](https://github.com/adeyemiadekunle/kestrel#quick-install) on your `PATH` (or pass `binary_path=...`).

## Quick Start

```python
from kestrel_sdk import KestrelClient

with KestrelClient(workspace=".", model="gemini/gemini-3.5-flash") as client:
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

## HTTP daemon

`kestrel serve --http` requires a bearer token. It prints one at startup unless `KESTREL_HTTP_TOKEN` is set, which this client also reads:

```python
from kestrel_sdk import KestrelHttpClient

client = KestrelHttpClient("http://127.0.0.1:7788", token="...")
print(client.prompt("Check diagnostics").reply)
```
