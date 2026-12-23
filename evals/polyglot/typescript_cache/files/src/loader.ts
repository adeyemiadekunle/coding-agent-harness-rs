import { Cache } from "./cache.ts";

export class Loader<K, V> {
  private cache: Cache<K, V>;
  private fetch: (key: K) => Promise<V>;

  constructor(cache: Cache<K, V>, fetch: (key: K) => Promise<V>) {
    this.cache = cache;
    this.fetch = fetch;
  }

  async load(key: K): Promise<V> {
    const cached = this.cache.get(key);
    if (cached) return cached;
    const value = await this.fetch(key);
    this.cache.set(key, value);
    return value;
  }

  invalidate(key: K): void {
    this.cache.delete(key);
  }
}
