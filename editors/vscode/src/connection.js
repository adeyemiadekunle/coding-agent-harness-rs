"use strict";

const { spawn } = require("node:child_process");
const { EventEmitter } = require("node:events");
const os = require("node:os");
const { StringDecoder } = require("node:string_decoder");

const NO_METHOD = -32601;
/** How long Kestrel gets to end by itself. */
const PATIENCE_MS = 3000;

/**
 * A running `kestrel acp`, which speaks the Agent Client Protocol over its input and output.
 *
 * Events: `update` with what a session shows, `log` with a line for the log, and `end` with the
 * reason, once.
 */
class Connection extends EventEmitter {
  /** `ask` gets the parameters of a question, and promises the chosen option and the user's own words. */
  constructor(program, { args = [], env = process.env, ask } = {}) {
    super();
    this._ask = ask;
    this._waiting = new Map();
    this._nextId = 1;
    this._ended = false;
    /** What sessions of this Kestrel can do. */
    this.can = {};
    this._lastLines = [];
    this._process = spawn(program, [...args, "acp"], {
      // Not in the project, as nothing of it should count before a session is opened there.
      cwd: os.homedir(),
      env,
      stdio: ["pipe", "pipe", "pipe"],
      windowsHide: true,
    });
    // It can end while something is written to it. `close` tells.
    this._process.stdin.on("error", () => {});
    readLines(this._process.stdout, (line) => this._receive(line));
    readLines(this._process.stderr, (line) => {
      this._lastLines = [...this._lastLines.slice(-9), line];
      this.emit("log", line);
    });
    this._process.on("error", (error) => this._end(error.message));
    this._process.on("close", (code, signal) => {
      const how = signal ? `was ended by ${signal}` : `ended with code ${code}`;
      this._end([`Kestrel ${how}`, ...this._lastLines].join("\n"));
    });
  }

  async initialize(version) {
    const answer = await this.request("initialize", {
      protocolVersion: 1,
      clientInfo: { name: "kestrel-vscode", title: "Kestrel for VS Code", version },
      clientCapabilities: {
        fs: { readTextFile: false, writeTextFile: false },
        terminal: false,
        _meta: { kestrel: { takesOwnWords: true } },
      },
    });
    this.can = answer.agentCapabilities?.sessionCapabilities ?? {};
    return answer.agentInfo ?? {};
  }

  request(method, params) {
    if (this._ended) return Promise.reject(new Error("Kestrel is not running"));
    const id = this._nextId++;
    return new Promise((resolve, reject) => {
      this._waiting.set(id, { resolve, reject });
      this._send({ id, method, params });
    });
  }

  notify(method, params) {
    this._send({ method, params });
  }

  /** Lets Kestrel end, and ends it if it does not. */
  close() {
    if (this._ended) return;
    this._process.stdin.end();
    const timer = setTimeout(() => this._process.kill(), PATIENCE_MS);
    this._process.once("close", () => clearTimeout(timer));
  }

  _send(message) {
    if (!this._ended) this._process.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", ...message })}\n`);
  }

  _receive(line) {
    let message;
    try {
      message = JSON.parse(line);
    } catch {
      this.emit("log", line);
      return;
    }
    if (message.method) {
      this._answer(message);
      return;
    }
    const waiting = this._waiting.get(message.id);
    this._waiting.delete(message.id);
    if (!waiting) return;
    if (message.error) waiting.reject(new Error(message.error.message));
    else waiting.resolve(message.result);
  }

  async _answer({ id, method, params }) {
    if (method === "session/update") {
      this.emit("update", params.sessionId, params.update);
    } else if (method === "_kestrel/task_ended") {
      this.emit("taskEnded", params.sessionId, params.text);
    } else if (method === "session/request_permission") {
      const { optionId, words } = (await this._ask?.(params)) ?? {};
      const outcome = optionId ? { outcome: "selected", optionId } : { outcome: "cancelled" };
      const _meta = words ? { kestrel: { answer: words } } : undefined;
      this._send({ id, result: { outcome, _meta } });
    } else if (id !== undefined) {
      this._send({ id, error: { code: NO_METHOD, message: `VS Code does not know ${method}` } });
    }
  }

  _end(reason) {
    if (this._ended) return;
    this._ended = true;
    for (const { reject } of this._waiting.values()) reject(new Error(reason));
    this._waiting.clear();
    this.emit("end", reason);
  }
}

function readLines(stream, take) {
  const decoder = new StringDecoder("utf8");
  let rest = [];
  const add = (text) => {
    const lines = text.split("\n");
    if (lines.length > 1) {
      lines[0] = rest.join("") + lines[0];
      rest = [];
    }
    rest.push(lines.pop());
    for (const line of lines) if (line.trim()) take(line.trimEnd());
  };
  stream.on("data", (data) => add(decoder.write(data)));
  stream.on("end", () => add(`${decoder.end()}\n`));
}

module.exports = { Connection };
