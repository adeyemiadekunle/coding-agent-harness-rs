export type EvictReason = "size" | "expired" | "replaced" | "deleted";

export interface CacheOptions<K, V> {
  maxWeight: number;
  ttlMs?: number;
  weigh?: (value: V) => number;
  now?: () => number;
  onEvict?: (key: K, value: V, reason: EvictReason) => void;
}

interface Entry<V> {
  value: V;
  weight: number;
  expiresAt: number;
}

export class Cache<K, V> {
  private entries = new Map<K, Entry<V>>();
  private total = 0;
  private options: CacheOptions<K, V>;

  constructor(options: CacheOptions<K, V>) {
    this.options = options;
  }

  private now(): number {
    return (this.options.now ?? Date.now)();
  }

  get size(): number {
    return this.entries.size;
  }

  get weight(): number {
    return this.total;
  }

  has(key: K): boolean {
    return this.get(key) !== undefined;
  }

  get(key: K): V | undefined {
    const entry = this.entries.get(key);
    if (!entry) return undefined;
    if (entry.expiresAt < this.now()) {
      this.entries.delete(key);
      return undefined;
    }
    return entry.value;
  }

  set(key: K, value: V): void {
    const weight = this.options.weigh?.(value) ?? 1;
    this.entries.set(key, {
      value,
      weight,
      expiresAt: this.now() + (this.options.ttlMs ?? Infinity),
    });
    this.total += weight;
    while (this.total > this.options.maxWeight) {
      const [oldest, entry] = this.entries.entries().next().value!;
      this.options.onEvict?.(oldest, entry.value, "size");
      this.entries.delete(oldest);
      this.total -= entry.weight;
    }
  }

  delete(key: K): boolean {
    return this.entries.delete(key);
  }
}
