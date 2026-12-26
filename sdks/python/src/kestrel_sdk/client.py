from __future__ import annotations

import asyncio
import collections
import inspect
import json
import logging
import os
import queue
import subprocess
import threading
import urllib.error
import urllib.request
from dataclasses import dataclass, field
from typing import (
    Any,
    AsyncIterator,
    Awaitable,
    Callable,
    Deque,
    Dict,
    Iterator,
    List,
    Optional,
    Sequence,
    Tuple,
    Union,
)

_log = logging.getLogger("kestrel_sdk")


class KestrelRpcError(RuntimeError):
    """Raised when a Kestrel JSON-RPC or HTTP call returns an error."""

    def __init__(self, message: str, code: int = -32000, data: Any = None) -> None:
        super().__init__(message)
        self.code = code
        self.data = data


def _cursor(
    before: str, after: str, path: str, others: Optional[Dict[str, str]]
) -> Dict[str, Any]:
    parts = [{"path": name, "text": text} for name, text in (others or {}).items()]
    return {"path": path, "before": before, "after": after, "others": parts}


@dataclass
class PromptResult:
    reply: str
    usage: Dict[str, Any] = field(default_factory=dict)
    estimated_cost_usd: float = 0.0
    turns_completed: int = 0
    session_id: str = ""
    stopped: bool = False
    """Whether `stop()` ended the turn early."""
    unsent: List[str] = field(default_factory=list)
    """Messages given to `steer()` that the model never saw, because the turn was stopped."""
    outcome: str = ""
    """How the turn ended: `finished`, `step_limit`, `spending_limit`, `checks_failed` or
    `stopped`. New versions can add others."""
    answer: Any = None
    """The answer to a prompt with a `schema`. None if the turn ended before the model gave one."""

    @classmethod
    def from_dict(cls, data: Dict[str, Any]) -> "PromptResult":
        return cls(
            reply=str(data.get("reply", "")),
            usage=dict(data.get("usage", {})),
            estimated_cost_usd=float(data.get("estimated_cost_usd", 0.0)),
            turns_completed=int(data.get("turns_completed", 0)),
            session_id=str(data.get("session_id", "")),
            stopped=bool(data.get("stopped", False)),
            unsent=list(data.get("unsent", [])),
            outcome=str(data.get("outcome", "")),
            answer=data.get("answer"),
        )


@dataclass
class Question:
    """Something that the model, or an MCP server, wants to know from the user."""

    text: str
    options: List[str]
    """Answers to choose from, the one the model recommends first."""
    server: Optional[str] = None
    """The MCP server that asks. Without one, it is the model."""
    url: Optional[str] = None
    """A page that the server wants the user to open. Open it only if they choose the first option."""


@dataclass
class CodeExecResult:
    content: str
    is_error: bool


# Marks "use the client's default timeout", because None means "no timeout".
_DEFAULT_TIMEOUT: Any = object()


class _SkillsApi:
    def __init__(self, client: "KestrelClient") -> None:
        self._c = client

    def list(self, query: Optional[str] = None) -> List[Dict[str, Any]]:
        params = {"query": query} if query else {}
        return list(self._c.rpc("skills.list", params).get("skills", []))

    def load(self, name: str) -> Dict[str, Any]:
        return dict(self._c.rpc("skills.load", {"name": name}))

    def read_resource(self, name: str, path: str) -> str:
        return str(self._c.rpc("skills.read_resource", {"name": name, "path": path})["content"])


class _PluginsApi:
    def __init__(self, client: "KestrelClient") -> None:
        self._c = client

    def list(self) -> List[Dict[str, Any]]:
        return list(self._c.rpc("plugins.list", {}).get("plugins", []))


class _CommandsApi:
    def __init__(self, client: "KestrelClient") -> None:
        self._c = client

    def list(self) -> List[Dict[str, Any]]:
        return list(self._c.rpc("commands.list", {}).get("commands", []))

    def expand(self, input_text: str) -> Dict[str, str]:
        return dict(self._c.rpc("commands.expand", {"input": input_text}))


class _MemoryApi:
    def __init__(self, client: "KestrelClient") -> None:
        self._c = client

    def save(
        self,
        content: str,
        *,
        key: Optional[str] = None,
        tags: Optional[List[str]] = None,
        scope: str = "workspace",
        importance: int = 3,
    ) -> Dict[str, Any]:
        return dict(
            self._c.rpc(
                "memory.save",
                {
                    "content": content,
                    "key": key,
                    "tags": tags or [],
                    "scope": scope,
                    "importance": importance,
                },
            )
        )

    def search(
        self,
        query: str,
        *,
        scope: Optional[str] = None,
        limit: int = 10,
    ) -> List[Dict[str, Any]]:
        return list(
            self._c.rpc(
                "memory.search", {"query": query, "scope": scope, "limit": limit}
            ).get("hits", [])
        )

    def list(self, scope: Optional[str] = None) -> List[Dict[str, Any]]:
        params = {"scope": scope} if scope else {}
        return list(self._c.rpc("memory.list", params).get("entries", []))

    def delete(self, id_or_key: str, scope: Optional[str] = None) -> bool:
        return bool(
            self._c.rpc("memory.delete", {"id_or_key": id_or_key, "scope": scope}).get(
                "deleted", False
            )
        )


class _WorktreesApi:
    def __init__(self, client: "KestrelClient") -> None:
        self._c = client

    def list(self) -> List[Dict[str, Any]]:
        return list(self._c.rpc("worktree.list", {}).get("worktrees", []))

    def create(
        self, *, label: Optional[str] = None, base: Optional[str] = None
    ) -> Dict[str, Any]:
        return dict(self._c.rpc("worktree.create", {"label": label, "base": base}))

    def diff(self, worktree_id: str) -> str:
        return str(self._c.rpc("worktree.diff", {"id": worktree_id}).get("diff", ""))

    def merge(self, worktree_id: str, *, cleanup: bool = True) -> Dict[str, Any]:
        return dict(self._c.rpc("worktree.merge", {"id": worktree_id, "cleanup": cleanup}))

    def remove(self, worktree_id: str, *, force: bool = True) -> Dict[str, Any]:
        return dict(self._c.rpc("worktree.remove", {"id": worktree_id, "force": force}))


class _ModelsApi:
    def __init__(self, client: "KestrelClient") -> None:
        self._c = client

    def list(self, provider: Optional[str] = None) -> List[Dict[str, Any]]:
        params = {"provider": provider} if provider else {}
        return list(self._c.rpc("models.list", params).get("models", []))


class KestrelClient:
    """Synchronous managed stdio JSON-RPC 2.0 client for Kestrel (`kestrel serve --stdio`)."""

    def __init__(
        self,
        workspace: Optional[str] = None,
        *,
        model: Optional[str] = None,
        mode: Optional[str] = None,
        sandbox: Optional[str] = None,
        base_url: Optional[str] = None,
        api_key: Optional[str] = None,
        config_path: Optional[str] = None,
        binary_path: Optional[str] = None,
        env: Optional[Dict[str, str]] = None,
        timeout: Optional[float] = 120.0,
        folders: Optional[Sequence[Union[str, "os.PathLike[str]"]]] = None,
        max_cost_usd: Optional[float] = None,
        suggestion_model: Optional[str] = None,
        thinking: Optional[str] = None,
        on_question: Optional[Callable[[Question], Optional[str]]] = None,
        on_task_end: Optional[Callable[[Dict[str, Any]], None]] = None,
    ) -> None:
        """`timeout` limits each RPC in seconds, except prompts and Code Mode runs, which take
        their own `timeout` argument and by default may run as long as they need.

        `folders` are other folders to work in, as in the workspace. They are relative to the
        folder that this program runs in.

        `max_cost_usd` stops the session, with its subagents, when it has cost that much. The
        cost is estimated from list prices.

        `suggestion_model` is the model for `suggest()`, such as "deepseek/deepseek-flash".

        `thinking` is how much the model thinks before it answers: "low", "medium", "high",
        "xhigh" or "max". More takes longer and costs more. Without it, the settings of the user
        count, or else the company behind the model decides.

        `on_question` lets the model and MCP servers ask the user something. It returns one of the options, other
        words, or None for no answer. The turn waits for it as long as it takes. It runs in a
        thread of its own. Without it, the model decides by itself.

        `on_task_end` is called when a background command of the model has ended by itself, which
        can be long after the prompt. It gets a dict with its `id`, `command` and `exit_code`. The
        model hears of it with the next prompt."""
        self._workspace = workspace
        self._model = model
        self._mode = mode
        self._sandbox = sandbox
        self._base_url = base_url
        self._api_key = api_key
        self._config_path = config_path
        self._binary_path = binary_path or os.environ.get("KESTREL_BIN") or "kestrel"
        self._extra_env = dict(env or {})
        self._timeout = timeout
        self._folders = [os.fspath(folder) for folder in folders or []]
        self._max_cost_usd = max_cost_usd
        self._suggestion_model = suggestion_model
        self._thinking = thinking
        self._on_question = on_question
        self._on_task_end = on_task_end

        self._proc: Optional[subprocess.Popen[str]] = None
        self._write_lock = threading.Lock()
        self._state_lock = threading.Lock()
        self._next_id = 1
        self._pending: Dict[int, "queue.Queue[Dict[str, Any]]"] = {}
        self._tool_handlers: Dict[str, Callable[[Dict[str, Any]], Any]] = {}
        self._event_listeners: List[Callable[[Dict[str, Any]], None]] = []
        self._event_queue: "queue.Queue[Optional[Tuple[Dict[str, Any], List[Callable[[Dict[str, Any]], None]]]]]" = (
            queue.Queue()
        )
        self._event_loop_stopped = threading.Event()
        self._reader_thread: Optional[threading.Thread] = None
        self._event_thread: Optional[threading.Thread] = None
        self._closed = False
        self._exited = False
        self._stderr_tail: "Deque[str]" = collections.deque(maxlen=50)

        self.skills = _SkillsApi(self)
        self.plugins = _PluginsApi(self)
        self.commands = _CommandsApi(self)
        self.memory = _MemoryApi(self)
        self.worktrees = _WorktreesApi(self)
        self.models = _ModelsApi(self)

        self._start()

    def _start(self) -> None:
        args = [self._binary_path]
        if self._workspace:
            args.extend(["--workspace", str(self._workspace)])
        if self._model:
            args.extend(["--model", str(self._model)])
        if self._mode:
            args.extend(["--mode", str(self._mode)])
        if self._sandbox:
            args.extend(["--sandbox", str(self._sandbox)])
        if self._base_url:
            args.extend(["--base-url", str(self._base_url)])
        if self._config_path:
            args.extend(["--config", str(self._config_path)])
        for folder in self._folders:
            args.append(f"--add-dir={folder}")
        if self._max_cost_usd is not None:
            args.extend(["--max-cost", str(self._max_cost_usd)])
        if self._suggestion_model:
            args.extend(["--suggestion-model", str(self._suggestion_model)])
        if self._thinking:
            args.extend(["--thinking", str(self._thinking)])
        args.extend(["serve", "--stdio"])

        proc_env = os.environ.copy()
        proc_env.update(self._extra_env)
        if self._api_key:
            proc_env["KESTREL_API_KEY"] = str(self._api_key)

        self._proc = subprocess.Popen(
            args,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            bufsize=1,
            env=proc_env,
        )
        self._stderr_thread = threading.Thread(
            target=self._drain_stderr, name="kestrel-rpc-stderr", daemon=True
        )
        self._stderr_thread.start()
        self._event_thread = threading.Thread(
            target=self._event_loop, name="kestrel-rpc-events", daemon=True
        )
        self._event_thread.start()
        self._reader_thread = threading.Thread(
            target=self._read_loop, name="kestrel-rpc-reader", daemon=True
        )
        self._reader_thread.start()

    def _drain_stderr(self) -> None:
        # Unread output would fill the pipe and block the harness.
        assert self._proc is not None and self._proc.stderr is not None
        for line in self._proc.stderr:
            self._stderr_tail.append(line)

    def _exit_message(self) -> str:
        self._stderr_thread.join(timeout=1.0)
        detail = "".join(list(self._stderr_tail)).strip()
        return "Kestrel stdio process exited" + (f": {detail}" if detail else "")

    def _write_json(self, payload: Dict[str, Any]) -> None:
        if self._closed or self._proc is None or self._proc.stdin is None:
            raise KestrelRpcError("Kestrel client is closed", -32001)
        raw = json.dumps(payload, separators=(",", ":")) + "\n"
        try:
            with self._write_lock:
                self._proc.stdin.write(raw)
                self._proc.stdin.flush()
        except (OSError, ValueError) as exc:
            raise KestrelRpcError(self._exit_message(), -32001) from exc

    def _read_loop(self) -> None:
        assert self._proc is not None and self._proc.stdout is not None
        try:
            for line in self._proc.stdout:
                trimmed = line.strip()
                if not trimmed:
                    continue
                try:
                    msg = json.loads(trimmed)
                except json.JSONDecodeError:
                    continue
                self._handle_incoming(msg)
        finally:
            self._event_queue.put(None)
            with self._state_lock:
                self._exited = True
                pending = list(self._pending.values())
                self._pending.clear()
            message = self._exit_message()
            for q in pending:
                q.put({"error": {"code": -32001, "message": message}})

    def _event_loop(self) -> None:
        try:
            while True:
                item = self._event_queue.get()
                if item is None:
                    break
                ev, listeners = item
                if ev is None and isinstance(listeners, threading.Event):
                    listeners.set()
                    continue
                for fn in listeners:
                    try:
                        fn(ev)
                    except Exception:
                        pass
        finally:
            self._event_loop_stopped.set()

    def _flush_events(self) -> None:
        if threading.current_thread() is self._event_thread:
            return
        done = threading.Event()
        self._event_queue.put((None, done))  # type: ignore[arg-type]
        while not done.is_set() and not self._event_loop_stopped.is_set():
            done.wait(timeout=0.1)

    def _handle_incoming(self, msg: Dict[str, Any]) -> None:
        method = msg.get("method")
        if method == "harness/event":
            ev = msg.get("params") or {}
            with self._state_lock:
                listeners = list(self._event_listeners)
            if listeners:
                self._event_queue.put((ev, listeners))
            return

        if method == "task.ended":
            if self._on_task_end is not None:
                threading.Thread(
                    target=self._dispatch_task_end, args=(msg.get("params") or {},), daemon=True
                ).start()
            return

        if method in ("tool.invoke", "question.ask") and "id" in msg:
            is_tool = method == "tool.invoke"
            threading.Thread(
                target=self._dispatch_host_tool if is_tool else self._dispatch_question,
                args=(msg["id"], msg.get("params") or {}),
                daemon=True,
            ).start()
            return

        req_id = msg.get("id")
        if req_id is not None:
            with self._state_lock:
                waiter = self._pending.pop(req_id, None)
            if waiter is not None:
                waiter.put(msg)

    def _dispatch_task_end(self, task: Dict[str, Any]) -> None:
        assert self._on_task_end is not None
        try:
            self._on_task_end(task)
        except Exception:
            _log.exception("on_task_end failed")

    def _dispatch_host_tool(self, req_id: Any, params: Dict[str, Any]) -> None:
        reply: Dict[str, Any] = {"jsonrpc": "2.0", "id": req_id}
        name = str(params.get("name", ""))
        with self._state_lock:
            handler = self._tool_handlers.get(name)
        if handler is None:
            reply["error"] = {
                "code": -32601,
                "message": f"host tool '{name}' is not registered",
            }
        else:
            try:
                out = handler(params.get("arguments") or {})
                if isinstance(out, dict) and "content" in out:
                    reply["result"] = {
                        "content": str(out["content"]),
                        "is_error": bool(out.get("is_error", False)),
                    }
                else:
                    content = out if isinstance(out, str) else json.dumps(out)
                    reply["result"] = {"content": content, "is_error": False}
            except Exception as exc:
                reply["result"] = {"content": str(exc) or repr(exc), "is_error": True}
        try:
            self._write_json(reply)
        except KestrelRpcError:
            pass  # the client was closed while the tool ran

    def _dispatch_question(self, req_id: Any, params: Dict[str, Any]) -> None:
        answer = None
        if self._on_question is not None:
            question = Question(
                str(params.get("text", "")),
                list(params.get("options", [])),
                params.get("server"),
                params.get("url"),
            )
            try:
                answer = self._on_question(question)
            except Exception:
                _log.exception("on_question failed, so the model gets no answer")
        result = {"answer": None if answer is None else str(answer)}
        try:
            self._write_json({"jsonrpc": "2.0", "id": req_id, "result": result})
        except KestrelRpcError:
            pass  # the client was closed while the user thought about it

    def rpc(
        self,
        method: str,
        params: Optional[Dict[str, Any]] = None,
        *,
        timeout: Optional[float] = _DEFAULT_TIMEOUT,
    ) -> Dict[str, Any]:
        if timeout is _DEFAULT_TIMEOUT:
            timeout = self._timeout
        waiter: "queue.Queue[Dict[str, Any]]" = queue.Queue(maxsize=1)
        with self._state_lock:
            if self._exited:
                raise KestrelRpcError(self._exit_message(), -32001)
            req_id = self._next_id
            self._next_id += 1
            self._pending[req_id] = waiter
        try:
            self._write_json(
                {"jsonrpc": "2.0", "id": req_id, "method": method, "params": params or {}}
            )
        except Exception:
            with self._state_lock:
                self._pending.pop(req_id, None)
            raise
        try:
            resp = waiter.get(timeout=timeout)
        except queue.Empty as exc:
            with self._state_lock:
                self._pending.pop(req_id, None)
            raise KestrelRpcError(f"RPC call '{method}' timed out", -32002) from exc
        if "error" in resp:
            err = resp["error"] or {}
            raise KestrelRpcError(
                str(err.get("message", "RPC error")),
                int(err.get("code", -32000)),
                err.get("data"),
            )
        return dict(resp.get("result") or {})

    def info(self) -> Dict[str, Any]:
        return self.rpc("harness.info", {})

    def prompt(
        self,
        prompt_text: str,
        *,
        on_event: Optional[Callable[[Dict[str, Any]], None]] = None,
        expand_commands: bool = True,
        queue: bool = False,
        timeout: Optional[float] = None,
        schema: Optional[Dict[str, Any]] = None,
    ) -> PromptResult:
        """Runs a turn and returns its result. While another turn runs, this fails unless `queue`
        is set: then it waits, and is dropped if that turn is stopped. Never queue from inside a
        host tool, which the running turn waits for. With a `schema`, a JSON Schema, the `answer`
        of the result is a value that fits it."""
        if on_event is not None:
            with self._state_lock:
                self._event_listeners.append(on_event)
        try:
            res = self.rpc(
                "session.prompt",
                {
                    "prompt": prompt_text,
                    "expand_commands": expand_commands,
                    "queue": queue,
                    "questions": self._on_question is not None,
                    "schema": schema,
                },
                timeout=timeout,
            )
            return PromptResult.from_dict(res)
        finally:
            if on_event is not None:
                with self._state_lock:
                    if on_event in self._event_listeners:
                        self._event_listeners.remove(on_event)

    def steer(self, message: str) -> bool:
        """Gives the running turn a message, which the model sees at its next step. Call it from
        another thread than the prompt. Returns False if no turn takes it any more."""
        return bool(self.rpc("session.steer", {"message": message}).get("accepted", False))

    def stop(self) -> bool:
        """Stops the running turn, which then returns what it has with `stopped` set. Queued
        prompts are dropped. Returns False if no turn was running."""
        return bool(self.rpc("session.stop", {}).get("stopped", False))

    def stream_prompt(
        self,
        prompt_text: str,
        *,
        expand_commands: bool = True,
        schema: Optional[Dict[str, Any]] = None,
    ) -> Iterator[Dict[str, Any]]:
        """Yields live HarnessEvent dicts while a prompt runs, ending with `PromptCompleted`."""
        ev_queue: "queue.Queue[Tuple[str, Any]]" = queue.Queue()

        def listener(ev: Dict[str, Any]) -> None:
            ev_queue.put(("event", ev))

        def runner() -> None:
            try:
                res = self.prompt(
                    prompt_text,
                    on_event=listener,
                    expand_commands=expand_commands,
                    schema=schema,
                )
                self._flush_events()
                ev_queue.put(("done", res))
            except Exception as exc:
                self._flush_events()
                ev_queue.put(("error", exc))

        t = threading.Thread(target=runner, daemon=True)
        t.start()
        while True:
            kind, payload = ev_queue.get()
            if kind == "event":
                yield payload
            elif kind == "done":
                yield {"type": "PromptCompleted", "result": payload}
                break
            else:
                raise payload

    def exec_code(
        self,
        code: str,
        *,
        dry_run: bool = False,
        atomic: bool = True,
        timeout: Optional[float] = None,
    ) -> CodeExecResult:
        res = self.rpc(
            "codemode.exec",
            {"code": code, "dry_run": dry_run, "atomic": atomic},
            timeout=timeout,
        )
        return CodeExecResult(
            content=str(res.get("content", "")), is_error=bool(res.get("is_error", False))
        )

    def register_tool(
        self,
        name: str,
        description: str,
        handler: Callable[[Dict[str, Any]], Any],
        *,
        parameters: Optional[Dict[str, Any]] = None,
        read_only: bool = False,
    ) -> Dict[str, Any]:
        """Registers a host tool. Pass `read_only=True` only if it changes nothing: such tools
        run without approval, even in read-only mode."""
        with self._state_lock:
            self._tool_handlers[name] = handler
        return self.rpc(
            "tools.register",
            {
                "name": name,
                "description": description,
                "parameters": parameters or {"type": "object", "properties": {}},
                "read_only": read_only,
            },
        )

    def tool(
        self,
        name: Optional[str] = None,
        *,
        description: str = "",
        parameters: Optional[Dict[str, Any]] = None,
        read_only: bool = False,
    ) -> Callable[[Callable[[Dict[str, Any]], Any]], Callable[[Dict[str, Any]], Any]]:
        """Decorator registering a Python function as a bidirectional Kestrel host tool."""

        def decorator(fn: Callable[[Dict[str, Any]], Any]) -> Callable[[Dict[str, Any]], Any]:
            tool_name = name or fn.__name__
            tool_desc = description or (fn.__doc__ or "").strip() or f"Python tool {tool_name}"
            self.register_tool(
                tool_name,
                tool_desc,
                fn,
                parameters=parameters,
                read_only=read_only,
            )
            return fn

        return decorator

    def switch_model(self, model: str, *, queue: bool = False) -> Dict[str, Any]:
        """Switches the model. While a turn runs, this fails unless `queue` is set: then it waits
        for the turn to end."""
        return self.rpc(
            "session.switch_model",
            {"model": model, "queue": queue},
            timeout=None if queue else _DEFAULT_TIMEOUT,
        )

    def set_max_cost(self, usd: Optional[float]) -> None:
        """Changes what the session may cost in total, or removes the limit with None. This is
        how to go on after `spending_limit`. It fails while a turn runs."""
        self.rpc("session.set_max_cost", {"max_cost_usd": usd})

    def set_thinking(self, level: Optional[str]) -> Optional[str]:
        """Changes how much the model thinks, from the next prompt on: "low", "medium", "high",
        "xhigh", "max", or None for what the settings say. Returns the level that the model
        really gets, as not every model has all of them. It fails while a turn runs."""
        return self.rpc("session.set_thinking", {"level": level})["level"]

    def repo_map(
        self, *, query: Optional[str] = None, max_tokens: int = 1024
    ) -> str:
        return str(
            self.rpc("intel.repo_map", {"query": query, "max_tokens": max_tokens}).get(
                "repo_map", ""
            )
        )

    def undo(self) -> List[str]:
        return list(self.rpc("session.undo", {}).get("restored", []))

    def redo(self) -> List[str]:
        """Does again what `undo` took back last."""
        return list(self.rpc("session.redo", {}).get("restored", []))

    def messages(self) -> List[Dict[str, Any]]:
        """The messages that `rewind` can go back to, the last one first. Each has a `number`, its
        `text`, and how many `images` came with it."""
        return list(self.rpc("session.messages", {})["messages"])

    def rewind(self, number: int, *, keep_files: bool = False) -> Dict[str, Any]:
        """Goes back to before a message, where 1 is the last one. This also takes back what was
        done to files since, unless `keep_files` is set. Returns the `text` of the message, the
        files it `restored`, and `notes` on what could not be put back. Use `fork` first to keep
        the conversation as it is."""
        return self.rpc("session.rewind", {"number": number, "keep_files": keep_files})

    def fork(self) -> str:
        """Saves the conversation as it is now as another session, and returns the ID of that."""
        return str(self.rpc("session.fork", {})["copy"])

    def compact(self, focus: Optional[str] = None) -> Dict[str, int]:
        """Replaces the older messages by a summary, which `focus` says what to keep in. Returns the
        size of the context in tokens `before` and `after`."""
        return self.rpc("session.compact", {"focus": focus})

    def context(self) -> Dict[str, Any]:
        """What the next request to the model consists of: its size in `tokens`, the `parts` of that,
        each with a `name` and `tokens`, the `window` of the model, and the size to `compact_at`."""
        return self.rpc("session.context", {})

    def subagents(self) -> List[Dict[str, Any]]:
        """The subagents that are set up, each with its `name`, `description`, `mode`, `model` and
        `file`."""
        return list(self.rpc("subagents.list", {})["subagents"])

    def save(self, name: Optional[str] = None) -> str:
        """Saves this session in the project, with a name if you give one, and returns its ID."""
        return str(self.rpc("session.save", {"name": name})["session_id"])

    def sessions(self, query: Optional[str] = None) -> List[Dict[str, Any]]:
        """The saved sessions of the project, the last used first, or those in which all words of
        `query` were said."""
        return list(self.rpc("session.list", {"query": query})["sessions"])

    def usage_report(self, days: int = 30, *, only_here: bool = False) -> Dict[str, Any]:
        """What Kestrel has used and cost on this computer in the last `days`, in all projects or
        only in this one: `total`, `by_model`, `by_project` and `by_day`."""
        return self.rpc("usage.report", {"days": days, "here": only_here})

    def suggest(
        self,
        before: str,
        after: str = "",
        *,
        path: str = "",
        others: Optional[Dict[str, str]] = None,
    ) -> Dict[str, Any]:
        """Suggests code at the cursor of an editor, between `before` and `after`. The answer has the
        `text` to insert, or None, the `cost_usd` and the `model`. `others` are parts of other files
        by their path, the most useful ones first. It works during a prompt too."""
        return self.rpc("code.suggest", _cursor(before, after, path, others))

    def resume(self, session: str) -> str:
        """Goes on with a saved session, by its ID or name. Returns what it is about."""
        return str(self.rpc("session.resume", {"session": session})["title"])

    def export_markdown(self) -> str:
        """The conversation as a Markdown document. It has what the model read and ran, and only
        hides the keys that Kestrel knows."""
        return str(self.rpc("session.export", {})["markdown"])

    def diff(self) -> List[str]:
        return list(self.rpc("session.diff", {}).get("diffs", []))

    def close(self) -> None:
        if self._closed:
            return
        if self._proc is not None and not self._exited:
            # Otherwise a turn that is running, and its commands, would go on.
            try:
                self._write_json(
                    {"jsonrpc": "2.0", "id": 0, "method": "session.stop", "params": {}}
                )
            except KestrelRpcError:
                pass
        self._closed = True
        self._event_queue.put(None)
        if self._proc is not None:
            try:
                if self._proc.stdin is not None:
                    self._proc.stdin.close()
            except Exception:
                pass
            try:
                self._proc.wait(timeout=2.0)
            except subprocess.TimeoutExpired:
                # First so that it can still end its commands.
                self._proc.terminate()
            try:
                self._proc.wait(timeout=2.0)
            except subprocess.TimeoutExpired:
                self._proc.kill()
                self._proc.wait(timeout=2.0)
            for thread, pipe in (
                (self._reader_thread, self._proc.stdout),
                (self._stderr_thread, self._proc.stderr),
            ):
                if thread is not None and thread is not threading.current_thread():
                    thread.join(timeout=2.0)
                    # Closing a pipe that is still being read would block.
                    if pipe is not None and not thread.is_alive():
                        pipe.close()

    def __enter__(self) -> "KestrelClient":
        return self

    def __exit__(self, *_exc: Any) -> None:
        self.close()


class AsyncKestrelClient:
    """Asyncio wrapper over `KestrelClient` with `async with` and `async for` streaming."""

    def __init__(
        self,
        *args: Any,
        on_question: Optional[
            Callable[[Question], Union[Optional[str], Awaitable[Optional[str]]]]
        ] = None,
        **kwargs: Any,
    ) -> None:
        """Takes what `KestrelClient` takes. `on_question` can also be an `async def`, which then
        runs in the event loop of the prompt."""
        self._loop: Optional[asyncio.AbstractEventLoop] = None

        def ask(question: Question) -> Optional[str]:
            assert on_question is not None
            answer = on_question(question)
            if not inspect.isawaitable(answer):
                return answer

            async def wait() -> Optional[str]:
                return await answer

            assert self._loop is not None
            return asyncio.run_coroutine_threadsafe(wait(), self._loop).result()

        self._sync = KestrelClient(
            *args, on_question=None if on_question is None else ask, **kwargs
        )

    async def info(self) -> Dict[str, Any]:
        return await asyncio.to_thread(self._sync.info)

    async def prompt(
        self,
        prompt_text: str,
        *,
        expand_commands: bool = True,
        queue: bool = False,
        schema: Optional[Dict[str, Any]] = None,
    ) -> PromptResult:
        self._loop = asyncio.get_running_loop()
        return await asyncio.to_thread(
            self._sync.prompt,
            prompt_text,
            expand_commands=expand_commands,
            queue=queue,
            schema=schema,
        )

    async def steer(self, message: str) -> bool:
        return await asyncio.to_thread(self._sync.steer, message)

    async def stop(self) -> bool:
        return await asyncio.to_thread(self._sync.stop)

    async def switch_model(self, model: str, *, queue: bool = False) -> Dict[str, Any]:
        return await asyncio.to_thread(self._sync.switch_model, model, queue=queue)

    async def set_max_cost(self, usd: Optional[float]) -> None:
        await asyncio.to_thread(self._sync.set_max_cost, usd)

    async def set_thinking(self, level: Optional[str]) -> Optional[str]:
        return await asyncio.to_thread(self._sync.set_thinking, level)

    async def messages(self) -> List[Dict[str, Any]]:
        return await asyncio.to_thread(self._sync.messages)

    async def rewind(self, number: int, *, keep_files: bool = False) -> Dict[str, Any]:
        return await asyncio.to_thread(self._sync.rewind, number, keep_files=keep_files)

    async def fork(self) -> str:
        return await asyncio.to_thread(self._sync.fork)

    async def compact(self, focus: Optional[str] = None) -> Dict[str, int]:
        return await asyncio.to_thread(self._sync.compact, focus)

    async def context(self) -> Dict[str, Any]:
        return await asyncio.to_thread(self._sync.context)

    async def subagents(self) -> List[Dict[str, Any]]:
        return await asyncio.to_thread(self._sync.subagents)

    async def save(self, name: Optional[str] = None) -> str:
        return await asyncio.to_thread(self._sync.save, name)

    async def sessions(self, query: Optional[str] = None) -> List[Dict[str, Any]]:
        return await asyncio.to_thread(self._sync.sessions, query)

    async def usage_report(
        self, days: int = 30, *, only_here: bool = False
    ) -> Dict[str, Any]:
        return await asyncio.to_thread(self._sync.usage_report, days, only_here=only_here)

    async def suggest(
        self,
        before: str,
        after: str = "",
        *,
        path: str = "",
        others: Optional[Dict[str, str]] = None,
    ) -> Dict[str, Any]:
        return await asyncio.to_thread(
            self._sync.suggest, before, after, path=path, others=others
        )

    async def resume(self, session: str) -> str:
        return await asyncio.to_thread(self._sync.resume, session)

    async def export_markdown(self) -> str:
        return await asyncio.to_thread(self._sync.export_markdown)

    async def stream_prompt(
        self,
        prompt_text: str,
        *,
        expand_commands: bool = True,
        schema: Optional[Dict[str, Any]] = None,
    ) -> AsyncIterator[Dict[str, Any]]:
        self._loop = loop = asyncio.get_running_loop()
        q: "asyncio.Queue[Tuple[str, Any]]" = asyncio.Queue()

        def worker() -> None:
            try:
                for item in self._sync.stream_prompt(
                    prompt_text, expand_commands=expand_commands, schema=schema
                ):
                    loop.call_soon_threadsafe(q.put_nowait, ("item", item))
                loop.call_soon_threadsafe(q.put_nowait, ("end", None))
            except Exception as exc:
                loop.call_soon_threadsafe(q.put_nowait, ("err", exc))

        threading.Thread(target=worker, daemon=True).start()
        while True:
            kind, payload = await q.get()
            if kind == "item":
                yield payload
            elif kind == "end":
                break
            else:
                raise payload

    async def exec_code(
        self, code: str, *, dry_run: bool = False, atomic: bool = True
    ) -> CodeExecResult:
        return await asyncio.to_thread(
            self._sync.exec_code, code, dry_run=dry_run, atomic=atomic
        )

    async def register_tool(
        self,
        name: str,
        description: str,
        handler: Callable[[Dict[str, Any]], Any],
        *,
        parameters: Optional[Dict[str, Any]] = None,
        read_only: bool = False,
    ) -> Dict[str, Any]:
        return await asyncio.to_thread(
            self._sync.register_tool,
            name,
            description,
            handler,
            parameters=parameters,
            read_only=read_only,
        )

    async def close(self) -> None:
        await asyncio.to_thread(self._sync.close)

    async def __aenter__(self) -> "AsyncKestrelClient":
        return self

    async def __aexit__(self, *_exc: Any) -> None:
        await self.close()


class KestrelHttpClient:
    """Zero-dependency HTTP client for a running `kestrel serve --http <addr>` daemon."""

    def __init__(
        self,
        base_url: str,
        *,
        token: Optional[str] = None,
        timeout: Optional[float] = 60.0,
    ) -> None:
        """`token` is the daemon's bearer token (default: `KESTREL_HTTP_TOKEN`). `timeout` does
        not apply to prompts and Code Mode runs, which take their own `timeout` argument."""
        self.base_url = base_url.rstrip("/")
        self._token = token or os.environ.get("KESTREL_HTTP_TOKEN")
        self._timeout = timeout

    def _request(
        self,
        method: str,
        path: str,
        body: Optional[Dict[str, Any]] = None,
        *,
        timeout: Optional[float] = _DEFAULT_TIMEOUT,
    ) -> Dict[str, Any]:
        if timeout is _DEFAULT_TIMEOUT:
            timeout = self._timeout
        data = json.dumps(body).encode("utf-8") if body is not None else None
        headers = {"Content-Type": "application/json"} if data is not None else {}
        if self._token:
            headers["Authorization"] = f"Bearer {self._token}"
        req = urllib.request.Request(
            f"{self.base_url}{path}", data=data, headers=headers, method=method
        )
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                raw = resp.read().decode("utf-8")
                return dict(json.loads(raw))
        except urllib.error.HTTPError as exc:
            raw = exc.read().decode("utf-8", errors="replace")
            try:
                parsed = json.loads(raw)
                msg = parsed.get("error", raw)
            except Exception:
                msg = raw
            raise KestrelRpcError(str(msg), exc.code) from exc

    def health(self) -> Dict[str, Any]:
        return self._request("GET", "/health")

    def models(self) -> List[Dict[str, Any]]:
        return list(self._request("GET", "/v1/models").get("models", []))

    def skills(self) -> List[Dict[str, Any]]:
        return list(self._request("GET", "/v1/skills").get("skills", []))

    def plugins(self) -> List[Dict[str, Any]]:
        return list(self._request("GET", "/v1/plugins").get("plugins", []))

    def commands(self) -> List[Dict[str, Any]]:
        return list(self._request("GET", "/v1/commands").get("commands", []))

    def usage_report(self, days: int = 30, *, only_here: bool = False) -> Dict[str, Any]:
        """What Kestrel has used and cost on that computer, as in `KestrelClient.usage_report`."""
        here = "true" if only_here else "false"
        return self._request("GET", f"/v1/usage?days={days}&here={here}")

    def suggest(
        self,
        before: str,
        after: str = "",
        *,
        path: str = "",
        others: Optional[Dict[str, str]] = None,
    ) -> Dict[str, Any]:
        """Suggests code at the cursor of an editor, as in `KestrelClient.suggest`. The daemon does
        one thing at a time, so this waits for a prompt."""
        return self._request("POST", "/v1/suggest", _cursor(before, after, path, others))

    def prompt(
        self,
        prompt_text: str,
        *,
        expand_commands: bool = True,
        timeout: Optional[float] = None,
        schema: Optional[Dict[str, Any]] = None,
    ) -> PromptResult:
        return PromptResult.from_dict(
            self._request(
                "POST",
                "/v1/prompt",
                {"prompt": prompt_text, "expand_commands": expand_commands, "schema": schema},
                timeout=timeout,
            )
        )

    def exec_code(
        self,
        code: str,
        *,
        dry_run: bool = False,
        atomic: bool = True,
        timeout: Optional[float] = None,
    ) -> CodeExecResult:
        res = self._request(
            "POST",
            "/v1/codemode",
            {"code": code, "dry_run": dry_run, "atomic": atomic},
            timeout=timeout,
        )
        return CodeExecResult(
            content=str(res.get("content", "")), is_error=bool(res.get("is_error", False))
        )
