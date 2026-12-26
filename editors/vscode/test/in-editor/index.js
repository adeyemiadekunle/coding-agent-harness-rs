"use strict";

// Runs inside VS Code; ../editor.js starts it. The model gives one change, and then a question.

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vscode = require("vscode");

async function until(what, isTrue) {
  for (const end = Date.now() + 20_000; Date.now() < end; ) {
    const value = isTrue();
    if (value) return value;
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  throw new Error(`waited too long: ${what}`);
}

exports.run = async () => {
  const extension = vscode.extensions.all.find(({ packageJSON }) => packageJSON.name === "kestrel");
  const { chat: view } = await extension.activate();
  const cwd = vscode.workspace.workspaceFolders[0].uri.fsPath;
  const posted = [];
  const post = view.post.bind(view);
  view.post = (message) => {
    posted.push(message);
    post(message);
  };

  // The page says that it is ready, which starts Kestrel.
  await vscode.commands.executeCommand("kestrel.open");
  await until("a chat", () => view.chat?.id || view.problem);
  assert.equal(view.problem, undefined, view.problem?.text);
  assert.ok(posted.some(({ type }) => type === "all"));
  await until("the commands", () => view.chat.commands.length);

  // Changes that are not saved yet count too.
  const file = vscode.Uri.file(path.join(cwd, "a.txt"));
  const editor = await vscode.window.showTextDocument(file);
  await editor.edit((edit) => edit.insert(new vscode.Position(0, 0), "zero\n"));
  editor.selection = new vscode.Selection(0, 0, 2, 0);
  await vscode.commands.executeCommand("kestrel.addSelection");
  assert.deepEqual(view.state().attached, ["a.txt:1-2"]);
  await view.receive({ type: "send", text: "Change it" });
  const { chat } = view;
  assert.equal(fs.readFileSync(file.fsPath, "utf8"), "zero\none\nTWO\n");
  const number = chat.items.findIndex(({ change }) => change);
  assert.equal(view.itemFor(chat.items[number]).name, "a.txt");
  assert.equal(view.itemFor(chat.items[number]).change, undefined);

  await view.receive({ type: "compare", number });
  const tab = await until("the comparison", () => {
    const { input } = vscode.window.tabGroups.activeTabGroup.activeTab ?? {};
    return input instanceof vscode.TabInputTextDiff && input;
  });
  const text = async (uri) => (await vscode.workspace.openTextDocument(uri)).getText();
  assert.deepEqual([await text(tab.original), await text(tab.modified)], ["two", "TWO"]);
  await view.receive({ type: "open", target: "a.txt:3" });
  await until("the file", () => vscode.window.activeTextEditor?.selection.active.line === 2);

  // What is suggested shows at the cursor, and can be taken over.
  const code = vscode.Uri.file(path.join(cwd, "b.js"));
  fs.writeFileSync(code.fsPath, "");
  const other = await vscode.window.showTextDocument(code);
  await other.edit((edit) => edit.insert(new vscode.Position(0, 0), "let x = th"));
  await vscode.commands.executeCommand("cursorEnd");
  const line = () => other.document.getText();
  for (let tries = 0; line() === "let x = th" && tries < 50; tries += 1) {
    await vscode.commands.executeCommand("editor.action.inlineSuggest.trigger");
    await new Promise((resolve) => setTimeout(resolve, 200));
    await vscode.commands.executeCommand("editor.action.inlineSuggest.commit");
  }
  assert.equal(line(), "let x = three + four");
  await other.document.save();

  // An answer to a question.
  await view.receive({ type: "option", id: "mode", value: "interactive" });
  const turn = view.receive({ type: "send", text: "Run it" });
  await until("the question", () => chat.isAsking);
  await until("the mark", () => view.view.badge?.value === 1);
  const asked = chat.items.findIndex(({ question }) => question);
  await view.receive({ type: "answer", number: asked, choice: "once" });
  await turn;
  assert.equal(chat.items[asked].status, "completed");
  await until("no mark", () => !view.view.badge?.value);

  // It goes on with the same chat after a restart, and a new one is empty.
  await vscode.commands.executeCommand("kestrel.restart");
  assert.equal(view.chat.id, chat.id);
  assert.equal(view.chat.items[0].text.startsWith("Change it"), true);
  await vscode.commands.executeCommand("kestrel.newChat");
  assert.notEqual(view.chat.id, chat.id);
  assert.equal(view.chat.items.length, 0);
  // The arrow keys bring these back.
  const isEarlier = ({ type, messages }) => type === "earlier" && messages.some((text) => text.startsWith("Change it"));
  await until("the earlier messages", () => posted.some(isEarlier));

  // Without the program, it says what to do.
  const settings = vscode.workspace.getConfiguration("kestrel");
  await settings.update("path", path.join(cwd, "missing"), vscode.ConfigurationTarget.Global);
  await until("the problem", () => view.problem);
  assert.match(view.problem.text, /There is no program at/);
  assert.deepEqual(view.problem.actions.map(({ does }) => does), ["install", "settings", "restart"]);
};
