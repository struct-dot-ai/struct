import { getObservationsState } from '../../../global-state.js';
import { byteLength, defineValue, hasOwn, ownData, safe, saved, startTimer } from '../primordials.js';

export const SUPERSEDED = 'install_superseded';
export const INFLATE_BUSY = 'inflate_busy';
export const MAX_COMPRESSED_BYTES = 256 * 1024 * 1024;
export const MAX_DECODED_BYTES = 1024 * 1024 * 1024;

/**
 * Resolves the opaque scope identifier from a descriptor's `scope` object: `scopeId` (preferred)
 * or `tenantId` (fallback). Returns `null` when neither is present, either present field is not a
 * non-empty string, or both are present with different values.
 */
export function resolveScopeId(scope: Record<string, unknown>): string | null {
  const hasScopeId = hasOwn(scope, 'scopeId');
  const hasTenantId = hasOwn(scope, 'tenantId');
  if (!hasScopeId && !hasTenantId) return null;
  if (hasScopeId && hasTenantId) {
    const scopeId = scope.scopeId;
    const tenantId = scope.tenantId;
    if (typeof scopeId !== 'string' || scopeId === '' || typeof tenantId !== 'string' || tenantId === '' || scopeId !== tenantId) {
      return null;
    }
    return scopeId;
  }
  const value = hasScopeId ? scope.scopeId : scope.tenantId;
  return typeof value === 'string' && value !== '' ? value : null;
}

export function finishSteps<T>(steps: Generator<void, T, void>): T {
  for (;;) {
    const step = saved.apply(saved.generatorNext, steps, []) as IteratorResult<void, T>;
    if (step.done) return step.value;
  }
}

export async function inTurns<T>(steps: Generator<void, T, void>, current: () => boolean): Promise<T | typeof SUPERSEDED> {
  let deadline = saved.hrtimeBigint() + 2_000_000n;
  while (current()) {
    const step = saved.apply(saved.generatorNext, steps, []) as IteratorResult<void, T>;
    if (step.done) return step.value;
    if (saved.hrtimeBigint() < deadline) continue;
    await safe(new saved.SafePromise<void>((resolve) => {
      if (saved.immediateUnref === undefined) startTimer(resolve, 0, { unref: true });
      else saved.apply(saved.immediateUnref, saved.setImmediate(resolve), []);
    }));
    deadline = saved.hrtimeBigint() + 2_000_000n;
  }
  return SUPERSEDED;
}

export async function inflate(payload: Uint8Array, size: number): Promise<Buffer | string> {
  if (!saved.numberIsSafeInteger(size) || size < 0) return 'size_mismatch';
  if (size > MAX_DECODED_BYTES || byteLength(payload) > MAX_COMPRESSED_BYTES) return 'payload_too_large';
  const obs = getObservationsState();
  let slot = obs.inflate;
  if (slot === undefined || typeof slot !== 'object' || slot === null || typeof slot.busy !== 'boolean') {
    slot = { busy: false };
    defineValue(obs, 'inflate', slot);
  }
  if (slot.busy) return INFLATE_BUSY;
  return new saved.SafePromise<Buffer | string>((resolve) => {
    slot.busy = true;
    try {
      const chunkSize = saved.min(256 * 1024, saved.max(16 * 1024, size));
      saved.gunzip(payload, { chunkSize, maxOutputLength: size || 1 }, (error, decoded) => {
        try {
          if (error) {
            const code = ownData(error, 'code');
            resolve(code.found && !code.blocked && code.value === 'ERR_BUFFER_TOO_LARGE' ? 'size_mismatch' : 'invalid_payload');
          } else resolve(byteLength(decoded) === size ? decoded : 'size_mismatch');
        } catch {
          resolve('invalid_payload');
        } finally {
          slot.busy = false;
        }
      });
    } catch {
      slot.busy = false;
      resolve('invalid_payload');
    }
  });
}
