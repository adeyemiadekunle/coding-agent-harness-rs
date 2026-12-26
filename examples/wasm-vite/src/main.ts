import init, { WasmHarness } from "@kestrel-code/wasm";
import wasmUrl from "@kestrel-code/wasm/kestrel_wasm_bg.wasm?url";
import release from "../release.json";
import { Agent, type Listener } from "./agent.ts";
import { demoModel } from "./demo-model.ts";
import { providerModel, readyProviders, THINKING_LEVELS, type Model } from "./models.ts";
import * as openRouter from "./openrouter.ts";
import { PROJECT } from "./project.ts";
import { compare, Workspace, type Change, type ToolResult } from "./workspace.ts";

/** Free with an NVIDIA key, so the page starts with it when there is one. */
const FIRST_CHOICE = "nvidia/nemotron-3.5-super-vl-120b-a12b";
const INSTALL = "curl -fsSL https://raw.githubusercontent.com/adeyemiadekunle/kestrel/main/scripts/install.sh | sh";

const COMMANDS: Record<string, [usage: string, help: string, run: (rest: string) => unknown]> = {
  "/help": ["/help", "show this list", help],
  "/model": ["/model <name>", `choose a model, such as ${FIRST_CHOICE} or demo`, chooseModel],
  "/key": ["/key", "use your own OpenRouter key", () => keyDialog.showModal()],
  "/models": ["/models", "list the models you can use", listModels],
  "/files": ["/files", "list the files", async () => note([...(await workspace.files()).keys()].join("\n"))],
  "/diff": ["/diff", "show what the last turn changed", showDiff],
  "/undo": ["/undo", "take back the last turn's changes", async () => note((await agent.undo()) ? "Taken back." : "Nothing to undo.")],
  "/rewind": ["/rewind <number>", "go back to before one of your messages, with the files", rewind],
  "/export": ["/export", "save the conversation as a Markdown file", exportConversation],
  "/limit": ["/limit <dollars>", "stop when the replies have cost that much, or off", setLimit],
  "/thinking": ["/thinking <level>", `how much the model thinks: ${THINKING_LEVELS.join(", ")} or default`, setThinking],
  "/script": ["/script <code>", "run a script yourself, e.g. /script return tools.list_files({}).lines()", runScript],
  "/clear": ["/clear", "start a new conversation, and keep the files", clear],
  "/reset": ["/reset", "start again, with the first files", reset],
};

const $ = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;
const log = $("log");
const screen = $("screen");
const input = $<HTMLTextAreaElement>("input");
const keyDialog = $<HTMLDialogElement>("key-dialog");
const keyInput = $<HTMLInputElement>("key-input");

let kestrel: WasmHarness;
let ready: string[] = [];
let workspace: Workspace;
let agent: Agent;
let spec = "demo";
/** What Kestrel calls the model. It does not know OpenRouter by name. */
let kestrelSpec = "demo";
let model: Model = demoModel;
let running: AbortController | undefined;
/** Takes the next message as the answer to the model's question. */
let answer: ((text: string) => void) | undefined;
const TITLE = document.title;
/** How long to wait for a model before saying that it is slow. */
const SLOW_MS = 10_000;
const history: string[] = [];
let recalled = 0;
let following = true;

// ---- Commands ----

function help() {
  const rows = Object.values(COMMANDS).map(([usage, text]) => `${usage.padEnd(18)}${text}`);
  note([...rows, `${"!<command>".padEnd(18)}run a shell command yourself, such as !./test.sh`, `${"Esc".padEnd(18)}stop`].join("\n"));
}

function chooseModel(name: string) {
  if (!name) return note(`Using ${spec}. /models lists the others.`);
  if (!useModel(name)) return problem("There is no key for that model. /key lets you use your own.");
  agent.clear();
  note(`Using ${spec}, in a new conversation.`);
}

function useModel(name: string): boolean {
  if (name === "demo") {
    [spec, kestrelSpec, model] = [name, name, demoModel];
  } else if (name.startsWith("openrouter/")) {
    const key = openRouter.savedKey();
    if (!key) return false;
    spec = name;
    kestrelSpec = `compatible/${name.slice("openrouter/".length)}`;
    model = openRouter.openRouterModel(name, key);
  } else {
    const info = JSON.parse(kestrel.inspect_model(name));
    if (!ready.includes(info.provider)) return false;
    spec = kestrelSpec = name;
    model = providerModel(info.provider, info.spec.slice(info.spec.indexOf("/") + 1), info.capabilities.default_max_tokens);
  }
  return true;
}

async function listModels() {
  const all = JSON.parse(kestrel.list_models()) as { spec: string; provider: string }[];
  const usable = all.filter((m) => ready.includes(m.provider)).map((m) => m.spec);
  if (openRouter.savedKey()) usable.push(...(await openRouter.freeModels()));
  note(["demo   (replies written in advance)", ...usable].join("\n"));
  if (!openRouter.savedKey()) note("With an OpenRouter key there are more, some of them free: /key");
}

function setLimit(amount: string) {
  if (amount === "off") {
    agent.maxCost = undefined;
    return note("There is no limit any more.");
  }
  const limit = Number(amount.replace("$", ""));
  if (amount && !(limit > 0)) return problem("Give an amount in US dollars, such as /limit 0.50, or off.");
  if (amount) agent.maxCost = limit;
  const { cost, maxCost } = agent;
  note(`${maxCost ? `The limit is $${maxCost}` : "There is no limit"}, and the replies have cost ${dollars(cost)}.`);
  if (!spec.startsWith("openrouter/")) note("Only OpenRouter says what a reply costs, so other models do not count.");
}

function setThinking(level: string) {
  const chosen = THINKING_LEVELS.find((known) => known === level);
  if (level && !chosen && level !== "default") {
    return problem(`Give one of these: ${THINKING_LEVELS.join(", ")} or default.`);
  }
  if (level) agent.thinking = chosen;
  note(agent.thinking ? `The model thinks at the level ${agent.thinking}, if it has that.` : "The model decides how much it thinks.");
}

async function rewind(number: string) {
  const prompts = agent.prompts;
  if (!prompts.length) return note("There is no message to go back to.");
  if (!number) {
    const lines = prompts.map((prompt, i) => `${i + 1}. ${prompt.replace(/\s+/g, " ").slice(0, 90)}`);
    return note(["Your messages, the last one first:", ...lines, "Go back to before one: /rewind <number>"].join("\n"));
  }
  const prompt = await agent.rewind(Number(number));
  if (prompt === undefined) return problem(`Give a number from 1 to ${prompts.length}.`);
  note("The conversation and the files are back to before that message, which you can change and send again.");
  input.value = prompt;
}

function exportConversation() {
  if (!agent.prompts.length) return note("There is nothing in this conversation yet.");
  const link = document.createElement("a");
  link.href = URL.createObjectURL(new Blob([agent.markdown()], { type: "text/markdown" }));
  link.download = "kestrel-conversation.md";
  link.click();
  setTimeout(() => URL.revokeObjectURL(link.href), 1000);
  note("Saved as kestrel-conversation.md.");
}

async function showDiff() {
  const before = agent.previousFiles;
  const changes = before ? compare(before, await workspace.files()) : [];
  if (!changes.length) return note("No changes.");
  for (const change of changes) add("div", "diff").append(...diffLines(change));
}

async function runScript(code: string) {
  if (!code) return note("Give a script, for example: /script return tools.list_files({}).lines()");
  const card = toolCard("script", code);
  card.finish(await agent.script(code));
}

function clear() {
  agent.clear();
  log.replaceChildren();
}

function reset() {
  workspace = new Workspace(PROJECT);
  const { cost, maxCost, thinking } = agent ?? {};
  agent = new Agent(kestrel, workspace);
  Object.assign(agent, { cost: cost ?? 0, maxCost, thinking });
  log.replaceChildren();
  note("A small project with a failing test is ready. Type /help for commands.");
  if (spec === "demo") {
    note("Replies are written in advance until you choose a real model. Some are free: /key");
  }
  suggest("Fix the failing test", "Find every TODO", spec === "demo" ? "/key" : "/models");
}

// ---- Turns ----

async function submit(line: string) {
  if (line && answer) return answer(line);
  if (!line || running) return;
  history.push(line);
  recalled = history.length;
  input.value = "";
  hint();
  suggest();
  add("div", "user", line);
  running = new AbortController();
  following = true;
  showStatus();
  try {
    const [name] = line.split(/\s/, 1);
    if (line.startsWith("!")) {
      const command = line.slice(1).trim();
      const card = toolCard("bash", command, true);
      card.finish(await workspace.run(command, running.signal));
    } else if (Object.hasOwn(COMMANDS, name)) {
      await COMMANDS[name][2](line.slice(name.length).trim());
    } else if (line.startsWith("/")) {
      problem(`There is no command ${name}. /help lists them.`);
    } else {
      const start = performance.now();
      let first = 0;
      const slow = setTimeout(() => {
        note("No answer yet. The model may be busy: wait, or press Esc and choose another with /models.");
      }, SLOW_MS);
      const onOutput = () => {
        first ||= performance.now();
        clearTimeout(slow);
      };
      try {
        await agent.run(line, kestrelSpec, model, listener(onOutput), running.signal);
      } finally {
        clearTimeout(slow);
      }
      // The demo model has a set speed, which would say nothing.
      if (spec !== "demo" && first) {
        note(`${seconds(performance.now() - start)}, first output after ${seconds(first - start)}`);
      }
    }
  } catch (error) {
    if (running.signal.aborted) note("Stopped. Finished changes stay; /undo takes them back.");
    else problem(error instanceof Error ? error.message : String(error));
  } finally {
    for (const card of log.querySelectorAll(".running")) card.classList.replace("running", "failed");
    running = undefined;
    tell("Done");
    showStatus();
    scroll();
  }
}

function listener(onOutput: () => void): Listener {
  let block: HTMLElement | undefined;
  let shown = "";
  let card: ReturnType<typeof toolCard> | undefined;
  const append = (kind: string, delta: string) => {
    onOutput();
    if (kind !== shown) {
      delta = delta.trimStart();
      if (!delta) return;
      block = kind === "thinking" ? thinkingBlock() : add("div", kind);
      shown = kind;
    }
    block?.append(delta);
    scroll();
  };
  return {
    text: (delta) => append("reply", delta),
    thinking: (delta) => append("thinking", delta),
    toolStart: ({ name, arguments: args }) => {
      onOutput();
      shown = "";
      card = undefined;
      if (name === "ask_user") return;
      card = toolCard(name, String(args.command ?? args.code ?? args.path ?? args.pattern ?? ""));
    },
    toolEnd: (result) => card?.finish(result),
    ask: askUser,
  };
}

/** Marks the tab until the visitor comes back to it. */
function tell(what: string) {
  if (!document.hidden) return;
  document.title = `${what} · Kestrel`;
  document.addEventListener("visibilitychange", () => (document.title = TITLE), { once: true });
}

/** The options become buttons. Their numbers work too, and so do other words. */
async function askUser(question: string, options: string[], signal: AbortSignal): Promise<string> {
  add("div", "reply", [question, ...options.map((option, i) => `${i + 1}. ${option}`)].join("\n"));
  suggest(...options);
  const said = await new Promise<string>((resolve) => {
    answer = resolve;
    tell("Question for you");
    signal.addEventListener("abort", () => resolve(""), { once: true });
    showStatus();
  });
  answer = undefined;
  suggest();
  showStatus();
  input.value = "";
  const choice = /^\d+$/.test(said) ? (options[Number(said) - 1] ?? said) : said;
  if (choice) add("div", "user", choice);
  return choice;
}

// ---- What is on screen ----

function add(tag: string, className: string, text = ""): HTMLElement {
  const element = document.createElement(tag);
  element.className = className;
  element.textContent = text;
  log.append(element);
  scroll();
  return element;
}
const note = (text: string) => void add("div", "note", text);
const problem = (text: string) => void add("div", "error", text);

/** What the model thinks is long and not meant for you, so it stays folded until you click it. */
function thinkingBlock(): HTMLElement {
  const block = add("details", "thinking");
  const [summary, text] = [document.createElement("summary"), document.createElement("div")];
  summary.textContent = "thinking";
  block.append(summary, text);
  return text;
}

/** One line for the call. A click shows all of the call and its result. */
function toolCard(name: string, detail: string, open = false) {
  const card = add("details", "tool running") as HTMLDetailsElement;
  const [first, ...rest] = detail.split("\n");
  const [title, argument] = [document.createElement("b"), document.createElement("span")];
  title.textContent = name;
  argument.textContent = ` ${first}${rest.length ? " …" : ""}`;
  const summary = document.createElement("summary");
  summary.append(title, argument);
  card.append(summary);
  return {
    finish({ is_error, content }: ToolResult) {
      const output = document.createElement("pre");
      output.textContent = rest.length ? `${detail}\n\n${content}` : content;
      card.append(output);
      card.className = is_error ? "tool failed" : "tool done";
      // Your own commands show their output, and so do failures, unless it is long.
      card.open = (open || is_error) && output.textContent.split("\n").length <= 30;
      scroll();
    },
  };
}

function diffLines({ path, before, after }: Change): HTMLElement[] {
  const line = (className: string, text: string) => {
    const element = document.createElement("div");
    element.className = className;
    element.textContent = text;
    return element;
  };
  const old = before?.split("\n") ?? [];
  const now = after?.split("\n") ?? [];
  // Shows the part between the first and the last line that differ.
  let start = 0;
  while (start < Math.min(old.length, now.length) && old[start] === now[start]) start++;
  let end = 0;
  while (end < Math.min(old.length, now.length) - start && old.at(-1 - end) === now.at(-1 - end)) end++;
  const label = before === undefined ? " (new)" : after === undefined ? " (deleted)" : `, line ${start + 1}`;
  return [
    line("path", path + label),
    ...old.slice(start, old.length - end).map((text) => line("remove", `- ${text}`)),
    ...now.slice(start, now.length - end).map((text) => line("add", `+ ${text}`)),
  ];
}

function suggest(...lines: string[]) {
  $("suggestions").replaceChildren(
    ...lines.map((text) => {
      const button = document.createElement("button");
      button.type = "button";
      button.textContent = text;
      button.onclick = () => {
        input.focus();
        void submit(text);
      };
      return button;
    }),
  );
}

function showStatus() {
  const { input: sent, output: received } = agent.tokens;
  const doing = answer ? "waiting for your answer" : running ? "working, Esc stops" : "ready";
  const parts = [doing, spec === "demo" ? "demo model" : spec];
  if (sent + received) parts.push(`${sent.toLocaleString("en")} tokens in, ${received.toLocaleString("en")} out`);
  if (agent.cost) parts.push(dollars(agent.cost));
  $("status").textContent = parts.join(" · ");
}

const dollars = (usd: number) => `$${usd.toFixed(usd < 0.1 ? 4 : 2)}`;

const seconds = (ms: number) => `${(ms / 1000).toFixed(1)} s`;

/** The released program's numbers were measured with measure.ts. The page's own are from this visit. */
function showFacts(wasmBytes: number, loadMs: number) {
  const notes = document.createElement("a");
  notes.href = "./changelog/";
  notes.textContent = "release notes";
  const fact = (name: string, value: string, detail: string | Node) => {
    const [group, term, number, about] = ["div", "dt", "dd", "dd"].map((tag) => document.createElement(tag));
    term.textContent = name;
    number.textContent = value;
    about.append(detail);
    group.append(term, number, about);
    return group;
  };
  $("facts").replaceChildren(
    fact("Version", release.version ?? "", notes),
    fact("Program", `${release.sizeMiB} MiB`, "one file"),
    fact("Starts in", `${release.startMs} ms`, `on ${release.measuredOn.split(", ").pop()}`),
    fact("In this page", `${(wasmBytes / 1024 ** 2).toFixed(1)} MiB`, `loaded in ${Math.ceil(loadMs)} ms`),
  );
}

const matching = () =>
  /^\/\w*$/.test(input.value) ? Object.keys(COMMANDS).filter((name) => name.startsWith(input.value)) : [];

function hint() {
  $("hints").textContent = matching().map((name) => `${COMMANDS[name][0].padEnd(16)}${COMMANDS[name][1]}`).join("\n");
  scroll();
}

/** Follows new output, unless you scrolled up to read something. */
function scroll() {
  if (following) screen.scrollTop = screen.scrollHeight;
}
const screenSize = () => `${screen.clientWidth}x${screen.clientHeight}`;
let size = screenSize();
new ResizeObserver(() => {
  size = screenSize();
  scroll();
}).observe(screen);
screen.addEventListener("scroll", () => {
  // A new size, as when a phone is turned, also moves the text. That is not you scrolling.
  if (size !== screenSize()) return;
  following = screen.scrollHeight - screen.scrollTop - screen.clientHeight < 40;
});
$("expand").addEventListener("click", () => {
  const expanded = $("terminal").classList.toggle("expanded");
  $("expand").textContent = expanded ? "shrink" : "expand";
  $("expand").setAttribute("aria-pressed", String(expanded));
  scroll();
  input.focus({ preventScroll: true });
});

// ---- Keys ----

$("form").addEventListener("submit", (event) => {
  event.preventDefault();
  void submit(input.value.trim());
});
input.addEventListener("input", hint);
input.addEventListener("keydown", (event) => {
  if (event.isComposing) return;
  const oneLine = !input.value.includes("\n");
  if (event.key === "Enter" && !event.shiftKey) {
    event.preventDefault();
    void submit(input.value.trim());
  } else if (event.key === "Tab" && matching().length) {
    event.preventDefault();
    input.value = `${matching()[0]} `;
    hint();
  } else if ((event.key === "ArrowUp" || event.key === "ArrowDown") && oneLine && history.length) {
    event.preventDefault();
    recalled = Math.min(history.length, Math.max(0, recalled + (event.key === "ArrowUp" ? -1 : 1)));
    input.value = history[recalled] ?? "";
    hint();
  }
});
addEventListener("keydown", (event) => {
  if (event.key === "Escape") running?.abort();
});
$("terminal").addEventListener("click", (event) => {
  const selecting = getSelection()?.toString();
  if (!selecting && !(event.target as Element).closest("a, button, summary")) input.focus();
});
$("install").addEventListener("click", async ({ currentTarget }) => {
  const button = currentTarget as HTMLElement;
  try {
    await navigator.clipboard.writeText(INSTALL);
    button.textContent = "copied";
  } catch {
    note(INSTALL);
  }
  setTimeout(() => (button.textContent = "copy install"), 1500);
});

// ---- The visitor's own key ----

$("open-key").addEventListener("click", () => keyDialog.showModal());
$("sign-in").addEventListener("click", () => void openRouter.signIn());
$("key-close").addEventListener("click", () => keyDialog.close());
keyDialog.addEventListener("close", () => {
  // The key never stays in the page's fields.
  keyInput.value = "";
  $("key-error").textContent = "";
  input.focus({ preventScroll: true });
});
$("forget").addEventListener("click", () => {
  openRouter.forgetKey();
  if (spec.startsWith("openrouter/")) {
    running?.abort();
    if (!useModel(FIRST_CHOICE)) useModel("demo");
    agent.clear();
  }
  keyDialog.close();
  note(`This page has no OpenRouter key now. Using ${spec}.`);
  showStatus();
});
$("key-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const key = keyInput.value.trim();
  if (!key) return;
  $("key-error").textContent = "Checking…";
  try {
    await openRouter.useKey(key);
  } catch (error) {
    $("key-error").textContent = error instanceof Error ? error.message : String(error);
    return;
  }
  keyDialog.close();
  if (running) return note("The key is saved. Choose a model with /models when this turn is done.");
  chooseModel(openRouter.FREE_MODEL);
  suggest("Fix the failing test", "Find every TODO", "/models");
  showStatus();
});

// ---- Start ----

try {
  const start = performance.now();
  const wasm = await (await fetch(wasmUrl)).arrayBuffer();
  await init({ module_or_path: wasm });
  kestrel = new WasmHarness();
  showFacts(wasm.byteLength, performance.now() - start);
  ready = await readyProviders();
  let signInError = "";
  const signedIn = await openRouter.finishSignIn().catch((error) => {
    signInError = String(error.message);
    return false;
  });
  // A key that the visitor just gave comes first, and so does the one from before in this tab.
  if (!useModel(openRouter.FREE_MODEL)) useModel(FIRST_CHOICE);
  reset();
  if (signedIn) note(`Signed in with OpenRouter. Using ${spec}.`);
  if (signInError) problem(signInError);
  showStatus();
  input.disabled = false;
  input.focus({ preventScroll: true });
} catch (error) {
  $("status").textContent = `Could not start: ${error}`;
}
