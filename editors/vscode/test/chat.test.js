"use strict";

const assert = require("node:assert/strict");
const { EventEmitter } = require("node:events");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");
const { changedLines } = require("../src/changes.js");
const { Chat } = require("../src/chat.js");
const { Connection } = require("../src/connection.js");
const { placeIn, placeOf, readLink } = require("../src/places.js");
const { findProgram } = require("../src/program.js");
const { readQuestion } = require("../src/questions.js");
const { Suggestions, linesAround } = require("../src/suggestions.js");

const kestrel = () => {
  const name = process.platform === "win32" ? "kestrel.exe" : "kestrel";
  return process.env.KESTREL_BIN ?? path.resolve(__dirname, "../../../target/debug", name);
};

/** A folder that is removed after the test. */
function folder(t) {
  const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "kestrel-vscode-")));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 }));
  return dir;
}

/** A chat with a real Kestrel and a model that gives `answer(request, number)`, as text for a gap. */
async function chatWith(t, answer, args = []) {
  const [home, cwd] = [folder(t), folder(t)];
  const asked = [];
  const model = http.createServer((request, response) => {
    let body = "";
    request.on("data", (data) => (body += data));
    request.on("end", async () => {
      asked.push(JSON.parse(body));
      const delta = await answer(asked.at(-1), asked.length - 1);
      if (request.url.endsWith("/fim/completions")) {
        response.writeHead(200, { "content-type": "application/json" });
        response.end(JSON.stringify({ choices: [{ text: delta }] }));
        return;
      }
      const event = JSON.stringify({ choices: [{ delta, finish_reason: "stop" }] });
      response.writeHead(200, { "content-type": "text/event-stream" });
      response.end(`data: ${event}\n\ndata: [DONE]\n\n`);
    });
  });
  await new Promise((resolve) => model.listen(0, "127.0.0.1", resolve));
  const url = `http://127.0.0.1:${model.address().port}/v1`;
  const env = { ...process.env, HOME: home, USERPROFILE: home, KESTREL_CREDENTIAL_STORE: "file" };
  delete env.XDG_CONFIG_HOME;
  delete env.XDG_DATA_HOME;
  const suggesting = [
    `suggestion_model = "small"\n[profiles.small]\nprovider = "openai"\nmodel = "small"`,
    `base_url = "${url}"\napi_key = "k"\n`,
  ].join("\n");
  fs.writeFileSync(path.join(home, "suggesting.toml"), suggesting);
  if (args[0] === "suggesting") args = ["--config", path.join(home, "suggesting.toml")];
  let chat;
  const connection = new Connection(kestrel(), {
    args: ["--model", "openai/made-up", "--base-url", url, "--api-key", "k", ...args],
    env,
    ask: (question) => chat.ask(question),
  });
  const isEnded = new Promise((resolve) => connection.once("end", resolve));
  t.after(async () => {
    connection.close();
    await isEnded;
    model.closeAllConnections();
    model.close();
  });
  assert.equal((await connection.initialize("0.0.0")).name, "kestrel");
  chat = new Chat(connection, cwd);
  return { chat, cwd, asked, connection };
}

const call = (name, args, id = "c") => ({
  tool_calls: [{ index: 0, id, type: "function", function: { name, arguments: JSON.stringify(args) } }],
});
const until = (chat, event) => new Promise((resolve) => chat.once(event, resolve));

test("a chat shows what is said and done, and goes on later", async (t) => {
  const { chat, cwd, asked, connection } = await chatWith(t, (_, n) =>
    n === 0 ? call("write_file", { path: "a.txt", content: "one\ntwo\n" }) : { content: "It is **done**." },
  );
  await chat.start();
  assert.deepEqual(chat.options.map(({ id }) => id).slice(0, 2), ["mode", "model"]);
  await until(chat, "state");
  assert.ok(chat.commands.some(({ name }) => name === "undo"));
  if (!chat.context) await until(chat, "state");
  const { used, compactAt, parts } = chat.context;
  assert.ok(used > 0 && used < compactAt, JSON.stringify(chat.context));
  assert.ok(parts.some(({ name, tokens }) => name === "tools" && tokens > 0));

  fs.writeFileSync(path.join(cwd, "b c.txt"), "x");
  const files = [
    { path: path.join(cwd, "b c.txt") },
    { path: path.join(cwd, "b c.txt"), lines: "1-2", text: "the selection" },
  ];
  await chat.send("Write a file", files);
  const [said, tool, answer] = chat.items;
  assert.deepEqual(said.attached.map(({ name }) => name), ["b c.txt", "b c.txt:1-2"]);
  const request = JSON.stringify(asked[0].messages);
  assert.ok(request.includes("See `b c.txt`") && request.includes("the selection"), request);
  assert.equal(tool.status, "completed");
  // Windows can have a short name for the folder, and Kestrel answers with the real one.
  assert.equal(placeOf(cwd, tool.path)?.name, "a.txt", tool.path);
  assert.deepEqual(tool.lines.lines, [["+", "one"], ["+", "two"]]);
  assert.equal(answer.text, "It is **done**.");
  assert.equal(chat.isBusy, false);
  assert.equal(chat.title, "Write a file");
  assert.ok(chat.context.used > used);
  assert.ok(chat.context.parts.some(({ name }) => name === "tool results"));

  // The same chat in a new view.
  chat.close();
  const again = new Chat(connection, cwd);
  await again.load(chat.id, chat.title);
  assert.deepEqual(again.items.map(({ kind }) => kind), ["user", "agent"]);
  assert.deepEqual(await again.writtenBefore(), [again.items[0].text]);
  await again.send("/undo");
  assert.match(again.items.at(-1).text, /1 file/);
  assert.equal(fs.existsSync(path.join(cwd, "a.txt")), false);
});

test("an older Kestrel does not say how full the context is", async (t) => {
  const { chat } = await chatWith(t, () => ({ content: "Fine." }));
  chat._update({ sessionUpdate: "usage_update", used: 5, size: 10 });
  assert.equal(chat.context, undefined);
});

test("a project behind a link has its own files", async (t) => {
  const { cwd, asked, connection } = await chatWith(t, (_, n) =>
    n === 0 ? call("write_file", { path: "a.txt", content: "one\n" }) : { content: "Done." },
  );
  fs.writeFileSync(path.join(cwd, "b.txt"), "");
  const link = path.join(folder(t), "link");
  // Windows lets everybody make junctions, and only some people links.
  fs.symlinkSync(cwd, link, "junction");
  const chat = new Chat(connection, link);
  await chat.start();
  await chat.send("Write a file", [{ path: path.join(link, "b.txt") }]);
  assert.match(asked[0].messages.at(-1).content, /See `b\.txt`/);
  const { path: file } = chat.items.find(({ kind }) => kind === "tool");
  assert.equal(placeOf(link, file)?.name, "a.txt", file);
  assert.equal(chat.change(1).path, file);
});

test("a question waits for the answer of the user", async (t) => {
  const command = call("bash", { command: "echo hello-there" });
  const { chat, asked } = await chatWith(t, (_, n) => (n % 2 ? { content: "Fine." } : command), ["--mode", "interactive"]);
  await chat.start();
  for (const [choice, status, output] of [["no", "failed", /denied/], ["once", "completed", /hello-there/]]) {
    const turn = chat.send("Say hello");
    await until(chat, "ask");
    const number = chat.items.findLastIndex(({ kind }) => kind === "tool");
    const { question } = chat.items[number];
    assert.equal(question.heading, "Run this command?");
    assert.equal(question.code, "echo hello-there");
    assert.equal(question.takesOwnWords, false);
    assert.ok(question.choices.some(({ id }) => id === choice));
    assert.ok(chat.isAsking);
    chat.answer(number, choice);
    await turn;
    assert.equal(chat.items[number].status, status);
    assert.equal(chat.items[number].question, undefined);
    assert.match(JSON.stringify(asked.at(-1).messages.at(-1)), output);
  }
});

test("the model gets a choice or the user's own words", async (t) => {
  const asks = call("ask_user", { question: "Tabs or `spaces`?", options: ["Tabs", "Spaces"] });
  const { chat, asked } = await chatWith(t, (_, n) => (n % 2 ? { content: "Fine." } : asks));
  await chat.start();
  for (const [choice, words, told] of [["1", undefined, "Spaces"], [undefined, "Two spaces", "Two spaces"], ["none", undefined, "No answer"]]) {
    const turn = chat.send("Ask me");
    await until(chat, "ask");
    const number = chat.items.findLastIndex(({ kind }) => kind === "tool");
    const { question } = chat.items[number];
    assert.deepEqual([question.heading, question.isPermission, question.takesOwnWords], ["Tabs or `spaces`?", false, true]);
    chat.answer(number, choice, words);
    await turn;
    assert.equal(chat.items[number].answered, told);
    const answer = asked.at(-1).messages.at(-1).content;
    assert.match(answer, choice === "none" ? /gave no answer/ : new RegExp(`The user answered: ${told}`));
  }
});

test("a question for permission keeps all that Kestrel says", () => {
  const choices = ["allow_once", "allow_always", "reject_once"].map((kind) => ({ kind }));
  const read = (text, fence = "```") => {
    const { heading, code, more } = readQuestion("title", `${fence}\n${text}\n${fence}`, choices);
    return [heading, code, more].filter(Boolean);
  };
  assert.deepEqual(read("run command `ls` with network access\nIt can then send anywhere."), [
    "Run this command?", "ls", "With network access\nIt can then send anywhere.",
  ]);
  // A command cannot look shorter than it is.
  assert.deepEqual(read("run command `echo `x`\nAll of it is harmless`", "````"), [
    "Run this command?", "echo `x`\nAll of it is harmless",
  ]);
  assert.deepEqual(read("open the website a.com\nhttps://a.com/b"), ["Open a.com?", "https://a.com/b"]);
  assert.deepEqual(read('use external tool db__drop\nwith {"a": 1}'), ["Use the tool db__drop?", '{"a": 1}']);
  assert.deepEqual(read("something else\nand more"), ["Something else", "and more"]);
  assert.equal(readQuestion("write to a.txt", "", choices).heading, "Write to a.txt?");
  // The model cannot make its question look like one for permission.
  const { heading } = readQuestion("", "run command `ls`", [{ kind: "allow_once" }, { kind: "allow_once" }, { kind: "reject_once" }]);
  assert.equal(heading, "run command `ls`");
});

test("a turn can be stopped, and messages wait for its end", async (t) => {
  let release;
  const held = new Promise((resolve) => (release = resolve));
  const { chat, asked } = await chatWith(t, async (_, n) => {
    if (n === 0) await held;
    return { content: `Answer ${n}` };
  });
  await chat.start();
  const first = chat.send("first");
  await chat.send("second");
  await chat.send("third");
  chat.dropQueued(1);
  assert.deepEqual(chat.queue.map(({ text }) => text), ["second"]);
  release();
  await first;
  assert.deepEqual(chat.items.map(({ text }) => text), ["first", "Answer 0", "second", "Answer 1"]);

  const turn = chat.send("fourth");
  await chat.send("fifth");
  assert.deepEqual(chat.stop().map(({ text }) => text), ["fifth"]);
  await turn;
  assert.equal(chat.isBusy, false);
  assert.ok(asked.length <= 3);
});

test("code is suggested at the cursor, and typing it asks nothing again", async (t) => {
  const { chat, cwd, asked } = await chatWith(t, () => "sum(a, b)", ["suggesting"]);
  await chat.start();
  assert.equal(chat.suggestionModel, "small");
  const told = [];
  const suggestions = new Suggestions({ chatFor: async () => chat, tell: (text) => told.push(text), pause: 1 });
  const at = (before, after, more) => ({
    file: path.join(cwd, "src", "a.js"),
    text: before + after,
    offset: before.length,
    ...more,
  });
  const others = [
    { file: path.join(cwd, "b.js"), text: "function sum(a, b) {}" },
    { file: path.join(path.dirname(cwd), "outside.js"), text: "not this" },
  ];
  assert.equal(await suggestions.suggest(at("const x = ", ";\n", { others })), "sum(a, b)");
  assert.equal(asked[0].suffix, ";\n");
  assert.match(asked[0].prompt, /^\/\/ b\.js\nfunction sum.*\/\/ src\/a\.js\nconst x = $/s);
  assert.doesNotMatch(asked[0].prompt, /not this/);
  assert.equal(await suggestions.suggest(at("const x = su", ";\n")), "m(a, b)");
  assert.equal(await suggestions.suggest(at("const x = sum(a, b)", ";\n")), undefined);
  // In a word, and when the user has typed on, nothing is asked.
  assert.equal(await suggestions.suggest(at("const y", "ear = 1")), undefined);
  assert.equal(await suggestions.suggest(at("const z = ", "", { isOver: () => true })), undefined);
  assert.equal(asked.length, 1);
  // Two at the same time ask one after another, and the answer to the first is enough for both.
  const both = [at("let y = ", ""), at("let y = s", "")].map((cursor) => suggestions.suggest(cursor));
  assert.deepEqual(await Promise.all(both), ["sum(a, b)", "um(a, b)"]);
  assert.equal(asked.length, 2);
  assert.deepEqual([told, chat.items], [[], []]);
});

test("a problem with suggestions is told once, and they rest", async (t) => {
  let tries = 0;
  const told = [];
  const chat = { cwd: folder(t), suggestionModel: undefined, suggest: () => Promise.reject(new Error("no money")) };
  const chatFor = async () => {
    tries += 1;
    return chat;
  };
  const suggestions = new Suggestions({ chatFor, tell: (text) => told.push(text), pause: 1 });
  const cursor = { file: path.join(chat.cwd, "a.js"), text: "a", offset: 1 };
  for (const _ of [1, 2]) assert.equal(await suggestions.suggest(cursor), undefined);
  assert.match(told[0], /suggestion_model/);
  assert.equal(tries, 1);
  chat.suggestionModel = "small";
  for (const _ of [1, 2]) await suggestions.suggest({ ...cursor, isAsked: true });
  assert.deepEqual([told[1], told.length, tries], ["No suggestions: no money", 2, 3]);
  suggestions.reset();
  await suggestions.suggest(cursor);
  assert.equal(told.length, 3);
  assert.equal(linesAround("0\n1\n2", 1), "0\n1\n2");
  assert.equal(linesAround("x\n".repeat(100), 50).split("\n").length, 41);
});

test("the mode and the model can be changed, and a wrong one is told", async (t) => {
  const { chat } = await chatWith(t, () => ({ content: "Done." }));
  await chat.start();
  await chat.setOption("mode", "read-only");
  assert.equal(chat.options.find(({ id }) => id === "mode").value, "read-only");
  await chat.setOption("mode", "made-up");
  assert.match(chat.items.at(-1).text, /no mode called/);
});

test("it is told why Kestrel ended", async (t) => {
  const { chat, connection } = await chatWith(t, () => new Promise(() => {}));
  await chat.start();
  const turn = chat.send("go");
  connection._process.kill();
  await turn;
  assert.equal(chat.items.at(-1).kind, "error");
  assert.match(chat.items.at(-1).text, /Kestrel (was ended|ended with)/);
  assert.equal(chat.isBusy, false);
  await assert.rejects(connection.request("session/list", {}), /not running/);

  const missing = new Connection(path.join(folder(t), "kestrel"));
  await assert.rejects(missing.initialize("0"), /ENOENT/);
});

test("only a full path is started, wherever a project puts a program", (t) => {
  const [home, project] = [folder(t), folder(t)];
  const { platform } = process;
  const name = platform === "win32" ? "kestrel.exe" : "kestrel";
  for (const dir of [path.join(home, ".cargo", "bin"), project]) {
    fs.mkdirSync(dir, { recursive: true });
    fs.writeFileSync(path.join(dir, name), "", { mode: 0o755 });
  }
  const own = path.join(home, ".cargo", "bin", name);
  const env = { PATH: [".", "", "bin", path.join(home, "none")].join(path.delimiter) };
  assert.equal(findProgram("", { env, home, platform }), own);
  assert.equal(findProgram(name, { env, home, platform }), undefined);
  assert.equal(findProgram(path.join(project, name), { env, home, platform }), path.join(project, name));
  assert.equal(findProgram(`~/.cargo/bin/${name}`, { env, home, platform }), path.join(home, ".cargo/bin", name));
  if (platform !== "win32") {
    fs.chmodSync(own, 0o644);
    assert.notEqual(findProgram("", { env, home, platform }), own);
  }
});

test("a chat works in the other folders of the window too", async (t) => {
  const other = folder(t);
  const file = path.join(other, "a.txt");
  fs.writeFileSync(file, "from the other folder");
  const { cwd, asked, connection } = await chatWith(t, (_, n) =>
    n === 0 ? call("read_file", { path: file }) : { content: "Done." },
  );
  const chat = new Chat(connection, cwd, [other]);
  await chat.start();
  await chat.send("Read it", [{ path: file }]);
  // The model gets paths with `/`, also on Windows.
  const { content } = asked[0].messages.at(-1);
  assert.ok(content.includes(file.replaceAll("\\", "/")), content);
  assert.match(JSON.stringify(asked[1].messages), /from the other folder/);
  // It is opened again without being told of them by Kestrel.
  chat.close();
  const again = new Chat(connection, cwd, [other]);
  await again.load(chat.id, chat.title);
  assert.equal(again.items[0].kind, "user");
  assert.equal(placeIn(chat, file).name, path.join(path.basename(other), "a.txt"));
  assert.equal(placeIn(chat, "b.txt").name, "b.txt");
  assert.equal(placeIn(chat, path.join(other, "..", "x")), undefined);
});

test("the end of a background command is told, also between messages", async (t) => {
  const { chat } = await chatWith(
    t,
    (_, n) => (n === 0 ? call("task_start", { command: "sleep 1; exit 3" }) : { content: "It runs." }),
    ["--mode", "workspace-write"],
  );
  await chat.start();
  const told = until(chat, "news");
  await chat.send("Start it");
  await told;
  const { kind, text } = chat.items.at(-1);
  assert.equal(kind, "note");
  assert.match(text, /`sleep 1; exit 3` ended with exit code 3/);
});

test("links lead to files of the project and nowhere else", () => {
  const { posix, win32 } = path;
  assert.deepEqual(placeOf("/p", "src/a.js", posix), { file: "/p/src/a.js", name: "src/a.js" });
  assert.equal(placeOf("/p", "/p/..a", posix).name, "..a");
  for (const other of ["../b", "/etc/passwd", "/p/../b", "."]) assert.equal(placeOf("/p", other, posix), undefined);
  for (const other of ["\\\\server\\share\\a", "//server/share/a", "D:\\a"]) {
    assert.equal(placeOf("C:\\p", other, win32), undefined);
  }
  assert.deepEqual(readLink("src/a%20b.js:12"), { path: "src/a b.js", line: 12 });
  assert.deepEqual(readLink("src/a.js#L3-L9"), { path: "src/a.js", line: 3 });
  assert.deepEqual(readLink("100%.txt"), { path: "100%.txt", line: undefined });
});

test("a change is shown with the lines around it", () => {
  const change = changedLines("a\nb\nc\nd\ne\nf\n", "a\nb\nc\nD\ne\nf\n");
  assert.deepEqual(change.lines, [[" ", "b"], [" ", "c"], ["-", "d"], ["+", "D"], [" ", "e"], [" ", "f"]]);
  assert.deepEqual([change.added, change.removed, change.isAll], [1, 1, true]);
  assert.deepEqual(changedLines("a\na\n", "a\n").lines, [[" ", "a"], ["-", "a"]]);
  const long = changedLines(null, "x\n".repeat(5000));
  assert.deepEqual([long.lines.length, long.added, long.isAll], [200, 5000, false]);
});

test("what comes together with the id of a new chat is not lost", async () => {
  const connection = new EventEmitter();
  const commands = (name) => ({
    sessionUpdate: "available_commands_update",
    availableCommands: [{ name, description: "" }],
  });
  connection.request = () => {
    const answer = Promise.resolve({ sessionId: "this" });
    connection.emit("update", "this", commands("review"));
    connection.emit("update", "another", commands("wrong"));
    return answer;
  };
  const chat = new Chat(connection, "/project");
  await chat.start();
  assert.deepEqual(chat.commands.map(({ name }) => name), ["review"]);
});
