"use strict";

/** How Kestrel begins what it wants to do, and how the chat asks for it. */
const sentence = (text) => `${text.charAt(0).toUpperCase()}${text.slice(1)}`;
const KINDS = [
  // The last ` is the one of Kestrel, as nothing after a command contains another.
  [/^run command `([\s\S]*)`(.*(?:\n[^`]*)?)$/, () => "Run this command?", ([, command, more]) => [command, more]],
  [/^write to (.+)(?:\n([\s\S]*))?$/, ([, file]) => `Write to ${file}?`, ([, , change]) => [change]],
  [/^open the website (.+)\n([\s\S]*)$/, ([, site]) => `Open ${site}?`, ([, , address]) => [address]],
  [/^use external tool (.+?)(?:\nwith ([\s\S]*))?$/, ([, tool]) => `Use the tool ${tool}?`, ([, , input]) => [input]],
];

/**
 * What a question asks (`heading`), about what (`code`), and what there is to know (`more`). All that
 * Kestrel says is in one of them, as the user decides by it.
 */
function readQuestion(title, text, choices) {
  const whole = /^(`{3,})[^\n`]*\n([\s\S]*?)\n?\1\s*$/.exec(text)?.[2] ?? (text || title);
  const only = (kind) => choices.filter((choice) => choice.kind === kind).length === 1;
  const isPermission = only("allow_once") && only("reject_once");
  if (!isPermission) return { isPermission, heading: whole };
  for (const [pattern, heading, rest] of KINDS) {
    const found = pattern.exec(whole);
    if (!found) continue;
    const [code = "", more = ""] = rest(found);
    return { isPermission, heading: heading(found), code, more: sentence(more.trim()) };
  }
  const [first, ...others] = whole.split("\n");
  return { isPermission, heading: sentence(first), code: others.join("\n") };
}

module.exports = { readQuestion };
