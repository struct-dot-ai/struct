/**
 * `struct agent memory struct-md show|generate|edit`: the workspace's STRUCT.md, the
 * business context every Struct agent reads.
 *
 * - Memories are available to every workspace. Legacy servers can still return
 *   `memories_not_enabled`; keep that compatibility mapping.
 * - Edits are optimistic: the CLI reads the current version first (or uses
 *   `--expected-version`) and Struct refuses a stale one with 409
 *   `memory_version_conflict`. While an agent generates STRUCT.md, edits are
 *   refused with `struct_md_generating`.
 * - `show` prints only the body on stdout, so `show > STRUCT.md` and
 *   `edit --file STRUCT.md` round-trip.
 */

import type { AxiosRequestConfig, AxiosResponse } from 'axios';
import {
  bootstrapStructMdMemoriesStructMdBootstrapPost,
  getMemoryBySlugMemoriesBySlugSlugGet,
  updateMemoryMemoriesMemoryIdPut,
} from '../generated/cloud.js';
import type {
  Memory,
  UpdateMemoryRequest,
} from '../generated/cloud.js';
import { ApiError } from '../api/errors.js';
import { callSetup } from '../api/setup.js';
import { type Credential, resolveCredential } from '../auth/credentials.js';
import { CliError, info, isJsonOutput, result, usageError } from '../cli/runtime.js';
import { readTextInput } from '../cli/input.js';
import { selectedCommand, terminalCommand } from '../config/target.js';

const STRUCT_MD_SLUG = 'struct-md';
const DEFAULT_CHANGE_REASON = 'Updated from the Struct CLI';
const DEFAULT_WAIT_SECONDS = 900;
const DEFAULT_POLL_SECONDS = 5;

const NOT_ENABLED_MESSAGE =
  'Memories are not enabled for this workspace. Contact Struct to turn them on.';

/** Refusals from servers that predate typed memory errors keep the same meaning. */
function mapMemoryError(error: unknown): unknown {
  if (error instanceof ApiError && error.status === 404 && error.code === 'not_found') {
    return new CliError('memories_not_enabled', NOT_ENABLED_MESSAGE);
  }
  if (error instanceof ApiError && error.code === 'memories_not_enabled') {
    return new CliError('memories_not_enabled', NOT_ENABLED_MESSAGE);
  }
  return error;
}

async function memoryCall<T>(
  operation: (options: AxiosRequestConfig) => Promise<AxiosResponse<T>>,
  credential: Credential
): Promise<T> {
  try {
    return await callSetup(operation, credential);
  } catch (error) {
    throw mapMemoryError(error);
  }
}

/** `timeoutMs` caps this request below the normal HTTP timeout (used by `--wait`). */
function getStructMd(credential: Credential, timeoutMs?: number): Promise<Memory> {
  return memoryCall(
    (options) =>
      getMemoryBySlugMemoriesBySlugSlugGet(
        STRUCT_MD_SLUG,
        timeoutMs === undefined
          ? options
          : { ...options, timeout: Math.max(1, Math.min(options.timeout ?? timeoutMs, timeoutMs)) }
      ),
    credential
  );
}

function summary(memory: Memory): string {
  const status = memory.bootstrapStatus ? `, generation ${memory.bootstrapStatus}` : '';
  return `STRUCT.md "${memory.title}" (version ${memory.version}${status})`;
}

export async function structMdShowCommand(): Promise<void> {
  const credential = await resolveCredential();
  const memory = await getStructMd(credential);
  if (!isJsonOutput()) {
    info(summary(memory));
    if (memory.bootstrapStatus === 'failed' && memory.bootstrapError) {
      info(`Generation failed: ${memory.bootstrapError}`);
    }
    if (!memory.body) {
      info(
        memory.canBootstrap
          ? `STRUCT.md is empty. Run \`${selectedCommand()} agent memory struct-md generate\` to have an agent write it.`
          : 'STRUCT.md is empty.'
      );
    }
  }
  if (isJsonOutput()) {
    result(memory);
  } else {
    // The body exactly as stored, so `show > STRUCT.md` round-trips through `edit --file`.
    process.stdout.write(memory.body);
  }
}

export interface StructMdGenerateOptions {
  wait?: boolean;
  timeout?: string;
  interval?: string;
}

function seconds(value: string | undefined, fallback: number, flag: string): number {
  if (value === undefined) return fallback;
  const parsed = Number(value);
  if (!Number.isFinite(parsed) || parsed <= 0) {
    throw usageError(`${flag} must be a positive number of seconds.`);
  }
  return parsed;
}

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

/**
 * `promise`, or `onTimeout()` once `ms` pass. The promise is not cancelled: a renewal it
 * started keeps its renewal record and lock rules (the next command resumes a renewal
 * whose answer this process did not wait for, as after any interruption).
 */
async function within<T>(promise: Promise<T>, ms: number, onTimeout: () => Error): Promise<T> {
  let timer: NodeJS.Timeout | undefined;
  const expired = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(onTimeout()), ms);
  });
  try {
    return await Promise.race([promise, expired]);
  } finally {
    clearTimeout(timer);
  }
}

export async function structMdGenerateCommand(options: StructMdGenerateOptions): Promise<void> {
  const timeoutSeconds = seconds(options.timeout, DEFAULT_WAIT_SECONDS, '--timeout');
  const intervalSeconds = seconds(options.interval, DEFAULT_POLL_SECONDS, '--interval');
  const credential = await resolveCredential();
  let memory: Memory;
  try {
    memory = await memoryCall(bootstrapStructMdMemoriesStructMdBootstrapPost, credential);
    info('Struct started generating STRUCT.md. This takes a few minutes.');
  } catch (error) {
    // Asking again while a generation runs is not an error: follow that run.
    if (!(error instanceof ApiError && error.code === 'struct_md_generating')) {
      throw error;
    }
    memory = await getStructMd(credential);
    if (!memory.bootstrapStatus) {
      // Nothing was ever admitted: the document changed (for example, someone saved a body)
      // while generation was starting. Older servers report that as "generating".
      throw new CliError(
        'struct_md_generation_not_allowed',
        'STRUCT.md changed while generation was starting, so nothing is being generated. ' +
          `Run \`${terminalCommand()} agent memory struct-md show\` to see it.`
      );
    }
    info('STRUCT.md is already being generated.');
  }
  if (!options.wait) {
    result(
      memory,
      `${summary(memory)}. Run \`${selectedCommand()} agent memory struct-md show\` to check on it.`
    );
    return;
  }
  // The whole wait, polls included, fits in --timeout: each poll gets only the time left.
  const deadline = Date.now() + timeoutSeconds * 1000;
  const timedOut = () =>
    new CliError(
      'timeout',
      `STRUCT.md is still being generated after ${timeoutSeconds} seconds. ` +
        `Run \`${terminalCommand()} agent memory struct-md show\` to check on it later.`
    );
  while (memory.bootstrapStatus === 'in_progress') {
    if (Date.now() >= deadline) throw timedOut();
    await sleep(Math.min(intervalSeconds * 1000, deadline - Date.now()));
    const remaining = deadline - Date.now();
    if (remaining <= 0) throw timedOut();
    try {
      // The budget covers the whole poll, including credential preparation (a renewal or
      // a wait for the profile lock), not only the HTTP request.
      memory = await within(getStructMd(credential, remaining), remaining, timedOut);
    } catch (error) {
      if (Date.now() >= deadline) throw timedOut();
      throw error;
    }
    if (Date.now() > deadline) throw timedOut();
  }
  if (memory.bootstrapStatus === 'failed') {
    throw new CliError(
      'struct_md_generation_failed',
      `STRUCT.md generation failed${memory.bootstrapError ? `: ${memory.bootstrapError.replace(/\.+$/, '')}` : ''}. ` +
        `Run \`${terminalCommand()} agent memory struct-md generate\` to try again.`
    );
  }
  if (memory.bootstrapStatus !== 'completed') {
    // For example a Struct admin reset the generation while it ran.
    throw new CliError(
      'struct_md_generation_cancelled',
      `STRUCT.md generation was reset. Run \`${terminalCommand()} agent memory struct-md generate\` to start again.`
    );
  }
  result(memory, `Generated ${summary(memory)}.`);
}

export interface StructMdEditOptions {
  title?: string;
  file?: string;
  reason?: string;
  expectedVersion?: string;
}

export async function structMdEditCommand(options: StructMdEditOptions): Promise<void> {
  if (options.title === undefined && options.file === undefined) {
    throw usageError('Nothing to change. Pass --title and/or --file.');
  }
  let expectedVersion: number | undefined;
  if (options.expectedVersion !== undefined) {
    expectedVersion = Number(options.expectedVersion);
    if (!Number.isInteger(expectedVersion) || expectedVersion < 1) {
      throw usageError('--expected-version must be a positive whole number.');
    }
  }
  const body = options.file === undefined ? undefined : await readTextInput(options.file);
  const credential = await resolveCredential();
  const current = await getStructMd(credential);
  if (current.bootstrapStatus === 'in_progress') {
    throw new CliError(
      'struct_md_generating',
      'STRUCT.md is being generated. Edit it after generation finishes ' +
        `(\`${terminalCommand()} agent memory struct-md generate --wait\` waits for it).`
    );
  }
  const version = expectedVersion ?? current.version;
  const update: UpdateMemoryRequest = {
    expectedVersion: version,
    changeReason: options.reason ?? DEFAULT_CHANGE_REASON,
  };
  if (options.title !== undefined) update.title = options.title;
  if (body !== undefined) update.body = body;
  let saved: Memory;
  try {
    saved = await memoryCall(
      (requestOptions) => updateMemoryMemoriesMemoryIdPut(current.id, update, requestOptions),
      credential
    );
  } catch (error) {
    if (error instanceof ApiError && error.code === 'memory_version_conflict') {
      throw new CliError(
        error.code,
        `STRUCT.md changed after version ${version}. Run \`${terminalCommand()} agent memory struct-md show\`, ` +
          'merge your changes, and try again.'
      );
    }
    throw error;
  }
  result(saved, `Saved ${summary(saved)}.`);
}
