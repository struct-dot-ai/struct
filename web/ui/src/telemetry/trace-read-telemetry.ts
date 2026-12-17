import { isCancelled, trackExplore } from './transport';

type TraceReadType = 'list' | 'next_page' | 'expansion' | 'span_detail';
type Outcome = 'success' | 'failure' | 'cancelled';
type ReadIdentity = { readId: string; readType: TraceReadType };

function emit(
  name: 'explore.trace_read_started' | 'explore.trace_read_outcome',
  properties: ReadIdentity & { outcome?: Outcome; durationMs?: number }
) {
  try {
    trackExplore(name, properties);
  } catch {
    return;
  }
}

export async function observeTraceRead<T extends { result: { kind: string } }>(
  readType: TraceReadType,
  signal: AbortSignal,
  read: () => Promise<T>,
  /** Whether an error means the read was never sent (the page held it): a cancellation. */
  unsent: (error: unknown) => boolean = () => false
): Promise<T> {
  if (signal.aborted || !globalThis.crypto?.randomUUID) {
    return read();
  }

  const identity = { readId: crypto.randomUUID(), readType };
  const started = performance.now();
  let finished = false;
  const finish = (outcome: Outcome) => {
    if (finished) {
      return;
    }
    finished = true;
    emit('explore.trace_read_outcome', {
      ...identity,
      outcome,
      durationMs: Math.round(performance.now() - started),
    });
  };
  const cancel = () => finish('cancelled');
  signal.addEventListener('abort', cancel, { once: true });
  emit('explore.trace_read_started', identity);

  try {
    const result = await read();
    finish(result.result.kind === 'unsupported' ? 'failure' : 'success');
    return result;
  } catch (error) {
    finish(
      unsent(error) ||
        isCancelled(error) ||
        (error instanceof DOMException && error.name === 'AbortError')
        ? 'cancelled'
        : 'failure'
    );
    throw error;
  } finally {
    signal.removeEventListener('abort', cancel);
  }
}
