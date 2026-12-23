import asyncio
import os
import pathlib
import tempfile
import unittest

from kestrel_sdk import AsyncKestrelClient, KestrelClient


def resolve_kestrel_binary() -> str:
    env_bin = os.environ.get("KESTREL_BIN")
    if env_bin:
        return env_bin
    repo_root = pathlib.Path(__file__).resolve().parents[3]
    exe = "kestrel.exe" if os.name == "nt" else "kestrel"
    for profile in ("debug", "release"):
        candidate = repo_root / "target" / profile / exe
        if candidate.is_file():
            return str(candidate)
    return "kestrel"


class TestPythonKestrelSdk(unittest.TestCase):
    def test_sync_client_streaming_callbacks_skills_commands_and_memory(self) -> None:
        with tempfile.TemporaryDirectory(prefix="kestrel-py-sdk-") as tmp:
            ws = pathlib.Path(tmp)
            trust_file = ws / "trust.json"
            (ws / "README.md").write_text("# Python SDK Test Repo\n", encoding="utf-8")
            sk_dir = ws / ".kestrel" / "skills" / "py-checks" / "references"
            sk_dir.mkdir(parents=True)
            (ws / ".kestrel" / "skills" / "py-checks" / "SKILL.md").write_text(
                "---\nname: py-checks\ndescription: Python typing rules\ntags: [python]\n---\nUse type annotations.\n",
                encoding="utf-8",
            )
            (sk_dir / "typing.txt").write_text("mypy --strict\n", encoding="utf-8")

            with KestrelClient(
                workspace=str(ws),
                model="mock://echo",
                mode="workspace-write",
                execution_mode="code",
                binary_path=resolve_kestrel_binary(),
                env={"KESTREL_TRUST_STORE": str(trust_file)},
            ) as client:
                info = client.info()
                self.assertEqual(info["model"], "mock://echo")
                self.assertEqual(info["execution_mode"], "code")
                self.assertTrue(len(client.models.list("gemini")) > 0)

                # Register bidirectional Python host tool via @client.tool decorator
                # (including a nested client RPC call back into Kestrel while tool.invoke is in flight!)
                client.memory.save(
                    "Ticket 99 belongs to billing-api",
                    key="ticket_99",
                    tags=["tickets"],
                    importance=4,
                )

                @client.tool(
                    name="py_ticket_lookup",
                    description="Lookup ticket status from Python host callback",
                    parameters={
                        "type": "object",
                        "properties": {"id": {"type": "string"}},
                        "required": ["id"],
                    },
                    read_only=True,
                )
                def py_ticket_lookup(args: dict) -> str:
                    hits = client.memory.search(f"Ticket {args['id']}")
                    return f"PY-TICKET-{args['id']}: verified (mem={len(hits)})"

                cm = client.exec_code(
                    'const r = tools.py_ticket_lookup({ id: "99" }); return { out: r.content };'
                )
                self.assertFalse(cm.is_error, cm.content)
                self.assertIn("PY-TICKET-99: verified (mem=1)", cm.content)

                # Streaming prompt + slash command expansion + flat event payload shape
                events = list(client.stream_prompt("/test README.md"))
                done = [e for e in events if e.get("type") == "PromptCompleted"]
                self.assertEqual(len(done), 1)
                self.assertIn("README.md", done[0]["result"].reply)
                step_events = [e for e in events if e.get("type") == "step_started"]
                self.assertTrue(step_events and isinstance(step_events[0].get("step"), int))

                # Synchronous on_event listener runs off the RPC reader thread and can call RPCs safely
                import threading

                ev_done = threading.Event()
                nested_mem_hits = []

                def on_ev(ev: dict) -> None:
                    if ev.get("type") == "step_started" and not ev_done.is_set():
                        nested_mem_hits.append(len(client.memory.search("Ticket 99")))
                        ev_done.set()

                client.prompt("Check event callback", on_event=on_ev)
                self.assertTrue(ev_done.wait(timeout=5.0), "on_event callback did not complete")
                self.assertEqual(nested_mem_hits, [1])

                # Skills & commands
                skills = client.skills.list("typing")
                self.assertTrue(any(s["name"] == "py-checks" for s in skills))
                loaded = client.skills.load("py-checks")
                self.assertIn("type annotations", loaded["body"])
                self.assertIn(
                    "mypy --strict",
                    client.skills.read_resource("py-checks", "references/typing.txt"),
                )
                cmds = client.commands.list()
                self.assertTrue(any(c["name"] == "refactor" for c in cmds))

                # Durable memory
                client.memory.save(
                    "Always run unittest", key="py_test_rule", tags=["python"], importance=5
                )
                hits = client.memory.search("unittest")
                self.assertGreaterEqual(len(hits), 1)
                self.assertTrue(client.memory.delete("py_test_rule", "workspace"))

    def test_async_client_streaming_and_codemode(self) -> None:
        async def run() -> None:
            with tempfile.TemporaryDirectory(prefix="kestrel-py-async-") as tmp:
                ws = pathlib.Path(tmp)
                trust_file = ws / "trust.json"
                async with AsyncKestrelClient(
                    workspace=str(ws),
                    model="mock://echo",
                    mode="read-only",
                    binary_path=resolve_kestrel_binary(),
                    env={"KESTREL_TRUST_STORE": str(trust_file)},
                ) as client:
                    info = await client.info()
                    self.assertEqual(info["model"], "mock://echo")
                    seen_done = False
                    async for ev in client.stream_prompt("Async ping"):
                        if ev.get("type") == "PromptCompleted":
                            seen_done = True
                            self.assertIn("Async ping", ev["result"].reply)
                    self.assertTrue(seen_done)
                    res = await client.exec_code("return 21 * 2;")
                    self.assertFalse(res.is_error)
                    self.assertIn("42", res.content)

        asyncio.run(run())


if __name__ == "__main__":
    unittest.main()
