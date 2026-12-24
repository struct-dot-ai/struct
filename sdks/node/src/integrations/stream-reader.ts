import { runWithStore, type StructContext } from "../context.js";

type Read = (...args: unknown[]) => Promise<IteratorResult<unknown>>;

/** The methods of a stream's reader that `for await` calls. */
export interface ReaderMethods {
  next: Read;
  return?: Read;
  throw?: Read;
}

const METHODS = ["next", "return", "throw"] as const;
const followed = new WeakSet<object>();

/**
 * Lets Struct follow a stream: `wrap` gets the package's own `next`, `return` and `throw`, and
 * what it returns takes their place on the reader. The app keeps the package's reader itself,
 * never a stand-in for it, so whatever else that reader offers still works: looping over the rest
 * after a `next()` by hand, `await using`, and anything a newer version adds.
 *
 * A package may hand out the same reader more than once (LangChain's stream is its own reader):
 * it is wrapped once. A reader that can't be changed is returned as it is, after `onSkipped`.
 */
export function followReader<T>(reader: T, wrap: (own: ReaderMethods) => ReaderMethods, onSkipped?: () => void): T {
  if (typeof reader !== "object" || reader === null || followed.has(reader)) return reader;
  try {
    followed.add(reader);
    const target = reader as unknown as Partial<ReaderMethods>;
    const own = {} as ReaderMethods;
    for (const name of METHODS) {
      const method = target[name];
      if (typeof method === "function") own[name] = (...args) => Reflect.apply(method, reader, args);
    }
    const wrapped = wrap(own);
    for (const name of METHODS) {
      if (wrapped[name] === undefined) continue;
      Object.defineProperty(reader, name, { value: wrapped[name], writable: true, configurable: true });
    }
  } catch {
    onSkipped?.();
  }
  return reader;
}

/** Runs every read in `store`, so work the reader does later keeps the context its call had. */
export function readInStore<T>(reader: T, store: StructContext | undefined, onSkipped?: () => void): T {
  const inStore = (method: Read | undefined): Read | undefined =>
    method && ((...args) => runWithStore(store, () => method(...args)));
  return followReader(
    reader,
    (own) => ({ next: inStore(own.next)!, return: inStore(own.return), throw: inStore(own.throw) }),
    onSkipped
  );
}
