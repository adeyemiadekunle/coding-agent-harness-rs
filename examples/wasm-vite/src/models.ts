export interface ToolCallDelta {
  index: number;
  id?: string;
  name?: string;
  arguments?: string;
  /** Gemini wants this back with the call. */
  signature?: string;
}
export interface Delta {
  text?: string;
  toolCalls?: ToolCallDelta[];
  thinking?: string;
  /** `cost` is in US dollars. Only some providers say it. */
  tokens?: { input: number; output: number; cost?: number };
  /** The model reached its output limit in the middle of the reply. */
  cutOff?: boolean;
}
export interface ChatMessage {
  role: string;
  content: string | null;
  tool_calls?: object[];
  tool_call_id?: string;
}
/** How much a model can think before it answers. Not every model has all of these. */
export const THINKING_LEVELS = ["low", "medium", "high", "xhigh", "max"] as const;
export type ThinkingLevel = (typeof THINKING_LEVELS)[number];
export interface ModelRequest {
  messages: ChatMessage[];
  /** Left out when the tools are described in the system prompt. */
  tools?: object[];
  /** Without it, the company behind the model decides. */
  thinking?: ThinkingLevel;
}
export type Model = (request: ModelRequest, signal: AbortSignal) => AsyncIterable<Delta>;

/** The providers that Vite has a key for. A page without Vite behind it has none. */
export async function readyProviders(): Promise<string[]> {
  try {
    const answer = await fetch("/api/providers");
    const ready: unknown = answer.ok ? await answer.json() : [];
    return Array.isArray(ready) ? ready : [];
  } catch {
    return [];
  }
}

/** A model through the proxy in model-proxy.ts, which adds the key. */
export function providerModel(provider: string, model: string, maxTokens: number): Model {
  const limit = provider === "openai" ? "max_completion_tokens" : "max_tokens";
  return chatModel({ url: `/api/${provider}/chat/completions`, body: { model, [limit]: maxTokens } });
}

/** A model that speaks the OpenAI chat format. */
export function chatModel(to: {
  url: string;
  headers?: Record<string, string>;
  body: object;
  /** How to ask for a thinking level, if not in OpenAI's way. */
  thinking?: (level: ThinkingLevel) => object;
}): Model {
  const effort = to.thinking ?? ((level) => ({ reasoning_effort: level }));
  return async function* ({ messages, tools, thinking }, signal) {
    const answer = await fetch(to.url, {
      method: "POST",
      headers: { "content-type": "application/json", ...to.headers },
      body: JSON.stringify({
        ...to.body,
        ...(thinking ? effort(thinking) : {}),
        messages,
        tools,
        stream: true,
        stream_options: { include_usage: true },
      }),
      signal,
    });
    if (!answer.ok || !answer.body) throw new Error(await errorText(answer));
    yield* readEvents(answer.body);
  };
}

export async function* readEvents(body: ReadableStream<Uint8Array>): AsyncIterable<Delta> {
  const decoder = new TextDecoder();
  const reader = body.getReader();
  let buffer = "";
  try {
    for (;;) {
      const { done, value } = await reader.read();
      buffer += done ? `${decoder.decode()}\n` : decoder.decode(value, { stream: true });
      const lines = buffer.split("\n");
      buffer = lines.pop() ?? "";
      for (const line of lines) {
        const data = line.startsWith("data:") ? line.slice(5).trim() : "";
        if (data && data !== "[DONE]") yield readEvent(JSON.parse(data));
      }
      if (done) return;
    }
  } finally {
    await reader.cancel().catch(() => {});
  }
}

function readEvent(event: any): Delta {
  if (event.error) throw new Error(event.error.message ?? JSON.stringify(event.error));
  const choice = event.choices?.[0];
  const usage = event.usage;
  return {
    text: choice?.delta?.content ?? undefined,
    thinking: choice?.delta?.reasoning_content ?? choice?.delta?.reasoning ?? undefined,
    toolCalls: choice?.delta?.tool_calls?.map((call: any, i: number) => ({
      index: call.index ?? i,
      id: call.id,
      name: call.function?.name,
      arguments: call.function?.arguments,
      signature: call.extra_content?.google?.thought_signature,
    })),
    cutOff: choice?.finish_reason === "length",
    tokens: usage
      ? {
          input: usage.prompt_tokens ?? 0,
          output: usage.completion_tokens ?? 0,
          ...(typeof usage.cost === "number" ? { cost: usage.cost } : {}),
        }
      : undefined,
  };
}

async function errorText(answer: Response): Promise<string> {
  const raw = await answer.text();
  try {
    const parsed = JSON.parse(raw);
    const error = (Array.isArray(parsed) ? parsed[0] : parsed).error;
    return `${answer.status}: ${error?.message ?? raw}`;
  } catch {
    return `${answer.status}: ${raw.slice(0, 300) || answer.statusText}`;
  }
}
