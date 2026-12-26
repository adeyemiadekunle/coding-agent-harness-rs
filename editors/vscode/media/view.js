import { codeBlock, make, markdown } from "./markdown.js";

const editor = acquireVsCodeApi();
const send = (type, more = {}) => editor.postMessage({ type, ...more });
const at = (id) => document.getElementById(id);
const [log, plan, queue, form, input, attached, options, suggestions, action, notice] = [
  "log", "plan", "queue", "form", "input", "attached", "options", "suggestions", "action", "notice",
].map(at);

const MARKS = { pending: "○", in_progress: "◌", completed: "✓", failed: "✗", cancelled: "–" };
const STATUS = {
  pending: "Waiting", in_progress: "Running", completed: "Done", failed: "Failed", cancelled: "Stopped",
};
const HISTORY = 50;

let state = { items: 0, commands: [], queue: [], options: [], plan: [], attached: [], isBusy: false };
const saved = editor.getState() ?? {};
/** Earlier messages, for the arrow keys. */
const said = saved.said ?? [];
let recalled = said.length;
let chosen = 0;

const open = (target) => send("open", { target });

/* The conversation */

function element(item, number) {
  switch (item.kind) {
    case "user": {
      const files = item.attached.map(({ name }) => make("span", { class: "chip" }, name));
      return make("div", { class: "user" }, make("div", { class: "text" }, item.text), ...files);
    }
    case "agent":
      return markdown(item.text, open);
    case "thought":
      return make(
        "details", { class: "thought" },
        make("summary", {}, "Thinking"),
        markdown(item.text, open),
      );
    case "tool":
      return toolCall(item, number);
    case "error":
      return make(
        "div", { class: "error", role: "alert" },
        make("div", { class: "text" }, item.text),
        ...(item.actions ?? []).map(({ name, does }) =>
          make("button", { onclick: () => send(does) }, name),
        ),
      );
    default:
      return make("div", { class: "note" }, item.text);
  }
}

function toolCall(item, number) {
  const { title, status, path, text, lines, question } = item;
  const head = [
    make("span", { class: `mark ${status}`, title: STATUS[status] }, MARKS[status]),
    make("span", { class: "title" }, title),
  ];
  const inside = [];
  if (path) {
    const name = item.name ?? path;
    inside.push(make("button", { class: "link", title: path, onclick: () => open(path) }, name));
  }
  if (lines) {
    const compare = () => send("compare", { number });
    const count = `+${lines.added} −${lines.removed}`;
    inside.push(
      make("button", { class: "link", onclick: compare }, `Compare (${count})`),
      codeBlock(lines.lines.map(([sign, line]) => `${sign}${line}`).join("\n"), "diff"),
    );
    if (!lines.isAll) inside.push(make("div", { class: "note" }, "Compare them to see the rest"));
  }
  if (text) inside.push(markdown(text, open));
  const call = make("details", { class: "tool", open: Boolean(lines) }, make("summary", {}, ...head));
  call.append(...inside);
  if (!inside.length) call.classList.add("empty");
  return question ? make("div", {}, call, ask(question, number)) : call;
}

function ask({ title, text, choices }, number) {
  const answer = (choice) => () => send("answer", { number, choice });
  const buttons = choices.map(({ id, name, kind }) =>
    make("button", { class: kind === "allow_once" ? "" : "second", onclick: answer(id) }, name),
  );
  const words = text ? markdown(text, open) : make("div", { class: "text" }, title);
  return make("div", { class: "ask", role: "group", "aria-label": title }, words, ...buttons);
}

function show(item, number) {
  const old = log.children[number];
  const now = element(item, number);
  now.classList.add("item");
  if (old) {
    // What the user has opened or closed stays that way.
    const [before, after] = [old, now].map((e) => (e.matches("details") ? e : e.querySelector(":scope > details")));
    if (before && after && before.dataset.touched) {
      after.open = before.open;
      after.dataset.touched = "yes";
    }
    old.replaceWith(now);
  } else {
    log.append(now);
  }
}

log.addEventListener("click", (event) => {
  const summary = event.target.closest("summary");
  if (summary) summary.parentElement.dataset.touched = "yes";
});

/** Shows the end as long as the user has not scrolled away from it. */
function following(change) {
  const place = at("scroll");
  const isAtEnd = place.scrollHeight - place.scrollTop - place.clientHeight < 40;
  change();
  if (isAtEnd) place.scrollTop = place.scrollHeight;
}

/* What is around it */

function showState() {
  document.body.classList.toggle("busy", state.isBusy);
  notice.hidden = state.items > 0 || state.isBusy;
  const steps = state.plan.map(({ text, status }) =>
    make("li", { class: status }, `${MARKS[status]} ${text}`),
  );
  const done = state.plan.filter(({ status }) => status === "completed").length;
  plan.hidden = !steps.length;
  at("plan-title").textContent = `Plan (${done} of ${steps.length} done)`;
  at("plan-steps").replaceChildren(...steps);
  queue.replaceChildren(
    ...state.queue.map((text, number) =>
      make(
        "div", { class: "waiting" },
        make("span", { class: "title" }, `Next: ${text}`),
        make("button", { class: "link", title: "Do not send this", onclick: () => send("drop", { number }) }, "✕"),
      ),
    ),
  );
  attached.replaceChildren(
    ...state.attached.map((name, number) =>
      make(
        "span", { class: "chip" }, name,
        make("button", { class: "link", title: `Remove ${name}`, onclick: () => send("detach", { number }) }, "✕"),
      ),
    ),
  );
  options.replaceChildren(...state.options.map(option));
  showAction();
}

function option({ id, name, value, choices }) {
  const change = (event) => send("option", { id, value: event.target.value });
  const all = choices.map((choice) =>
    make("option", { value: choice.value, title: choice.description }, choice.name),
  );
  // During a turn, it has already begun with the old one.
  const select = make("select", { title: name, "aria-label": name, disabled: state.isBusy, onchange: change }, ...all);
  select.value = value;
  return select;
}

function showAction() {
  const stops = state.isBusy && !input.value.trim();
  action.textContent = stops ? "Stop" : state.isBusy ? "Send next" : "Send";
  action.title = stops ? "Stop (Escape)" : state.isBusy ? "Send this when Kestrel is done" : "Send (Enter)";
}

/* The input */

function fit() {
  input.style.height = "auto";
  input.style.height = `${Math.min(input.scrollHeight, 240)}px`;
  editor.setState({ said, draft: input.value });
  showAction();
  suggest();
}

function submit() {
  const text = input.value.trim();
  if (!text) {
    if (state.isBusy) send("stop");
    return;
  }
  if (said.at(-1) !== text) said.push(text);
  said.splice(0, said.length - HISTORY);
  recalled = said.length;
  send("send", { text });
  input.value = "";
  fit();
}

function suggest() {
  const typed = /^\/(\S*)$/.exec(input.value)?.[1].toLowerCase();
  const fitting = typed === undefined ? [] : state.commands.filter(({ name }) => name.toLowerCase().includes(typed));
  fitting.sort((a, b) => b.name.toLowerCase().startsWith(typed) - a.name.toLowerCase().startsWith(typed));
  chosen = Math.min(chosen, Math.max(0, fitting.length - 1));
  suggestions.hidden = !fitting.length;
  suggestions.replaceChildren(
    ...fitting.map(({ name, description, hint }, number) =>
      make(
        "div",
        {
          role: "option", class: "suggestion", "aria-selected": String(number === chosen), "data-name": name,
          onmousedown: (event) => { event.preventDefault(); complete(name); },
        },
        make("b", {}, `/${name} `), make("span", {}, hint), make("div", {}, description),
      ),
    ),
  );
  suggestions.children[chosen]?.scrollIntoView({ block: "nearest" });
}

function complete(name) {
  input.value = `/${name} `;
  chosen = 0;
  input.focus();
  fit();
}

function recall(step) {
  const next = recalled + step;
  if (next < 0 || next > said.length) return;
  recalled = next;
  input.value = said[recalled] ?? "";
  fit();
}

input.addEventListener("input", () => { chosen = 0; fit(); });
input.addEventListener("blur", () => { suggestions.hidden = true; });
input.addEventListener("keydown", (event) => {
  // Enter may only end a word in Japanese or Chinese.
  if (event.isComposing) return;
  const has = (key) => event.key === key && !event.shiftKey && !event.altKey;
  const handled = () => event.preventDefault();
  if (!suggestions.hidden) {
    const count = suggestions.children.length;
    if (has("ArrowDown") || has("ArrowUp")) {
      handled();
      chosen = (chosen + (event.key === "ArrowDown" ? 1 : count - 1)) % count;
      suggest();
      return;
    }
    const name = suggestions.children[chosen].dataset.name;
    if (has("Tab") || (has("Enter") && input.value !== `/${name}`)) {
      handled();
      complete(name);
      return;
    }
  }
  if (has("Enter")) {
    handled();
    submit();
  } else if (has("Escape")) {
    if (!suggestions.hidden) suggestions.hidden = true;
    else if (state.isBusy) send("stop");
  } else if (has("ArrowUp") && input.selectionStart === 0 && input.selectionEnd === 0) {
    recall(-1);
  } else if (has("ArrowDown") && input.selectionStart === input.value.length && recalled < said.length) {
    recall(1);
  }
});
input.addEventListener("paste", (event) => {
  for (const file of event.clipboardData.files) {
    if (!file.type.startsWith("image/")) continue;
    event.preventDefault();
    const reader = new FileReader();
    reader.onload = () => send("image", { image: reader.result.split(",")[1], media: file.type });
    reader.readAsDataURL(file);
  }
});
form.addEventListener("submit", (event) => { event.preventDefault(); submit(); });
at("attach").addEventListener("click", () => send("attach"));

window.addEventListener("message", ({ data }) => {
  switch (data.type) {
    case "all":
      state = data.state;
      log.replaceChildren();
      data.items.forEach(show);
      showState();
      at("scroll").scrollTop = at("scroll").scrollHeight;
      break;
    case "change":
      following(() => {
        for (const [number, item] of data.items) show(item, number);
        state = data.state ?? state;
        if (data.state) showState();
      });
      break;
    case "restore":
      input.value = [data.text, input.value].filter(Boolean).join("\n\n");
      fit();
      break;
    case "focus":
      input.focus();
      break;
  }
});

input.value = saved.draft ?? "";
fit();
send("ready");
