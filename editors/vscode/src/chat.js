"use strict";

const { EventEmitter } = require("node:events");
const { pathToFileURL } = require("node:url");
const { changedLines } = require("./changes.js");
const { readQuestion } = require("./questions.js");

const ENDED = new Set(["completed", "failed", "cancelled"]);

/**
 * A conversation in one project, as the view shows it. `items` are what was said and done, in order.
 *
 * Events: `item` with the number of an item that is new or different, and `state` when something
 * else has changed.
 */
class Chat extends EventEmitter {
  /** `folders` are others to work in besides `cwd`. */
  constructor(connection, cwd, folders = []) {
    super();
    this.connection = connection;
    this.cwd = cwd;
    // Older versions of Kestrel work in one folder only.
    this.folders = connection.can?.additionalDirectories ? folders : [];
    this.id = undefined;
    this.items = [];
    this.plan = [];
    this.options = [];
    this.commands = [];
    this.title = "";
    /** The model that suggests code, if one is chosen. */
    this.suggestionModel = undefined;
    /** How full the context is, and with what. An older Kestrel does not say. */
    this.context = undefined;
    this.isBusy = false;
    /** Messages that are sent when the turn ends. */
    this.queue = [];
    this._isLoading = false;
    this._calls = new Map();
    this._asks = new Map();
    /** What came before the id of a new chat was known. It can be for this chat. */
    this._early = [];
    this._onUpdate = (id, update) => {
      if (!this.id) this._early.push([id, update]);
      else if (id === this.id) this._update(update);
    };
    connection.on("update", this._onUpdate);
    this._onTaskEnd = (id, text) => {
      if (id !== this.id) return;
      this._add({ kind: "note", text });
      if (!this.isBusy) this.emit("news");
    };
    connection.on("taskEnded", this._onTaskEnd);
  }

  _place() {
    const { cwd, folders } = this;
    return { cwd, mcpServers: [], ...(folders.length && { additionalDirectories: folders }) };
  }

  async start() {
    const answer = await this.connection.request("session/new", this._place());
    this.id = answer.sessionId;
    this._open(answer);
    for (const [id, update] of this._early.splice(0)) this._onUpdate(id, update);
  }

  /** Goes on with a saved session. */
  async load(id, title = "") {
    // What was said comes before the answer.
    this.id = id;
    this.title = title;
    this._isLoading = true;
    try {
      const params = { sessionId: id, ...this._place() };
      this._open(await this.connection.request("session/load", params));
    } finally {
      this._isLoading = false;
    }
  }

  _open({ configOptions, _meta }) {
    this.suggestionModel = _meta?.kestrel?.suggestionModel;
    this._setOptions(configOptions);
  }

  /** Text for the cursor, as `{ path, before, after, others }`. It is no part of the chat. */
  async suggest(cursor) {
    const params = { sessionId: this.id, cursor };
    return (await this.connection.request("_kestrel/suggest", params)).text;
  }

  /** What the user wrote in this project before, the latest last. An older Kestrel does not know. */
  async writtenBefore() {
    const params = { sessionId: this.id };
    return (await this.connection.request("_kestrel/earlier_messages", params).catch(() => ({}))).messages ?? [];
  }

  close() {
    this.connection.off("update", this._onUpdate);
    this.connection.off("taskEnded", this._onTaskEnd);
    this._forgetAsks();
    if (this.id) this.connection.request("session/close", { sessionId: this.id }).catch(() => {});
  }

  /**
   * Sends a message, or keeps it for after the running turn. `attached` are files, as
   * `{ path }`, parts of files, as `{ path, lines, text }`, and images, as `{ image, type }`.
   */
  async send(text, attached = []) {
    const message = { text, attached };
    if (this.isBusy) {
      this.queue.push(message);
      this.emit("state");
      return;
    }
    this._add({ kind: "user", text, attached: attached.map(nameOf) });
    if (!this.title) this.title = text.trim().split("\n")[0].slice(0, 80);
    this.isBusy = true;
    this.emit("state");
    let isStopped = false;
    try {
      const params = { sessionId: this.id, prompt: blocksOf(message) };
      const { stopReason } = await this.connection.request("session/prompt", params);
      isStopped = stopReason === "cancelled";
      if (isStopped) this._add({ kind: "note", text: "Stopped" });
      if (stopReason === "max_turn_requests") {
        this._add({ kind: "note", text: "Kestrel reached a limit for this turn. Send a message to go on" });
      }
    } catch (error) {
      isStopped = true;
      this._add({ kind: "error", text: error.message });
    }
    this._endTurn();
    const next = isStopped ? undefined : this.queue.shift();
    this.emit("state");
    this.emit("done");
    if (next) await this.send(next.text, next.attached);
  }

  /** Stops the turn, and returns the messages that waited for its end. */
  stop() {
    const waited = this.queue.splice(0);
    if (this.isBusy) this.connection.notify("session/cancel", { sessionId: this.id });
    this.emit("state");
    return waited;
  }

  dropQueued(number) {
    this.queue.splice(number, 1);
    this.emit("state");
  }

  /** Changes the mode, the model or how much it thinks. */
  async setOption(configId, value) {
    try {
      const params = { sessionId: this.id, configId, value };
      const answer = await this.connection.request("session/set_config_option", params);
      this._setOptions(answer.configOptions);
    } catch (error) {
      this._add({ kind: "error", text: error.message });
      // So that the view shows the old value again.
      this.emit("state");
    }
  }

  /** Shows a question at the call that it is about, and promises the answer. */
  ask({ toolCall: { toolCallId, title, content }, options, _meta }) {
    if (!this._calls.has(toolCallId)) this._changeCall({ toolCallId, title });
    const number = this._calls.get(toolCallId);
    const text = content?.[0]?.content?.text ?? "";
    const choices = options.map(({ optionId, name, kind }) => ({ id: optionId, name, kind }));
    const takesOwnWords = Boolean(_meta?.kestrel?.takesOwnWords);
    this._change(number, { question: { title, ...readQuestion(title, text, choices), choices, takesOwnWords } });
    this.emit("ask", title);
    return new Promise((resolve) => this._asks.set(number, resolve));
  }

  /** Answers with one of the choices, or with the user's own `words`. */
  answer(number, optionId, words) {
    const resolve = this._asks.get(number);
    if (!resolve) return;
    this._asks.delete(number);
    const { isPermission, choices, takesOwnWords } = this.items[number].question;
    // Every question has a choice for no answer, which stands for the words.
    if (words && takesOwnWords) optionId = choices.at(-1).id;
    else words = undefined;
    const answered = isPermission ? undefined : (words ?? choices.find(({ id }) => id === optionId)?.name);
    this._change(number, { question: undefined, answered });
    this.emit("state");
    resolve(optionId && { optionId, words });
  }

  get isAsking() {
    return this._asks.size > 0;
  }

  /** The texts of a change, to compare them. */
  change(number) {
    return this.items[number]?.change;
  }

  _forgetAsks() {
    for (const number of [...this._asks.keys()]) this.answer(number, undefined);
  }

  _endTurn() {
    this.isBusy = false;
    this._forgetAsks();
    for (const number of this._calls.values()) {
      if (!ENDED.has(this.items[number].status)) this._change(number, { status: "cancelled" });
    }
    this._calls.clear();
  }

  _update(update) {
    const text = update.content?.text ?? "";
    switch (update.sessionUpdate) {
      case "user_message_chunk":
        this._add({ kind: "user", text, attached: [] });
        break;
      case "agent_message_chunk":
        this._say("agent", text);
        break;
      case "agent_thought_chunk":
        this._say("thought", text);
        break;
      case "tool_call":
      case "tool_call_update":
        this._changeCall(update);
        break;
      case "plan":
        this.plan = update.entries.map(({ content, status }) => ({ text: content, status }));
        this.emit("state");
        break;
      case "available_commands_update":
        this.commands = update.availableCommands.map(({ name, description, input }) => ({
          name,
          description,
          hint: input?.hint ?? "",
        }));
        this.emit("state");
        break;
      case "usage_update": {
        const { compactAt, parts } = update._meta?.kestrel ?? {};
        if (!compactAt) break;
        this.context = { used: update.used, compactAt, parts: parts ?? [] };
        this.emit("state");
        break;
      }
      case "config_option_update":
        this._setOptions(update.configOptions);
        break;
      case "session_info_update":
        this.title = update.title ?? this.title;
        this.emit("state");
        break;
    }
  }

  _setOptions(options = []) {
    this.options = options.map(({ id, name, currentValue, options }) => ({
      id,
      name,
      value: currentValue,
      choices: options.map(({ value, name, description }) => ({ value, name, description })),
    }));
    this.emit("state");
  }

  /** Text comes in pieces, but each message of a saved session at once. */
  _say(kind, text) {
    const last = this.items.length - 1;
    if (!this._isLoading && this.items[last]?.kind === kind) {
      this._change(last, { text: this.items[last].text + text });
    } else {
      this._add({ kind, text });
    }
  }

  _add(item) {
    this.items.push(item);
    this.emit("item", this.items.length - 1);
    return this.items.length - 1;
  }

  _change(number, changes) {
    this.items[number] = { ...this.items[number], ...changes };
    this.emit("item", number);
  }

  _changeCall({ toolCallId, title, kind, status, locations, content }) {
    let number = this._calls.get(toolCallId);
    if (number === undefined) {
      number = this._add({ kind: "tool", title: "", tool: "other", status: "pending", text: "" });
      this._calls.set(toolCallId, number);
    }
    const changes = {};
    if (title) changes.title = title;
    if (kind) changes.tool = kind;
    if (status) changes.status = status;
    if (locations?.[0]) changes.path = locations[0].path;
    for (const part of content ?? []) {
      if (part.type === "diff") {
        const { path, oldText, newText } = part;
        changes.path = path;
        changes.change = { path, before: oldText ?? "", after: newText, isNew: oldText == null };
        changes.lines = changedLines(oldText, newText);
      } else if (part.content?.text) {
        changes.text = part.content.text;
      }
    }
    this._change(number, changes);
  }
}

const fileUrl = (path) => pathToFileURL(path).href;

function nameOf({ path, lines, image }) {
  if (image) return { name: "Image" };
  const name = path.split(/[\\/]/).pop();
  return { name: lines ? `${name}:${lines}` : name };
}

function blocksOf({ text, attached }) {
  const blocks = [{ type: "text", text }];
  for (const { path, lines, text, image, type } of attached) {
    if (image) {
      blocks.push({ type: "image", data: image, mimeType: type });
    } else if (lines) {
      blocks.push({ type: "text", text: `\n\nSee lines ${lines} of ` });
      blocks.push({ type: "resource", resource: { uri: fileUrl(path), text } });
    } else {
      blocks.push({ type: "text", text: "\n\nSee " });
      blocks.push({ type: "resource_link", uri: fileUrl(path), name: nameOf({ path }).name });
    }
  }
  return blocks;
}

module.exports = { Chat };
