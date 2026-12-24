import { runWithStore, type StructContext } from "../context.js";

type Read = (...args: unknown[]) => Promise<IteratorResult<unknown>>;

/** The methods of a stream's reader that `for await` calls. */
export interface ReaderMethods {
  next: Read;
  return?: Read;
  throw?: Read;
}

const METHODS = ["next", "return", "throw"] as const;

/** What a call put on a reader, and the methods it replaced. */
interface Change {
  call: object;
  put: ReaderMethods;
  own: ReaderMethods;
  order: number;
}

const changes = new WeakMap<object, Change>();
let changesMade = 0;

/**
 * Lets Struct follow the readers that one call's stream hands out through `open`. `wrap` gets the
 * package's own `next`, `return` and `throw`, and what it returns takes their place on the reader.
 * The app keeps the package's reader, so whatever else that reader offers still works: looping
 * over the rest after a `next()` by hand, `await using`, and anything a newer version adds.
 *
 * If the methods can't be put on the reader, or an earlier call already changed it, the app gets a
 * stand-in that has them and inherits everything else. A stand-in goes straight to the package's
 * own methods, so a read passes through one layer, however many calls had the reader before.
 */
export function followReaders<T>(open: () => T, wrap: (own: ReaderMethods) => ReaderMethods): () => T {
  const call = {};
  return () => {
    const madeBefore = changesMade;
    const reader = open();
    if (typeof reader !== "object" || reader === null) return reader;
    const change = changes.get(reader);
    // A stream may hand out the same reader again: LangChain's stream is its own reader.
    if (change?.call === call) return reader;
    // A change made while `open` ran comes from another call that got this same stream. It stays,
    // so that both calls are recorded.
    const earlier = change && change.order <= madeBefore ? change : undefined;
    try {
      const own = {} as ReaderMethods;
      for (const name of METHODS) {
        const method = (reader as Partial<ReaderMethods>)[name];
        if (typeof method !== "function") continue;
        // The package may have given the reader a new method since the earlier call.
        own[name] = method === earlier?.put[name] ? earlier.own[name]! : (...args) => Reflect.apply(method, reader, args);
      }
      const put = wrap(own);
      const methods: PropertyDescriptorMap = {};
      for (const name of METHODS) {
        if (put[name]) methods[name] = { value: put[name], writable: true, configurable: true };
      }
      if (earlier || !putAll(reader, methods)) return Object.create(reader, methods) as T;
      changes.set(reader, { call, put, own, order: ++changesMade });
    } catch {
      // The reader's own methods can't even be looked up: leave it to the app as it is.
    }
    return reader;
  };
}

/** Puts every one of `methods` on `reader`, or leaves it as it was and returns false. */
function putAll(reader: object, methods: PropertyDescriptorMap): boolean {
  try {
    const changeable = Object.keys(methods).every(
      (name) => Object.getOwnPropertyDescriptor(reader, name)?.configurable ?? Object.isExtensible(reader)
    );
    if (changeable) Object.defineProperties(reader, methods);
    return changeable;
  } catch {
    return false;
  }
}

/** Runs every read in `store`, so work the reader does later keeps the context its call had. */
export function readInStore<T>(open: () => T, store: StructContext | undefined): () => T {
  const inStore = (method: Read | undefined): Read | undefined =>
    method && ((...args) => runWithStore(store, () => method(...args)));
  return followReaders(open, (own) => ({
    next: inStore(own.next)!,
    return: inStore(own.return),
    throw: inStore(own.throw),
  }));
}
