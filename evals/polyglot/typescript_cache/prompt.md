The files in `src` hold a cache with a size limit and expiry (`cache.ts`) and a loader that fills it (`loader.ts`). Both have bugs. Make them follow these rules, and keep the exported names and signatures:

1. Entries weigh `weigh(value)`, or 1 without that option. When the total is above `maxWeight`, the least recently used entries are dropped until it is not. Reading with `get` and writing with `set` both count as use; `has` does not.
2. Setting an existing key replaces its value, weight and expiry. A value that is heavier than `maxWeight` on its own is not stored, and the old value for that key is dropped too.
3. An entry expires `ttlMs` after it was set, using the `now` option as the clock. At exactly `ttlMs` it is expired. Expired entries are never returned or counted: `size`, `weight` and `has` leave them out. They are dropped before any entry that has not expired.
4. `undefined` is a valid value: `has` tells it apart from a missing entry.
5. `onEvict(key, value, reason)` is called once for each entry that leaves the cache, with the reason `"size"`, `"expired"`, `"replaced"` or `"deleted"`. The cache is already up to date when it is called, so it can use the cache.
6. `Loader.load(key)` returns the cached value or calls `fetch`. Calls for the same key while a fetch is running share it. Failures are not cached: everyone waiting gets the error and the next call fetches again, also when `fetch` throws instead of returning a promise.
7. `Loader.invalidate(key)` also covers a fetch that is running: those waiting still get its result, but it is not cached, and a `load` after `invalidate` starts a new fetch.

Run the tests with `node --test "test/*.test.ts"`. They cover only part of these rules. Node runs the TypeScript directly, so use only syntax that can be stripped away (no enums or parameter properties), and keep the `.ts` in imports.
