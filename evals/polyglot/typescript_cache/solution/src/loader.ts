import { Cache } from "./cache.ts";

export class Loader<K, V> {
  private cache: Cache<K, V>;
  private fetch: (key: K) => Promise<V>;
  private running = new Map<K, Promise<V>>();

  constructor(cache: Cache<K, V>, fetch: (key: K) => Promise<V>) {
    this.cache = cache;
    this.fetch = fetch;
  }

  async load(key: K): Promise<V> {
    if (this.cache.has(key)) return this.cache.get(key) as V;
    const shared = this.running.get(key);
    if (shared) return shared;
    const fetching: Promise<V> = this.fetch(key).then(
      (value) => {
        if (this.finish(key, fetching)) this.cache.set(key, value);
        return value;
      },
      (error) => {
        this.finish(key, fetching);
        throw error;
      },
    );
    this.running.set(key, fetching);
    return fetching;
  }

  invalidate(key: K): void {
    this.running.delete(key);
    this.cache.delete(key);
  }

  /** Whether the fetch was still wanted. */
  private finish(key: K, fetching: Promise<V>): boolean {
    if (this.running.get(key) !== fetching) return false;
    this.running.delete(key);
    return true;
  }
}
