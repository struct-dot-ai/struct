/**
 * How an `async` function's ending is worked out.
 *
 * The guard sits inside the async body, so a throw (before or after an `await`) and a returned
 * plain value are already final when the guard's `finally` reports them. What needs care is a
 * returned value the implicit promise will adopt:
 *
 * - a plain native promise gets its ending from its settlement, through a reaction attached with
 *   the saved built-in `then` that runs no custom `then` or species code;
 * - an object with no `then` anywhere on its chain is the final value;
 * - anything else (a Proxy, a subclass such as OpenAI's `APIPromise`, a custom species, a `then`
 *   getter, a non-native thenable) ends as `return` with the value `blocked_read`.
 *
 * Outstanding reactions count against a per-process cap kept on `globalThis`, so it survives the
 * runtime stopping and starting again: a promise that never settles keeps its place until the
 * process ends, and Struct's retained state levels off at the cap. A reaction keeps only numbers:
 * the runtime epoch, the core's token and the handle numbers it withheld.
 */
import { getObservationsState } from '../../global-state.js';
import { defineValue, hasOwn, isObjectLike, prototypeOf, saved } from './primordials.js';

export const Ending = {
  /** Report the value as the return value now. */
  Final: 0,
  /** Report `return` with `blocked_read` now. */
  Blocked: 1,
  /** A plain native promise: report from its settlement. */
  Promise: 2,
} as const;
export type Ending = (typeof Ending)[keyof typeof Ending];

/** The most reactions outstanding in one process. Proposed; qualification may tune it. */
export const MAX_OUTSTANDING_REACTIONS = 4096;

/** How deep a prototype chain is walked looking for `then`. Deeper is treated as a thenable. */
const MAX_CHAIN = 64;

interface ReactionCount {
  outstanding: number;
  /** Async endings reported as `blocked_read` because the cap was full. */
  capped: number;
}

/** The process-wide reaction count, shared by every copy of the SDK in the process. */
export function reactions(): ReactionCount {
  const obs = getObservationsState();
  const current = obs.reactions;
  if (current !== undefined && typeof current.outstanding === 'number') return current;
  const fresh: ReactionCount = { outstanding: 0, capped: 0 };
  defineValue(obs, 'reactions', fresh);
  return fresh;
}

const SPECIES = Symbol.species;

/** Whether the built-ins adoption uses are still the ones saved at startup. */
function promiseBuiltinsIntact(): boolean {
  const then = saved.getOwnPropertyDescriptor(saved.promisePrototype, 'then');
  if (then === undefined || !hasOwn(then, 'value') || then.value !== saved.promiseThen) return false;
  const ctor = saved.getOwnPropertyDescriptor(saved.promisePrototype, 'constructor');
  if (ctor === undefined || !hasOwn(ctor, 'value') || ctor.value !== saved.Promise) return false;
  const species = saved.getOwnPropertyDescriptor(saved.Promise, SPECIES);
  return species !== undefined && saved.promiseSpecies !== undefined && hasOwn(species, 'get') && species.get === saved.promiseSpecies;
}

/** Whether `value` is a native promise that adoption can follow with built-ins only. */
export function isPlainPromise(value: unknown): value is Promise<unknown> {
  if (!isObjectLike(value) || saved.isProxy(value)) return false;
  if (!saved.isPromise(value)) return false;
  if (prototypeOf(value) !== saved.promisePrototype) return false;
  try {
    if (saved.getOwnPropertyDescriptor(value, 'then') !== undefined) return false;
    if (saved.getOwnPropertyDescriptor(value, 'constructor') !== undefined) return false;
  } catch {
    return false;
  }
  return promiseBuiltinsIntact();
}

/** Whether `value` could be a thenable, read only through descriptors: true when unsure. */
function mayBeThenable(value: object): boolean {
  let current: object | null | undefined = value;
  for (let depth = 0; current !== null; depth++) {
    if (current === undefined || depth >= MAX_CHAIN || saved.isProxy(current)) return true;
    let then: PropertyDescriptor | undefined;
    try {
      then = saved.getOwnPropertyDescriptor(current, 'then');
    } catch {
      return true;
    }
    if (then !== undefined) {
      // Adoption calls a callable `then`; a data `then` that isn't a function is ignored.
      return !hasOwn(then, 'value') || typeof then.value === 'function';
    }
    current = prototypeOf(current);
  }
  return false;
}

/** How a value an `async` function returned ends the call. */
export function classifyAsyncReturn(value: unknown): Ending {
  if (!isObjectLike(value)) return Ending.Final;
  if (saved.isProxy(value)) return Ending.Blocked;
  if (saved.isPromise(value)) return isPlainPromise(value) ? Ending.Promise : Ending.Blocked;
  return mayBeThenable(value) ? Ending.Blocked : Ending.Final;
}

/**
 * Attaches `onFulfilled` and `onRejected` to a plain promise with the saved built-in `then`, if
 * the cap has room. Returns false, attaching nothing, when it is full. The derived promise always
 * fulfills (the handlers never throw), so it never adds an unhandled rejection.
 */
export function attachReaction(
  promise: Promise<unknown>,
  onFulfilled: (value: unknown) => void,
  onRejected: (reason: unknown) => void
): boolean {
  const count = reactions();
  if (count.outstanding >= MAX_OUTSTANDING_REACTIONS) {
    count.capped++;
    return false;
  }
  count.outstanding++;
  let settled = false;
  const settle = (): boolean => {
    if (settled) return false;
    settled = true;
    count.outstanding = count.outstanding > 0 ? count.outstanding - 1 : 0;
    return true;
  };
  try {
    saved.apply(saved.promiseThen, promise, [
      (value: unknown) => {
        if (!settle()) return;
        try {
          onFulfilled(value);
        } catch {
          // Contained: a reaction never rejects its derived promise.
        }
      },
      (reason: unknown) => {
        if (!settle()) return;
        try {
          onRejected(reason);
        } catch {
          // Contained, as above.
        }
      },
    ]);
  } catch {
    settle();
    return false;
  }
  return true;
}
