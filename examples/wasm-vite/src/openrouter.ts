import { chatModel, type Model } from "./models.ts";

const API = "https://openrouter.ai/api/v1";
const KEY = "openrouter-key";
const VERIFIER = "openrouter-verifier";

/** The same family as the NVIDIA model that Vite's page starts with. */
export const FREE_MODEL = "openrouter/nvidia/nemotron-3.5-super-vl:free";

/**
 * The visitor's own key. It stays in this tab until the tab is closed, and only goes to OpenRouter,
 * so a page with this needs no server.
 */
export const savedKey = () => sessionStorage.getItem(KEY) ?? "";
export const forgetKey = () => sessionStorage.removeItem(KEY);

export async function useKey(key: string): Promise<void> {
  const answer = await fetch(`${API}/key`, { headers: { authorization: `Bearer ${key}` } });
  if (answer.status === 401) throw new Error("OpenRouter does not know this key.");
  if (!answer.ok) throw new Error(`OpenRouter could not check the key (${answer.status}).`);
  sessionStorage.setItem(KEY, key);
}

/** Sends the visitor to OpenRouter, which makes a key for this page and sends them back. */
export async function signIn(): Promise<void> {
  const verifier = base64Url(crypto.getRandomValues(new Uint8Array(32)));
  sessionStorage.setItem(VERIFIER, verifier);
  location.assign(await signInUrl(verifier, location.origin + location.pathname));
}

export async function signInUrl(verifier: string, back: string): Promise<string> {
  const hash = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(verifier));
  const query = new URLSearchParams({
    callback_url: back,
    code_challenge: base64Url(new Uint8Array(hash)),
    code_challenge_method: "S256",
    key_label: "Kestrel in the browser",
    // Suggestions, which the visitor can change. The free models cost nothing.
    limit: "1",
    expiration: "1-day",
  });
  return `https://openrouter.ai/auth?${query}`;
}

/** Finishes the sign-in when the visitor comes back from OpenRouter. */
export async function finishSignIn(): Promise<boolean> {
  const code = new URLSearchParams(location.search).get("code");
  if (!code) return false;
  history.replaceState(null, "", location.pathname);
  const verifier = sessionStorage.getItem(VERIFIER);
  sessionStorage.removeItem(VERIFIER);
  // Without it, this tab did not start the sign-in.
  if (!verifier) return false;
  const answer = await fetch(`${API}/auth/keys`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ code, code_verifier: verifier, code_challenge_method: "S256" }),
  });
  const key = answer.ok ? (await answer.json()).key : undefined;
  if (typeof key !== "string" || !key) throw new Error(`The sign-in with OpenRouter failed (${answer.status}).`);
  sessionStorage.setItem(KEY, key);
  return true;
}

export function openRouterModel(name: string, key: string): Model {
  return chatModel({
    url: `${API}/chat/completions`,
    headers: { authorization: `Bearer ${key}`, "x-title": "Kestrel in the browser" },
    body: { model: name.replace(/^openrouter\/(?=.*\/)/, ""), max_tokens: 16_000 },
    thinking: (effort) => ({ reasoning: { effort } }),
  });
}

/** The models that cost nothing and can call tools. */
export async function freeModels(): Promise<string[]> {
  const answer = await fetch(`${API}/models`);
  if (!answer.ok) throw new Error(`OpenRouter could not list its models (${answer.status}).`);
  const { data } = (await answer.json()) as { data: any[] };
  return data
    .filter((m) => Number(m.pricing?.prompt) === 0 && Number(m.pricing?.completion) === 0)
    .filter((m) => m.supported_parameters?.includes("tools") && !m.id.startsWith("~"))
    .map((m) => `openrouter/${m.id}`);
}

function base64Url(bytes: Uint8Array): string {
  return btoa(String.fromCharCode(...bytes)).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}
