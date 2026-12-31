import { types } from "node:util";

import { runWithStore, type StructContext } from "../context.js";
import { defaultInternalLogger, safe } from "../core.js";

type Reader = AsyncIterator<unknown>;

/**
 * What the app gets for a reader that Struct follows: the methods that `methodsFor` makes for it, and
 * everything else from the reader its AI package made. Looping over the rest after a `next()` by hand
 * and `await using` then work as they do without Struct. The package's reader itself stays as it is,
 * since it may be frozen or serve several calls.
 */
export function standIn(reader: Reader, methodsFor: (reader: Reader) => Required<Reader>): Reader {
  if (Object(reader) !== reader) throw new TypeError("The stream gave no reader");
  const own: Reader & Partial<AsyncIterable<unknown>> = methodsFor(reader);
  let loops = false;
  try {
    loops = typeof (reader as Partial<AsyncIterable<unknown>>)[Symbol.asyncIterator] === "function";
  } catch {
    // The stand-in inherits it, so the app gets that error where it does without Struct.
  }
  if (loops) {
    own[Symbol.asyncIterator] = function (this: Reader) {
      let rest: Reader = (reader as AsyncIterableIterator<unknown>)[Symbol.asyncIterator]();
      // Anthropic's reader returns itself by name, not `this`, once the package's own tracing is on.
      // A loop over the rest would go around the stand-in.
      if (rest === reader) return this;
      // Another reader for the rest, which gets a stand-in too.
      safe(() => (rest = standIn(rest, methodsFor)), "stream.follow", defaultInternalLogger);
      return rest;
    };
  }
  // Ordinary properties, so that another tracer can replace them and an app can copy them.
  return Object.create(reader, Object.getOwnPropertyDescriptors(own)) as Reader;
}

/**
 * A stand-in for the reader `opened` that reads in `store`, so work it does later keeps its call's
 * context, and tells `over` once the reader has ended.
 */
export function readIn(store: StructContext | undefined, opened: Reader, over?: () => void): Reader {
  const run = (name: string, step: () => Promise<any>) => {
    const inStore = () => runWithStore(store, step);
    return over ? untilOver(name, inStore, over) : inStore();
  };
  return standIn(opened, (reader) => ({
    next: (...args) => run("next", () => reader.next(...args)),
    return: (value) =>
      run("return", () => (reader.return ? reader.return(value) : Promise.resolve({ value, done: true }))),
    throw: (err) => run("throw", () => (reader.throw ? reader.throw(err) : Promise.reject(err))),
  }));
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
  let then: any;
  try {
    then = given?.then;
  } catch (err) {
    // An answer that can't be asked is a failed one, as for `await`.
    then = () => {
      throw err;
    };
  }
  try {
    if (typeof then !== "function") return onResult(given) as any;
    // A package's promise may offer more than a plain one, and so does what this gives.
    if (types.isPromise(given) && then === Promise.prototype.then) return Reflect.apply(then, given, [onResult, onError]);
    // Any other then() may let an error crash the app, so it gets functions that never throw. If it
    // throws after it has answered, that answer counts, as for `await`.
    let threw = true;
    const settled = new Promise<T>((...settlers) => {
      Reflect.apply(then, given, settlers);
      threw = false;
    }).then(onResult, onError);
    if (types.isPromise(given) && !threw) return settled;
    // The rest isn't a promise, or its then() fails. The app gets a stand-in for it that passes on
    // what Struct was told, since a then() may work only once. The stand-in isn't a promise either:
    // Node reports an error in one that the app never awaits.
    settled.catch(() => undefined);
    const own = { then: settled.then.bind(settled), catch: settled.catch.bind(settled), finally: settled.finally.bind(settled) };
    return Object.create(given, Object.getOwnPropertyDescriptors(own));
  } catch (err) {
    try {
      onError(err);
    } catch {
      // Struct's own code failed, or a plain promise did. The app gets what the package gave.
    }
    return given;
  }
}

/**
 * Answers as `step` does, which runs a stream's method `name`, and tells `over` if that ended the
 * stream: the last read, a read that failed, and any `return()` or `throw()`.
 */
function untilOver<T>(name: string, step: () => Promise<T>, over: () => void): Promise<T> {
  const tell = (ended: () => boolean) =>
    safe(() => void (ended() && over()), "stream.over", defaultInternalLogger);
  return settle(
    step,
    (result) => {
      tell(() => name !== "next" || (result as any)?.done);
      return result;
    },
    (err) => {
      tell(() => true);
      throw err;
    }
  );
}

const FOLLOWED = Symbol.for("@struct-ai/sdk.followedStream/1");

/** What Struct's function `current` stands for, and its calls. Anything else has no record, or one that can't be used. */
function recordOf(current: any): { own: any; calls: Set<any> } | undefined {
  try {
    const { self, own, calls } = current[FOLLOWED] ?? {};
    // Another tracer's wrapper around Struct's function may carry a copy of what is on it.
    if (self === current && typeof own === "function" && types.isSet(calls)) return { own, calls };
  } catch {
    // Struct's own can always be read.
  }
  return undefined;
}

/** The calls in `calls` now, oldest first. That set may come from elsewhere, so Struct uses only native methods on it. */
function callsIn<C>(calls: Set<C>): C[] {
  const now: C[] = [];
  const read = () => Set.prototype.forEach.call(calls, (call) => now.push(call));
  safe(read, "stream.calls", defaultInternalLogger);
  return now;
}

/**
 * Puts Struct's function in place of `target[name]`, for `call` and those that joined before it, and
 * returns what takes `call` off again. A package may return one stream for several calls. Each is
 * followed, and a finished one isn't kept. The function carries what it stands for and its calls,
 * where any copy of the SDK finds them.
 *
 * `make` gets the package's own method and the calls. Another tracer may keep what it returns, so
 * that must not hold a call.
 */
function follow<C extends object>(target: any, name: PropertyKey, call: C, make: (own: any, calls: Set<C>) => any): () => void {
  const current = target[name];
  if (typeof current !== "function") return () => undefined;
  const { own, calls } = recordOf(current) ?? { own: current, calls: new Set<C>() };
  const self = make(own, calls);
  self[FOLLOWED] = { self, own, calls };
  // Takes the place of Struct's last function, so that they don't pile up. A property the target
  // already has keeps its other settings. A new one is hidden, like the method the target inherits.
  const settings = Object.hasOwn(target, name) ? {} : { configurable: true };
  Object.defineProperty(target, name, { value: self, writable: true, ...settings });
  Set.prototype.add.call(calls, call);
  // Only the target keeps its calls. An abort signal or an open run may outlive it.
  const weakCalls = new WeakRef(calls);
  const weakCall = new WeakRef(call);
  return () => {
    const joined = weakCalls.deref();
    if (joined) Set.prototype.delete.call(joined, weakCall.deref());
  };
}

/** A call that follows the readers of a stream until its record ends. */
interface Call {
  /** Puts the call around a reader that the app opens. That reader then ends it. */
  follow: (reader: Reader) => Reader;
  /** Ends a call that got no reader: opening failed with `err`, or Struct can't follow what the app got. */
  end: (err?: unknown) => void;
  /** Whether the app has a reader that the call follows. */
  followed?: boolean;
}

/** Opens `stream` as `own` does, and puts the `calls` it has by then around the reader. */
function openerFor(stream: AsyncIterable<unknown>, own: () => Reader, calls: Set<Call>): () => Reader {
  // The newest call goes innermost, so that the package reads in its context.
  const each = (step: (call: Call) => void) => {
    for (const call of callsIn(calls).reverse()) safe(() => step(call), "stream.follow", defaultInternalLogger);
  };
  const endUnfollowed = (err?: unknown) => each((call) => call.followed || call.end(err));
  return () => {
    let reader: Reader;
    try {
      reader = Reflect.apply(own, stream, []);
    } catch (err) {
      endUnfollowed(err);
      throw err;
    }
    each((call) => {
      const followed = call.follow(reader);
      if (typeof followed.next !== "function") throw new TypeError("follow() returned no reader");
      reader = followed;
      call.followed = true;
    });
    endUnfollowed();
    return reader;
  };
}

/** Lets `call` follow every reader that `stream[opener]()` gives the app, and returns what takes it off again. */
export function followStream(stream: AsyncIterable<unknown>, call: Call, opener: PropertyKey = Symbol.asyncIterator): () => void {
  return follow<Call>(stream, opener, call, (own, calls) => openerFor(stream, own, calls));
}

/** What a call does around one method of a stream that is its own reader, or of the generator behind it. */
interface MethodCall {
  /** What the method runs in, if the call sets that. */
  store?: StructContext;
  /** The app called the method. */
  before?: () => void;
  /** The method ended the stream. */
  over: () => void;
}

/**
 * Runs `own`, a method `name`, for its `calls`. When two of them use one stream at the same time,
 * nobody can tell whose read it is: it runs in the newest call's context, and the end is for both.
 */
function methodFor(name: string, own: (...args: unknown[]) => Promise<unknown>, calls: Set<MethodCall>) {
  return function (this: unknown, ...args: unknown[]) {
    // Not one that joins while the method runs. Its own reads are still to come.
    const now = callsIn(calls);
    if (now.length === 0) return Reflect.apply(own, this, args);
    const each = (step: (call: MethodCall) => void) => {
      for (const call of now) safe(() => step(call), "stream.method", defaultInternalLogger);
    };
    let store: StructContext | undefined;
    each((call) => {
      store = call.store;
      call.before?.();
    });
    const run = () => Reflect.apply(own, this, args);
    return untilOver(name, () => (store ? runWithStore(store, run) : run()), () => each((call) => call.over()));
  };
}

/** Lets `call` follow a method of `target`, if it has that, and returns what takes it off again. */
export function followMethod(target: object, name: "next" | "return" | "throw", call: MethodCall): () => void {
  return follow<MethodCall>(target, name, call, (own, calls) => methodFor(name, own, calls));
}
