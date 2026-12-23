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

  get size(): number {
    this.dropExpired();
    return this.entries.size;
  }

  get weight(): number {
    this.dropExpired();
    return this.total;
  }

  has(key: K): boolean {
    this.dropExpired();
    return this.entries.has(key);
  }

  get(key: K): V | undefined {
    this.dropExpired();
    const entry = this.entries.get(key);
    if (!entry) return undefined;
    this.entries.delete(key);
    this.entries.set(key, entry);
    return entry.value;
  }

  set(key: K, value: V): void {
    this.dropExpired();
    const weight = this.options.weigh?.(value) ?? 1;
    const gone: [K, V, EvictReason][] = [];
    this.remove(key, "replaced", gone);
    if (weight <= this.options.maxWeight) {
      const expiresAt = this.now() + (this.options.ttlMs ?? Infinity);
      this.entries.set(key, { value, weight, expiresAt });
      this.total += weight;
      for (const oldest of [...this.entries.keys()]) {
        if (this.total <= this.options.maxWeight) break;
        this.remove(oldest, "size", gone);
      }
    }
    this.report(gone);
  }

  delete(key: K): boolean {
    this.dropExpired();
    const gone: [K, V, EvictReason][] = [];
    this.remove(key, "deleted", gone);
    this.report(gone);
    return gone.length > 0;
  }

  private now(): number {
    return (this.options.now ?? Date.now)();
  }

  private dropExpired(): void {
    const now = this.now();
    const gone: [K, V, EvictReason][] = [];
    for (const [key, entry] of [...this.entries]) {
      if (entry.expiresAt <= now) this.remove(key, "expired", gone);
    }
    this.report(gone);
  }

  private remove(key: K, reason: EvictReason, gone: [K, V, EvictReason][]): void {
    const entry = this.entries.get(key);
    if (!entry) return;
    this.entries.delete(key);
    this.total -= entry.weight;
    gone.push([key, entry.value, reason]);
  }

  private report(gone: [K, V, EvictReason][]): void {
    for (const [key, value, reason] of gone) this.options.onEvict?.(key, value, reason);
  }
}
