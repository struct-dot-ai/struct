import { safe, type InternalLogger } from "./core.js";

/** How a provider call ended. Exactly one of these runs, once. */
export interface AnswerObserver {
  /** The answer, as the package parsed it. */
  parsed(answer: unknown): void;
  /** The call worked, but only the app sees the answer: it took the raw response, at `endTime`. */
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
 */
export function observeAnswer(
  answer: unknown,
  observer: AnswerObserver,
  site: string,
  logger: InternalLogger
): void {
  const guard = (fn: () => void): void => safe(fn, `${site}.observe_answer`, logger);
  let settled = false;
  // Once only: a custom promise may call back twice, or call back and then throw.
  const settle = (tell: () => void): void => {
    if (settled) return;
    settled = true;
    guard(tell);
  };
  // Rejections stop here. The app's own promise still rejects, so none goes unhandled.
  const listen = (promise: PromiseLike<unknown>): void => {
    promise.then(
      (value) => settle(() => observer.parsed(value)),
      (err) => settle(() => observer.failed(err))
    );
  };

  let asked = false; // for the parsed answer, by the app or by Struct
  let rawTaken = false;
  let latest: ProviderPromise; // what the app holds: `responses.parse()` makes a second promise
  const watch = (promise: ProviderPromise): void => {
    latest = promise;
    const { parse, asResponse, _thenUnwrap: unwrap } = promise;
    replace(promise, "parse", function (this: unknown, ...args) {
      const parsed = Reflect.apply(parse, this, args) as PromiseLike<unknown>;
      if (!asked) {
        asked = true;
        guard(() => listen(parsed));
      }
      return parsed;
    });
    replace(promise, "asResponse", function (this: unknown, ...args) {
      rawTaken = true;
      return Reflect.apply(asResponse, this, args);
    });
    if (typeof unwrap !== "function") return;
    replace(promise, "_thenUnwrap", function (this: unknown, transform, ...rest) {
      // The model has answered, even if the app's own parser in `transform` then fails.
      const see: Method = (value, ...more) => {
        settle(() => observer.parsed(value));
        return (transform as Method)(value, ...more);
      };
      const next = Reflect.apply(unwrap, this, [see, ...rest]);
      guard(() => {
        if (isProviderPromise(next)) watch(next);
      });
      return next;
    });
  };
  const arrived = (): void => {
    if (asked) return;
    if (!rawTaken) {
      latest.parse();
      return;
    }
    // An app that checks the headers and then awaits the same call has asked by the next tick.
    const arrivedAt = performance.now();
    process.nextTick(() => {
      if (!asked) settle(() => observer.unseen(arrivedAt));
    });
  };

  try {
    if (typeof (answer as Partial<PromiseLike<unknown>> | undefined)?.then !== "function") {
      settle(() => observer.parsed(answer)); // a synchronous or mocked call
    } else if (isProviderPromise(answer)) {
      watch(answer);
      answer.responsePromise.then(
        () => guard(arrived),
        (err) => settle(() => observer.failed(err))
      );
    } else {
      listen(answer as PromiseLike<unknown>); // an ordinary promise: listening reads nothing
    }
  } catch {
    // A hostile promise. The call already went out: close the record and leave the promise alone.
    settle(() => observer.unseen());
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

function replace(promise: ProviderPromise, method: string, value: Method): void {
  Object.defineProperty(promise, method, { value, configurable: true, writable: true });
}
