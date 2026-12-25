import { ROOT, type Files, type ToolResult } from "./workspace.ts";

const text = { type: "string" };
const tool = (name: string, description: string, properties: object, required: string[]) => ({
  name,
  description,
  parameters: { type: "object", properties, required },
});

/** Tools that only need the files. Scripts can call these too. */
export const FILE_TOOLS = [
  tool("list_files", "List the files of the project. `pattern` is a glob such as **/*.sh.", { pattern: text }, []),
  tool("read_file", "Read a file.", { path: text }, ["path"]),
  tool("write_file", "Create a file, or replace all of it.", { path: text, content: text }, ["path", "content"]),
  tool(
    "edit_file",
    "Replace `old_text`, which has to be in the file exactly once, with `new_text`. Read the file first.",
    { path: text, old_text: text, new_text: text },
    ["path", "old_text", "new_text"],
  ),
  tool("grep_search", "Find the lines that match a regular expression.", { pattern: text }, ["pattern"]),
];

export const TOOLS = [
  tool(
    "ask_user",
    "Ask the user to choose, and wait for the answer. Only for a decision that is theirs and changes " +
      "what you do. Not for what you can find out yourself, for small choices with a usual answer, or " +
      "for permission to go on. Give 2 to 6 short options, the one you recommend first.",
    { question: text, options: { type: "array", items: text, minItems: 2, maxItems: 6 } },
    ["question", "options"],
  ),
  tool("bash", "Run a command in the project's folder. There is no network.", { command: text }, ["command"]),
  ...FILE_TOOLS,
  tool(
    "code_execute",
    "Run a small JavaScript program over many files. It calls the file tools as " +
      "`tools.read_file({ path }).content` and `tools.list_files({}).lines()`, not `bash`, and ends " +
      "with `return value`. If it fails, none of its changes are kept.",
    { code: text },
    ["code"],
  ),
];

const ok = (content: string): ToolResult => ({ is_error: false, content });
const fail = (content: string): ToolResult => ({ is_error: true, content });

/** Runs a file tool on `files`, and changes only that map. */
export function runFileTool(name: string, args: Record<string, unknown>, files: Files): ToolResult {
  const required = FILE_TOOLS.find((t) => t.name === name)?.parameters.required;
  if (!required) return fail(`There is no tool called ${name} here.`);
  const missing = required.filter((key) => typeof args[key] !== "string");
  if (missing.length) return fail(`Missing: ${missing.join(", ")}.`);
  const value = (key: string) => args[key] as string;

  if (name === "list_files") {
    const all = [...files.keys()];
    const found = typeof args.pattern === "string" ? all.filter(glob(args.pattern)) : all;
    return ok(found.join("\n") || "(no files)");
  }
  if (name === "grep_search") {
    let pattern: RegExp;
    try {
      pattern = new RegExp(value("pattern"));
    } catch (error) {
      return fail(String(error));
    }
    const hits = [...files].flatMap(([path, content]) =>
      content.split("\n").flatMap((line, i) => (pattern.test(line) ? `${path}:${i + 1}:${line}` : [])),
    );
    return ok(hits.join("\n") || "(no matches)");
  }

  const path = relative(value("path"));
  if (!path) return fail(`${value("path")} is outside the project.`);
  if (name === "write_file") {
    files.set(path, value("content"));
    return ok(`Wrote ${path}.`);
  }
  const content = files.get(path);
  if (content === undefined) return fail(`There is no file ${path}.`);
  if (name === "read_file") return ok(content);

  const parts = content.split(value("old_text"));
  if (!value("old_text") || parts.length !== 2) {
    return fail(`old_text has to be in ${path} exactly once, and is there ${parts.length - 1} times.`);
  }
  files.set(path, parts.join(value("new_text")));
  return ok(`Edited ${path}.`);
}

function relative(path: string): string | undefined {
  const inside = path.startsWith(`${ROOT}/`) ? path.slice(ROOT.length + 1) : path;
  if (inside.startsWith("/")) return undefined;
  const parts = inside.split("/").filter((part) => part && part !== ".");
  return parts.includes("..") ? undefined : parts.join("/");
}

function glob(pattern: string): (path: string) => boolean {
  const source = pattern
    .replace(/^\.\//, "")
    .split(/(\*\*\/|\*\*|\*|\?)/)
    .map((part) => {
      if (part === "**/") return "(?:.*/)?";
      if (part === "**") return ".*";
      if (part === "*") return "[^/]*";
      if (part === "?") return "[^/]";
      return part.replace(/[.+^${}()|[\]\\]/g, "\\$&");
    })
    .join("");
  const expression = new RegExp(`^${source}$`);
  return (path) => expression.test(path);
}
