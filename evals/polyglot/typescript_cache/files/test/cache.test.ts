import assert from "node:assert/strict";
import { test } from "node:test";
import { Cache } from "../src/cache.ts";
import { Loader } from "../src/loader.ts";

test("drops the least recently used entry", () => {
  const cache = new Cache<string, number>({ maxWeight: 2 });
  cache.set("a", 1);
  cache.set("b", 2);
  cache.get("a");
  cache.set("c", 3);
  assert.equal(cache.get("a"), 1);
  assert.equal(cache.get("b"), undefined);
});

test("replacing a value does not count it twice", () => {
  const cache = new Cache<string, number>({ maxWeight: 2 });
  cache.set("a", 1);
  cache.set("a", 2);
  assert.equal(cache.weight, 1);
});

test("shares a running fetch", async () => {
  let calls = 0;
  const loader = new Loader(new Cache<string, number>({ maxWeight: 5 }), async () => ++calls);
  assert.deepEqual(await Promise.all([loader.load("a"), loader.load("a")]), [1, 1]);
});
