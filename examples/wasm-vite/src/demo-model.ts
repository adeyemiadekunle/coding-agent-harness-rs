import type { ChatMessage, Model } from "./models.ts";

const call = (name: string, args: object) =>
  `<tool_call>${JSON.stringify({ name, arguments: args })}</tool_call>`;

const BUG = "sed -e 's/[^a-z0-9]/-/g'";
const FIX = "sed -E -e 's/[^a-z0-9]+/-/g' -e 's/^-|-$//g'";

const TODO_SCRIPT = `const found = {};
for (const path of tools.list_files({}).lines()) {
  const lines = tools.read_file({ path }).content.split("\\n");
  const todos = lines.filter((line) => line.includes("TODO"));
  if (todos.length > 0) found[path] = todos.map((line) => line.trim());
}
return found;`;

const OTHER = `I only know two tasks, because my replies are written in advance:

- Fix the failing test
- Find every TODO

The tools, the files and the shell are real. To give your own tasks, choose a model with /model.`;

/** Replies that were written in advance, so the page works without a key. The tool calls are real. */
export function demoReply(messages: ChatMessage[]): string {
  const start = messages.findLastIndex((m) => m.role === "user" && !m.content?.startsWith("<tool_result"));
  const task = messages[start]?.content ?? "";
  const results = messages.slice(start + 1).filter((m) => m.role === "user").map((m) => m.content ?? "");
  const last = results.at(-1) ?? "";

  if (/todo/i.test(task)) {
    if (!results.length) return `I'll look through all files with one script.\n${call("code_execute", { code: TODO_SCRIPT })}`;
    return last.includes('status="ok"')
      ? "Those are all the TODOs. One script read every file, so only its result came back to me."
      : "The script failed, and I have no other reply for that.";
  }
  if (!/test|fix|bug/i.test(task)) return OTHER;

  switch (results.length) {
    case 0:
      return `<think>First I need to see how it fails.</think>I'll run the tests first.\n${call("bash", { command: "./test.sh" })}`;
    case 1:
      if (last.includes('status="ok"')) return "All tests pass already. Use /reset to get the bug back.";
      return `Extra dashes end up in the result. Next, the script.\n${call("read_file", { path: "slug.sh" })}`;
    case 2:
      return `<think>Each special character becomes a dash of its own, and nothing trims the ends.</think>Every special character becomes its own dash, and those at the ends stay. I'll join them and trim the ends.\n${call("edit_file", { path: "slug.sh", old_text: BUG, new_text: FIX })}`;
    case 3:
      return last.includes('status="ok"')
        ? `Now the tests again.\n${call("bash", { command: "./test.sh" })}`
        : "The script is not what I expected, and I have no other reply for that. Use /reset to start again.";
    default:
      return last.includes('status="ok"')
        ? "Fixed: all three tests pass. In `slug.sh`, characters next to each other now become one dash, and dashes at the ends are removed.\n\nType /diff to see the change, or /undo to take it back."
        : "The tests still fail, and I have no other reply for that. Use /reset to start again.";
  }
}

export const demoModel: Model = async function* ({ messages }, signal) {
  for (const word of demoReply(messages).match(/\s*\S+/g) ?? []) {
    await new Promise((resolve) => setTimeout(resolve, 18));
    signal.throwIfAborted();
    yield { text: word };
  }
};
