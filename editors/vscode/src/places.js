"use strict";

const fs = require("node:fs");
const nodePath = require("node:path");

/**
 * The full path of a file of the project as `file`, and the one in the project as `name`. Undefined
 * for anything else. An address such as `\\server\share` would send the user's password to the
 * server on Windows.
 */
function placeOf(cwd, target, path = nodePath) {
  // Kestrel names files by the real folder, also if the project was opened through a link.
  for (const root of new Set([cwd, realFolder(cwd)])) {
    const name = path.relative(root, path.resolve(root, target));
    const isOutside = !name || name === ".." || name.startsWith(`..${path.sep}`) || path.isAbsolute(name);
    if (!isOutside) return { file: path.resolve(cwd, name), name };
  }
  return undefined;
}

/** The same for a chat, which can work in more than one folder. */
function placeIn({ cwd, folders = [] }, target, path = nodePath) {
  const place = placeOf(cwd, target, path);
  if (place || !path.isAbsolute(target)) return place;
  for (const folder of folders) {
    const place = placeOf(folder, target, path);
    if (place) return { file: place.file, name: path.join(path.basename(folder), place.name) };
  }
  return undefined;
}

function realFolder(cwd) {
  try {
    return fs.realpathSync.native(cwd);
  } catch {
    return cwd;
  }
}

/** The path and the line in a link such as `src/a%20b.js:12` or `src/a.js#L12`. */
function readLink(target) {
  const [, text, line] = /^(.*?)(?:(?::|#L)(\d+)(?:[-:]L?\d+)?)?$/s.exec(target);
  let path = text;
  try {
    path = decodeURIComponent(text);
  } catch {
    // It has a percent sign of its own.
  }
  return { path, line: line ? Number(line) : undefined };
}

module.exports = { placeIn, placeOf, readLink };
