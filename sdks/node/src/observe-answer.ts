import { setImmediate } from "node:timers";

import { reportSuppressed, safe, type InternalLogger } from "./core.js";
import { getGlobalState } from "./global-state.js";

/** How a provider call ended. Exactly one of these runs, once. */
export interface AnswerObserver {
  /** The answer, as the package parsed it. */
  parsed(answer: unknown): void;
  /**
   * Struct won't see the answer: the app took the raw response, at `endTime`, or Struct can't follow
   * the promise.
   */
  unseen(endTime?: number): void;
  failed(err: unknown): void;
}

type Method = (...args: unknown[]) => unknown;

/** What Struct uses of the promise `@anthropic-ai/sdk` and `openai` return. */
interface ProviderPromise extends PromiseLike<unknown> {
  /** Reads the body and parses it, once. `await`, `.withResponse()` and the others call it. */
  parse: Method;
  asResponse: Method;
  /** Settles when the headers arrive or the request fails. The body is still unread. */
  responsePromise: PromiseLike<unknown>;
  /** Makes another promise for the same response. OpenAI's `responses.parse()` returns that one. */
  _thenUnwrap?: Method;
}

/** Methods that some versions of the packages put on the promise itself, and not on its class. */
const OWN_METHODS = new Set(["parseResponse", "asResponse", "withResponse", "_thenUnwrap"]);

/**
 * Tell `observer` how a provider call ended, and leave a raw response to the app.
 *
 * Anthropic's and OpenAI's promises read the response body when something first asks for the parsed
 * answer, and a body can be read only once. So Struct waits for the headers and then looks at what
 * the app has done. If it has asked for the answer, Struct sees the same one. If it has only called
 * `.asResponse()`, Struct leaves the body alone. If it has asked for nothing yet, Struct asks, so
 * that a call the app awaits late or never uses is still recorded in full.
 *
 * Struct never calls `.asResponse()` itself: newer packages take that to mean the app has the
 * response, and stop retrying a body that was cut off.
 *
 * Node reports a failed call that nobody handles, and by default that stops the app. Struct's own
 * handler hides such a failure from Node, so Struct then warns about it. `call` is what the app's
 * developer knows the call as; without it, Struct doesn't warn.
 */
export function observeAnswer(
  answer: unknown,
  observer: AnswerObserver,
  site: string,
  logger: InternalLogger,
  call?: string
): void {
  // Cleared once the call has ended: the app may keep the promise, and the methods replaced below
  // would keep the finished record in memory with it.
  let waiting: AnswerObserver | undefined = observer;
  // Once only: a custom promise may call back twice, or call back and then throw.
  const settle = (tell: (observer: AnswerObserver) => void): void => {
    const told = waiting;
    if (!told) return;
    waiting = undefined;
    safe(() => tell(told), `${site}.observe_answer`, logger);
  };
  // Struct's own part can fail on a custom promise. The call already went out: close the record, and
  // from then on leave the promise alone.
  const attempt = (fn: () => void): void => {
    try {
      fn();
    } catch (err) {
      reportSuppressed(err, `${site}.observe_answer`, logger);
      settle((told) => told.unseen());
    }
  };
  // Rejections stop here. The app's own promise still rejects, so none goes unhandled.
  const listen = (promise: PromiseLike<unknown>): void => {
    promise.then(
      (value) => settle((told) => told.parsed(value)),
      (err) => settle((told) => told.failed(err))
    );
  };

  let asked = false; // for the parsed answer, by the app or by Struct
  let rawTaken = false;
  // Whether anyone but Struct has the promise of the request, and so gets its failure.
  let taken = false;
  const take = (): void => void (taken = true);
  let latest: ProviderPromise; // what the app holds: `responses.parse()` makes a second promise
  const watch = (promise: ProviderPromise): void => {
    latest = promise;
    const { responsePromise, parse, asResponse, _thenUnwrap: unwrap } = promise;
    const isUnknown = ([key, value]: [string, unknown]) => typeof value === "function" && !OWN_METHODS.has(key);
    if (Object.entries(promise).some(isUnknown)) take();
    Object.defineProperty(promise, "responsePromise", {
      configurable: true,
      get: () => (take(), responsePromise),
      set: (value) => replace(promise, "responsePromise", value),
    });
    replace(promise, "parse", function (this: unknown, ...args) {
      if (asked || !waiting) return Reflect.apply(parse, this, args);
      asked = true; // even if `parse` throws, so that Struct doesn't ask again
      let parsed: unknown;
      try {
        parsed = Reflect.apply(parse, this, args);
      } catch (err) {
        settle((told) => told.unseen());
        throw err;
      }
      attempt(() => listen(parsed as PromiseLike<unknown>));
      return parsed;
    });
    replace(promise, "asResponse", function (this: unknown, ...args) {
      rawTaken = true;
      take();
      return Reflect.apply(asResponse, this, args);
    });
    if (typeof unwrap !== "function") return;
    replace(promise, "_thenUnwrap", function (this: unknown, transform, ...rest) {
      // The model has answered, even if the app's own parser in `transform` then fails.
      const see: Method = (value, ...more) => {
        settle((told) => told.parsed(value));
        return (transform as Method)(value, ...more);
      };
      const before = taken;
      const next = Reflect.apply(unwrap, this, [see, ...rest]);
      attempt(() => {
        if (!isProviderPromise(next)) return take();
        taken = before; // the package has only passed it on to `next`
        call = call?.replace("create()", "parse()");
        watch(next);
      });
      return next;
    });
  };
  const arrived = (): void => {
    if (asked || !waiting) return;
    if (!rawTaken) {
      latest.parse();
      return;
    }
    // An app that checks the headers and then awaits the same call has asked by the next tick.
    const arrivedAt = performance.now();
    process.nextTick(() => {
      if (!asked) settle((told) => told.unseen(arrivedAt));
    });
  };

  attempt(() => {
    if (typeof (answer as Partial<PromiseLike<unknown>> | undefined)?.then !== "function") {
      settle((told) => told.parsed(answer)); // a synchronous or mocked call
    } else if (isProviderPromise(answer)) {
      const { responsePromise } = answer;
      watch(answer);
      responsePromise.then(
        () => attempt(arrived),
        (err) => {
          settle((told) => told.failed(err));
          // Like Node, look only once the app's own code has had its turn.
          setImmediate(() => taken || warnUnhandled(call, err, CATCH_IT, logger));
        }
      );
    } else {
      listen(answer as PromiseLike<unknown>); // an ordinary promise: listening reads nothing
    }
  });
}

const CATCH_IT = "Add a catch() to the call, or wait for calls that run at the same time with Promise.all().";

/**
 * Warn about a failure that nothing handled and Struct hides from Node, once in a process for each
 * kind of `call`. The provider's message can repeat what a user typed, so it stays out.
 */
export function warnUnhandled(call: string | undefined, err: unknown, advice: string, logger: InternalLogger): void {
  try {
    const warned = (getGlobalState().unhandledCallsLogged ??= new Set());
    if (!call || warned.has(call)) return;
    warned.add(call);
    const kind = err instanceof Error ? err.constructor.name : typeof err;
    const status = (err as { status?: unknown } | undefined)?.status;
    logger.warn(
      `${call} failed (${typeof status === "number" ? `${kind}, HTTP ${status}` : kind}), and nothing was handling the failure when it happened. ` +
        `A later version of Struct will pass such failures on to Node, which by default stops the app. ${advice} ` +
        "Struct prints this once for each kind of call."
    );
  } catch {
    // The app's console can throw, and that must not reach the call.
  }
}

function isProviderPromise(value: unknown): value is ProviderPromise {
  const promise = value as Partial<ProviderPromise> | null | undefined;
  return (
    typeof promise?.parse === "function" &&
    typeof promise.asResponse === "function" &&
    typeof promise.responsePromise?.then === "function"
  );
}

function replace(promise: ProviderPromise, property: string, value: Method | PromiseLike<unknown>): void {
  Object.defineProperty(promise, property, { value, configurable: true, writable: true });
}
