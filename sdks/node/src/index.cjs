"use strict";

const { spawn } = require("node:child_process");
const readline = require("node:readline");

class KestrelRpcError extends Error {
  constructor(message, code = -32000, data = undefined) {
    super(message);
    this.name = "KestrelRpcError";
    this.code = code;
    this.data = data;
  }
}

/**
 * Managed stdio JSON-RPC 2.0 client for Kestrel (`kestrel serve --stdio`).
 * Zero runtime dependencies; supports streaming events and bidirectional JS/TS host tool callbacks.
 */
class KestrelClient {
  constructor(options = {}) {
    this.options = options;
    this._proc = null;
    this._rl = null;
    this._nextId = 1;
    this._pending = new Map();
    this._toolHandlers = new Map();
    this._eventListeners = new Set();
    this._closed = false;
    this._stderrChunks = [];

    this.skills = {
      list: (query) => this.rpc("skills.list", query ? { query } : {}).then((r) => r.skills || []),
      load: (name) => this.rpc("skills.load", { name }),
      readResource: (name, path) =>
        this.rpc("skills.read_resource", { name, path }).then((r) => r.content),
    };

    this.plugins = {
      list: () => this.rpc("plugins.list", {}).then((r) => r.plugins || []),
    };

    this.commands = {
      list: () => this.rpc("commands.list", {}).then((r) => r.commands || []),
      expand: (input) => this.rpc("commands.expand", { input }),
    };

    this.memory = {
      save: (content, opts = {}) =>
        this.rpc("memory.save", {
          content,
          key: opts.key ?? null,
          tags: opts.tags ?? [],
          scope: opts.scope ?? "workspace",
          importance: opts.importance ?? 3,
        }),
      search: (query, opts = {}) =>
        this.rpc("memory.search", {
          query,
          scope: opts.scope ?? null,
          limit: opts.limit ?? 10,
        }).then((r) => r.hits || []),
      list: (scope) =>
        this.rpc("memory.list", scope ? { scope } : {}).then((r) => r.entries || []),
      delete: (idOrKey, scope) =>
        this.rpc("memory.delete", {
          id_or_key: idOrKey,
          scope: scope ?? null,
        }).then((r) => Boolean(r.deleted)),
    };

    this.worktrees = {
      list: () => this.rpc("worktree.list", {}).then((r) => r.worktrees || []),
      create: (opts = {}) =>
        this.rpc("worktree.create", {
          label: opts.label ?? null,
          base: opts.base ?? null,
        }),
      diff: (id) => this.rpc("worktree.diff", { id }).then((r) => r.diff),
      merge: (id, opts = {}) =>
        this.rpc("worktree.merge", { id, cleanup: opts.cleanup ?? true }),
      remove: (id, opts = {}) =>
        this.rpc("worktree.remove", { id, force: opts.force ?? true }),
    };

    this.models = {
      list: (provider) =>
        this.rpc("models.list", provider ? { provider } : {}).then((r) => r.models || []),
    };
  }

  /**
   * Spawns a managed `kestrel serve --stdio` subprocess and returns a connected KestrelClient.
   */
  static async connect(options = {}) {
    const client = new KestrelClient(options);
    client._start();
    await client.info();
    return client;
  }

  _start() {
    if (this._proc) return;
    const bin = this.options.binaryPath || process.env.KESTREL_BIN || "kestrel";
    const args = [];
    if (this.options.workspace) args.push("--workspace", String(this.options.workspace));
    if (this.options.model) args.push("--model", String(this.options.model));
    if (this.options.mode) args.push("--mode", String(this.options.mode));
    if (this.options.executionMode) args.push("--execution-mode", String(this.options.executionMode));
    if (this.options.sandbox) args.push("--sandbox", String(this.options.sandbox));
    if (this.options.baseUrl) args.push("--base-url", String(this.options.baseUrl));
    if (this.options.configPath) args.push("--config", String(this.options.configPath));
    args.push("serve", "--stdio");

    const env = { ...process.env, ...(this.options.env || {}) };
    if (this.options.apiKey) {
      env.KESTREL_API_KEY = String(this.options.apiKey);
    }
    this._proc = spawn(bin, args, {
      stdio: ["pipe", "pipe", "pipe"],
      env,
    });

    this._proc.stderr.on("data", (chunk) => {
      if (this._stderrChunks.length < 64) {
        this._stderrChunks.push(chunk.toString("utf8"));
      }
    });

    this._rl = readline.createInterface({ input: this._proc.stdout });
    this._rl.on("line", (line) => {
      const trimmed = line.trim();
      if (!trimmed) return;
      let msg;
      try {
        msg = JSON.parse(trimmed);
      } catch {
        return;
      }
      this._handleIncoming(msg);
    });

    const onDisconnect = (err) => {
      this._closed = true;
      const stderrText = this._stderrChunks.join("").trim();
      const reason = err
        ? `Kestrel process error: ${err.message}`
        : `Kestrel stdio process exited${stderrText ? `: ${stderrText}` : ""}`;
      for (const [, pending] of this._pending) {
        pending.reject(new KestrelRpcError(reason, -32001));
      }
      this._pending.clear();
    };

    this._proc.on("error", onDisconnect);
    this._proc.on("close", () => onDisconnect(null));
  }

  _writeJson(payload) {
    if (!this._proc || this._closed || !this._proc.stdin.writable) {
      throw new KestrelRpcError("Kestrel client is not connected", -32001);
    }
    this._proc.stdin.write(`${JSON.stringify(payload)}\n`);
  }

  _handleIncoming(msg) {
    // 1. Streaming harness event notification
    if (msg.method === "harness/event") {
      for (const listener of this._eventListeners) {
        try {
          listener(msg.params);
        } catch {
          // Ignore listener exceptions to keep stream healthy
        }
      }
      return;
    }

    // 2. Bidirectional host tool invocation from Kestrel -> Node/TS callback
    if (msg.method === "tool.invoke" && msg.id !== undefined) {
      this._dispatchHostTool(msg.id, msg.params || {});
      return;
    }

    // 3. Response to a client RPC request
    if (msg.id !== undefined && this._pending.has(msg.id)) {
      const entry = this._pending.get(msg.id);
      this._pending.delete(msg.id);
      if (msg.error) {
        entry.reject(
          new KestrelRpcError(
            msg.error.message || "RPC error",
            msg.error.code ?? -32000,
            msg.error.data
          )
        );
      } else {
        entry.resolve(msg.result);
      }
    }
  }

  async _dispatchHostTool(reqId, params) {
    const name = params.name;
    const args = params.arguments ?? {};
    const handler = this._toolHandlers.get(name);
    if (!handler) {
      this._writeJson({
        jsonrpc: "2.0",
        id: reqId,
        error: { code: -32601, message: `host tool '${name}' is not registered` },
      });
      return;
    }
    try {
      const out = await handler(args);
      const result =
        out && typeof out === "object" && "content" in out
          ? { content: String(out.content), is_error: Boolean(out.is_error ?? out.isError) }
          : {
              content: typeof out === "string" ? out : JSON.stringify(out ?? ""),
              is_error: false,
            };
      this._writeJson({ jsonrpc: "2.0", id: reqId, result });
    } catch (err) {
      this._writeJson({
        jsonrpc: "2.0",
        id: reqId,
        result: {
          content: err instanceof Error ? err.message : String(err),
          is_error: true,
        },
      });
    }
  }

  rpc(method, params = {}) {
    if (!this._proc) this._start();
    const id = this._nextId++;
    return new Promise((resolve, reject) => {
      this._pending.set(id, { resolve, reject });
      try {
        this._writeJson({ jsonrpc: "2.0", id, method, params });
      } catch (err) {
        this._pending.delete(id);
        reject(err);
      }
    });
  }

  onEvent(listener) {
    this._eventListeners.add(listener);
    return () => this._eventListeners.delete(listener);
  }

  async info() {
    return this.rpc("harness.info", {});
  }

  async prompt(promptText, opts = {}) {
    let off = null;
    if (typeof opts.onEvent === "function") {
      off = this.onEvent(opts.onEvent);
    }
    try {
      return await this.rpc("session.prompt", {
        prompt: promptText,
        expand_commands: opts.expandCommands ?? true,
      });
    } finally {
      if (off) off();
    }
  }

  /**
   * Async iterator yielding live HarnessEvent objects while a prompt runs,
   * ending with `{ type: "PromptCompleted", result }`.
   */
  async *streamPrompt(promptText, opts = {}) {
    const queue = [];
    let notify = null;
    let done = false;
    let finalResult = null;
    let finalError = null;

    const push = (item) => {
      queue.push(item);
      if (notify) {
        const fn = notify;
        notify = null;
        fn();
      }
    };

    const off = this.onEvent((ev) => push(ev));
    const reqPromise = this.rpc("session.prompt", {
      prompt: promptText,
      expand_commands: opts.expandCommands ?? true,
    }).then(
      (res) => {
        finalResult = res;
        done = true;
        push(null);
      },
      (err) => {
        finalError = err;
        done = true;
        push(null);
      }
    );

    try {
      while (true) {
        if (queue.length === 0 && !done) {
          await new Promise((r) => {
            notify = r;
          });
        }
        while (queue.length > 0) {
          const item = queue.shift();
          if (item === null) break;
          yield item;
        }
        if (done) break;
      }
      await reqPromise;
      if (finalError) throw finalError;
      yield { type: "PromptCompleted", result: finalResult };
    } finally {
      off();
    }
  }

  async execCode(code, opts = {}) {
    return this.rpc("codemode.exec", {
      code,
      dry_run: opts.dryRun ?? false,
      atomic: opts.atomic ?? true,
    });
  }

  /**
   * Registers a custom JS/TS callback tool callable by the LLM and inside Code Mode (`tools.<name>(args)`).
   */
  async registerTool(definition, handler) {
    if (!definition || !definition.name) {
      throw new Error("registerTool requires { name, description, ... }");
    }
    this._toolHandlers.set(definition.name, handler);
    return this.rpc("tools.register", {
      name: definition.name,
      description: definition.description || "",
      parameters: definition.parameters || { type: "object", properties: {} },
      read_only: definition.readOnly ?? true,
    });
  }

  async switchModel(model) {
    return this.rpc("session.switch_model", { model });
  }

  async setExecutionMode(mode) {
    return this.rpc("session.set_execution_mode", { mode });
  }

  async repoMap(opts = {}) {
    return this.rpc("intel.repo_map", {
      query: opts.query ?? null,
      max_tokens: opts.maxTokens ?? 1024,
    }).then((r) => r.repo_map);
  }

  async diagnostics(command) {
    return this.rpc("intel.diagnostics", command ? { command } : {});
  }

  async undo() {
    return this.rpc("session.undo", {}).then((r) => r.restored || []);
  }

  async diff() {
    return this.rpc("session.diff", {}).then((r) => r.diffs || []);
  }

  async close() {
    if (this._closed) return;
    this._closed = true;
    try {
      if (this._rl) this._rl.close();
      if (this._proc && this._proc.stdin.writable) {
        this._proc.stdin.end();
      }
    } catch {
      // Ignore close races
    }
    if (this._proc && !this._proc.killed) {
      const proc = this._proc;
      await new Promise((resolve) => {
        const timer = setTimeout(() => {
          try {
            proc.kill("SIGKILL");
          } catch {
            // ignore
          }
          resolve();
        }, 1500);
        proc.once("exit", () => {
          clearTimeout(timer);
          resolve();
        });
      });
    }
  }
}

/**
 * Lightweight HTTP/SSE client connecting to a running `kestrel serve --http <addr>` daemon.
 */
class KestrelHttpClient {
  constructor(baseUrl) {
    this.baseUrl = String(baseUrl).replace(/\/+$/, "");
  }

  async _json(method, path, body) {
    const res = await fetch(`${this.baseUrl}${path}`, {
      method,
      headers: body !== undefined ? { "Content-Type": "application/json" } : {},
      body: body !== undefined ? JSON.stringify(body) : undefined,
    });
    const text = await res.text();
    let parsed;
    try {
      parsed = JSON.parse(text);
    } catch {
      parsed = { raw: text };
    }
    if (!res.ok) {
      throw new KestrelRpcError(parsed.error || `HTTP ${res.status}`, res.status, parsed);
    }
    return parsed;
  }

  health() {
    return this._json("GET", "/health");
  }

  models() {
    return this._json("GET", "/v1/models").then((r) => r.models || []);
  }

  skills() {
    return this._json("GET", "/v1/skills").then((r) => r.skills || []);
  }

  plugins() {
    return this._json("GET", "/v1/plugins").then((r) => r.plugins || []);
  }

  commands() {
    return this._json("GET", "/v1/commands").then((r) => r.commands || []);
  }

  prompt(promptText, opts = {}) {
    return this._json("POST", "/v1/prompt", {
      prompt: promptText,
      expand_commands: opts.expandCommands ?? true,
    });
  }

  execCode(code, opts = {}) {
    return this._json("POST", "/v1/codemode", {
      code,
      dry_run: opts.dryRun ?? false,
      atomic: opts.atomic ?? true,
    });
  }

  repoMap(opts = {}) {
    return this._json("POST", "/v1/repo-map", {
      query: opts.query ?? null,
      max_tokens: opts.maxTokens ?? 1024,
    }).then((r) => r.repo_map);
  }
}

module.exports = {
  KestrelClient,
  KestrelHttpClient,
  KestrelRpcError,
};
