import type { IncomingMessage, ServerResponse } from "node:http";
import { Readable } from "node:stream";
import { loadEnv, type Plugin } from "vite";

/** Addresses that speak the OpenAI chat format, and the variables that can hold their keys. */
const PROVIDERS: Record<string, { url: string; keys: string[] }> = {
  anthropic: { url: "https://api.anthropic.com/v1", keys: ["ANTHROPIC_API_KEY"] },
  openai: { url: "https://api.openai.com/v1", keys: ["OPENAI_API_KEY"] },
  gemini: {
    url: "https://generativelanguage.googleapis.com/v1beta/openai",
    keys: ["GEMINI_API_KEY", "GOOGLE_API_KEY"],
  },
  grok: { url: "https://api.x.ai/v1", keys: ["XAI_API_KEY", "GROK_API_KEY"] },
  deepseek: { url: "https://api.deepseek.com/v1", keys: ["DEEPSEEK_API_KEY"] },
  nvidia: { url: "https://integrate.api.nvidia.com/v1", keys: ["NVIDIA_API_KEY", "NGC_API_KEY"] },
  meta: { url: "https://api.meta.ai/v1", keys: ["META_API_KEY", "MODEL_API_KEY"] },
  ollama: { url: "http://127.0.0.1:11434/v1", keys: [] },
};

const MAX_REQUEST_BYTES = 8 * 1024 * 1024;

/**
 * Sends the page's model requests on to the provider and adds the API key, so that the key never
 * reaches the browser. It only answers this page on this computer: anyone else who could reach it
 * would be spending your credit.
 */
export function modelProxy(envDir: string): Plugin {
  const install = (middlewares: { use(handler: Handler): unknown }) => {
    const env = { ...loadEnv("development", envDir, ""), ...process.env };
    middlewares.use((req, res, next) => {
      if (!req.url?.startsWith("/api/")) return next();
      handle(req, res, env).catch((error: unknown) => {
        if (res.headersSent) res.destroy();
        else reply(res, 502, String(error instanceof Error ? (error.cause ?? error.message) : error));
      });
    });
  };
  return {
    name: "kestrel-model-proxy",
    configureServer: (server) => install(server.middlewares),
    configurePreviewServer: (server) => install(server.middlewares),
  };
}

type Handler = (req: IncomingMessage, res: ServerResponse, next: () => void) => void;

export async function handle(
  req: IncomingMessage,
  res: ServerResponse,
  env: Record<string, string | undefined>,
): Promise<void> {
  if (!isOwnPage(req)) return reply(res, 403, "Only this page, on this computer, may use this.");

  const keyOf = (id: string) => PROVIDERS[id].keys.map((name) => env[name]).find(Boolean);
  if (req.method === "GET" && req.url === "/api/providers") {
    const ready = Object.keys(PROVIDERS).filter((id) => !PROVIDERS[id].keys.length || keyOf(id));
    return reply(res, 200, ready);
  }

  const id = /^\/api\/([a-z]+)\/chat\/completions$/.exec(req.url ?? "")?.[1];
  if (req.method !== "POST" || !id || !Object.hasOwn(PROVIDERS, id)) return reply(res, 404, "Not found.");
  const { url, keys } = PROVIDERS[id];
  const key = keyOf(id);
  if (keys.length && !key) return reply(res, 401, `Set ${keys[0]} and restart Vite.`);

  const chunks: Buffer[] = [];
  let size = 0;
  for await (const chunk of req) {
    size += chunk.length;
    if (size > MAX_REQUEST_BYTES) return reply(res, 413, "The conversation is too large.");
    chunks.push(chunk);
  }

  const stopped = new AbortController();
  res.on("close", () => stopped.abort());
  const answer = await fetch(`${url}/chat/completions`, {
    method: "POST",
    headers: { "content-type": "application/json", ...(key ? { authorization: `Bearer ${key}` } : {}) },
    body: Buffer.concat(chunks),
    signal: stopped.signal,
    redirect: "error",
  });
  res.writeHead(answer.status, {
    "content-type": answer.headers.get("content-type") ?? "application/json",
    "cache-control": "no-store",
  });
  if (!answer.body) return void res.end();
  const body = Readable.fromWeb(answer.body as Parameters<typeof Readable.fromWeb>[0]);
  body.on("error", () => res.destroy());
  body.pipe(res);
}

function isOwnPage(req: IncomingMessage): boolean {
  const local = ["127.0.0.1", "::1", "::ffff:127.0.0.1"].includes(req.socket.remoteAddress ?? "");
  // A website can point its own name at this computer, so the name has to be a local one too.
  const host = req.headers.host ?? "";
  const localName = /^(localhost|127\.0\.0\.1|\[::1\])(:\d+)?$/.test(host);
  const { origin } = req.headers;
  const sameOrigin = origin ? origin === `http://${host}` : req.method === "GET";
  return local && localName && sameOrigin;
}

function reply(res: ServerResponse, status: number, body: unknown): void {
  res.writeHead(status, { "content-type": "application/json", "cache-control": "no-store" });
  res.end(JSON.stringify(status === 200 ? body : { error: { message: body } }));
}
