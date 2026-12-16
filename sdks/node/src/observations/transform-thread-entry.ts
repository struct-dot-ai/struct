/**
 * The transform thread's entry (see ./transform-thread.ts). It runs the load-time transform for
 * each module the hook posts and reports the result and the transform's diagnostics back, then
 * wakes the hook through the shared signal. It also signals when it exits, so a hook waiting on
 * it falls back at once instead of waiting for its timeout.
 */
import { workerData, type MessagePort } from 'node:worker_threads';

import { loadTransformModule } from './load-local.js';
import type { TransformEvent, ThreadReply, ThreadRequest } from './transform-thread.js';

// Same slots as CHANGES and EXITED in ./transform-thread.ts, which this file doesn't import.
const CHANGES = 0;
const EXITED = 1;

const { port, signal } = workerData as { port: MessagePort; signal: Int32Array };

function wake(): void {
  Atomics.add(signal, CHANGES, 1);
  Atomics.notify(signal, CHANGES);
}

process.on('exit', () => {
  Atomics.store(signal, EXITED, 1);
  wake();
});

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
  try {
    port.postMessage(reply);
  } catch {
    port.postMessage({ id, failed: true } satisfies ThreadReply);
  }
  wake();
});
