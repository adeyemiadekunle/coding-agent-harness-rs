"use strict";

const { spawn } = require("node:child_process");
const http = require("node:http");
const https = require("node:https");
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
    try {
      await client.info();
    } catch (err) {
      await client.close();
      throw err;
    }
    return client;
  }

  _start() {
    if (this._proc) return;
    const bin = this.options.binaryPath || process.env.KESTREL_BIN || "kestrel";
    const args = [];
    if (this.options.workspace) args.push("--workspace", String(this.options.workspace));
    if (this.options.model) args.push("--model", String(this.options.model));
    if (this.options.mode) args.push("--mode", String(this.options.mode));
    if (this.options.sandbox) args.push("--sandbox", String(this.options.sandbox));
    if (this.options.baseUrl) args.push("--base-url", String(this.options.baseUrl));
    if (this.options.configPath) args.push("--config", String(this.options.configPath));
    for (const folder of this.options.folders ?? []) args.push(`--add-dir=${folder}`);
    if (this.options.maxCostUsd != null) args.push("--max-cost", String(this.options.maxCostUsd));
    if (this.options.suggestionModel) args.push("--suggestion-model", String(this.options.suggestionModel));
    if (this.options.thinking) args.push("--thinking", String(this.options.thinking));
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
      this._stderrChunks.push(chunk.toString("utf8"));
      if (this._stderrChunks.length > 64) this._stderrChunks.shift();
    });
    // Without a handler, writing to a harness that just exited would crash the host process.
    // The "close" handler below reports the exit.
    this._proc.stdin.on("error", () => {});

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

    // A background command has ended by itself
    if (msg.method === "task.ended") {
      const tell = async () => this.options.onTaskEnd?.(msg.params);
      tell().catch((err) => process.emitWarning(`onTaskEnd failed: ${err?.message ?? err}`));
      return;
    }

    // 2. Bidirectional host tool invocation from Kestrel -> Node/TS callback
    if (msg.method === "tool.invoke" && msg.id !== undefined) {
      // The reply can only fail if the client was closed while the tool ran.
      this._dispatchHostTool(msg.id, msg.params || {}).catch(() => {});
      return;
    }

    // 3. A question of the model to the user
    if (msg.method === "question.ask" && msg.id !== undefined) {
      this._dispatchQuestion(msg.id, msg.params || {}).catch(() => {});
      return;
    }

    // 4. Response to a client RPC request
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

  async _dispatchQuestion(reqId, params) {
    let answer = null;
    try {
      answer = (await this.options.onQuestion?.(params)) ?? null;
    } catch (err) {
      const why = err instanceof Error ? err.stack : String(err);
      process.emitWarning(`onQuestion failed, so the model gets no answer: ${why}`);
    }
    const result = { answer: answer === null ? null : String(answer) };
    this._writeJson({ jsonrpc: "2.0", id: reqId, result });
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
        queue: opts.queue ?? false,
        questions: this._takesQuestions(),
        schema: opts.schema,
      });
    } finally {
      if (off) off();
    }
  }

  _takesQuestions() {
    return typeof this.options.onQuestion === "function";
  }

  async steer(message) {
    return (await this.rpc("session.steer", { message })).accepted;
  }

  async stop() {
    return (await this.rpc("session.stop")).stopped;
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
      questions: this._takesQuestions(),
      schema: opts.schema,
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
   * Set `readOnly: true` only if the tool changes nothing: such tools run without approval.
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
      read_only: definition.readOnly ?? false,
    });
  }

  async switchModel(model, opts = {}) {
    return this.rpc("session.switch_model", { model, queue: opts.queue ?? false });
  }

  async setMaxCost(usd) {
    await this.rpc("session.set_max_cost", { max_cost_usd: usd });
  }

  async setThinking(level) {
    return (await this.rpc("session.set_thinking", { level })).level;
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

  async redo() {
    return this.rpc("session.redo", {}).then((r) => r.restored || []);
  }

  async messages() {
    return (await this.rpc("session.messages", {})).messages;
  }

  async rewind(number, opts = {}) {
    return this.rpc("session.rewind", { number, keep_files: opts.keepFiles ?? false });
  }

  async fork() {
    return (await this.rpc("session.fork", {})).copy;
  }

  async compact(focus) {
    return this.rpc("session.compact", { focus });
  }

  async context() {
    return this.rpc("session.context", {});
  }

  async subagents() {
    return (await this.rpc("subagents.list", {})).subagents;
  }

  async save(name) {
    return (await this.rpc("session.save", { name })).session_id;
  }

  async sessions(query) {
    return (await this.rpc("session.list", { query })).sessions;
  }

  async usageReport(opts = {}) {
    return this.rpc("usage.report", { days: opts.days ?? 30, here: opts.onlyHere ?? false });
  }

  async suggest(cursor) {
    return this.rpc("code.suggest", cursor);
  }

  async resume(session) {
    return (await this.rpc("session.resume", { session })).title;
  }

  async exportMarkdown() {
    return (await this.rpc("session.export", {})).markdown;
  }

  async diff() {
    return this.rpc("session.diff", {}).then((r) => r.diffs || []);
  }

  async close() {
    if (this._closed) return;
    try {
      // Otherwise a turn that is running, and its commands, would go on.
      this._writeJson({ jsonrpc: "2.0", id: 0, method: "session.stop", params: {} });
    } catch {
      // It has ended already
    }
    this._closed = true;
    try {
      if (this._rl) this._rl.close();
      if (this._proc && this._proc.stdin.writable) {
        this._proc.stdin.end();
      }
    } catch {
      // Ignore close races
    }
    if (this._proc && this._proc.exitCode === null && this._proc.signalCode === null) {
      const proc = this._proc;
      await new Promise((resolve) => {
        const kill = (signal) => {
          try {
            proc.kill(signal);
          } catch {
            // ignore
          }
        };
        // First a signal that lets it end its commands.
        const timers = [
          setTimeout(() => kill("SIGTERM"), 1500),
          setTimeout(() => {
            kill("SIGKILL");
            resolve();
          }, 3500),
        ];
        proc.once("exit", () => {
          timers.forEach(clearTimeout);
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
  /**
   * `options.token` is the daemon's bearer token (default: `KESTREL_HTTP_TOKEN`).
   */
  constructor(baseUrl, options = {}) {
    this.baseUrl = String(baseUrl).replace(/\/+$/, "");
    this._token = options.token || process.env.KESTREL_HTTP_TOKEN;
  }

  async _json(method, path, body) {
    const data = body !== undefined ? JSON.stringify(body) : undefined;
    const headers = {};
    if (data !== undefined) {
      headers["Content-Type"] = "application/json";
      headers["Content-Length"] = Buffer.byteLength(data);
    }
    if (this._token) headers.Authorization = `Bearer ${this._token}`;

    // Not `fetch`: it gives up after five minutes without a response, and prompts can take longer.
    const url = new URL(`${this.baseUrl}${path}`);
    const { status, text } = await new Promise((resolve, reject) => {
      const lib = url.protocol === "https:" ? https : http;
      const req = lib.request(url, { method, headers }, (res) => {
        const chunks = [];
        res.on("data", (c) => chunks.push(c));
        res.on("error", reject);
        res.on("end", () =>
          resolve({ status: res.statusCode, text: Buffer.concat(chunks).toString("utf8") })
        );
      });
      req.on("error", reject);
      req.end(data);
    });
    let parsed;
    try {
      parsed = JSON.parse(text);
    } catch {
      parsed = { raw: text };
    }
    if (status < 200 || status > 299) {
      throw new KestrelRpcError(parsed.error || `HTTP ${status}`, status, parsed);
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

  usageReport(opts = {}) {
    return this._json("GET", `/v1/usage?days=${opts.days ?? 30}&here=${opts.onlyHere ?? false}`);
  }

  suggest(cursor) {
    return this._json("POST", "/v1/suggest", cursor);
  }

  prompt(promptText, opts = {}) {
    return this._json("POST", "/v1/prompt", {
      prompt: promptText,
      expand_commands: opts.expandCommands ?? true,
      schema: opts.schema,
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
