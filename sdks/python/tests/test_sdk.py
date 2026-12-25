import asyncio
import json
import os
import pathlib
import tempfile
import threading
import time
import unittest
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Callable

import re
import subprocess

from kestrel_sdk import AsyncKestrelClient, KestrelClient, KestrelHttpClient, KestrelRpcError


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
                binary_path=resolve_kestrel_binary(),
                env={"KESTREL_TRUST_STORE": str(trust_file)},
            ) as client:
                info = client.info()
                self.assertEqual(info["model"], "mock://echo")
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

    def test_changes_can_be_shown_undone_and_done_again(self) -> None:
        with tempfile.TemporaryDirectory(prefix="kestrel-py-undo-") as tmp:
            file = pathlib.Path(tmp) / "notes.py"
            file.write_text("def before(): pass\n", encoding="utf-8")
            with KestrelClient(
                workspace=tmp, model="mock://echo", binary_path=resolve_kestrel_binary()
            ) as client:
                code = 'tools.write_file({ path: "notes.py", content: "def after(): pass\\n" })'
                self.assertFalse(client.exec_code(code).is_error)
                self.assertIn("notes.py", "".join(client.diff()))
                self.assertEqual(len(client.undo()), 1)
                self.assertIn("before", file.read_text(encoding="utf-8"))
                self.assertEqual(len(client.redo()), 1)
                self.assertIn("after", file.read_text(encoding="utf-8"))
                self.assertIn("notes.py", client.repo_map())
                self.assertEqual(client.plugins.list(), [])
                self.assertEqual(client.worktrees.list(), [])

    def test_http_client_authenticates_with_token(self) -> None:
        with tempfile.TemporaryDirectory(prefix="kestrel-py-http-") as tmp:
            daemon = subprocess.Popen(
                [resolve_kestrel_binary(), "-w", tmp, "-m", "mock://echo"]
                + ["serve", "--http", "127.0.0.1:0"],
                env={**os.environ, "KESTREL_HTTP_TOKEN": "test-token"},
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                assert daemon.stderr is not None
                url = None
                while url is None:
                    line = daemon.stderr.readline()
                    self.assertTrue(line, "daemon exited before listening")
                    url = re.search(r"http://[\d.]+:\d+", line)
                client = KestrelHttpClient(url[0], token="test-token")
                self.assertIn("42", client.exec_code("return 42;").content)
                self.assertIn("hi", client.prompt("hi").reply)
                with self.assertRaises(KestrelRpcError) as denied:
                    KestrelHttpClient(url[0], token="wrong").exec_code("return 1;")
                self.assertEqual(denied.exception.code, 401)
            finally:
                daemon.kill()
                daemon.wait()
                daemon.stderr.close()

    def test_running_turn_can_be_steered_and_stopped(self) -> None:
        arrived, release = threading.Event(), threading.Event()

        class Held(BaseHTTPRequestHandler):
            def do_POST(self) -> None:
                self.rfile.read(int(self.headers["content-length"]))
                arrived.set()
                release.wait(20)

            def log_message(self, *_args: object) -> None:
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Held)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            with tempfile.TemporaryDirectory() as ws, KestrelClient(
                workspace=ws,
                model="openai/a",
                base_url=f"http://127.0.0.1:{server.server_port}",
                api_key="test-key",
                binary_path=resolve_kestrel_binary(),
            ) as client, ThreadPoolExecutor() as pool:
                running = pool.submit(client.prompt, "hi")
                self.assertTrue(arrived.wait(20))
                self.assertTrue(client.steer("be brief"))
                with self.assertRaisesRegex(KestrelRpcError, "queue"):
                    client.switch_model("openai/b")
                switched = pool.submit(client.switch_model, "openai/b", queue=True)
                self.assertTrue(client.stop())
                result = running.result(20)
                self.assertTrue(result.stopped)
                self.assertEqual(result.unsent, ["be brief"])
                self.assertEqual(switched.result(20)["model"], "openai/b")
                self.assertFalse(client.stop())
        finally:
            release.set()
            server.shutdown()
            server.server_close()

    def test_closing_during_a_turn_also_ends_its_command(self) -> None:
        command = "echo $$ > pid.tmp; mv pid.tmp pid; sleep 300; true"
        call = {
            "index": 0,
            "id": "c",
            "type": "function",
            "function": {"name": "bash", "arguments": json.dumps({"command": command})},
        }
        choice = {"delta": {"tool_calls": [call]}, "finish_reason": "tool_calls"}
        body = f"data: {json.dumps({'choices': [choice]})}\n\ndata: [DONE]\n\n".encode()

        class Model(BaseHTTPRequestHandler):
            def do_POST(self) -> None:
                self.rfile.read(int(self.headers["content-length"]))
                self.send_response(200)
                self.send_header("content-type", "text/event-stream")
                self.send_header("content-length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_args: object) -> None:
                pass

        def runs(pid: int) -> bool:
            try:
                os.kill(pid, 0)
                return True
            except ProcessLookupError:
                return False

        def until(done: Callable[[], bool]) -> None:
            end = time.monotonic() + 20
            while not done():
                self.assertLess(time.monotonic(), end, "it took too long")
                time.sleep(0.02)

        server = ThreadingHTTPServer(("127.0.0.1", 0), Model)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            with tempfile.TemporaryDirectory() as ws, ThreadPoolExecutor() as pool:
                client = KestrelClient(
                    workspace=ws,
                    # In the sandbox of Linux, the command would only know its number in there.
                    sandbox="env-scrub",
                    model="openai/a",
                    base_url=f"http://127.0.0.1:{server.server_port}",
                    api_key="test-key",
                    binary_path=resolve_kestrel_binary(),
                )
                running = pool.submit(client.prompt, "go")
                file = pathlib.Path(ws) / "pid"
                until(file.exists)
                pid = int(file.read_text())
                self.assertTrue(runs(pid))
                client.close()
                running.exception(20)
                until(lambda: not runs(pid))
        finally:
            server.shutdown()
            server.server_close()

    def test_tools_need_approval_unless_marked_read_only(self) -> None:
        with tempfile.TemporaryDirectory(prefix="kestrel-py-ro-") as tmp:
            with KestrelClient(
                workspace=tmp,
                model="mock://echo",
                mode="read-only",
                binary_path=resolve_kestrel_binary(),
            ) as client:
                calls = []
                client.register_tool("deploy", "Deploys", lambda a: calls.append(a) or "done")
                client.exec_code("return tools.deploy({});")
                self.assertEqual(calls, [])

    def test_exited_process_reports_its_stderr(self) -> None:
        with tempfile.TemporaryDirectory(prefix="kestrel-py-exit-") as tmp:
            fake = pathlib.Path(tmp) / "fake"
            # More stderr than a pipe holds, to show that it is being read.
            fake.write_text(
                "#!/bin/sh\nhead -c 300000 /dev/zero | tr '\\0' 'x\\n' >&2\n"
                "echo >&2; echo fatal: bad config >&2; exit 3\n"
            )
            fake.chmod(0o755)
            client = KestrelClient(binary_path=str(fake), timeout=20)
            try:
                with self.assertRaisesRegex(KestrelRpcError, "bad config"):
                    client.info()
            finally:
                client.close()


if __name__ == "__main__":
    unittest.main()
