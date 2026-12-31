import { reportSuppressed, safe, type InternalLogger } from "./core.js";

/** How a provider call ended. Exactly one of these runs, once. */
export interface AnswerObserver {
  /** The answer, as the package parsed it. */
  parsed(answer: unknown, byHelper?: boolean): void;
  /**
   * Struct won't see the answer: the app took the raw response, at `endTime`, or Struct can't follow
   * the promise.
   */
  unseen(endTime?: number): void;
  failed(err: unknown): void;
  /**
   * A helper of the package took the response to make its own stream from it. Resolves once `observer`
   * will see that stream or its construction error. Left out for a call that isn't streamed.
   */
  streamedByHelper?(props: unknown, observer: Pick<AnswerObserver, "parsed" | "failed">): Promise<void>;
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
  /** The response, unread. Anthropic's message threads and tool runner take it. */
  _responseProps?: Method;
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
  const giveUp = (err: unknown): void => {
    reportSuppressed(err, `${site}.observe_answer`, logger);
    settle((told) => told.unseen());
  };
  const attempt = (fn: () => void): void => {
    try {
      fn();
    } catch (err) {
      giveUp(err);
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
  let helperHasIt = false;
  let latest: ProviderPromise; // what the app holds: `responses.parse()` makes a second promise
  const watch = (promise: ProviderPromise): void => {
    latest = promise;
    const { parse, asResponse, _thenUnwrap: unwrap, _responseProps: take } = promise;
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
      return Reflect.apply(asResponse, this, args);
    });
    if (typeof take === "function" && waiting?.streamedByHelper) {
      replace(promise, "_responseProps", function (this: unknown, ...args) {
        const taken = Reflect.apply(take, this, args) as Promise<unknown>;
        if (asked || !waiting) return taken;
        helperHasIt = true;
        return taken.then(async (props) => {
          await waiting?.streamedByHelper?.(props, {
            parsed: (stream) => settle((told) => told.parsed(stream, true)),
            failed: (err) => settle((told) => told.failed(err)),
          }).catch(giveUp);
          return props;
        });
      });
    }
    if (typeof unwrap !== "function") return;
    replace(promise, "_thenUnwrap", function (this: unknown, transform, ...rest) {
      // The model has answered, even if the app's own parser in `transform` then fails.
      const see: Method = (value, ...more) => {
        settle((told) => told.parsed(value));
        return (transform as Method)(value, ...more);
      };
      const next = Reflect.apply(unwrap, this, [see, ...rest]);
      attempt(() => {
        if (isProviderPromise(next)) watch(next);
      });
      return next;
    });
  };
  const arrived = (): void => {
    if (asked || helperHasIt || !waiting) return;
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
      watch(answer);
      answer.responsePromise.then(
        () => attempt(arrived),
        (err) => settle((told) => told.failed(err))
      );
    } else {
      listen(answer as PromiseLike<unknown>); // an ordinary promise: listening reads nothing
    }
  });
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
