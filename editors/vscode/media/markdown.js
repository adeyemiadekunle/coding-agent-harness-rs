// Markdown of a model as elements of a page. All of its text stays text: nothing in it becomes HTML.

const INLINE =
  /(`+)([^`]|[^`][\s\S]*?[^`])\1(?!`)|\*\*(\S(?:[\s\S]*?\S)?)\*\*|(?<![\w*])\*(\S(?:[^*]*?\S)?)\*(?![\w*])|(?<![\w_])_(\S(?:[^_]*?\S)?)_(?![\w_])|\[([^\]\n]+)\]\(([^()\s]+(?:\([^()\s]*\)[^()\s]*)*)\)|(https?:\/\/[^\s<>"'`]*[^\s<>"'`.,;:!?)\]])/;
const FENCE = /^( {0,3})(`{3,}|~{3,})\s*([^\s`]*)[^`]*$/;
const HEADING = /^ {0,3}(#{1,6})\s+(.*?)\s*#*$/;
const RULE = /^ {0,3}([-*_])(?:\s*\1){2,}\s*$/;
const ITEM = /^(\s*)([-*+]|\d{1,9}[.)])\s+(.*)$/;
const QUOTE = /^ {0,3}> ?(.*)$/;
const TABLE_LINE = /^\s*\|?\s*:?-+:?\s*(\|\s*:?-+:?\s*)*\|?\s*$/;

/** An element with attributes and what is in it. */
export function make(name, attributes = {}, ...inside) {
  const element = document.createElement(name);
  for (const [key, value] of Object.entries(attributes)) {
    if (value === undefined || value === false) continue;
    if (key.startsWith("on")) element.addEventListener(key.slice(2), value);
    else element.setAttribute(key, value === true ? "" : value);
  }
  element.append(...inside.filter((part) => part !== undefined && part !== false));
  return element;
}

/** `open` is called with the address of a link, or with the path of a file. */
export function markdown(text, open) {
  const root = make("div", { class: "markdown" });
  blocks(text.replace(/\r\n?/g, "\n").split("\n"), root, open, 0);
  return root;
}

function blocks(lines, into, open, depth) {
  let at = 0;
  let words = [];
  const endParagraph = () => {
    if (words.length) into.append(make("p", {}, ...inline(words.join("\n"), open)));
    words = [];
  };
  while (at < lines.length) {
    const line = lines[at];
    const fence = FENCE.exec(line);
    if (fence) {
      endParagraph();
      const [, indent, marks, language] = fence;
      const code = [];
      at++;
      const isEnd = (line) => {
        const end = line.trim();
        return end.length >= marks.length && end === marks[0].repeat(end.length);
      };
      while (at < lines.length && !isEnd(lines[at])) {
        code.push(lines[at].startsWith(indent) ? lines[at].slice(indent.length) : lines[at]);
        at++;
      }
      at++;
      into.append(codeBlock(code.join("\n"), language));
      continue;
    }
    const heading = HEADING.exec(line);
    if (heading) {
      endParagraph();
      const level = Math.min(heading[1].length + 2, 6);
      into.append(make(`h${level}`, {}, ...inline(heading[2], open)));
      at++;
      continue;
    }
    if (RULE.test(line)) {
      endParagraph();
      into.append(make("hr"));
      at++;
      continue;
    }
    if (line.includes("|") && TABLE_LINE.test(lines[at + 1] ?? "") && lines[at + 1].includes("-")) {
      const columns = cells(line);
      if (columns.length === cells(lines[at + 1]).length) {
        endParagraph();
        const rows = [];
        at += 2;
        while (at < lines.length && lines[at].includes("|") && lines[at].trim()) {
          rows.push(cells(lines[at++]));
        }
        const row = (name, all) =>
          make("tr", {}, ...columns.map((_, n) => make(name, {}, ...inline(all[n] ?? "", open))));
        const body = make("tbody", {}, ...rows.map((all) => row("td", all)));
        const table = make("table", {}, make("thead", {}, row("th", columns)), body);
        into.append(make("div", { class: "table" }, table));
        continue;
      }
    }
    // What is nested deeper than anybody would write is shown as it is.
    if (depth < 8) {
      if (QUOTE.test(line)) {
        endParagraph();
        const inside = [];
        while (at < lines.length && QUOTE.test(lines[at])) inside.push(QUOTE.exec(lines[at++])[1]);
        const quote = make("blockquote");
        blocks(inside, quote, open, depth + 1);
        into.append(quote);
        continue;
      }
      const item = ITEM.exec(line);
      // A number in the middle of a sentence starts no list.
      if (item && (!words.length || !/^\d/.test(item[2]) || /^1[.)]$/.test(item[2]))) {
        endParagraph();
        at = list(lines, at, into, open, depth);
        continue;
      }
    }
    if (line.trim()) words.push(line.trim());
    else endParagraph();
    at++;
  }
  endParagraph();
}

function list(lines, at, into, open, depth) {
  const [, indent, mark] = ITEM.exec(lines[at]);
  const isNumbered = /\d/.test(mark);
  const start = isNumbered && parseInt(mark, 10) !== 1 ? parseInt(mark, 10) : undefined;
  const all = make(isNumbered ? "ol" : "ul", { start });
  while (at < lines.length) {
    const item = ITEM.exec(lines[at]);
    if (!item || item[1].length !== indent.length || /\d/.test(item[2]) !== isNumbered) break;
    if (RULE.test(lines[at])) break;
    const inside = [item[3]];
    at++;
    while (at < lines.length) {
      const line = lines[at];
      const deeper = line.search(/\S/) > indent.length;
      const isNext = !line.trim() && (lines[at + 1] ?? "").search(/\S/) > indent.length;
      // The rest of a sentence may start at the margin.
      const isRest = line.trim() && inside.at(-1).trim() && !startsBlock(line);
      if (!deeper && !isNext && !isRest) break;
      inside.push(line.slice(Math.min(indent.length + 2, Math.max(0, line.search(/\S/)))));
      at++;
    }
    const element = make("li");
    const task = /^\[([ xX])\]\s+(.*)$/.exec(inside[0]);
    if (task) inside[0] = task[2];
    blocks(inside, element, open, depth + 1);
    if (task) {
      const box = make("input", { type: "checkbox", disabled: true, checked: task[1] !== " " });
      (element.firstElementChild ?? element).prepend(box, " ");
      element.className = "task";
    }
    // Without the space between paragraphs.
    const [first] = element.children;
    if (first?.tagName === "P") first.replaceWith(...first.childNodes);
    all.append(element);
    while (at < lines.length && !lines[at].trim() && ITEM.exec(lines[at + 1] ?? "")?.[1] === indent) at++;
  }
  into.append(all);
  return at;
}

const startsBlock = (line) =>
  [FENCE, HEADING, RULE, ITEM, QUOTE].some((pattern) => pattern.test(line));

function cells(line) {
  const inside = line.trim().replace(/^\|/, "").replace(/(?<!\\)\|$/, "");
  return inside.split(/(?<!\\)\|/).map((cell) => cell.trim().replaceAll("\\|", "|"));
}

export function codeBlock(text, language = "") {
  const code = make("code");
  if (language === "diff") {
    for (const line of text.split("\n")) {
      const sign = /^(\+\+\+|---)/.test(line) ? "" : line[0];
      const kind = { "+": "added", "-": "removed" }[sign];
      code.append(make("span", { class: kind }, `${line}\n`));
    }
  } else {
    code.append(text);
  }
  const copy = (event) => {
    navigator.clipboard.writeText(text);
    event.currentTarget.textContent = "Copied";
  };
  const button = make("button", { class: "copy", title: "Copy this code", onclick: copy }, "Copy");
  return make("div", { class: "code" }, button, make("pre", {}, code));
}

function inline(text, open) {
  const parts = [];
  let rest = text;
  while (rest) {
    const found = INLINE.exec(rest);
    if (!found) break;
    const [all, ticks, code, bold, star, line, label, target, address] = found;
    if (found.index) parts.push(...plain(rest.slice(0, found.index)));
    if (ticks) parts.push(make("code", {}, code.replace(/^ (.*\S.*) $/s, "$1")));
    else if (bold) parts.push(make("strong", {}, ...inline(bold, open)));
    else if (star || line) parts.push(make("em", {}, ...inline(star || line, open)));
    else parts.push(link(label ?? address, target ?? address, open));
    rest = rest.slice(found.index + all.length);
  }
  if (rest) parts.push(...plain(rest));
  return parts;
}

/** Text with its line breaks, and without the backslashes before signs. */
function plain(text) {
  const clean = text.replace(/\\([!-/:-@[-`{-~])/g, "$1");
  return clean.split("\n").flatMap((line, n) => (n ? [make("br"), line] : [line]));
}

/** The address is shown, as the words of a link can say anything. */
function link(words, target, open) {
  const isAddress = /^https?:\/\//i.test(target);
  if (!isAddress && /^[a-z][a-z0-9+.-]+:/i.test(target)) return `${words} (${target})`;
  const go = (event) => {
    event.preventDefault();
    open(target);
  };
  return make("a", { href: "#", title: target, onclick: go }, words);
}
