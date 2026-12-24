import { safe, type InternalLogger } from "./core.js";

/** How a model call ended. Exactly one of these runs, once. */
export interface AnswerObserver {
  /** The app asked the package for the parsed answer and gets this same value. */
  parsed(answer: unknown, endTime?: number): void;
  /** Only the app can see the answer: it took the raw response, or never asked for anything. */
  unseen(endTime?: number): void;
  failed(err: unknown): void;
}

/** What Struct uses of the promise `@anthropic-ai/sdk` and `openai` return. */
interface ProviderPromise extends PromiseLike<unknown> {
  asResponse?: unknown;
  /** Settles when the headers arrive or the request fails. The body is still unread. */
  responsePromise?: PromiseLike<unknown>;
  _thenUnwrap?: unknown;
}

interface Call {
  /** Cleared once told, so a promise the app keeps doesn't keep the span too. */
  observer: AnswerObserver | undefined;
  site: string;
  logger: InternalLogger;
  /** `performance.now()` when the headers arrived. */
  arrivedAt?: number;
  /** `performance.now()` when the app first asked for the parsed answer. */
  askedAt?: number;
  rawTaken?: boolean;
}

/** The methods that make the package read the body and parse it. */
const PARSING_METHODS = ["then", "catch", "finally", "parse", "withResponse"] as const;

/** Calls whose response arrived before the app asked for the parsed answer. */
const waiting = new Set<Call>();

/** Records a waiting call once the app has dropped its promise and can't ask any more. */
const dropped =
  typeof FinalizationRegistry === "function" ? new FinalizationRegistry<Call>(recordUnseen) : undefined;

/**
 * Tell `observer` how a provider call ended, and leave its response to the app.
 *
 * Anthropic's and OpenAI's promises read the response body the first time anything asks for the
 * parsed answer, and a body can be read only once. If Struct asked first, `.asResponse()` would
 * give the app a response it can no longer read, and OpenAI's `responses.parse()`, which reads the
 * body itself, would fail. So Struct asks only when the app does, and sees what the app gets. It
 * doesn't call `.asResponse()` either: newer packages take that call to mean the app has the
 * response, and stop retrying a body that fails to arrive.
 *
 * An end time is passed when the app came for the answer after it had arrived, so the time it sat
 * waiting isn't counted as the model's.
 */
export function observeAnswer(
  answer: unknown,
  observer: AnswerObserver,
  site: string,
  logger: InternalLogger
): void {
  const call: Call = { observer, site: `${site}.observe_answer`, logger };
  try {
    const promise = answer as ProviderPromise | null | undefined;
    if (typeof promise?.then !== "function") {
      seen(call, answer); // a synchronous or mocked call
    } else if (typeof promise.asResponse !== "function") {
      listen(call, promise, promise.then); // an ordinary promise: listening reads nothing
    } else {
      hook(call, promise);
      promise.responsePromise?.then(
        () => safe(() => arrived(call, promise), call.site, logger),
        (err) => settle(call, (o) => o.failed(err))
      );
    }
  } catch {
    // A hostile promise. The call already went out: close the record and leave the promise alone.
    settle(call, (o) => o.unseen());
  }
}

/**
 * Record waiting calls now, so that `struct.flush()` and `struct.shutdown()` don't miss them. A
 * flush records only those whose raw response the app took, as it may still ask for the others.
 */
export function recordWaiting(rawOnly: boolean): void {
  for (const call of waiting) if (call.rawTaken || !rawOnly) recordUnseen(call);
}

/** Record a call without its answer, unless the app has asked for it: Struct then sees it too. */
function recordUnseen(call: Call): void {
  if (call.askedAt === undefined) settle(call, (o) => o.unseen(call.arrivedAt));
}

/** Tell the observer once: a custom promise may call back twice, or call back and then throw. */
function settle(call: Call, tell: (observer: AnswerObserver) => void): void {
  const { observer } = call;
  call.observer = undefined;
  waiting.delete(call);
  if (observer) safe(() => tell(observer), call.site, call.logger);
}

function seen(call: Call, answer: unknown): void {
  settle(call, (o) => {
    const { arrivedAt, askedAt } = call;
    const askedLate = arrivedAt !== undefined && askedAt !== undefined && askedAt > arrivedAt;
    o.parsed(answer, askedLate ? performance.now() - (askedAt - arrivedAt) : undefined);
  });
}

/** Rejections stop here. The app's own promise still rejects, so none goes unhandled. */
function listen(call: Call, promise: ProviderPromise, then: ProviderPromise["then"]): void {
  Reflect.apply(then, promise, [
    (answer: unknown) => seen(call, answer),
    (err: unknown) => settle(call, (o) => o.failed(err)),
  ]);
}

function arrived(call: Call, promise: ProviderPromise): void {
  call.arrivedAt = performance.now();
  if (call.askedAt !== undefined) return;
  waiting.add(call);
  if (call.rawTaken) recordRaw(call);
  else dropped?.register(promise, call);
}

/**
 * Record a call whose raw response the app took, once the app's current turn is over. An app that
 * looks at the headers and then awaits the same call has asked for the parsed answer by then.
 */
function recordRaw(call: Call): void {
  process.nextTick(recordUnseen, call);
}

/** Learn what the app asks this one promise for. Every method still does exactly what it did. */
function hook(call: Call, promise: ProviderPromise): void {
  const { then, _thenUnwrap: unwrap } = promise;
  let listening = false;
  const onParse = (): void => {
    call.askedAt ??= performance.now();
    if (listening) return;
    listening = true;
    listen(call, promise, then);
  };
  for (const method of PARSING_METHODS) runBefore(call, promise, method, onParse);
  runBefore(call, promise, "asResponse", () => {
    call.rawTaken = true;
    if (call.arrivedAt !== undefined) recordRaw(call);
  });

  // `responses.parse()` calls this on the promise `create()` returned. The new promise reads the
  // body for itself and hands the answer to `transform`.
  if (typeof unwrap !== "function") return;
  replace(promise, "_thenUnwrap", function (this: unknown, transform: (...args: unknown[]) => unknown) {
    const next = Reflect.apply(unwrap, this, [
      (...args: unknown[]) => {
        seen(call, args[0]);
        return transform(...args);
      },
    ]);
    safe(() => hook(call, next), call.site, call.logger);
    return next;
  });
}

function runBefore(call: Call, promise: ProviderPromise, method: string, before: () => void): void {
  const original = (promise as unknown as Record<string, unknown>)[method];
  if (typeof original !== "function") return;
  replace(promise, method, function (this: unknown, ...args: unknown[]) {
    safe(before, call.site, call.logger);
    return Reflect.apply(original, this, args);
  });
}

function replace(promise: ProviderPromise, method: string, value: Function): void {
  Object.defineProperty(promise, method, { value, configurable: true, writable: true });
}
