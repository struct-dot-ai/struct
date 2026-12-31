/**
 * The transform thread's entry (see ./transform-thread.ts). It runs the load-time transform for
 * each module the hook posts and reports the result and the transform's diagnostics back, then
 * wakes the hook through the shared signal. It also signals when it exits, so a hook waiting on
 * it falls back at once instead of waiting for its timeout. It ends itself when no module comes for
 * a while: the thread that started it may be blocked, and then runs no timer.
 */
import { workerData, type MessagePort } from 'node:worker_threads';

import { loadTransformModule } from './load-local.js';
import type { TransformEvent, ThreadReply, ThreadRequest } from './transform-thread.js';

// Same slots and states as in ./transform-thread.ts, which this file doesn't import.
const CHANGES = 0;
const EXITED = 1;
const STATE = 2;
const IDLE = 1;
const STOPPED = 2;

const { port, signal, idleMs } = workerData as {
  port: MessagePort;
  signal: Int32Array;
  idleMs: number;
};

function wake(): void {
  Atomics.add(signal, CHANGES, 1);
  Atomics.notify(signal, CHANGES);
}

process.on('exit', () => {
  Atomics.store(signal, EXITED, 1);
  wake();
});

// Closing the port ends the thread: nothing else keeps it alive.
const idle = setTimeout(() => {
  if (Atomics.compareExchange(signal, STATE, IDLE, STOPPED) === IDLE) port.close();
}, idleMs);

let loaded: ReturnType<typeof loadTransformModule> | undefined;

port.on('message', ({ id, request }: ThreadRequest) => {
  let reply: ThreadReply;
  try {
    loaded ??= loadTransformModule();
    const events: TransformEvent[] = [];
    const code = loaded.transformLoadedSource(request, {
      unchangedFile: (file, reason, detail) => events.push(['unchanged', file, reason, detail]),
      unguardedModule: (moduleId, file, skipped) =>
        events.push(['unguarded', moduleId, file, [...skipped]]),
    });
    reply = { id, code, events };
  } catch {
    reply = { id, failed: true };
  }
  // Before the reply: with it, the hook may claim the thread for the next module.
  Atomics.store(signal, STATE, IDLE);
  idle.refresh();
  try {
    port.postMessage(reply);
  } catch {
    port.postMessage({ id, failed: true } satisfies ThreadReply);
  }
  wake();
});
