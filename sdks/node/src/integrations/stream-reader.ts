import { runWithStore, type StructContext } from "../context.js";

type Reader = AsyncIterator<unknown>;

/**
 * What the app gets for a reader that Struct follows: `methods`, and everything else from the
 * reader its AI package made. Looping over the rest after a `next()` by hand and `await using`
 * then work as they do without Struct. The package's reader itself stays as it is, since it may be
 * frozen or serve several calls.
 */
export function standIn(reader: Reader, methods: Required<Reader>): Reader {
  const own: Reader & Partial<AsyncIterable<unknown>> = { ...methods };
  if (Symbol.asyncIterator in reader) {
    // Anthropic's reader returns itself by name, not `this`, once the package's own tracing is on.
    // A loop over the rest would go around the stand-in.
    own[Symbol.asyncIterator] = function (this: Reader) {
      const looped = (reader as AsyncIterableIterator<unknown>)[Symbol.asyncIterator]();
      return looped === reader ? this : looped;
    };
  }
  // Ordinary properties, so that another tracer can replace them and an app can copy them.
  return Object.create(reader, Object.getOwnPropertyDescriptors(own)) as Reader;
}

/** A stand-in for `reader` that reads in `store`, so work it does later keeps its call's context. */
export function readIn(store: StructContext | undefined, reader: Reader): Reader {
  return standIn(reader, {
    next: (...args) => runWithStore(store, () => reader.next(...args)),
    return: (value) =>
      runWithStore(store, () => (reader.return ? reader.return(value) : Promise.resolve({ value, done: true }))),
    throw: (err) => runWithStore(store, () => (reader.throw ? reader.throw(err) : Promise.reject(err))),
  });
}

/**
 * `answer().then(onResult, onError)`, for a reader that may also answer or throw at once, as
 * `for await` allows. The app then gets that at once too.
 */
export function settle<T>(
  answer: () => Promise<T>,
  onResult: (result: T) => T,
  onError: (err: unknown) => never
): Promise<T> {
  let given: any;
  try {
    given = answer();
  } catch (err) {
    onError(err);
  }
  return typeof given?.then === "function" ? given.then(onResult, onError) : (onResult(given) as any);
}

/** A call that follows a stream until it `isOver`. `follow` puts it around a reader of the stream. */
interface Call {
  isOver: () => boolean;
  follow: (reader: Reader) => Reader;
}

type Opener = (() => Reader) & { [FOLLOWED]?: Followed };

/** Kept on the opener Struct puts on a stream, where any copy of the SDK in the process finds it. */
interface Followed {
  opener: Opener;
  /** What opened the stream before any call followed it. */
  own: () => Reader;
  calls: Call[];
}

const FOLLOWED = Symbol.for("@struct-ai/sdk.followedStream/1");

/**
 * Lets a call follow every reader the app opens on `stream`. A package may return one stream for
 * several calls. Those that are over come off it, and the others stay, so that each is recorded.
 */
export function followStream(stream: AsyncIterable<unknown>, isOver: Call["isOver"], follow: Call["follow"]): void {
  const open: Opener = stream[Symbol.asyncIterator];
  const followed = open[FOLLOWED];
  // Another tracer's wrapper around Struct's opener may carry a copy of what is on it.
  const { own, calls } = followed?.opener === open ? followed : { own: open.bind(stream), calls: [] };
  const following = [...calls.filter((call) => !call.isOver()), { isOver, follow }];
  // The newest call goes innermost, so that the package reads in its context.
  const opener: Opener = () => following.reduceRight((reader, call) => call.follow(reader), own());
  opener[FOLLOWED] = { opener, own, calls: following };
  stream[Symbol.asyncIterator] = opener;
}
