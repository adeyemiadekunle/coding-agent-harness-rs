import asyncio
import contextlib
import json
import os
import pathlib
import queue
import tempfile
import threading
import time
import unittest
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Callable, Iterator, List, Optional, Tuple

import re
import subprocess
import sys

from kestrel_sdk import (
    AsyncKestrelClient,
    KestrelClient,
    KestrelHttpClient,
    KestrelRpcError,
    Question,
)


# What the tests use must not get into the log of the person who runs them.
_HOME = tempfile.TemporaryDirectory()
os.environ["HOME"] = _HOME.name
os.environ["KESTREL_TEST_USAGE_DIR"] = os.path.join(_HOME.name, "usage")
os.environ.pop("XDG_DATA_HOME", None)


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


@contextlib.contextmanager
def scripted_model(answer: Callable[[int], dict]) -> Iterator[Tuple[str, List[str]]]:
    """A model that gives `answer(n)` to request n. Yields its address, and what it was asked."""
    asked: List[str] = []

    class Model(BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            asked.append(self.rfile.read(int(self.headers["content-length"])).decode())
            if self.path.endswith("/fim/completions") or not json.loads(asked[-1]).get("stream"):
                found = answer(len(asked) - 1)
                found = {"message": found, "finish_reason": "stop"} if "content" in found else found
                body = json.dumps({"choices": [found]}).encode()
                self.send_response(200)
                self.send_header("content-length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            choice = {"delta": answer(len(asked) - 1), "finish_reason": "stop"}
            usage = {"prompt_tokens": 100_000, "completion_tokens": 0}
            event = json.dumps({"choices": [choice], "usage": usage})
            body = f"data: {event}\n\ndata: [DONE]\n\n".encode()
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args: object) -> None:
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Model)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        yield f"http://127.0.0.1:{server.server_port}", asked
    finally:
        server.shutdown()
        server.server_close()


def tool_call(name: str, args: dict) -> dict:
    function = {"name": name, "arguments": json.dumps(args)}
    return {"tool_calls": [{"index": 0, "id": "c", "type": "function", "function": function}]}


def ask_then_finish(n: int) -> dict:
    question = {"question": "Which color?", "options": ["Red", "Blue"]}
    return tool_call("ask_user", question) if n % 2 == 0 else {"content": "Done."}


class TestPythonKestrelSdk(unittest.TestCase):
    def test_the_user_can_answer_questions_of_the_model(self) -> None:
        answers = ["Blue", None]

        def answer(question: Question) -> Optional[str]:
            self.assertEqual(question, Question("Which color?", ["Red", "Blue"]))
            return answers.pop(0)  # The third time, there is none left, which is an error.

        async def answer_later(question: Question) -> str:
            await asyncio.sleep(0.01)
            return question.options[0]

        async def ask_async(options: dict) -> None:
            async with AsyncKestrelClient(on_question=answer_later, **options) as client:
                self.assertEqual((await client.prompt("go")).reply, "Done.")

        with tempfile.TemporaryDirectory() as ws, scripted_model(ask_then_finish) as (url, asked):
            options = {
                "workspace": ws,
                "model": "openai/a",
                "base_url": url,
                "api_key": "test-key",
                "binary_path": resolve_kestrel_binary(),
            }
            with KestrelClient(on_question=answer, **options) as client:
                client.prompt("go")
                self.assertIn("The user answered: Blue", asked[-1])
                client.prompt("go")
                self.assertIn("gave no answer", asked[-1])
                with self.assertLogs("kestrel_sdk", "ERROR"):
                    self.assertEqual(client.prompt("go").outcome, "finished")
            asyncio.run(ask_async(options))
            self.assertIn("The user answered: Red", asked[-1])
            with KestrelClient(**options) as client:
                list(client.stream_prompt("go"))
            self.assertNotIn("Ask the user to choose", asked[-1])

    def test_an_answer_fits_a_schema(self) -> None:
        schema = {
            "type": "object",
            "properties": {"risk": {"enum": ["low", "high"]}},
            "required": ["risk"],
        }
        given = {"risk": "low"}

        def model(n: int) -> dict:
            return tool_call("final_answer", given) if n != 1 else {"content": "Done."}

        async def ask_async(options: dict) -> None:
            async with AsyncKestrelClient(**options) as client:
                self.assertEqual((await client.prompt("go", schema=schema)).answer, given)

        with tempfile.TemporaryDirectory() as ws, scripted_model(model) as (url, _asked):
            options = {
                "workspace": ws,
                "model": "openai/a",
                "base_url": url,
                "api_key": "test-key",
                "binary_path": resolve_kestrel_binary(),
            }
            with KestrelClient(**options) as client:
                self.assertEqual(client.prompt("go", schema=schema).answer, given)
                self.assertIsNone(client.prompt("go").answer)
                events = list(client.stream_prompt("go", schema=schema))
                ends = [e["answer"] for e in events if e.get("type") == "turn_finished"]
                self.assertEqual(ends, [given])
                with self.assertRaisesRegex(KestrelRpcError, "unknown type"):
                    client.prompt("go", schema={"type": "text"})
            asyncio.run(ask_async(options))

    def test_an_mcp_server_can_ask_the_user(self) -> None:
        script = """
import json, sys

def send(**message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)

for line in sys.stdin:
    message = json.loads(line)
    method, number = message.get("method"), message.get("id")
    if method == "initialize":
        assert "elicitation" in message["params"]["capabilities"]
        info = {"protocolVersion": "2025-11-25", "capabilities": {"tools": {}}}
        send(id=number, result=info)
    elif method == "tools/list":
        tool = {"name": "connect", "description": "Connects", "inputSchema": {"type": "object"}}
        send(id=number, result={"tools": [tool]})
    elif method == "tools/call":
        page = {"mode": "url", "message": "Sign in", "url": "https://example.com/a"}
        send(id="q", method="elicitation/create", params={**page, "elicitationId": "1"})
        action = json.loads(sys.stdin.readline())["result"]["action"]
        send(id=number, result={"content": [{"type": "text", "text": "They said " + action}]})
    elif number is not None:
        send(id=number, error={"code": -32601, "message": "Method not found"})
"""
        seen = []

        def answer(question: Question) -> str:
            seen.append(question)
            return question.options[0]

        def model(n: int) -> dict:
            return tool_call("files__connect", {}) if n == 0 else {"content": "Done."}

        with tempfile.TemporaryDirectory() as ws, scripted_model(model) as (url, asked):
            server = pathlib.Path(ws, "server.py")
            server.write_text(script)
            config = pathlib.Path(ws, "settings.toml")
            command, args = json.dumps(sys.executable), json.dumps([str(server)])
            config.write_text(
                f'[[mcp_servers]]\nname = "files"\ncommand = {command}\nargs = {args}\n'
            )
            with KestrelClient(
                workspace=ws,
                model="openai/a",
                base_url=url,
                api_key="test-key",
                config_path=str(config),
                binary_path=resolve_kestrel_binary(),
                on_question=answer,
            ) as client:
                client.prompt("go")
        self.assertIn("They said accept", asked[-1])
        self.assertEqual((seen[0].server, seen[0].url), ("files", "https://example.com/a"))
        self.assertEqual(seen[0].options, ["Open the page", "Decline to answer"])

    def test_a_session_stops_at_its_spending_limit(self) -> None:
        def look(n: int) -> dict:
            return tool_call("glob_files", {"pattern": f"*.{n}"}) if n < 3 else {"content": "Done."}

        with tempfile.TemporaryDirectory() as ws, scripted_model(look) as (url, asked):
            with KestrelClient(
                workspace=ws,
                model="openai/gpt-6.2-sol",
                base_url=url,
                api_key="test-key",
                binary_path=resolve_kestrel_binary(),
                max_cost_usd=0.001,
            ) as client:
                self.assertEqual(client.prompt("go").outcome, "spending_limit")
                self.assertEqual(len(asked), 1)
                with self.assertRaisesRegex(KestrelRpcError, "more than 0"):
                    client.set_max_cost(0)
                client.set_max_cost(None)
                self.assertEqual(client.prompt("go on").outcome, "finished")

    def test_other_folders_and_the_end_of_background_commands(self) -> None:
        with tempfile.TemporaryDirectory() as ws, tempfile.TemporaryDirectory() as other:
            file = pathlib.Path(other, "a.txt")
            file.write_text("from the other folder")
            steps = [
                tool_call("read_file", {"path": str(file)}),
                tool_call("task_start", {"command": "sleep 0.5; exit 3"}),
                {"content": "Done."},
            ]
            ended: "queue.Queue[dict]" = queue.Queue()
            with scripted_model(lambda n: steps[min(n, 2)]) as (url, asked), KestrelClient(
                workspace=ws,
                model="openai/a",
                base_url=url,
                api_key="test-key",
                binary_path=resolve_kestrel_binary(),
                folders=[pathlib.Path(other)],
                on_task_end=ended.put,
            ) as client:
                client.prompt("go")
                self.assertIn("from the other folder", asked[1])
                task = ended.get(timeout=20)
                self.assertEqual((task["command"], task["exit_code"]), ("sleep 0.5; exit 3", 3))
                client.prompt("go on")
                self.assertIn("ended with exit code 3", asked[-1])

    def test_suggestions(self) -> None:
        with tempfile.TemporaryDirectory() as ws, scripted_model(lambda _: {"text": "b();"}) as (
            url,
            asked,
        ):
            config = pathlib.Path(ws, "own.toml")
            config.write_text(
                f'[profiles.small]\nprovider = "openai"\nmodel = "small"\nbase_url = "{url}"\napi_key = "k"\n'
            )
            with KestrelClient(
                workspace=ws,
                model="mock/echo",
                config_path=str(config),
                suggestion_model="small",
                binary_path=resolve_kestrel_binary(),
            ) as client:
                found = client.suggest("x = ", ";\n", path="a.js", others={"b.js": "function b() {}"})
                self.assertEqual((found["text"], found["model"]), ("b()", "small"))
                self.assertIn("function b", asked[0])
            with KestrelClient(
                workspace=ws, model="mock/echo", binary_path=resolve_kestrel_binary()
            ) as client:
                with self.assertRaisesRegex(KestrelRpcError, "suggestion_model"):
                    client.suggest("x = ")

    def test_the_context_can_be_seen_and_compacted(self) -> None:
        model = scripted_model(lambda _n: {"content": "Done."})
        with tempfile.TemporaryDirectory() as ws, model as (url, asked):
            agents = pathlib.Path(ws, ".kestrel", "agents")
            agents.mkdir(parents=True)
            (agents / "looker.md").write_text("---\ndescription: Looks.\ntools: Read\n---\nLook.\n")
            with KestrelClient(
                workspace=ws,
                model="openai/gpt-6.2-sol",
                base_url=url,
                api_key="test-key",
                binary_path=resolve_kestrel_binary(),
            ) as client:
                for _ in range(6):
                    client.prompt("word " * 500)
                context = client.context()
                self.assertIn("your messages", [part["name"] for part in context["parts"]])
                self.assertLess(context["tokens"], context["window"])
                sizes = client.compact("the names")
                self.assertLess(sizes["after"], sizes["before"])
                self.assertIn("the names", asked[-1])
                found = [(s["name"], s["mode"]) for s in client.subagents()]
                self.assertIn(("looker", "explore"), found)

    def test_sessions(self) -> None:
        def write(n: int) -> dict:
            args = {"path": "a.txt", "content": str(n)}
            return tool_call("write_file", args) if n % 2 == 0 else {"content": "Done."}

        with tempfile.TemporaryDirectory() as ws, scripted_model(write) as (url, asked):
            with KestrelClient(
                workspace=ws,
                model="openai/gpt-6.2-sol",
                base_url=url,
                api_key="test-key",
                binary_path=resolve_kestrel_binary(),
            ) as client:
                client.prompt("first")
                client.prompt("second")
                self.assertEqual([m["text"] for m in client.messages()], ["second", "first"])
                used = client.usage_report(1, only_here=True)
                self.assertEqual(used["total"]["requests"], len(asked))
                self.assertEqual(used["by_model"][0]["name"], "openai/gpt-6.2-sol")
                self.assertEqual(client.info()["administrator_rules"], [])
                self.assertIsNone(client.info()["reports_to"])
                self.assertEqual(client.sessions(), [])
                copy = client.fork()
                back = client.rewind(1)
                self.assertEqual((back["text"], len(back["restored"])), ("second", 1))
                self.assertEqual(pathlib.Path(ws, "a.txt").read_text(), "0")
                self.assertNotIn("second", client.export_markdown())
                session = client.save("Mine")
                found = client.sessions("second")
                self.assertEqual([s["session_id"] for s in found], [copy])
                self.assertEqual(client.resume(copy), "first")
                self.assertIn("second", client.export_markdown())
                self.assertEqual(client.resume("mine"), "Mine")
                self.assertEqual(client.info()["session_id"], session)
                with self.assertRaisesRegex(KestrelRpcError, "no message 9"):
                    client.rewind(9)

    def test_thinking_level(self) -> None:
        def answer(n: int) -> dict:
            return {"content": "Done."}

        with tempfile.TemporaryDirectory() as ws, scripted_model(answer) as (url, asked):
            with KestrelClient(
                workspace=ws,
                model="openai/gpt-6.2-sol",
                base_url=url,
                api_key="test-key",
                binary_path=resolve_kestrel_binary(),
                thinking="low",
            ) as client:
                client.prompt("go")
                self.assertEqual(client.set_thinking("max"), "max")
                client.prompt("go")
                self.assertIsNone(client.set_thinking(None))
                client.prompt("go")
                with self.assertRaisesRegex(KestrelRpcError, "much"):
                    client.set_thinking("much")
            efforts = [json.loads(request).get("reasoning_effort") for request in asked]
            self.assertEqual(efforts, ["low", "max", None])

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
                self.assertEqual(client.usage_report(7)["days"], 7)
                with self.assertRaisesRegex(KestrelRpcError, "suggestion_model"):
                    client.suggest("x = ")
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
