export type PermissionMode = "read-only" | "workspace-write" | "interactive";
export type SandboxMode = "auto" | "env-scrub" | "os-enforced" | "none";

export interface KestrelConnectOptions {
  workspace?: string;
  model?: string;
  mode?: PermissionMode;
  sandbox?: SandboxMode;
  baseUrl?: string;
  apiKey?: string;
  configPath?: string;
  /** Other folders to work in, as in the workspace. Relative to the folder this program runs in. */
  folders?: string[];
  binaryPath?: string;
  env?: Record<string, string | undefined>;
  /**
   * Stops the session, with its subagents, when it has cost that much, as estimated from list
   * prices.
   */
  maxCostUsd?: number;
  /** The model for `suggest()`, such as `deepseek/deepseek-flash`. */
  suggestionModel?: string;
  /**
   * How much the model thinks before it answers. More takes longer and costs more. Without it, the
   * settings of the user count, or else the company behind the model decides.
   */
  thinking?: ThinkingLevel;
  /**
   * Lets the model ask the user something. Return one of the options, other words, or nothing for
   * no answer. The turn waits for it as long as it takes. Without it, the model decides by itself.
   */
  onQuestion?: (
    question: Question
  ) => string | null | undefined | Promise<string | null | undefined>;
  /**
   * Is called when a background command of the model has ended by itself, which can be long after
   * the prompt. The model hears of it with the next prompt.
   */
  onTaskEnd?: (task: EndedTask) => void | Promise<void>;
}

/** A background command that has ended. */
export interface EndedTask {
  id: string;
  label: string | null;
  command: string;
  /** Null if a signal ended it. */
  exit_code: number | null;
  log_path: string;
  /** In seconds since 1970. */
  started_at: number;
  finished_at: number | null;
}

export type ThinkingLevel = "low" | "medium" | "high" | "xhigh" | "max";

/** Something that the model, or an MCP server, wants to know from the user. */
export interface Question {
  text: string;
  /** Answers to choose from, the one the model recommends first. */
  options: string[];
  /** The MCP server that asks. Without one, it is the model. */
  server?: string;
  /** A page that the server wants the user to open. Open it only if they choose the first option. */
  url?: string;
}

/** How a turn ended. New versions can add others. */
export type TurnOutcome =
  | "finished"
  | "step_limit"
  | "spending_limit"
  | "checks_failed"
  | "stopped";

export interface HarnessInfo {
  version: string;
  session_id: string;
  model: string;
  permission_mode: PermissionMode;
  workspace: string;
  /** What the administrator of the computer allows and forbids, one line for each rule. */
  administrator_rules: string[];
  /** Where the user or the administrator has reports sent. Missing before Kestrel 0.11.0. */
  reports_to?: string | null;
}

export interface UsageAmount {
  requests: number;
  input_tokens: number;
  output_tokens: number;
  /** The part of the input that came from the provider's cache. */
  cached_tokens: number;
  reasoning_tokens: number;
  /** By list prices. 0 for what is free, and for models whose price Kestrel does not know. */
  cost_usd: number;
}

export interface UsageRow extends UsageAmount {
  /** The model, the folder of the project, or the day, such as `2026-12-26`. */
  name: string;
}

export interface UsageReport {
  days: number;
  /** The project, if the report is only about one. */
  project?: string;
  sessions: number;
  total: UsageAmount;
  by_model: UsageRow[];
  by_project: UsageRow[];
  by_day: UsageRow[];
}

/** The place of the cursor in an editor. */
export interface Cursor {
  /** The text of the file up to the cursor. */
  before: string;
  /** The text from there on. */
  after?: string;
  path?: string;
  /** Parts of other files, the most useful ones first. */
  others?: Array<{ path: string; text: string }>;
}

export interface Suggestion {
  /** What to insert at the cursor, if there is anything. */
  text: string | null;
  cost_usd: number;
  model: string;
}

export interface SessionSummary {
  session_id: string;
  /** Its name, or else the first message. */
  title: string;
  model: string;
  turns_completed: number;
  /** Such as `2026-12-25T10:00:00Z`. */
  modified: string;
  /** Whether it was kept as it was, while the conversation went on elsewhere. */
  is_copy: boolean;
  /** What was said around the first word of the query. */
  excerpt: string | null;
}

export interface TokenUsage {
  input_tokens: number;
  output_tokens: number;
  reasoning_tokens: number;
  cached_tokens: number;
  /** The part of the input that was put into the cache. Some providers charge more for it. */
  cache_write_tokens: number;
  /** What the provider says this cost, if it does. */
  cost_usd?: number;
}

export interface PromptResult {
  reply: string;
  usage: TokenUsage;
  estimated_cost_usd: number;
  turns_completed: number;
  session_id: string;
  /** Whether `stop()` ended the turn early. */
  stopped: boolean;
  outcome: TurnOutcome;
  /** Messages given to `steer()` that the model never saw. Not set over HTTP. */
  unsent?: string[];
  /** The answer to a prompt with a `schema`. Null if the turn ended before the model gave one. */
  answer: unknown;
}

export interface CodeExecResult {
  content: string;
  is_error: boolean;
}

export interface CustomToolDefinition {
  name: string;
  description: string;
  parameters?: Record<string, unknown>;
  /** Default false. Read-only tools run without approval, even in read-only mode. */
  readOnly?: boolean;
}

export type ToolHandlerResult =
  | string
  | { content: string; isError?: boolean; is_error?: boolean }
  | Record<string, unknown>;

export type ToolHandler = (
  args: Record<string, unknown>
) => ToolHandlerResult | Promise<ToolHandlerResult>;

export interface SkillSummary {
  name: string;
  description: string;
  source: string;
  globs: string[];
  triggers: string[];
  tags: string[];
}

export interface LoadedSkill {
  name: string;
  description: string;
  source: string;
  body: string;
  resources: string[];
}

export interface PluginSummary {
  name: string;
  version: string;
  description: string;
  scope: string;
  enabled: boolean;
  trust: string;
  capabilities: string[];
}

export interface SlashCommandSummary {
  name: string;
  description: string;
  source: string;
}

export interface MemoryEntry {
  id: string;
  key?: string | null;
  content: string;
  tags: string[];
  scope: "workspace" | "global";
  importance: number;
  created_at: number;
  updated_at: number;
}

export interface WorktreeInfo {
  id: string;
  branch: string;
  path: string;
  base_ref: string;
}

export class KestrelRpcError extends Error {
  readonly code: number;
  readonly data?: unknown;
  constructor(message: string, code?: number, data?: unknown);
}

export class KestrelClient {
  readonly skills: {
    list(query?: string): Promise<SkillSummary[]>;
    load(name: string): Promise<LoadedSkill>;
    readResource(name: string, path: string): Promise<string>;
  };
  readonly plugins: {
    list(): Promise<PluginSummary[]>;
  };
  readonly commands: {
    list(): Promise<SlashCommandSummary[]>;
    expand(input: string): Promise<{ name: string; prompt: string }>;
  };
  readonly memory: {
    save(
      content: string,
      opts?: { key?: string; tags?: string[]; scope?: "workspace" | "global"; importance?: number }
    ): Promise<MemoryEntry>;
    search(
      query: string,
      opts?: { scope?: "workspace" | "global"; limit?: number }
    ): Promise<Array<{ entry: MemoryEntry; score: number }>>;
    list(scope?: "workspace" | "global"): Promise<MemoryEntry[]>;
    delete(idOrKey: string, scope?: "workspace" | "global"): Promise<boolean>;
  };
  readonly worktrees: {
    list(): Promise<WorktreeInfo[]>;
    create(opts?: { label?: string; base?: string }): Promise<WorktreeInfo>;
    diff(id: string): Promise<string>;
    merge(id: string, opts?: { cleanup?: boolean }): Promise<Record<string, unknown>>;
    remove(id: string, opts?: { force?: boolean }): Promise<{ removed: string }>;
  };
  readonly models: {
    list(provider?: string): Promise<Array<Record<string, unknown>>>;
  };

  constructor(options?: KestrelConnectOptions);
  static connect(options?: KestrelConnectOptions): Promise<KestrelClient>;

  rpc<T = unknown>(method: string, params?: Record<string, unknown>): Promise<T>;
  onEvent(listener: (event: Record<string, unknown>) => void): () => void;
  info(): Promise<HarnessInfo>;
  prompt(
    promptText: string,
    opts?: {
      onEvent?: (event: Record<string, unknown>) => void;
      expandCommands?: boolean;
      /**
       * While another turn runs, wait for it instead of failing. The prompt is dropped if that
       * turn is stopped. Never use this inside a host tool, which the running turn waits for.
       */
      queue?: boolean;
      /** A JSON Schema. The `answer` of the result is then a value that fits it. */
      schema?: Record<string, unknown>;
    }
  ): Promise<PromptResult>;
  /** Gives the running turn a message for its next step. `false` if no turn takes it any more. */
  steer(message: string): Promise<boolean>;
  /** Stops the running turn and drops queued prompts. `false` if no turn was running. */
  stop(): Promise<boolean>;
  streamPrompt(
    promptText: string,
    opts?: { expandCommands?: boolean; schema?: Record<string, unknown> }
  ): AsyncGenerator<Record<string, unknown>, void, unknown>;
  execCode(code: string, opts?: { dryRun?: boolean; atomic?: boolean }): Promise<CodeExecResult>;
  registerTool(
    definition: CustomToolDefinition,
    handler: ToolHandler
  ): Promise<{ registered: string; read_only: boolean }>;
  /** With `queue`, waits for the running turn to end instead of failing. */
  switchModel(model: string, opts?: { queue?: boolean }): Promise<{ model: string; context_window: number; base_url: string | null }>;
  /**
   * Changes what the session may cost in total, or removes the limit with `null`. This is how to go
   * on after `spending_limit`. It fails while a turn runs.
   */
  setMaxCost(usd: number | null): Promise<void>;
  /**
   * Changes how much the model thinks, from the next prompt on, or goes back to the settings with
   * `null`. Returns the level that the model really gets, as not every model has all of them. It
   * fails while a turn runs.
   */
  setThinking(level: ThinkingLevel | null): Promise<ThinkingLevel | null>;
  repoMap(opts?: { query?: string; maxTokens?: number }): Promise<string>;
  diagnostics(command?: string): Promise<Record<string, unknown>>;
  undo(): Promise<string[]>;
  /** Does again what `undo` took back last. */
  redo(): Promise<string[]>;
  /** The messages that `rewind` can go back to, the last one first. */
  messages(): Promise<{ number: number; text: string; images: number }[]>;
  /**
   * Goes back to before a message, where 1 is the last one. This also takes back what was done to
   * files since, unless `keepFiles` is set. Use `fork` first to keep the conversation as it is.
   */
  rewind(
    number: number,
    opts?: { keepFiles?: boolean },
  ): Promise<{ text: string; images: number; restored: string[]; notes: string[]; copy: string | null }>;
  /** Saves the conversation as it is now as another session, and returns the ID of that one. */
  fork(): Promise<string>;
  /**
   * Replaces the older messages by a summary, which `focus` says what to keep in. Returns the size
   * of the context in tokens.
   */
  compact(focus?: string): Promise<{ before: number; after: number }>;
  /** What the next request to the model consists of, the largest part first. */
  context(): Promise<{
    tokens: number;
    window: number;
    compact_at: number;
    parts: { name: string; tokens: number }[];
  }>;
  /** The subagents that are set up. */
  subagents(): Promise<
    { name: string; description: string | null; mode: string; model: string | null; file: string | null }[]
  >;
  /** Saves this session in the project, with a name if you give one, and returns its ID. */
  save(name?: string): Promise<string>;
  /** The saved sessions, the last used first, or those in which all words of `query` were said. */
  sessions(query?: string): Promise<SessionSummary[]>;
  /** What Kestrel has used and cost on this computer, in the last 30 days unless you say more. */
  usageReport(opts?: { days?: number; onlyHere?: boolean }): Promise<UsageReport>;
  /** Suggests code at the cursor, with the `suggestionModel`. It works during a prompt too. */
  suggest(cursor: Cursor): Promise<Suggestion>;
  /** Goes on with a saved session, by its ID or name. Returns what it is about. */
  resume(session: string): Promise<string>;
  /**
   * The conversation as a Markdown document. It has what the model read and ran, and only hides the
   * keys that Kestrel knows.
   */
  exportMarkdown(): Promise<string>;
  diff(): Promise<string[]>;
  close(): Promise<void>;
}

export class KestrelHttpClient {
  readonly baseUrl: string;
  /** `token` is the daemon's bearer token (default: `KESTREL_HTTP_TOKEN`). */
  constructor(baseUrl: string, options?: { token?: string });
  health(): Promise<Record<string, unknown>>;
  models(): Promise<Array<Record<string, unknown>>>;
  skills(): Promise<SkillSummary[]>;
  plugins(): Promise<PluginSummary[]>;
  commands(): Promise<SlashCommandSummary[]>;
  usageReport(opts?: { days?: number; onlyHere?: boolean }): Promise<UsageReport>;
  /** As in `KestrelClient`, but it waits for a prompt: the daemon does one thing at a time. */
  suggest(cursor: Cursor): Promise<Suggestion>;
  prompt(promptText: string, opts?: { expandCommands?: boolean; schema?: Record<string, unknown> }): Promise<PromptResult>;
  execCode(code: string, opts?: { dryRun?: boolean; atomic?: boolean }): Promise<CodeExecResult>;
  repoMap(opts?: { query?: string; maxTokens?: number }): Promise<string>;
}
