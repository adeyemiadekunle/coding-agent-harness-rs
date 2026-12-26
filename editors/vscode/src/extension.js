"use strict";

const fs = require("node:fs");
const path = require("node:path");
const vscode = require("vscode");
const { Chat } = require("./chat.js");
const { Connection } = require("./connection.js");
const { placeIn, readLink } = require("./places.js");
const { findProgram } = require("./program.js");
const { Suggestions, linesAround } = require("./suggestions.js");

const VIEW = "kestrel.chat";
/** The texts of a change that VS Code compares. */
const COMPARED = "kestrel-change";
const INSTALL = "https://github.com/adeyemiadekunle/kestrel#install";
const SUGGESTIONS = "https://github.com/adeyemiadekunle/kestrel/blob/main/editors/vscode/README.md#suggestions";
const LAST = "lastSession";
/** Text of a model comes in many small pieces, which are shown together. */
const PAUSE_MS = 40;

const settings = () => vscode.workspace.getConfiguration("kestrel");

class ChatView {
  constructor(context) {
    this.context = context;
    this.log = vscode.window.createOutputChannel("Kestrel", { log: true });
    this.view = undefined;
    this.connection = undefined;
    this.chat = undefined;
    /** What is shown if there is no chat. */
    this.problem = undefined;
    /** Files, selections and images for the next message. */
    this.attached = [];
    this.compared = new Map();
    this.changed = new Set();
    this.stateChanged = false;
    this.timer = undefined;
    /** Only one chat is opened at a time. */
    this.opening = undefined;
  }

  dispose() {
    clearTimeout(this.timer);
    this.connection?.close();
    this.log.dispose();
  }

  /* The view */

  resolveWebviewView(view) {
    this.view = view;
    const media = vscode.Uri.joinPath(this.context.extensionUri, "media");
    view.webview.options = { enableScripts: true, localResourceRoots: [media] };
    view.webview.onDidReceiveMessage((message) => this.receive(message));
    view.onDidDispose(() => {
      this.view = undefined;
    });
    view.onDidChangeVisibility(() => this.showBadge());
    const file = (name) => view.webview.asWebviewUri(vscode.Uri.joinPath(media, name));
    view.webview.html = page(view.webview.cspSource, file("view.css"), file("view.js"));
  }

  post(message) {
    this.view?.webview.postMessage(message);
  }

  async receive({ type, text, number, choice, words, target, id, value, image, media }) {
    switch (type) {
      case "ready":
        this.showAll();
        if (!this.chat && !this.problem) await this.open({ last: true });
        else await this.showEarlier();
        break;
      case "send":
        await this.send(text);
        break;
      case "stop":
        this.stop();
        break;
      case "answer":
        this.chat?.answer(number, choice, words);
        break;
      case "option":
        await this.chat?.setOption(id, value);
        break;
      case "drop":
        this.chat?.dropQueued(number);
        break;
      case "image":
        this.attach({ image, type: media });
        break;
      case "attach":
        await this.chooseFiles();
        break;
      case "detach":
        this.attached.splice(number, 1);
        this.showSoon();
        break;
      case "compare":
        await this.compare(number);
        break;
      case "open":
        await this.openTarget(target);
        break;
      case "restart":
        await this.restart();
        break;
      case "terminal":
        this.openTerminal();
        break;
      case "install":
        vscode.env.openExternal(vscode.Uri.parse(INSTALL));
        break;
      case "settings":
        vscode.commands.executeCommand("workbench.action.openSettings", "kestrel.path");
        break;
    }
  }

  itemFor(item) {
    if (item.kind !== "tool") return item;
    // The whole texts stay here. They can be long.
    const { change, ...shown } = item;
    if (item.path) shown.name = placeIn(this.chat, item.path)?.name;
    return shown;
  }

  /** For the arrow keys in the input. */
  async showEarlier() {
    const messages = await this.chat?.writtenBefore();
    if (messages) this.post({ type: "earlier", messages });
  }

  state() {
    const { items = [], plan = [], options = [], commands = [], queue = [], isBusy = false, context } = this.chat ?? {};
    return {
      items: this.chat ? items.length : Number(Boolean(this.problem)),
      plan, options, commands, isBusy, context,
      queue: queue.map(({ text }) => text),
      attached: this.attached.map(({ image, lines, path: file }) => {
        if (image) return "Image";
        return lines ? `${path.basename(file)}:${lines}` : path.basename(file);
      }),
    };
  }

  showAll() {
    this.changed.clear();
    const items = this.chat ? this.chat.items.map((item) => this.itemFor(item)) : [this.problem].filter(Boolean);
    this.post({ type: "all", items, state: this.state() });
    this.showTitle();
  }

  showSoon() {
    this.stateChanged = true;
    this.timer ??= setTimeout(() => this.showChanges(), PAUSE_MS);
  }

  showChanges() {
    this.timer = undefined;
    const numbers = [...this.changed].sort((a, b) => a - b);
    this.changed.clear();
    if (this.chat) {
      const items = numbers.map((number) => [number, this.itemFor(this.chat.items[number])]);
      this.post({ type: "change", items, state: this.stateChanged ? this.state() : undefined });
    } else {
      this.showAll();
    }
    this.stateChanged = false;
    this.showTitle();
  }

  showTitle() {
    if (this.view) this.view.title = this.chat?.title || "Chat";
    this.showBadge();
  }

  showBadge() {
    if (!this.view) return;
    // VS Code keeps showing the old number if there is none, but hides a zero.
    this.view.badge = this.chat?.isAsking ? { value: 1, tooltip: "Kestrel asks something" } : { value: 0, tooltip: "" };
  }

  /** Tells the user about something while the chat is out of sight. */
  async tell(text) {
    if (this.view?.visible) return;
    if ((await vscode.window.showInformationMessage(text, "Show")) === "Show") await this.focus();
  }

  async focus() {
    await vscode.commands.executeCommand(`${VIEW}.focus`);
    this.post({ type: "focus" });
  }

  /* Kestrel */

  /** Opens a chat: a new one, the one with an `id`, or the `last` one of this project. */
  open(which = {}) {
    this.opening ??= this.openNow(which).finally(() => {
      this.opening = undefined;
    });
    return this.opening;
  }

  async openNow({ id, title, last, folder }) {
    const cwd = folder ?? this.chat?.cwd ?? (await chooseFolder());
    if (!cwd) return;
    this.leave();
    this.problem = undefined;
    this.showAll();
    try {
      const connection = await this.connect();
      const chat = await this.start(connection, cwd, id, title, last);
      this.chat = chat;
      this.remember();
      this.showEarlier();
    } catch (error) {
      this.problem = { kind: "error", text: error.message, actions: error.actions ?? this.helpActions() };
    }
    this.showAll();
  }

  async start(connection, cwd, id, title, last) {
    const make = () => {
      const chat = new Chat(connection, cwd, openFolders().filter((folder) => folder !== cwd));
      chat.on("item", (number) => {
        if (this.chat !== chat) return;
        this.changed.add(number);
        this.timer ??= setTimeout(() => this.showChanges(), PAUSE_MS);
      });
      chat.on("state", () => {
        if (this.chat === chat) this.showSoon();
      });
      chat.on("ask", (question) => this.tell(`Kestrel asks: ${question}`));
      chat.on("done", () => this.tell("Kestrel is done"));
      chat.on("news", () => this.tell("A background command of Kestrel has ended"));
      return chat;
    };
    const known = last ? this.context.workspaceState.get(LAST) : undefined;
    if (known?.cwd === cwd) {
      const chat = make();
      try {
        await chat.load(known.id, known.title);
        return chat;
      } catch (error) {
        // It can be deleted, or open in another window.
        chat.close();
        this.log.info(`The last chat was not opened: ${error.message}`);
      }
    }
    const chat = make();
    await (id ? chat.load(id, title) : chat.start());
    return chat;
  }

  async connect() {
    if (this.connection) return this.connection;
    const chosen = settings().get("path", "").trim();
    const program = findProgram(chosen);
    if (!program) {
      const text = chosen
        ? `There is no program at ${chosen}, the path of Kestrel in your settings.`
        : "Kestrel is not installed on this computer, or not found. Install it, or set its path.";
      throw withActions(text, [
        { name: "How to install it", does: "install" },
        { name: "Set the path", does: "settings" },
        { name: "Try again", does: "restart" },
      ]);
    }
    const { ELECTRON_RUN_AS_NODE, ...env } = process.env;
    const connection = new Connection(program, {
      args: settings().get("arguments", []),
      env,
      ask: (params) => (params.sessionId === this.chat?.id ? this.chat.ask(params) : undefined),
    });
    this.connection = connection;
    connection.on("log", (line) => this.log.info(line));
    connection.on("end", (reason) => {
      this.log.info(reason);
      if (this.connection === connection) this.connection = undefined;
    });
    const { version } = await connection.initialize(this.context.extension.packageJSON.version);
    this.log.info(`Kestrel ${version} at ${program}`);
    return connection;
  }

  helpActions() {
    return [
      // This is where a model is chosen, and its key is saved.
      { name: "Open Kestrel in a terminal", does: "terminal" },
      { name: "Try again", does: "restart" },
    ];
  }

  leave() {
    const { chat } = this;
    this.chat = undefined;
    chat?.close();
    this.compared.clear();
  }

  remember() {
    const { id, cwd, title } = this.chat ?? {};
    if (id) this.context.workspaceState.update(LAST, { id, cwd, title });
  }

  async restart() {
    const folder = this.chat?.cwd;
    this.leave();
    this.connection?.close();
    this.connection = undefined;
    await this.open({ last: true, folder });
  }

  /** Whether a running turn may be ended. */
  async mayLeave() {
    if (!this.chat?.isBusy) return true;
    const stop = "Stop It";
    return (await vscode.window.showWarningMessage("Kestrel is still working.", { modal: true }, stop)) === stop;
  }

  async newChat() {
    if (!(await this.mayLeave())) return;
    const isAlone = (vscode.workspace.workspaceFolders ?? []).length < 2;
    const folder = isAlone ? undefined : await chooseFolder(true);
    if (!isAlone && !folder) return;
    await this.context.workspaceState.update(LAST, undefined);
    await this.open({ folder });
    await this.focus();
  }

  async history() {
    if (!this.chat) await this.open({ last: true });
    if (!this.chat || !this.connection) {
      await this.focus();
      return;
    }
    const { cwd, id } = this.chat;
    const { sessions } = await this.connection.request("session/list", { cwd });
    const picks = sessions.map(({ sessionId, title, updatedAt }) => ({
      label: title || "Without a name",
      description: `${new Date(updatedAt).toLocaleString()}${sessionId === id ? ", open now" : ""}`,
      sessionId,
    }));
    const placeHolder = picks.length ? "Go on with an earlier chat of this project" : "No earlier chats in this project";
    const pick = await vscode.window.showQuickPick(picks, { placeHolder, matchOnDescription: true });
    if (!pick || pick.sessionId === id || !(await this.mayLeave())) return;
    await this.open({ id: pick.sessionId, title: pick.label, folder: cwd });
    await this.focus();
  }

  /* What the user does */

  async send(text) {
    await this.opening;
    if (!this.chat || !this.connection) await this.restart();
    const { chat } = this;
    if (!chat) {
      this.post({ type: "restore", text });
      return;
    }
    if (settings().get("saveFiles", true)) await saveFiles(chat);
    const sent = chat.send(text, this.attached.splice(0));
    this.showSoon();
    await sent;
    if (this.chat !== chat) return;
    this.remember();
    // After an error, they would wait for ever.
    if (!chat.isBusy && chat.queue.length) this.stop();
    if (!this.connection) {
      const last = chat.items.length - 1;
      chat.items[last] = { ...chat.items[last], actions: [{ name: "Start it again", does: "restart" }] };
      this.changed.add(last);
      this.showSoon();
    }
  }

  stop() {
    const waited = this.chat?.stop() ?? [];
    // Nothing that was written is lost.
    if (waited.length) {
      this.attached.push(...waited.flatMap(({ attached }) => attached));
      this.post({ type: "restore", text: waited.map(({ text }) => text).join("\n\n") });
    }
  }

  attach(what) {
    this.attached.push(what);
    this.showSoon();
  }

  async chooseFiles() {
    const { chat } = this;
    if (!chat) return;
    const inFolder = (folder) => vscode.workspace.findFiles(new vscode.RelativePattern(folder, "**/*"), undefined, 20000);
    const files = await Promise.all([chat.cwd, ...chat.folders].map(inFolder));
    const picks = files
      .flat()
      .map(({ fsPath }) => ({ label: path.basename(fsPath), description: placeIn(chat, fsPath)?.name ?? fsPath, fsPath }))
      .sort((a, b) => a.description.localeCompare(b.description));
    const placeHolder = "Files that Kestrel should look at";
    const chosen = await vscode.window.showQuickPick(picks, { placeHolder, canPickMany: true, matchOnDescription: true });
    for (const { fsPath } of chosen ?? []) this.attach({ path: fsPath });
    this.post({ type: "focus" });
  }

  async addSelection() {
    const editor = vscode.window.activeTextEditor;
    if (!editor || editor.document.uri.scheme !== "file") return;
    const { selection, document } = editor;
    if (selection.isEmpty) return;
    // Lines count from 1 here, and a line of which nothing is selected does not count.
    const last = selection.end.line + (selection.end.character ? 1 : 0);
    const first = selection.start.line + 1;
    this.attach({
      path: document.uri.fsPath,
      lines: last > first ? `${first}-${last}` : `${first}`,
      text: document.getText(selection),
    });
    await this.focus();
  }

  async addFiles(uri, all) {
    for (const { scheme, fsPath } of all?.length ? all : [uri]) {
      if (scheme === "file") this.attach({ path: fsPath });
    }
    await this.focus();
  }

  async compare(number) {
    const change = this.chat?.change(number);
    if (!change) return;
    const name = path.basename(change.path);
    const [before, after] = ["before", "after"].map((side) => {
      const uri = vscode.Uri.from({ scheme: COMPARED, path: `/${number}/${side}/${name}`, query: this.chat.id });
      this.compared.set(uri.toString(), change[side]);
      return uri;
    });
    await vscode.commands.executeCommand("vscode.diff", before, after, `${name}: change by Kestrel`, { preview: true });
  }

  async openTarget(target) {
    if (/^https?:\/\//i.test(target)) {
      await vscode.env.openExternal(vscode.Uri.parse(target, true));
      return;
    }
    const find = (path) => {
      const place = this.chat && placeIn(this.chat, path);
      return place && fs.existsSync(place.file) ? place.file : undefined;
    };
    const link = readLink(target);
    const asItIs = find(target);
    const file = asItIs ?? find(link.path);
    if (!file) {
      vscode.window.showWarningMessage(`This file is not in the project: ${target}`);
      return;
    }
    const line = asItIs ? undefined : link.line;
    const selection = line ? new vscode.Range(line - 1, 0, line - 1, 0) : undefined;
    await vscode.commands.executeCommand("vscode.open", vscode.Uri.file(file), { selection, preview: true });
  }

  openTerminal() {
    const program = findProgram(settings().get("path", "").trim());
    if (!program) {
      vscode.env.openExternal(vscode.Uri.parse(INSTALL));
      return;
    }
    const cwd = this.chat?.cwd ?? vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
    const terminal = vscode.window.createTerminal({ name: "Kestrel", shellPath: program, cwd });
    terminal.show();
    if (this.chat) return;
    // A model may have been chosen there.
    const closed = vscode.window.onDidCloseTerminal((other) => {
      if (other !== terminal) return;
      closed.dispose();
      if (!this.chat && this.view) this.restart();
    });
    this.context.subscriptions.push(closed);
  }
}

/** Shows suggestions at the cursor, for the project of the chat. */
class SuggestionProvider {
  constructor(view) {
    this.view = view;
    /** Where the user was in each file, the last one at the end. */
    this.places = new Map();
    this.suggestions = new Suggestions({
      chatFor: (file) => this.chatFor(file),
      tell: async (text) => {
        view.log.warn(text);
        const how = "How to Set It Up";
        const isClicked = (await vscode.window.showWarningMessage(text, how)) === how;
        if (isClicked) vscode.env.openExternal(vscode.Uri.parse(SUGGESTIONS));
      },
    });
  }

  /** Kestrel starts for it if it does not run yet, but not again and again if it cannot. */
  async chatFor(file) {
    const { view } = this;
    if (!view.chat && !view.problem) await view.open({ last: true });
    return view.chat && view.connection && placeIn(view.chat, file) ? view.chat : undefined;
  }

  remember({ document, selection }) {
    if (document.uri.scheme !== "file") return;
    this.places.delete(document.uri.fsPath);
    this.places.set(document.uri.fsPath, selection.active.line);
  }

  /** Parts of the files that the user was in before, those in the same language first. */
  others({ uri, languageId }) {
    const open = new Map(vscode.workspace.textDocuments.map((document) => [document.uri.fsPath, document]));
    const files = [...this.places.keys()].reverse().filter((file) => file !== uri.fsPath && open.has(file));
    const isSame = (file) => Number(open.get(file).languageId === languageId);
    files.sort((a, b) => isSame(b) - isSame(a));
    return files.map((file) => ({ file, text: linesAround(open.get(file).getText(), this.places.get(file)) }));
  }

  async provideInlineCompletionItems(document, position, { triggerKind, selectedCompletionInfo }, token) {
    // The list of VS Code itself is open, and is about something else.
    if (!settings().get("suggestions", false) || selectedCompletionInfo) return undefined;
    const text = await this.suggestions.suggest({
      file: document.uri.fsPath,
      text: document.getText(),
      offset: document.offsetAt(position),
      others: this.others(document),
      isAsked: triggerKind === vscode.InlineCompletionTriggerKind.Invoke,
      isOver: () => token.isCancellationRequested,
    });
    return text && [new vscode.InlineCompletionItem(text, new vscode.Range(position, position))];
  }

  async toggle() {
    const isOn = !settings().get("suggestions", false);
    await settings().update("suggestions", isOn, vscode.ConfigurationTarget.Global);
    vscode.window.setStatusBarMessage(`Kestrel's suggestions are ${isOn ? "on" : "off"}`, 3000);
  }
}

function withActions(text, actions) {
  return Object.assign(new Error(text), { actions });
}

/** The folders of the window that are on this computer. */
function openFolders() {
  const folders = (vscode.workspace.workspaceFolders ?? []).filter(({ uri }) => uri.scheme === "file");
  return folders.map(({ uri }) => uri.fsPath);
}

/** The folder that a chat is about. It can work in the others too. */
async function chooseFolder(mustAsk = false) {
  const folders = openFolders();
  if (folders.length < 2) return folders[0];
  const active = vscode.window.activeTextEditor?.document.uri;
  const open = active && vscode.workspace.getWorkspaceFolder(active);
  if (!mustAsk && open) return open.uri.fsPath;
  const picks = folders.map((folder) => ({ label: path.basename(folder), description: folder }));
  const pick = await vscode.window.showQuickPick(picks, { placeHolder: "The main folder of the chat. Its settings and chats count" });
  return pick?.description;
}

/** Kestrel reads the files on the disk. */
async function saveFiles(chat) {
  const isOurs = ({ isDirty, uri }) => isDirty && uri.scheme === "file" && placeIn(chat, uri.fsPath);
  await Promise.all(vscode.workspace.textDocuments.filter(isOurs).map((document) => document.save()));
}

/** The mark of Kestrel, in parts, so that its wings can beat. */
const BIRD = `<svg class="bird" viewBox="0 0 16 12" aria-hidden="true"><path class="left" d="M1 2l7 3v3.5L6 8z"/><path class="right" d="M15 2L8 5v3.5L10 8z"/><path d="M6 8l2-3 2 3-2 4z"/></svg>`;

function page(source, style, script) {
  const policy = `default-src 'none'; style-src ${source}; script-src ${source}; img-src ${source} data:`;
  return `<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta http-equiv="Content-Security-Policy" content="${policy}">
  <link rel="stylesheet" href="${style}">
</head>
<body>
  <main id="scroll">
    <div id="notice" hidden>
      ${BIRD}
      <h2>What should Kestrel do?</h2>
      <p>It reads your files, changes them and runs commands. You decide what it may do.</p>
      <div>
        <button type="button" class="start">Explain this project to me</button>
        <button type="button" class="start">Find a bug and fix it</button>
        <button type="button" class="start">Review my changes</button>
      </div>
      <p>Type / for commands. To ask about some code, select it and choose “Add the Selection to the Chat” from its menu.</p>
    </div>
    <div id="log" role="log" aria-label="Chat"></div>
    <div id="working" role="status" hidden>${BIRD}<span>Working</span></div>
  </main>
  <div id="edge"><button id="down" type="button" class="icon" title="Go to the end" aria-label="Go to the end" hidden></button></div>
  <details id="plan" hidden><summary id="plan-title"></summary><ol id="plan-steps"></ol></details>
  <div id="queue"></div>
  <form id="form">
    <div id="suggestions" class="over" role="listbox" aria-label="Commands" hidden></div>
    <section id="context" class="over" aria-label="What fills the context" hidden>
      <p><b id="left"></b> <span id="then"></span></p>
      <table id="parts"></table>
      <div class="answers">
        <button id="compact" type="button" class="second">Compact now</button>
        <button id="keep" type="button" class="link">Choose what to keep</button>
      </div>
    </section>
    <div id="box">
      <div id="question" role="group" aria-live="polite" hidden></div>
      <div id="attached"></div>
      <textarea id="input" rows="1" placeholder="Ask Kestrel…" aria-label="Message"></textarea>
      <div class="bar">
        <button id="attach" type="button" class="icon" title="Add files of the project" aria-label="Add files of the project"></button>
        <div id="mode"></div>
        <button id="action" type="submit"></button>
      </div>
    </div>
    <div id="gauge" hidden><div></div></div>
    <div id="under">
      <div id="options"></div>
      <button id="room" type="button" aria-expanded="false" aria-controls="context" hidden></button>
    </div>
  </form>
  <script type="module" src="${script}"></script>
</body>
</html>`;
}

function activate(context) {
  const chat = new ChatView(context);
  const suggestions = new SuggestionProvider(chat);
  const command = (name, run) => vscode.commands.registerCommand(`kestrel.${name}`, run);
  context.subscriptions.push(
    chat,
    vscode.window.registerWebviewViewProvider(VIEW, chat),
    vscode.workspace.registerTextDocumentContentProvider(COMPARED, {
      provideTextDocumentContent: (uri) => chat.compared.get(uri.toString()) ?? "",
    }),
    vscode.languages.registerInlineCompletionItemProvider({ scheme: "file" }, suggestions),
    vscode.window.onDidChangeTextEditorSelection(({ textEditor }) => suggestions.remember(textEditor)),
    vscode.workspace.onDidChangeConfiguration((event) => {
      if (event.affectsConfiguration("kestrel")) suggestions.suggestions.reset();
      const isOther = event.affectsConfiguration("kestrel.path") || event.affectsConfiguration("kestrel.arguments");
      // A running turn is not ended for it.
      const isUsed = chat.view || chat.connection || settings().get("suggestions", false);
      if (isOther && isUsed && !chat.chat?.isBusy) chat.restart();
    }),
    command("open", () => chat.focus()),
    command("newChat", () => chat.newChat()),
    command("history", () => chat.history()),
    command("addSelection", () => chat.addSelection()),
    command("addFile", (uri, all) => chat.addFiles(uri, all)),
    command("stop", () => chat.stop()),
    command("terminal", () => chat.openTerminal()),
    command("restart", async () => {
      if (await chat.mayLeave()) await chat.restart();
      suggestions.suggestions.reset();
    }),
    command("toggleSuggestions", () => suggestions.toggle()),
    command("log", () => chat.log.show()),
  );
  // For the tests.
  return context.extensionMode === vscode.ExtensionMode.Test ? { chat, suggestions } : undefined;
}

module.exports = { activate };
