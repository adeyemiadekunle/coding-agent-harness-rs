"use strict";

const path = require("node:path");
const { placeOf } = require("./places.js");

/** Nothing is asked before the user stops typing for this long. */
const PAUSE_MS = 150;
/** After an error, such as one of the network. */
const REST_MS = 30_000;
/** Kestrel shortens these more. This only keeps large files from being sent to it as a whole. */
const MOST_BEFORE = 12_000;
const MOST_AFTER = 4_000;
const MOST_FILES = 3;
/** Lines of another file on each side of the place where the user was. */
const LINES_AROUND = 20;

/**
 * Suggests code at the cursor. `chatFor(file)` promises the chat whose project has the file, if
 * there is one. `tell(text)` shows a problem to the user.
 */
class Suggestions {
  constructor({ chatFor, tell, pause = PAUSE_MS }) {
    this._chatFor = chatFor;
    this._tell = tell;
    this._pause = pause;
    /** The last answer, for as long as the user types what it says. */
    this._last = undefined;
    this._running = undefined;
    this._restsUntil = 0;
    this._told = new Set();
  }

  /** Asks again, and tells again, after the settings have changed. */
  reset() {
    this._last = undefined;
    this._restsUntil = 0;
    this._told.clear();
  }

  /**
   * What to insert at `offset` of a file, or undefined. `others` are parts of other files, as
   * `{ file, text }`. `isAsked` says that the user wants it now.
   */
  async suggest({ file, text, offset, others = [], isAsked = false, isOver = () => false }) {
    const before = text.slice(0, offset);
    const after = text.slice(offset, offset + MOST_AFTER);
    // In the middle of a word, or while the user only looks at an empty file.
    if (!isAsked && (/^\w/.test(after) || !text.trim())) return undefined;
    const known = this._known(file, before, after);
    if (known !== undefined) return known || undefined;
    if (!isAsked) {
      if (Date.now() < this._restsUntil) return undefined;
      await new Promise((resolve) => setTimeout(resolve, this._pause));
    }
    // One at a time, as each one costs money. The answer may be what the user types now.
    while (this._running && !isOver()) await this._running;
    if (isOver()) return undefined;
    const found = this._known(file, before, after);
    if (found !== undefined) return found || undefined;
    const running = this._ask(file, before, after, others);
    this._running = running;
    await running;
    if (this._running === running) this._running = undefined;
    return isOver() ? undefined : this._known(file, before, after) || undefined;
  }

  _known(file, before, after) {
    const { _last: last } = this;
    if (last?.file !== file || last.after !== after || before.length < last.before.length) return undefined;
    const whole = last.before + last.text;
    return whole.startsWith(before) ? whole.slice(before.length) : undefined;
  }

  async _ask(file, before, after, others) {
    try {
      const chat = await this._chatFor(file);
      if (!chat) return;
      if (!chat.suggestionModel) {
        this._tellOnce("Suggestions need Kestrel 0.11.0 or newer, and a suggestion_model in its settings.");
        this._restsUntil = Date.now() + REST_MS;
        return;
      }
      const nameOf = (file) => placeOf(chat.cwd, file)?.name.split(path.sep).join("/");
      const parts = others
        .map(({ file, text }) => ({ path: nameOf(file), text }))
        .filter((part) => part.path)
        .slice(0, MOST_FILES);
      const cursor = { path: nameOf(file), before: before.slice(-MOST_BEFORE), after, others: parts };
      const text = await chat.suggest(cursor);
      this._last = { file, before, after, text };
    } catch (error) {
      this._restsUntil = Date.now() + REST_MS;
      this._tellOnce(`No suggestions: ${error.message}`);
    }
  }

  _tellOnce(text) {
    if (this._told.has(text)) return;
    this._told.add(text);
    this._tell(text);
  }
}

/** The lines of a text around one of them. */
function linesAround(text, line) {
  const lines = text.split("\n");
  return lines.slice(Math.max(0, line - LINES_AROUND), line + LINES_AROUND + 1).join("\n");
}

module.exports = { Suggestions, linesAround };
