// Runs next to the page, in a world of its own: it sees the same elements, but the page's scripts
// cannot see or change what is here.
(() => {
  if (globalThis.kestrel) return;
  const numbers = new WeakMap();
  const elements = new Map();
  let last = 0;

  const number = (el) => {
    let n = numbers.get(el);
    if (!n) {
      n = ++last;
      numbers.set(el, n);
      elements.set(n, new WeakRef(el));
    }
    return n;
  };
  const find = (n) => {
    const el = elements.get(n)?.deref();
    if (!el || !el.isConnected) throw `there is no element [${n}] on the page any more. Look at the page again`;
    return el;
  };
  const tidy = (text) => (text ?? "").replace(/\s+/g, " ").trim();
  const short = (text, most = 100) => {
    text = tidy(text);
    return text.length > most ? text.slice(0, most) + "…" : text;
  };
  const quoted = (text) => (text ? ` "${short(text)}"` : "");
  const windowOf = (el) => el.ownerDocument.defaultView;
  const styleOf = (el) => windowOf(el)?.getComputedStyle(el);
  const isShown = (el) =>
    el.checkVisibility ? el.checkVisibility({ visibilityProperty: true }) : el.getClientRects().length > 0;

  const roles = new Set(
    ("button link checkbox radio switch tab menuitem menuitemcheckbox menuitemradio option " +
      "combobox textbox searchbox slider spinbutton treeitem").split(" "),
  );
  const kindOf = (el) => {
    const tag = el.localName;
    const role = el.getAttribute("role");
    if (roles.has(role)) return role;
    if (tag === "a" && el.hasAttribute("href")) return "link";
    if (tag === "button" || tag === "summary") return "button";
    if (tag === "select") return "select";
    if (tag === "textarea") return "textbox";
    if (tag === "input") {
      const type = el.type;
      if (type === "hidden") return null;
      if (["button", "submit", "reset", "image"].includes(type)) return "button";
      return type === "text" ? "textbox" : type === "checkbox" || type === "radio" ? type : `${type} field`;
    }
    if (el.isContentEditable && !el.parentElement?.isContentEditable) return "textbox";
    return null;
  };
  // Many apps react to clicks on elements that are nothing special otherwise.
  const isClickable = (el) => {
    if (el.hasAttribute("onclick")) return true;
    const parent = el.parentElement;
    return styleOf(el)?.cursor === "pointer" && !(parent && styleOf(parent)?.cursor === "pointer") && el.localName !== "label";
  };
  const nameOf = (el) => {
    const by = el.getAttribute("aria-labelledby");
    const named = by && by.split(/\s+/).map((id) => el.getRootNode().getElementById?.(id)?.textContent).join(" ");
    const isField = ["input", "select", "textarea"].includes(el.localName);
    const isButton = isField && ["button", "submit", "reset"].includes(el.type);
    return tidy(
      el.getAttribute("aria-label") ||
        named ||
        (isButton && (el.value || el.type)) ||
        (el.labels?.length && [...el.labels].map((l) => l.innerText).join(" ")) ||
        el.placeholder ||
        (!isField && el.innerText) ||
        el.title ||
        el.alt ||
        el.querySelector?.("img[alt], svg title")?.alt ||
        el.querySelector?.("svg title")?.textContent ||
        el.name,
    );
  };
  const stateOf = (el) => {
    const states = [];
    const aria = (name) => el.getAttribute(`aria-${name}`);
    if (el.localName === "select") {
      const options = [...el.options].map((o) => (o.selected ? `*${tidy(o.label)}*` : tidy(o.label)));
      const more = options.length > 30 ? `, and ${options.length - 30} more` : "";
      states.push(`options: ${options.slice(0, 30).join(", ")}${more}`);
    } else if (el.type === "checkbox" || el.type === "radio" || aria("checked") !== null) {
      states.push(el.checked || aria("checked") === "true" ? "checked" : "not checked");
    } else if (el.type === "password") {
      if (el.value) states.push(`${el.value.length} characters`);
    } else if (["input", "textarea"].includes(el.localName) && kindOf(el) !== "button") {
      if (el.value) states.push(`value${quoted(el.value)}`);
    } else if (el.isContentEditable && el.innerText) {
      states.push(`value${quoted(el.innerText)}`);
    }
    if (el.matches(":disabled") || aria("disabled") === "true") states.push("disabled");
    if (aria("expanded")) states.push(aria("expanded") === "true" ? "open" : "closed");
    if (aria("selected") === "true" || (aria("current") && aria("current") !== "false")) states.push("current");
    if (el.willValidate && el.value && !el.validity.valid) states.push(`invalid: ${el.validationMessage}`);
    if (el.ownerDocument.activeElement === el) states.push("focused");
    return states.length ? ` (${states.join("; ")})` : "";
  };

  const inline = new Set("a abbr b bdi br button cite code data em i input kbd label mark q s samp select small span strong sub sup textarea time u var wbr".split(" "));
  const skipped = new Set("script style noscript template head svg canvas video audio object embed option".split(" "));

  // The page as lines of text, with a number for each element that can be used.
  const look = () => {
    const lines = [];
    let line = "";
    let start = "";
    const end = () => {
      const text = line.replace(/[ \t\n\r\f]+/g, " ").trim();
      if (text) lines.push(start + text);
      line = "";
      start = "";
    };
    const children = (el) => {
      const nodes = el.shadowRoot ? el.shadowRoot.childNodes
        : el.localName === "slot" && el.assignedNodes().length ? el.assignedNodes()
        : el.childNodes;
      for (const node of nodes) walk(node);
    };
    const walk = (node) => {
      if (lines.length > 3000) return;
      if (node.nodeType === 3) {
        line += node.data;
        return;
      }
      if (node.nodeType !== 1) return;
      const tag = node.localName;
      if (tag === "canvas" || tag === "video") {
        const box = node.getBoundingClientRect();
        if (isShown(node)) line += ` [${number(node)}] ${tag} ${Math.round(box.width)}x${Math.round(box.height)} `;
        return;
      }
      if (skipped.has(tag)) return;
      if (tag === "slot" || styleOf(node)?.display === "contents") return children(node);
      const kind = kindOf(node);
      // Pages often hide the real checkbox behind a picture of one.
      if (!isShown(node) && !((kind === "checkbox" || kind === "radio") && node.labels?.length && isShown(node.labels[0]))) return;
      if (tag === "br") return end();
      if (kind) {
        line += ` [${number(node)}] ${kind}${quoted(nameOf(node))}${stateOf(node)} `;
        return;
      }
      if (tag === "img") {
        line += node.alt ? ` (image${quoted(node.alt)}) ` : "";
        if (node.complete && !node.naturalWidth && node.currentSrc) line += ` (image does not load: ${short(node.currentSrc)}) `;
        return;
      }
      if (tag === "iframe" || tag === "frame") {
        end();
        const inside = node.contentDocument?.body;
        lines.push(inside ? "(frame)" : `(frame of another website: ${short(node.src)})`);
        if (inside) children(inside);
        end();
        if (inside) lines.push("(end of the frame)");
        return;
      }
      const isBlock = !inline.has(tag) && !/^inline|^none/.test(styleOf(node)?.display ?? "");
      const isCell = tag === "td" || tag === "th";
      if (isBlock && !isCell) end();
      if (/^h[1-6]$/.test(tag)) start = "#".repeat(+tag[1]) + " ";
      if (tag === "li") start = "- ";
      if (tag === "dialog" || node.getAttribute("role") === "dialog") lines.push(`(dialog${quoted(node.getAttribute("aria-label"))})`);
      if (isClickable(node)) line += ` [${number(node)}] clickable: `;
      children(node);
      if (isCell && node.nextElementSibling) line += " | ";
      if (isBlock && !isCell) end();
    };
    if (document.body) walk(document.body);
    end();
    const page = document.scrollingElement;
    return {
      url: location.href,
      title: short(document.title),
      text: lines.join("\n"),
      height: page ? page.scrollHeight : 0,
    };
  };

  // Where to click, in the coordinates of the page's window.
  const place = (n) => {
    let el = find(n);
    if (!isShown(el) && el.labels?.length) el = el.labels[0];
    if (el.matches(":disabled")) throw `${describe(el)} is disabled`;
    el.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
    const box = [...el.getClientRects()].find((r) => r.width > 0 && r.height > 0);
    if (!box) throw `${describe(el)} is not visible`;
    let x = box.x + box.width / 2;
    let y = box.y + box.height / 2;
    let top = el.getRootNode().elementFromPoint(x, y);
    if (top && top !== el && !el.contains(top) && !top.contains(el) && ![...(el.labels ?? [])].some((l) => l.contains(top)))
      throw `${describe(el)} is covered by ${describe(top)}. Close or move that first`;
    for (let frame = windowOf(el).frameElement; frame; frame = windowOf(frame).frameElement) {
      const outer = frame.getBoundingClientRect();
      x += outer.x + frame.clientLeft;
      y += outer.y + frame.clientTop;
    }
    return { x, y, what: describe(el) };
  };
  const describe = (el) => {
    const id = el.id ? `#${el.id}` : "";
    const classes = [...el.classList].slice(0, 2).map((c) => `.${c}`).join("");
    return `<${el.localName}${id}${classes}>${quoted(nameOf(el))}`;
  };

  // Gets a field ready for `text`. Returns whether it still has to be typed.
  const prepare = (n, text) => {
    const el = find(n);
    if (el.matches(":disabled") || el.readOnly) throw `${describe(el)} cannot be changed`;
    const set = (name, value) => {
      const type = el.localName === "select" ? "HTMLSelectElement" : "HTMLInputElement";
      Object.getOwnPropertyDescriptor(windowOf(el)[type].prototype, name).set.call(el, value);
      el.dispatchEvent(new Event("input", { bubbles: true }));
      el.dispatchEvent(new Event("change", { bubbles: true }));
    };
    if (el.localName === "select") {
      const options = [...el.options];
      const wanted = tidy(text).toLowerCase();
      const found = options.find((o) => tidy(o.label).toLowerCase() === wanted) ?? options.find((o) => o.value === text);
      if (!found) throw `there is no option "${text}". There are: ${options.slice(0, 50).map((o) => tidy(o.label)).join(", ")}`;
      el.focus();
      set("value", found.value);
      return false;
    }
    el.scrollIntoView({ block: "center", behavior: "instant" });
    el.focus();
    if (el.localName === "input" && /^(date|time|datetime-local|month|week|color|range)$/.test(el.type)) {
      set("value", text);
      if (el.value !== text) throw `${describe(el)} does not take "${text}". It has "${el.value}" now. Dates are written as 2026-01-31, times as 13:45`;
      return false;
    }
    if (el.type === "file") throw "files cannot be chosen here";
    if (el.type === "checkbox" || el.type === "radio") throw `click ${describe(el)} instead`;
    if (el.select) el.select();
    else if (el.isContentEditable) windowOf(el).getSelection().selectAllChildren(el);
    else throw `${describe(el)} is not a field for text`;
    return true;
  };

  globalThis.kestrel = { look, place, prepare, name: (n) => describe(find(n)) };
})();
