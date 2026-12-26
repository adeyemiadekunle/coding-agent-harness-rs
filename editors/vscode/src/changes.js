"use strict";

/** Lines around a change that are shown too. */
const AROUND = 2;
/** What is shown in the chat. VS Code can compare the rest. */
const MOST_LINES = 200;

const linesOf = (text) => (text ? text.replace(/\n$/, "").split("\n") : []);

/**
 * What a change does to a text, line by line, as `[sign, text]` with a sign of ` `, `+` or `-`. It
 * is one piece from the first line that differs to the last one, which fits edits of an agent.
 */
function changedLines(before, after) {
  const [old, now] = [linesOf(before), linesOf(after)];
  let start = 0;
  while (start < old.length && start < now.length && old[start] === now[start]) start++;
  let end = 0;
  const shorter = Math.min(old.length, now.length) - start;
  while (end < shorter && old[old.length - 1 - end] === now[now.length - 1 - end]) end++;

  const signed = (sign, lines) => lines.map((line) => [sign, line]);
  const [removed, added] = [old.length - end - start, now.length - end - start];
  const lines = [
    ...signed(" ", now.slice(Math.max(0, start - AROUND), start)),
    ...signed("-", old.slice(start, start + Math.min(removed, MOST_LINES))),
    ...signed("+", now.slice(start, start + Math.min(added, MOST_LINES))),
    ...signed(" ", now.slice(now.length - end, now.length - end + AROUND)),
  ];
  return { lines: lines.slice(0, MOST_LINES), added, removed, isAll: lines.length <= MOST_LINES && Math.max(added, removed) <= MOST_LINES };
}

module.exports = { changedLines };
