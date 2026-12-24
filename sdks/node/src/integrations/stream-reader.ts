import { runWithStore, type StructContext } from "../context.js";
import { getIntegrationsState } from "../global-state.js";

type Read = (...args: unknown[]) => Promise<IteratorResult<unknown>>;

/** The methods of a stream's reader that `for await` calls. */
export interface ReaderMethods {
  next: Read;
  return?: Read;
  throw?: Read;
}

/** Gets a reader's own methods and returns the ones that take their place. */
type Wrap = (own: ReaderMethods) => ReaderMethods;

const METHODS = ["next", "return", "throw"] as const;

/** What a call put on a reader, and the methods it replaced. */
interface Change {
  call: object;
  put: ReaderMethods;
  own: ReaderMethods;
  order: number;
}

/** A call that follows a stream until it `isOver`. */
interface Call {
  wrap: Wrap;
  isOver: () => boolean;
}

/** What Struct put on readers and streams. Every copy of the SDK in the process shares it. */
interface Followed {
  changes: WeakMap<object, Change>;
  changesMade: number;
  /** What each opener Struct put on a stream replaced, and the calls that follow that stream. */
  openers: WeakMap<object, { own: () => AsyncIterator<unknown>; calls: Call[] }>;
}

const ownFollowed: Followed = { changes: new WeakMap(), changesMade: 0, openers: new WeakMap() };

function sharedFollowed(): Followed {
  try {
    const integrations = getIntegrationsState();
    const shared = integrations.followedStreams as Followed | undefined;
    if (shared?.changes instanceof WeakMap && shared.openers instanceof WeakMap) return shared;
    integrations.followedStreams = ownFollowed;
  } catch {
    // The shared state is frozen, so this copy keeps its own.
  }
  return ownFollowed;
}

/**
 * Lets Struct follow the readers that a stream hands out through `open`. `wrap` gets the
 * package's own `next`, `return` and `throw`, and what it returns takes their place on the reader.
 * The app keeps the package's reader, so whatever else that reader offers still works: looping
 * over the rest after a `next()` by hand, `await using`, and anything a newer version adds.
 *
 * If the methods can't be put on the reader, or an earlier call already changed it, the app gets a
 * stand-in that has them and inherits everything else. A stand-in goes straight to the package's
 * own methods, so a read passes through one layer, however many calls had the reader before.
 */
export function followReaders<T>(open: () => T, wrap: Wrap): () => T {
  const call = {};
  return () => {
    const followed = sharedFollowed();
    const madeBefore = followed.changesMade;
    const reader = open();
    if (typeof reader !== "object" || reader === null) return reader;
    const change = followed.changes.get(reader);
    // A stream may hand out the same reader again: LangChain's stream is its own reader.
    if (change?.call === call) return reader;
    // A change made while `open` ran comes from another call, whose stream this one gets its reader
    // from. It stays, so that both calls are recorded.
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
      followed.changes.set(reader, { call, put, own, order: ++followed.changesMade });
    } catch {
      // The reader's own methods can't even be looked up: leave it to the app as it is.
    }
    return reader;
  };
}

/**
 * Lets a call follow every reader the app opens on `stream`. A package may return one stream for
 * several calls. Those that are over come off it, and the others stay, so that each is recorded.
 */
export function followStream(stream: AsyncIterable<unknown>, isOver: () => boolean, wrap: Wrap): void {
  const { openers } = sharedFollowed();
  const open = stream[Symbol.asyncIterator];
  const { own, calls: earlier } = openers.get(open) ?? { own: open.bind(stream), calls: [] };
  const calls = [...earlier.filter((call) => !call.isOver()), { wrap, isOver }];
  // The newest call goes innermost, so that the package reads in its context.
  const opener = followReaders(own, (methods) => calls.reduceRight((inner, call) => call.wrap(inner), methods));
  stream[Symbol.asyncIterator] = opener;
  openers.set(opener, { own, calls });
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
export function inStore(store: StructContext | undefined): Wrap {
  const run = (method: Read | undefined): Read | undefined =>
    method && ((...args) => runWithStore(store, () => method(...args)));
  return (own) => ({ next: run(own.next)!, return: run(own.return), throw: run(own.throw) });
}
