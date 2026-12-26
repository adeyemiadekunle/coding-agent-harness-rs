import type { WasmHarness } from "@kestrel-code/wasm";
import type { ChatMessage, Model, ModelRequest, ThinkingLevel } from "./models.ts";
import { FILE_TOOLS, TOOLS, runFileTool } from "./tools.ts";
import { shorten, type Files, type ToolResult, type Workspace } from "./workspace.ts";

const MAX_STEPS = 25;

const SYSTEM_PROMPT = `You are Kestrel, a coding agent. You work on a small project in the user's browser, in /workspace.
- A question gets an answer, not a change. When the user asks what, why or how, or only talks to you, change no files: look at what you need to know, answer, and offer the change if there is one to make.
- When the user asks for a change, look first, make it, and check it with the project's tests.
- Use tools without announcing them. Write only what the user needs to know, once, at the end.
- bash has the usual text tools (ls, cat, grep, sed, awk, jq), but no network, git, Node.js or Python.
- Keep replies short and plain. Your text is shown as it is, without Markdown.`;

// Models like to fix what they were only asked about, so the first edit is held back once.
const EDITS = ["edit_file", "write_file"];
const CONFIRM_EDIT = `Not run yet. The user's message has a question in it. If it only asks something, such as why something fails, whether it is right or how you would do it, change nothing: answer now, describe the change, and offer to make it. If the user asks for the change itself, send this call again.`;

interface ToolCall {
  id: string;
  name: string;
  arguments: Record<string, unknown>;
  thought_signature?: string;
}
type Part = Record<string, unknown> & { type: string };
interface Message {
  role: "user" | "assistant" | "tool";
  parts: Part[];
}

export interface Listener {
  text(delta: string): void;
  thinking(delta: string): void;
  toolStart(call: ToolCall): void;
  toolEnd(result: ToolResult): void;
  /** Lets the user decide: one of the options, other words, or nothing for no answer. */
  ask(question: string, options: string[], signal: AbortSignal): Promise<string>;
}

/**
 * The loop of a coding agent. Kestrel's WebAssembly module prepares the request for the model,
 * reads the reply while it arrives, finds the tool calls in it and runs scripts.
 */
export class Agent {
  readonly tokens = { input: 0, output: 0 };
  /** What the replies have cost in US dollars, if the provider says so. OpenRouter does. */
  cost = 0;
  /** Asks the model nothing more once the replies have cost this much. */
  maxCost?: number;
  /** How much the model thinks. Without it, the company behind it decides. */
  thinking?: ThinkingLevel;
  private messages: Message[] = [];
  private beforeTurn?: Files;
  /** Where each message of the user is, and the files as they were before it. */
  private turns: { at: number; prompt: string; files: Files }[] = [];

  private readonly kestrel: WasmHarness;
  private readonly workspace: Workspace;

  constructor(kestrel: WasmHarness, workspace: Workspace) {
    this.kestrel = kestrel;
    this.workspace = workspace;
    // What `search_tools` finds from inside a script.
    kestrel.register_tools(JSON.stringify(FILE_TOOLS));
  }

  clear(): void {
    this.messages = [];
    this.turns = [];
  }

  /** The user's messages, the last one first. */
  get prompts(): string[] {
    return this.turns.map((turn) => turn.prompt).reverse();
  }

  /** Goes back to before a message, where 1 is the last one, and returns it. */
  async rewind(number: number): Promise<string | undefined> {
    const at = this.turns.length - number;
    const turn = this.turns[at];
    if (!turn) return undefined;
    await this.workspace.write(turn.files);
    this.messages.length = turn.at;
    this.turns.length = at;
    this.beforeTurn = undefined;
    return turn.prompt;
  }

  /** The conversation as a Markdown document. */
  markdown(): string {
    let speaker = "";
    const say = (who: string, text: string) => {
      const heading = who === speaker && who !== "You" ? "" : `## ${who}\n\n`;
      speaker = who;
      return `${heading}${text.trim()}\n`;
    };
    // Nothing in the text can end its block.
    const block = (text: string) => {
      const longest = Math.max(2, ...(text.match(/`+/g) ?? []).map((run) => run.length));
      const fence = "`".repeat(longest + 1);
      return `${fence}\n${text.trimEnd()}\n${fence}`;
    };
    const parts = this.messages.flatMap(({ role, parts }) =>
      parts.flatMap((part) => {
        if (part.type === "text") return say(role === "user" ? "You" : "Kestrel", String(part.text));
        if (part.type === "tool_result") return say("Kestrel", block(String(part.content)));
        const args = Object.values(part.arguments as object).map((arg) => (typeof arg === "string" ? arg : JSON.stringify(arg)));
        return say("Kestrel", `Used ${part.name}:\n\n${block(args.join("\n"))}`);
      }),
    );
    return [`# ${(this.turns[0]?.prompt ?? "").replace(/\s+/g, " ")}\n`, ...parts].join("\n");
  }

  /** The files as they were before the last turn. */
  get previousFiles(): Files | undefined {
    return this.beforeTurn;
  }

  async undo(): Promise<boolean> {
    if (!this.beforeTurn) return false;
    await this.workspace.write(this.beforeTurn);
    this.beforeTurn = undefined;
    return true;
  }

  async run(prompt: string, spec: string, model: Model, on: Listener, signal: AbortSignal): Promise<void> {
    this.beforeTurn = await this.workspace.files();
    this.turns.push({ at: this.messages.length, prompt, files: this.beforeTurn });
    this.messages.push({ role: "user", parts: [{ type: "text", text: prompt }] });

    let confirmEdits = /[?？؟](?![\p{L}\p{N}.])/u.test(prompt);
    for (let step = 0; step < MAX_STEPS; step++) {
      if (this.maxCost !== undefined && this.cost >= this.maxCost) {
        throw new Error(`Stopped at your limit of $${this.maxCost}. The work may be half done. /limit changes it.`);
      }
      const { reply, nativeCalls, cutOff } = await this.ask(spec, model, on, signal);
      const { visible_text, tool_calls } = JSON.parse(
        this.kestrel.extract_xml(reply, JSON.stringify(TOOLS.map((t) => t.name)), true),
      ) as { visible_text: string; tool_calls: ToolCall[] };
      const calls = [...nativeCalls, ...tool_calls].map((call, i) => ({ ...call, id: `call_${this.messages.length}_${i}` }));

      const parts: Part[] = calls.map((call) => ({ type: "tool_call", ...call }));
      if (visible_text || !parts.length) parts.unshift({ type: "text", text: visible_text || "(empty reply)" });
      this.messages.push({ role: "assistant", parts });
      if (!calls.length) {
        if (cutOff) throw new Error("The reply was cut off at the model's output limit.");
        if (!visible_text) throw new Error("The model sent an empty reply.");
        return;
      }

      // Every call gets a result, also after a stop, because models expect one.
      // What follows an edit may count on it.
      const firstEdit = confirmEdits ? calls.findIndex((call) => EDITS.includes(call.name)) : -1;
      const held = firstEdit < 0 ? [] : calls.slice(firstEdit);
      if (held.length) confirmEdits = false;
      for (const call of calls) {
        if (held.includes(call)) {
          const result = { is_error: false, content: CONFIRM_EDIT };
          this.messages.push({
            role: "tool",
            parts: [{ type: "tool_result", tool_call_id: call.id, name: call.name, ...result }],
          });
          continue;
        }
        const stopped = { is_error: true, content: "Not run: the user stopped the turn." };
        if (!signal.aborted) on.toolStart(call);
        const result = signal.aborted ? stopped : await this.call(call, on, signal);
        if (!signal.aborted) on.toolEnd(result);
        this.messages.push({
          role: "tool",
          parts: [{ type: "tool_result", tool_call_id: call.id, name: call.name, ...result }],
        });
      }
      signal.throwIfAborted();
    }
    throw new Error(`Stopped after ${MAX_STEPS} steps. Send another message to go on.`);
  }

  private async ask(spec: string, model: Model, on: Listener, signal: AbortSignal) {
    let reply = "";
    let cutOff = false;
    const native: { name: string; json: string; signature?: string }[] = [];
    const show = (json: string) => {
      for (const event of JSON.parse(json) as { type: string; text: string }[]) {
        if (event.type === "thinking_delta") on.thinking(event.text);
        else on.text(event.text);
      }
    };
    // The last turn may have been stopped in the middle of a reply.
    this.kestrel.stream_filter_finish();
    try {
      for await (const delta of model({ ...this.prepare(spec), thinking: this.thinking }, signal)) {
        if (delta.thinking) on.thinking(delta.thinking);
        if (delta.text) {
          reply += delta.text;
          show(this.kestrel.stream_filter_push(delta.text));
        }
        for (const part of delta.toolCalls ?? []) {
          const call = (native[part.index] ??= { name: "", json: "" });
          call.name += part.name ?? "";
          call.json += part.arguments ?? "";
          call.signature ??= part.signature;
        }
        if (delta.tokens) {
          this.tokens.input += delta.tokens.input;
          this.tokens.output += delta.tokens.output;
          this.cost += delta.tokens.cost ?? 0;
        }
        cutOff ||= delta.cutOff ?? false;
      }
      signal.throwIfAborted();
    } catch (error) {
      if (reply) this.messages.push({ role: "assistant", parts: [{ type: "text", text: "(stopped)" }] });
      throw error;
    }
    show(this.kestrel.stream_filter_finish());
    const nativeCalls = native.filter(Boolean).map(({ name, json, signature }) => ({
      name,
      arguments: parseArguments(json),
      ...(signature ? { thought_signature: signature } : {}),
    }));
    return { reply, nativeCalls, cutOff };
  }

  /**
   * Kestrel fits the conversation to the model. For a model without tool calls of its own, it puts
   * the tools into the system prompt, and the calls come back as text.
   */
  private prepare(spec: string): ModelRequest {
    const request = {
      model: spec,
      messages: [{ role: "system", parts: [{ type: "text", text: SYSTEM_PROMPT }] }, ...this.messages],
      tools: TOOLS,
      tool_choice: "auto",
      temperature: null,
      max_tokens: null,
      stop_sequences: [],
      stream: true,
      thinking_budget_tokens: null,
      extra_headers: {},
    };
    const prepared = JSON.parse(this.kestrel.normalize_request(spec, JSON.stringify(request), toolsAsText(spec)));
    const messages = (prepared.request.messages as Message[]).flatMap(toChat);
    if (prepared.using_xml_tools) return { messages };
    return { messages, tools: TOOLS.map((tool) => ({ type: "function", function: tool })) };
  }

  private async call({ name, arguments: args }: ToolCall, on: Listener, signal: AbortSignal): Promise<ToolResult> {
    try {
      if ("__malformed_arguments" in args) return { is_error: true, content: "The arguments are not valid JSON." };
      if (name === "ask_user") return await askUser(args, on, signal);
      if (name === "bash") return await this.workspace.run(String(args.command ?? ""), signal);
      if (name === "code_execute") return await this.script(String(args.code ?? ""));
      const files = await this.workspace.files();
      const result = runFileTool(name, args, files);
      await this.workspace.write(files);
      return { ...result, content: shorten(result.content) };
    } catch (error) {
      return { is_error: true, content: error instanceof Error ? error.message : String(error) };
    }
  }

  /** Runs a script in Kestrel's own interpreter. It works on a copy, which is only kept if it succeeds. */
  async script(code: string): Promise<ToolResult> {
    const files = await this.workspace.files();
    const callTool = (name: string, args: string) => JSON.stringify(runFileTool(name, JSON.parse(args), files));
    let report: { return_value: unknown; logs: string[]; failed_calls: string[] };
    try {
      report = JSON.parse(this.kestrel.execute_code(code, callTool));
    } catch (error) {
      return { is_error: true, content: `${error}\nNone of the script's changes were kept.` };
    }
    await this.workspace.write(files);
    const { return_value: value, logs, failed_calls: failed } = report;
    const lines = [...logs, ...failed.map((call) => `failed: ${call}`)];
    if (value !== null && value !== undefined) {
      lines.push(typeof value === "string" ? value : JSON.stringify(value, null, 2));
    }
    return { is_error: false, content: shorten(lines.join("\n")) || "(no output)" };
  }
}

/** The demo writes its calls as text. OpenAI's newest models take tools only through another API. */
const toolsAsText = (spec: string) => spec === "demo" || spec.startsWith("openai/");

async function askUser(args: Record<string, unknown>, on: Listener, signal: AbortSignal): Promise<ToolResult> {
  const question = String(args.question ?? "").trim();
  const given = Array.isArray(args.options) ? args.options.map((option) => String(option).trim()) : [];
  const options = [...new Set(given.filter(Boolean))];
  if (!question || options.length < 2 || options.length > 6) {
    return { is_error: true, content: "ask_user needs a question and 2 to 6 different options." };
  }
  const answer = (await on.ask(question, options, signal)).trim();
  const content = answer
    ? `The user answered: ${answer}`
    : "The user gave no answer. Do what is safest and easiest to undo, and say what you decided.";
  return { is_error: false, content };
}

function parseArguments(json: string): Record<string, unknown> {
  try {
    const value = JSON.parse(json || "{}");
    if (value && typeof value === "object") return value;
  } catch {
    // Reported to the model below.
  }
  return { __malformed_arguments: json };
}

/** One of Kestrel's messages in the OpenAI chat format. */
function toChat({ role, parts }: Message): ChatMessage[] {
  const results = parts.filter((part) => part.type === "tool_result");
  if (results.length) {
    return results.map((part) => ({
      role: "tool",
      tool_call_id: String(part.tool_call_id),
      content: String(part.content),
    }));
  }
  const text = parts.flatMap((part) => (part.type === "text" ? [part.text] : [])).join("\n");
  const calls = parts.flatMap((part) => {
    if (part.type !== "tool_call") return [];
    const { id, name, arguments: args, thought_signature: signature } = part;
    return {
      id,
      type: "function",
      function: { name, arguments: JSON.stringify(args) },
      ...(signature ? { extra_content: { google: { thought_signature: signature } } } : {}),
    };
  });
  return [calls.length ? { role, content: text || null, tool_calls: calls } : { role, content: text }];
}
