# `kestrel-sdk` — Official Python SDK for Kestrel

Zero-dependency Python 3.9+ SDK (sync & async) for [Kestrel](https://github.com/adeyemiadekunle/kestrel).

## Install

```bash
pip install kestrel-sdk
```

Requires the `kestrel` CLI binary on your `PATH` (or pass `binary_path=...`).

## Quick Start

```python
from kestrel_sdk import KestrelClient

with KestrelClient(workspace=".", model="gemini/gemini-3.5-flash") as client:
    @client.tool(description="Look up internal ticket status by ID")
    def ticket_lookup(args: dict) -> str:
        return f"TICKET-{args['id']}: open"

    for ev in client.stream_prompt("Inspect Cargo.toml and summarize the workspace"):
        print(ev)

    out = client.exec_code('return tools.ticket_lookup({ id: "42" });')
    print(out.content)
```
