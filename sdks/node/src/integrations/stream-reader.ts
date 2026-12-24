import { runWithStore, type StructContext } from "../context.js";

type Read = (...args: unknown[]) => Promise<IteratorResult<unknown>>;

/** The methods of a stream's reader that `for await` calls. */
export interface ReaderMethods {
  next: Read;
  return?: Read;
  throw?: Read;
}

const METHODS = ["next", "return", "throw"] as const;

/**
 * Lets Struct follow the readers that one call's stream hands out through `open`. `wrap` gets the
 * package's own `next`, `return` and `throw`, and what it returns takes their place on the reader.
 * The app keeps the package's reader, so whatever else that reader offers still works: looping
 * over the rest after a `next()` by hand, `await using`, and anything a newer version adds.
 *
 * If the methods can't be put on the reader, the app gets a stand-in that has them and inherits
 * everything else. A stream may hand out the same reader again (LangChain's stream is its own
 * reader), so the call remembers the ones it changed.
 */
export function followReaders<T>(open: () => T, wrap: (own: ReaderMethods) => ReaderMethods): () => T {
  const followed = new WeakSet<object>();
  return () => {
    const reader = open();
    if (typeof reader !== "object" || reader === null || followed.has(reader)) return reader;
    try {
      const own = {} as ReaderMethods;
      for (const name of METHODS) {
        const method = (reader as Partial<ReaderMethods>)[name];
        if (typeof method === "function") own[name] = (...args) => Reflect.apply(method, reader, args);
      }
      const wrapped = wrap(own);
      const methods: PropertyDescriptorMap = {};
      for (const name of METHODS) {
        if (wrapped[name]) methods[name] = { value: wrapped[name], writable: true, configurable: true };
      }
      if (!putAll(reader, methods)) return Object.create(reader, methods) as T;
      followed.add(reader);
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
