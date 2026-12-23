import assert from "node:assert/strict";
import { test } from "node:test";
import { Cache, type EvictReason } from "../src/cache.ts";
import { Loader } from "../src/loader.ts";

function setup(options: { maxWeight?: number; ttlMs?: number } = {}) {
  const clock = { time: 0 };
  const log: [string, string, EvictReason][] = [];
  const cache = new Cache<string, string>({
    maxWeight: 10,
    weigh: (v) => v.length,
    now: () => clock.time,
    onEvict: (k, v, r) => void log.push([k, v, r]),
    ...options,
  });
  return { clock, log, cache };
}

test("weights decide what is dropped", () => {
  const { cache, log } = setup();
  cache.set("a", "xxxx");
  cache.set("b", "xxxx");
  cache.set("c", "xxxxxxx");
  assert.equal(cache.size, 1);
  assert.equal(cache.weight, 7);
  assert.deepEqual(log, [["a", "xxxx", "size"], ["b", "xxxx", "size"]]);
});

test("set counts as use and has does not", () => {
  const { cache } = setup({ maxWeight: 2 });
  cache.set("a", "1");
  cache.set("b", "1");
  cache.set("a", "2");
  cache.set("c", "1");
  assert.equal(cache.has("b"), false);
  assert.equal(cache.has("a"), true);
  cache.set("d", "1");
  assert.equal(cache.has("a"), false);
});

test("a value that can never fit is not stored", () => {
  const { cache, log } = setup({ maxWeight: 3 });
  cache.set("a", "1");
  cache.set("b", "1");
  cache.set("a", "too long");
  assert.equal(cache.has("a"), false);
  assert.equal(cache.get("b"), "1");
  assert.equal(cache.weight, 1);
  assert.equal(log.filter(([k, v]) => k === "a" && v === "1").length, 1);
});

test("expired entries are gone everywhere", () => {
  const { cache, clock, log } = setup({ ttlMs: 100 });
  cache.set("a", "xx");
  clock.time = 50;
  cache.set("b", "x");
  clock.time = 99;
  assert.equal(cache.has("a"), true);
  clock.time = 100;
  assert.equal(cache.has("a"), false);
  assert.equal(cache.size, 1);
  assert.equal(cache.weight, 1);
  assert.equal(cache.get("a"), undefined);
  assert.deepEqual(log, [["a", "xx", "expired"]]);
});

test("setting again renews the expiry", () => {
  const { cache, clock } = setup({ ttlMs: 100 });
  cache.set("a", "1");
  clock.time = 80;
  cache.set("a", "2");
  clock.time = 150;
  assert.equal(cache.get("a"), "2");
});

test("expired entries go before live ones", () => {
  const { cache, clock, log } = setup({ maxWeight: 2, ttlMs: 100 });
  cache.set("old", "1");
  clock.time = 60;
  cache.set("live", "1");
  cache.get("old");
  clock.time = 120;
  cache.set("new", "1");
  assert.equal(cache.has("live"), true);
  assert.deepEqual(log, [["old", "1", "expired"]]);
});

test("undefined is a value", () => {
  const cache = new Cache<string, undefined>({ maxWeight: 5 });
  cache.set("a", undefined);
  assert.equal(cache.has("a"), true);
  assert.equal(cache.has("b"), false);
});

test("reasons for replacing and deleting", () => {
  const { cache, log } = setup();
  cache.set("a", "1");
  cache.set("a", "2");
  assert.equal(cache.delete("a"), true);
  assert.equal(cache.delete("a"), false);
  assert.equal(cache.weight, 0);
  assert.deepEqual(log, [["a", "1", "replaced"], ["a", "2", "deleted"]]);
});

test("onEvict sees an up-to-date cache and can use it", () => {
  const seen: [number, boolean][] = [];
  const cache: Cache<string, number> = new Cache<string, number>({
    maxWeight: 1,
    onEvict: (key) => {
      seen.push([cache.weight, cache.has(key)]);
    },
  });
  cache.set("a", 1);
  cache.set("b", 2);
  cache.delete("b");
  assert.deepEqual(seen, [[1, false], [0, false]]);
});

test("falsy values are cached", async () => {
  let calls = 0;
  const loader = new Loader(new Cache<string, number>({ maxWeight: 5 }), async () => (calls++, 0));
  await loader.load("a");
  await loader.load("a");
  assert.equal(calls, 1);
  const none = new Loader(new Cache<string, undefined>({ maxWeight: 5 }), async () => void calls++);
  await none.load("a");
  await none.load("a");
  assert.equal(calls, 2);
});

test("failures reach everyone and are not cached", async () => {
  let calls = 0;
  const loader = new Loader(new Cache<string, number>({ maxWeight: 5 }), async () => {
    if (++calls === 1) throw new Error("down");
    return calls;
  });
  const results = await Promise.allSettled([loader.load("a"), loader.load("a")]);
  assert.deepEqual(results.map((r) => r.status), ["rejected", "rejected"]);
  assert.equal(await loader.load("a"), 2);
});

test("a fetch that throws at once can be tried again", async () => {
  let calls = 0;
  const loader = new Loader(new Cache<string, number>({ maxWeight: 5 }), (): Promise<number> => {
    if (++calls === 1) throw new Error("down");
    return Promise.resolve(calls);
  });
  await assert.rejects(async () => loader.load("a"));
  assert.equal(await loader.load("a"), 2);
});

test("invalidate covers a running fetch", async () => {
  const waiting: ((v: string) => void)[] = [];
  const cache = new Cache<string, string>({ maxWeight: 50 });
  const loader = new Loader(cache, () => new Promise<string>((r) => waiting.push(r)));
  const first = loader.load("a");
  loader.invalidate("a");
  const second = loader.load("a");
  const third = loader.load("a");
  assert.equal(waiting.length, 2);
  waiting[1]("new");
  assert.equal(await second, "new");
  waiting[0]("old");
  assert.equal(await first, "old");
  assert.equal(await third, "new");
  assert.equal(await loader.load("a"), "new");
  assert.equal(waiting.length, 2);
});

test("an outdated fetch does not end the sharing of the new one", async () => {
  const waiting: ((v: string) => void)[] = [];
  const loader = new Loader(
    new Cache<string, string>({ maxWeight: 50 }),
    () => new Promise<string>((r) => waiting.push(r)),
  );
  const first = loader.load("a");
  loader.invalidate("a");
  const second = loader.load("a");
  waiting[0]("old");
  assert.equal(await first, "old");
  const third = loader.load("a");
  assert.equal(waiting.length, 2);
  waiting[1]("new");
  assert.deepEqual(await Promise.all([second, third]), ["new", "new"]);
});
