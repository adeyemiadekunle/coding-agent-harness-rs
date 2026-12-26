import { codeBlock, make, markdown } from "./markdown.js";

const editor = acquireVsCodeApi();
const send = (type, more = {}) => editor.postMessage({ type, ...more });
const at = (id) => document.getElementById(id);
const [log, plan, queue, form, input, attached, options, suggestions, action, notice, working, down, place] = [
  "log", "plan", "queue", "form", "input", "attached", "options", "suggestions", "action", "notice", "working", "down", "scroll",
].map(at);
const [context, room, gauge, dock] = ["context", "room", "gauge", "question"].map(at);

const ICONS = {
  asking: "M8 3.5a4.5 4.5 0 1 0 0 9 4.5 4.5 0 0 0 0-9zM8 6v2.3M8 10.3v.1",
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
  asking: "Waits for your answer", pending: "Waiting", in_progress: "Running", completed: "Done", failed: "Failed", cancelled: "Stopped",
};
const HISTORY = 50;
/** From here on, the space that is left stands out. */
const LITTLE = 0.15;
const short = new Intl.NumberFormat("en", { notation: "compact", maximumFractionDigits: 1 });

let state = { items: 0, commands: [], queue: [], options: [], plan: [], attached: [], isBusy: false };
/** What Kestrel asks, by the number of the step that it is about. */
const questions = new Map();
const saved = editor.getState() ?? {};
/** Earlier messages, for the arrow keys. */
const said = saved.said ?? [];
/** The same of other chats, and of the terminal. */
let earlier = [];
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
  const { title, path, text, lines, answered } = item;
  const status = item.question ? "asking" : item.status;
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
  return answered ? make("div", {}, call, make("div", { class: "answered" }, answered)) : call;
}

/** Shows the first open question in the message box, where the user answers it. */
function showQuestion() {
  const [number, question] = [...questions].sort(([a], [b]) => a - b)[0] ?? [];
  const now = JSON.stringify([number, question]);
  if (dock.dataset.shown === now) return;
  dock.dataset.shown = now;
  const hadFocus = dock.contains(document.activeElement);
  dock.hidden = !question;
  dock.replaceChildren(...(question ? ask(question, number) : []));
  dock.setAttribute("aria-label", question?.title ?? "");
  input.placeholder = question?.takesOwnWords ? "Or answer in your own words" : "Ask Kestrel…";
  if (hadFocus) input.focus();
  showAction();
}

const takesAnswer = () => dock.querySelector("[data-takes-words]") !== null;

function ask({ heading, code, more, isPermission, takesOwnWords, choices }, number) {
  const answer = (choice) => () => send("answer", { number, choice });
  // Names in it, such as of files, are written `so`. A server can ask too, so nothing else counts.
  const words = (text) => text.split(/`([^`\n]+)`/).map((part, n) => (n % 2 ? make("code", {}, part) : part));
  const button = (look) => ({ id, name }) =>
    make("button", { type: "button", class: look, onclick: answer(id) }, ...(isPermission ? [name] : words(name)));
  const is = (...kinds) => choices.filter(({ kind }) => kinds.includes(kind));
  const about = make(
    "div", { class: "about", tabindex: -1 },
    make("div", { class: isPermission ? "text heading" : "text" }, ...(isPermission ? [heading] : words(heading))),
    code && make("pre", {}, make("code", {}, code)),
    more && make("div", { class: "text note" }, more),
  );
  // Yes and no are next to each other. What lasts longer than this once is below them.
  const buttons = isPermission
    ? [
        make("div", { class: "answers" }, ...is("allow_once").map(button("")), ...is("reject_once").map(button("second"))),
        ...is("allow_always", "reject_always").map(button("link")),
      ]
    : [...is("allow_once").map(button("choice")), ...is("reject_once").map(button("link"))];
  return [about, make("div", { class: "choices", "data-takes-words": takesOwnWords }, ...buttons)];
}

function show(item, number) {
  const old = log.children[number];
  const now = element(item, number);
  now.classList.add("item");
  if (item.question) questions.set(number, item.question);
  else questions.delete(number);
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
  showQuestion();
  showWorking();
  if (follows) toEnd();
  showDown();
}

/** Says that something happens. A question says for itself that Kestrel waits. */
function showWorking() {
  working.hidden = !state.isBusy || questions.size > 0;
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
  // What Kestrel may do belongs to the message. The rest is about what answers it.
  const isMode = ({ id }) => id === "mode";
  at("mode").replaceChildren(...state.options.filter(isMode).map(option));
  options.replaceChildren(...state.options.filter((one) => !isMode(one)).map(option));
  showContext();
  showAction();
}

/** Shows how much still fits before older messages become a summary, and what is in there. */
function showContext() {
  room.hidden = gauge.hidden = !state.context;
  if (!state.context) {
    openContext(false);
    return;
  }
  const { used, compactAt, parts } = state.context;
  const left = Math.max(0, compactAt - used);
  const share = left / compactAt;
  const all = parts.reduce((sum, { tokens }) => sum + tokens, 0) || 1;
  const largest = Math.max(1, ...parts.map(({ tokens }) => tokens));
  form.classList.toggle("little", share < LITTLE);
  gauge.firstElementChild.style.width = `${share * 100}%`;
  room.textContent = left ? `${Math.max(1, Math.floor(share * 100))}% left` : "Full";
  room.title = `${short.format(used)} of ${short.format(compactAt)} tokens used. Show what fills the context`;
  at("left").textContent = left ? `${short.format(left)} tokens left.` : "The context is full.";
  at("then").textContent = left
    ? "After that, Kestrel replaces older messages with a summary."
    : "Kestrel replaces older messages with a summary at the next step.";
  at("parts").replaceChildren(
    ...parts.map(({ name, tokens }) => {
      const bar = make("div", {});
      bar.style.width = `${(tokens / largest) * 100}%`;
      return make(
        "tr", {},
        make("th", { scope: "row" }, name[0].toUpperCase() + name.slice(1)),
        make("td", { class: "bar-of", "aria-hidden": "true" }, bar),
        make("td", {}, short.format(tokens)),
        make("td", {}, tokens / all < 0.01 ? "<1%" : `${Math.round((tokens / all) * 100)}%`),
      );
    }),
  );
  at("compact").disabled = at("keep").disabled = !state.items;
}

function openContext(opens) {
  context.hidden = !opens;
  room.setAttribute("aria-expanded", String(opens));
  if (opens) suggestions.hidden = true;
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
  const hasText = Boolean(input.value.trim());
  const stops = state.isBusy && !hasText;
  action.replaceChildren(icon(stops ? "stop" : "send"));
  action.title = stops ? "Stop (Escape)" : takesAnswer() ? "Answer with this" : state.isBusy ? "Send this when Kestrel is done" : "Send (Enter)";
  action.setAttribute("aria-label", action.title);
  action.classList.toggle("stops", stops);
  action.disabled = !state.isBusy && !hasText;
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
  if (takesAnswer()) {
    send("answer", { number: JSON.parse(dock.dataset.shown)[0], words: text });
    input.value = "";
    fit();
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
  const typed = takesAnswer() ? undefined : /^\/(\S*)$/.exec(input.value)?.[1].toLowerCase();
  const fitting = typed === undefined ? [] : state.commands.filter(({ name }) => name.toLowerCase().includes(typed));
  fitting.sort((a, b) => b.name.toLowerCase().startsWith(typed) - a.name.toLowerCase().startsWith(typed));
  chosen = Math.min(chosen, Math.max(0, fitting.length - 1));
  suggestions.hidden = !fitting.length;
  if (fitting.length) openContext(false);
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

const recalledText = () => (recalled < 0 ? earlier.at(recalled) : said[recalled]);

function recall(step) {
  const next = recalled + step;
  if (next < -earlier.length || next > said.length) return;
  recalled = next;
  input.value = recalledText() ?? "";
  fit();
}

/** Whether the arrows have nowhere to go in the text, so that the next one is meant. */
const isOneLineOfBefore = () => input.value === recalledText() && !input.value.includes("\n");

room.addEventListener("click", () => openContext(context.hidden));
at("compact").addEventListener("click", () => {
  openContext(false);
  send("send", { text: "/compact" });
  input.focus();
});
at("keep").addEventListener("click", () => {
  // What is already there says what to keep.
  input.value = `/compact ${input.value.trim()}`;
  openContext(false);
  input.focus();
  fit();
});
document.addEventListener("keydown", (event) => {
  if (event.key !== "Escape" || context.hidden) return;
  event.stopPropagation();
  openContext(false);
  room.focus();
}, true);
document.addEventListener("pointerdown", ({ target }) => {
  if (!context.contains(target) && target !== room) openContext(false);
});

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
  } else if (has("ArrowUp") && !input.value && !dock.hidden) {
    // Up to the question
    handled();
    [...dock.querySelectorAll("button")].at(-1).focus();
  } else if (has("ArrowUp") && ((input.selectionStart === 0 && input.selectionEnd === 0) || isOneLineOfBefore())) {
    handled();
    recall(-1);
  } else if (has("ArrowDown") && input.selectionStart === input.value.length && recalled < said.length) {
    handled();
    recall(1);
  }
});
dock.addEventListener("keydown", (event) => {
  const step = { ArrowUp: -1, ArrowLeft: -1, ArrowDown: 1, ArrowRight: 1 }[event.key];
  const buttons = [...dock.querySelectorAll("button")];
  const now = buttons.indexOf(document.activeElement);
  if (event.key !== "Escape" && (!step || now < 0)) return;
  event.preventDefault();
  (step ? (buttons[Math.max(0, now + step)] ?? input) : input).focus();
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
  if (target.matches("#box, .bar, #mode")) input.focus();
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
      questions.clear();
      data.items.forEach(show);
      showQuestion();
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
    case "earlier":
      earlier = data.messages.filter((text) => !said.includes(text));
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
