"use strict";

const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

/** Where Kestrel is often installed. Programs that are not started in a terminal may not look there. */
function usualFolders(home, platform) {
  if (platform === "win32") return [path.win32.join(home, ".cargo", "bin")];
  const own = [".local/bin", ".cargo/bin"].map((dir) => path.posix.join(home, dir));
  return [...own, "/opt/homebrew/bin", "/usr/local/bin", "/home/linuxbrew/.linuxbrew/bin"];
}

function isProgram(file, platform) {
  try {
    if (!fs.statSync(file).isFile()) return false;
    if (platform !== "win32") fs.accessSync(file, fs.constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

/**
 * The full path of Kestrel, or undefined. Only full paths count: the system could otherwise start a
 * program with this name that a project brings along.
 */
function findProgram(chosen, { env = process.env, home = os.homedir(), platform = process.platform } = {}) {
  const paths = platform === "win32" ? path.win32 : path.posix;
  if (chosen) {
    const file = paths.normalize(chosen.replace(/^~(?=[\\/])/, () => home));
    return paths.isAbsolute(file) && isProgram(file, platform) ? file : undefined;
  }
  const name = platform === "win32" ? "kestrel.exe" : "kestrel";
  const key = Object.keys(env).find((key) => key.toUpperCase() === "PATH");
  const listed = (key ? env[key] : "").split(paths.delimiter);
  const folders = [...listed, ...usualFolders(home, platform)].filter((dir) => paths.isAbsolute(dir));
  return folders.map((dir) => paths.join(dir, name)).find((file) => isProgram(file, platform));
}

module.exports = { findProgram };
