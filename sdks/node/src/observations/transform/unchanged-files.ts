/**
 * A small, bounded, per-process list of files the transform failed on, for the
 * Observations runtime to turn into health records later.
 *
 * It lives on a `globalThis` symbol so every copy of the SDK in one process (an
 * ESM and a CommonJS copy, or two installed versions) shares one list. It holds
 * only failures, plus files that use the guard's reserved `__struct_obs_` prefix
 * or bind a global the guard header reads (an app would not expect those to be
 * unobservable): files skipped on purpose
 * (node_modules, tests, sloppy mode, ...)
 * are not recorded. It is per process: a build worker's list stays in that worker.
 */
import { getObservationsState } from '../../global-state.js';
import type { UnchangedReason } from './transform.js';

/** At most this many files are kept; later failures only count as `dropped`. */
export const UNCHANGED_FILES_LIMIT = 100;

/** Each detail is cut to this many UTF-16 code units. */
export const DETAIL_LIMIT = 300;

export type FailureReason =
  | Extract<
      UnchangedReason,
      | 'parse_error'
      | 'transform_error'
      | 'source_map_error'
      | 'reserved_identifier'
      | 'shadowed_global'
    >
  | 'loader_error';

export interface UnchangedFile {
  file: string;
  reason: FailureReason;
  detail?: string;
}

interface Registry {
  files: UnchangedFile[];
  dropped: number;
}

const FAILURES: ReadonlySet<string> = new Set([
  'parse_error',
  'transform_error',
  'source_map_error',
  'reserved_identifier',
  'shadowed_global',
  'loader_error',
]);

export function isFailureReason(reason: string): reason is FailureReason {
  return FAILURES.has(reason);
}

function registry(): Registry {
  const obs = getObservationsState();
  const current = obs.unchangedFiles as Partial<Registry> | undefined;
  if (current && Array.isArray(current.files) && typeof current.dropped === 'number') {
    return current as Registry;
  }
  const fresh: Registry = { files: [], dropped: 0 };
  obs.unchangedFiles = fresh;
  return fresh;
}

/** Records one failure. A file already recorded with the same reason is not added again. */
export function recordUnchangedFile(file: string, reason: FailureReason, detail?: string): void {
  try {
    const list = registry();
    if (list.files.some((entry) => entry.file === file && entry.reason === reason)) return;
    if (list.files.length >= UNCHANGED_FILES_LIMIT) {
      list.dropped++;
      return;
    }
    const entry: UnchangedFile = { file, reason };
    if (detail) entry.detail = detail.slice(0, DETAIL_LIMIT);
    list.files.push(entry);
  } catch {
    // Recording is best effort and must never affect a build or a module load.
  }
}

const defineProperty = Object.defineProperty;

/**
 * A copy of the recorded failures and how many were dropped past the limit. The runtime reads it
 * on every tick and flush, so it copies by index into own properties: no `map`, iterator or
 * `Array.prototype` setter an app replaced runs.
 */
export function unchangedFiles(): { files: UnchangedFile[]; dropped: number } {
  const list = registry();
  const files: UnchangedFile[] = [];
  for (let i = 0; i < list.files.length; i++) {
    defineProperty(files, i, { __proto__: null, value: { ...list.files[i] }, writable: true, enumerable: true, configurable: true } as PropertyDescriptor);
  }
  return { files, dropped: list.dropped };
}

export function clearUnchangedFiles(): void {
  const list = registry();
  list.files.length = 0;
  list.dropped = 0;
}
