// Never runs: CI checks that this compiles against the types of the package.
import { KestrelClient, KestrelHttpClient, type PromptResult } from "@kestrel-code/sdk";

const client = await KestrelClient.connect({ workspace: ".", mode: "read-only" });
const turn: PromptResult = await client.prompt("Hello", { queue: true });
const cached: number = turn.usage.cached_tokens + turn.usage.cache_write_tokens;
const cost: number = turn.usage.cost_usd ?? turn.estimated_cost_usd;
const stopped: boolean = turn.stopped;
const address: string | null = (await client.switchModel("mock/echo")).base_url;
const files: string[] = [...(await client.undo()), ...(await client.redo())];
await client.registerTool({ name: "a", description: "b", readOnly: true }, (args) => `${args.id}`);
const http = new KestrelHttpClient("http://127.0.0.1:7788", { token: "t" });
const overHttp: boolean = (await http.prompt("Hello")).stopped;
// @ts-expect-error There is no such mode.
await KestrelClient.connect({ mode: "yolo" });
export { address, cached, cost, files, overHttp, stopped };
