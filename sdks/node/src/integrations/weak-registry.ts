/**
 * An enumerable weak registry that tracks loaded module copies and patched
 * prototypes without preventing garbage collection (e.g. under CommonJS
 * hot-reload loaders). Dead `WeakRef` entries are pruned incrementally by
 * `FinalizationRegistry` using load-time saved intrinsics (so host tampering
 * with `Set.prototype.delete` can never throw an uncaught exception from GC),
 * and also pruned on explicit iteration.
 */
import { getIntegrationsState } from "../global-state.js";

const savedSetDelete = Set.prototype.delete;
const savedApply = Reflect.apply;

export class WeakRegistry<T extends object> {
  private readonly refs = new Set<WeakRef<T>>();
  private seen = new WeakSet<T>();
  private readonly finalizer: FinalizationRegistry<WeakRef<T>> | undefined =
    typeof FinalizationRegistry === "function"
      ? new FinalizationRegistry((ref) => {
          try {
            savedApply(savedSetDelete, this.refs, [ref]);
          } catch {
            /* never throw from a GC finalizer into the host process */
          }
        })
      : undefined;

  add(item: T): void {
    if (this.seen.has(item)) return;
    this.seen.add(item);
    const ref = new WeakRef(item);
    this.refs.add(ref);
    this.finalizer?.register(item, ref, ref);
  }

  values(): T[] {
    const live: T[] = [];
    for (const ref of this.refs) {
      const value = ref.deref();
      if (value === undefined) {
        savedApply(savedSetDelete, this.refs, [ref]);
      } else {
        live.push(value);
      }
    }
    return live;
  }

  hasAny(): boolean {
    for (const ref of this.refs) {
      if (ref.deref() !== undefined) return true;
      savedApply(savedSetDelete, this.refs, [ref]);
    }
    return false;
  }

  get size(): number {
    return this.refs.size;
  }

  clear(): void {
    if (this.finalizer !== undefined) {
      for (const ref of this.refs) {
        try {
          this.finalizer.unregister(ref);
        } catch {
          /* ignore */
        }
      }
    }
    this.refs.clear();
    this.seen = new WeakSet<T>();
  }
}

const fallbackRegistries: Record<string, unknown> = Object.create(null);

/**
 * Returns the process-shared `WeakRegistry` stored under `key` in
 * `globalThis[STRUCT_STATE_KEY].integrations.seenCopies`, creating it once.
 */
export function getSharedRegistry<T extends object>(key: string): WeakRegistry<T> {
  try {
    const integrations = getIntegrationsState();
    const bag = (integrations.seenCopies ??= Object.create(null) as Record<string, unknown>);
    let reg = bag[key] as WeakRegistry<T> | undefined;
    if (!reg || typeof reg.add !== "function" || typeof reg.values !== "function") {
      reg = new WeakRegistry<T>();
      bag[key] = reg;
    }
    return reg;
  } catch {
    let reg = fallbackRegistries[key] as WeakRegistry<T> | undefined;
    if (!reg) {
      reg = new WeakRegistry<T>();
      fallbackRegistries[key] = reg;
    }
    return reg;
  }
}
