import { codeBlock, make, markdown } from "./markdown.js";

const editor = acquireVsCodeApi();
const send = (type, more = {}) => editor.postMessage({ type, ...more });
const at = (id) => document.getElementById(id);
const [log, plan, queue, form, input, attached, options, suggestions, action, notice, working, down, place] = [
  "log", "plan", "queue", "form", "input", "attached", "options", "suggestions", "action", "notice", "working", "down", "scroll",
].map(at);

const ICONS = {
  pending: "M8 3.5a4.5 4.5 0 1 0 0 9 4.5 4.5 0 0 0 0-9z",
  in_progress: "M8 3.5a4.5 4.5 0 1 1-4.5 4.5",
  completed: "M3.5 8.5l3 3 6-7",
  failed: "M4.5 4.5l7 7m0-7l-7 7",
  cancelled: "M4 8h8",
  add: "M8 3v10M3 8h10",
  send: "M8 13V3.5M3.8 7.5L8 3.3l4.2 4.2",
  stop: "M5 5h6v6H5z",
  down: "M8 3v9.5M3.8 8.5L8 12.7l4.2-4.2",
  more: "M6.5 4.5L10 8l-3.5 3.5",
  remove: "M5 5l6 6m0-6l-6 6",
};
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

function icon(name) {
  const [svg, path] = ["svg", "path"].map((tag) => document.createElementNS("http://www.w3.org/2000/svg", tag));
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("aria-hidden", "true");
  path.setAttribute("d", ICONS[name]);
  svg.append(path);
  return svg;
}
const removeButton = (title, onclick) =>
  make("button", { type: "button", class: "icon", title, "aria-label": title, onclick }, icon("remove"));

/* The conversation */

function element(item, number) {
  switch (item.kind) {
    case "user": {
      const files = item.attached.map(({ name }) => make("span", { class: "chip" }, name));
      return make(
        "div", { class: "user" },
        make("div", { class: "text" }, item.text),
        files.length > 0 && make("div", { class: "chips" }, ...files),
      );
    }
    case "agent":
      return markdown(item.text, open);
    case "thought":
      return make(
        "details", { class: "thought" },
        make("summary", {}, make("span", { class: "mark" }, icon("more")), "Thoughts"),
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
    make("span", { class: `mark ${status}`, title: STATUS[status] }, icon(status)),
    make("span", { class: "title" }, title),
  ];
  const inside = [];
  const file = path && make("button", { class: "link", title: path, onclick: () => open(path) }, item.name ?? path);
  if (lines) {
    const compare = () => send("compare", { number });
    inside.push(
      make(
        "div", { class: "change" },
        make(
          "div", { class: "change-head" },
          file,
          make("span", { class: "count" }, make("ins", {}, `+${lines.added}`), " ", make("del", {}, `−${lines.removed}`)),
          make("button", { class: "link", onclick: compare }, "Compare"),
        ),
        codeBlock(lines.lines.map(([sign, line]) => `${sign}${line}`).join("\n"), "diff"),
        !lines.isAll && make("div", { class: "note" }, "Compare them to see the rest"),
      ),
    );
  } else if (file) {
    inside.push(file);
  }
  if (text) inside.push(markdown(text, open));
  const call = make("details", { class: "tool", open: Boolean(lines) }, make("summary", {}, ...head));
  call.append(...inside);
  if (!inside.length) call.classList.add("empty");
  return question ? make("div", {}, call, ask(question, number)) : call;
}

function ask({ title, text, choices }, number) {
  const answer = (choice) => () => send("answer", { number, choice });
  const button = (look) => ({ id, name }) => make("button", { class: look, onclick: answer(id) }, name);
  const words = text ? markdown(text, open) : make("div", { class: "text" }, title);
  const is = (...kinds) => choices.filter(({ kind }) => kinds.includes(kind));
  // Yes and no are next to each other. What lasts longer than this once is below them.
  const [once, no] = [is("allow_once"), is("reject_once")];
  const isPermission = once.length === 1 && no.length === 1;
  const buttons = isPermission
    ? [
        make("div", { class: "answers" }, button("")(once[0]), button("second")(no[0])),
        ...is("allow_always", "reject_always").map(button("link")),
      ]
    : choices.map(button("second"));
  return make("div", { class: "ask", role: "group", "aria-label": title }, words, ...buttons);
}

function show(item, number) {
  const old = log.children[number];
  const now = element(item, number);
  now.classList.add("item");
  if (item.kind === "tool" || item.kind === "thought") now.classList.add("step");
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

const isAtEnd = () => place.scrollHeight - place.scrollTop - place.clientHeight < 40;
const showDown = () => { down.hidden = isAtEnd(); };
const toEnd = () => { place.scrollTop = place.scrollHeight; };

/** Shows the end as long as the user has not scrolled away from it. */
function following(change) {
  const follows = isAtEnd();
  change();
  showWorking();
  if (follows) toEnd();
  showDown();
}

/** Says that something happens. A question says for itself that Kestrel waits. */
function showWorking() {
  working.hidden = !state.isBusy || Boolean(log.querySelector(".ask"));
}

/* What is around it */

function showState() {
  document.body.classList.toggle("busy", state.isBusy);
  notice.hidden = state.items > 0 || state.isBusy;
  const steps = state.plan.map(({ text, status }) =>
    make("li", {}, make("span", { class: `mark ${status}`, title: STATUS[status] }, icon(status)), make("span", {}, text)),
  );
  const done = state.plan.filter(({ status }) => status === "completed").length;
  plan.hidden = !steps.length;
  at("plan-title").textContent = `Plan, ${done} of ${steps.length} done`;
  at("plan-steps").replaceChildren(...steps);
  queue.replaceChildren(
    ...state.queue.map((text, number) =>
      make(
        "div", { class: "waiting" },
        make("span", { class: "title" }, `Next: ${text}`),
        removeButton("Do not send this", () => send("drop", { number })),
      ),
    ),
  );
  attached.replaceChildren(
    ...state.attached.map((name, number) =>
      make(
        "span", { class: "chip" }, name,
        removeButton(`Remove ${name}`, () => send("detach", { number })),
      ),
    ),
  );
  options.replaceChildren(...state.options.map(option));
  showAction();
}

function option({ id, name, value, choices }) {
  const change = (event) => send("option", { id, value: event.target.value });
  // Models have names such as anthropic/claude-sonnet-5-6, and are listed by their company.
  const groups = new Map();
  const all = [];
  for (const { value: own, name: full, description } of choices) {
    const [, company, short] = /^([^/\s]+)\/(\S+)$/.exec(full) ?? [];
    const choice = make("option", { value: own, title: description }, short ?? full);
    if (!company) {
      all.push(choice);
      continue;
    }
    if (!groups.has(company)) all.push(groups.set(company, make("optgroup", { label: company })).get(company));
    groups.get(company).append(choice);
  }
  // During a turn, it has already begun with the old one.
  const select = make("select", { class: id, title: name, "aria-label": name, disabled: state.isBusy, onchange: change }, ...all);
  select.value = value;
  if (select.selectedOptions[0]) select.title = `${name}: ${choices.find((choice) => choice.value === value)?.name}`;
  return select;
}

function showAction() {
  const stops = state.isBusy && !input.value.trim();
  action.replaceChildren(icon(stops ? "stop" : "send"));
  action.title = stops ? "Stop (Escape)" : state.isBusy ? "Send this when Kestrel is done" : "Send (Enter)";
  action.setAttribute("aria-label", action.title);
  action.classList.toggle("stops", stops);
  action.disabled = !state.isBusy && !input.value.trim();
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
at("attach").append(icon("add"));
at("attach").addEventListener("click", () => send("attach"));
down.append(icon("down"));
down.addEventListener("click", toEnd);
place.addEventListener("scroll", showDown);
addEventListener("resize", showDown);
at("box").addEventListener("click", ({ target }) => {
  if (target.matches("#box, .bar, #options")) input.focus();
});
// The words go into the message, where the user can change them first.
for (const button of document.querySelectorAll(".start")) {
  button.addEventListener("click", () => {
    input.value = button.textContent;
    input.focus();
    fit();
  });
}

window.addEventListener("message", ({ data }) => {
  switch (data.type) {
    case "all":
      state = data.state;
      log.replaceChildren();
      data.items.forEach(show);
      showState();
      showWorking();
      toEnd();
      showDown();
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
