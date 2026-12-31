/**
 * The load hook's transform thread: a worker thread that runs the load-time transform, and so
 * Babel, for the app's first-party modules. The app's own thread never loads Babel, and its heap
 * never holds Babel's parse trees. Babel work there at startup makes V8 much more likely to keep
 * dead request objects alive later under load.
 *
 * The hook stays synchronous: it posts one module, then blocks on a shared counter
 * (`Atomics.wait`) and takes the reply with `receiveMessageOnPort`. The thread:
 * - starts on the first module to transform, with no `execArgv` and no `NODE_OPTIONS`, so no
 *   preload (ours or the app's) runs in it;
 * - never keeps the process alive (`unref`) and ends itself after a short idle, even while the
 *   app's thread is blocked; the next module starts a new one;
 * - is given up for the rest of the process when it can't start, dies, sends a bad reply or
 *   doesn't answer in time. `transform()` then returns null and the hook transforms in its
 *   own thread, with the same output. Nothing is thrown or logged.
 */
import { existsSync } from 'node:fs';
import { MessageChannel, Worker, receiveMessageOnPort, type MessagePort } from 'node:worker_threads';

import { TRANSFORM_THREAD_ENTRY } from './load-local.js';
import type { LoadTransformRequest } from './load-transform.js';
import type { SkippedFunction } from './transform/transform.js';
import type { FailureReason } from './transform/unchanged-files.js';

/** How long a thread with no work lives. */
export const TRANSFORM_THREAD_IDLE_MS = 2_000;
/** How long the hook waits after posting a request, including a new thread's async startup. */
export const TRANSFORM_THREAD_TIMEOUT_MS = 10_000;

/** Slots of the shared signal. The thread adds to CHANGES after each reply and when it exits. */
const CHANGES = 0;
const EXITED = 1;
/**
 * WORKING from before the hook posts a module until the thread's reply, then IDLE. An idle thread
 * is either claimed for the next module or sets STOPPED and ends: whichever changes IDLE first.
 */
const STATE = 2;
const WORKING = 0;
const IDLE = 1;
const STOPPED = 2;

/** A diagnostic the transform reported, in order, for the hook to record in the app's thread. */
export type TransformEvent =
  | [kind: 'unchanged', file: string, reason: FailureReason, detail: string | undefined]
  | [kind: 'unguarded', id: string, file: string, skipped: SkippedFunction[]];

export interface TransformReply {
  code: string | null;
  events: TransformEvent[];
}

export interface ThreadRequest {
  id: number;
  request: LoadTransformRequest;
}

export type ThreadReply = ({ id: number } & TransformReply) | { id: number; failed: true };

export interface TransformThreadOptions {
  /** The thread's entry file. Default: the built `transform-thread-entry.js`. */
  entry?: string;
  idleMs?: number;
  timeoutMs?: number;
}

export interface TransformThread {
  /** The thread's result for one module, or null when the caller must transform it itself. */
  transform(request: LoadTransformRequest): TransformReply | null;
}

interface Running {
  worker: Worker;
  port: MessagePort;
  signal: Int32Array;
}

const ignore = (): void => {};

// A monotonic clock, saved before app code runs: the wait must end on time even when the wall
// clock moves or an app replaces Date.now.
const monotonic = performance.now.bind(performance);

function isReply(value: unknown, id: number): value is { id: number } & TransformReply {
  if (!value || typeof value !== 'object') return false;
  const reply = value as Partial<{ id: number } & TransformReply>;
  return (
    reply.id === id &&
    (reply.code === null || typeof reply.code === 'string') &&
    Array.isArray(reply.events)
  );
}

export function createTransformThread(options: TransformThreadOptions = {}): TransformThread {
  const entry = options.entry ?? TRANSFORM_THREAD_ENTRY;
  const idleMs = options.idleMs ?? TRANSFORM_THREAD_IDLE_MS;
  const timeoutMs = options.timeoutMs ?? TRANSFORM_THREAD_TIMEOUT_MS;
  let running: Running | null = null;
  let unavailable = false;
  let sequence = 0;

  function stop(thread: Running): void {
    if (running === thread) running = null;
    // Each step on its own, so one that throws can't leave the worker running.
    try {
      thread.port.close();
    } catch {
      // Terminating the worker closes its end too.
    }
    try {
      thread.worker.terminate().then(ignore, ignore);
    } catch {
      // Nothing more can be done; the worker is unref'd and can't keep the process alive.
    }
  }

  function giveUp(thread: Running | null): null {
    unavailable = true;
    if (thread !== null) stop(thread);
    return null;
  }

  function start(): Running {
    // Don't wait for a thread whose entry file is missing.
    if (!existsSync(entry)) throw new Error('The transform thread entry is missing.');
    const { port1, port2 } = new MessageChannel();
    const signal = new Int32Array(new SharedArrayBuffer(3 * Int32Array.BYTES_PER_ELEMENT));
    // execArgv: [] drops command-line preloads; NODE_OPTIONS preloads would still run in a
    // worker, so the thread gets the environment without it.
    const env: Record<string, string | undefined> = { ...process.env };
    delete env.NODE_OPTIONS;
    let worker: Worker;
    try {
      worker = new Worker(entry, {
        name: 'struct-observations-transform',
        execArgv: [],
        env,
        workerData: { port: port2, signal, idleMs },
        transferList: [port2],
      });
    } catch (error) {
      port1.close();
      throw error;
    }
    const thread: Running = { worker, port: port1, signal };
    running = thread;
    // Without an 'error' listener a thread's failure would be thrown in the app.
    worker.on('error', () => {
      if (running === thread) giveUp(thread);
    });
    worker.on('exit', () => {
      if (running !== thread) return;
      if (Atomics.load(signal, STATE) === STOPPED) stop(thread);
      else giveUp(thread);
    });
    worker.unref();
    port1.unref();
    return thread;
  }

  function transform(request: LoadTransformRequest): TransformReply | null {
    if (unavailable) return null;
    let thread = running;
    try {
      if (
        thread !== null &&
        Atomics.compareExchange(thread.signal, STATE, IDLE, WORKING) === STOPPED
      ) {
        stop(thread);
        thread = null;
      }
      if (thread !== null && Atomics.load(thread.signal, EXITED) !== 0) return giveUp(thread);
      thread ??= start();
      const id = ++sequence;
      let seen = Atomics.load(thread.signal, CHANGES);
      thread.port.postMessage({ id, request } satisfies ThreadRequest);
      const deadline = monotonic() + timeoutMs;
      for (;;) {
        const received = receiveMessageOnPort(thread.port);
        if (received !== undefined) {
          const reply = received.message as unknown;
          if (reply && typeof reply === 'object' && (reply as { id?: unknown }).id !== id) continue;
          if (!isReply(reply, id)) return giveUp(thread);
          return { code: reply.code, events: reply.events };
        }
        if (Atomics.load(thread.signal, EXITED) !== 0) return giveUp(thread);
        const left = deadline - monotonic();
        if (left <= 0) return giveUp(thread);
        Atomics.wait(thread.signal, CHANGES, seen, left);
        seen = Atomics.load(thread.signal, CHANGES);
      }
    } catch {
      return giveUp(thread ?? running);
    }
  }

  return { transform };
}
