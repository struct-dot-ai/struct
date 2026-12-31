/**
 * The hidden prompt every command uses to ask for a secret in a terminal.
 *
 * Callers decide whether a prompt may be shown (`canPrompt`) and which source of the secret wins;
 * this only asks. The question goes to stderr, so stdout keeps only command data, and what is
 * typed is never shown: `mask` is echoed once per character typed (`'*'`), or nothing at all when
 * it is left out.
 */

import { open as openFile } from 'node:fs/promises';
import { usageError } from './runtime.js';

export interface SecretPromptOptions {
  /** Echoed once per character typed; nothing is echoed without it. */
  mask?: string;
  /** For tests: where the answer is read from (default stdin). */
  input?: NodeJS.ReadStream;
  /** For tests: where the question is written (default stderr). */
  output?: NodeJS.WriteStream;
}

/** Ask for a secret named by `label` ("the password", "CURSOR_API_KEY") and return what was typed. */
export async function promptSecret(
  label: string,
  { mask, input = process.stdin, output = process.stderr }: SecretPromptOptions = {}
): Promise<string> {
  const { default: inquirer } = await import('inquirer');
  const ask = inquirer.createPromptModule({ input, output });
  const { value } = await ask<{ value: string }>([
    { type: 'password', name: 'value', message: `${label}:`, mask },
  ]);
  return value;
}

/**
 * A secret piped on stdin. A terminal is refused: what is pasted there is echoed (and it waits for
 * end of input); the hidden prompt is the way to type a secret in a terminal.
 */
export async function readStdin(
  input: NodeJS.ReadableStream & { isTTY?: boolean } = process.stdin
): Promise<string> {
  if (input.isTTY) {
    throw usageError('Pipe the secret on stdin, or omit the stdin flag to use the hidden prompt.');
  }
  const chunks: Buffer[] = [];
  for await (const chunk of input) {
    chunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(String(chunk)));
  }
  // One trailing newline (from `echo` or a file) is not part of the secret.
  return Buffer.concat(chunks)
    .toString('utf8')
    .replace(/\r?\n$/, '');
}

/**
 * The most a value file may hold (a Google Cloud key file is about 2 KB; a kubeconfig with inline
 * certificates a few KB). Exported for tests.
 */
export const SECRET_FILE_LIMIT = 1024 * 1024;

/**
 * At most `limit + 1` bytes of a file (enough to tell it is too large), the handle closed on every
 * exit. Exported for tests.
 */
export async function readAtMost(path: string, limit: number): Promise<Buffer> {
  const handle = await openFile(path, 'r');
  try {
    const buffer = Buffer.alloc(limit + 1);
    let filled = 0;
    while (filled < buffer.length) {
      const { bytesRead } = await handle.read(buffer, filled, buffer.length - filled, null);
      if (bytesRead === 0) break;
      filled += bytesRead;
    }
    return buffer.subarray(0, filled);
  } finally {
    await handle.close();
  }
}

/**
 * A value file's contents (`fileFlag`, `fileEnvVar`, `--field-file`). Errors name the flag or variable,
 * never the path or the contents (a mistyped path can be a pasted secret).
 */
export async function readSecretFile(
  path: string,
  source: string,
  read: (path: string) => Promise<Buffer> = (file) => readAtMost(file, SECRET_FILE_LIMIT)
): Promise<string> {
  let bytes: Buffer;
  try {
    bytes = await read(path);
  } catch {
    throw usageError(
      `Could not read the file named by ${source}. Check the path.`,
      'file_unreadable'
    );
  }
  if (bytes.length > SECRET_FILE_LIMIT) {
    throw usageError(`The file named by ${source} is larger than 1 MB.`, 'file_too_large');
  }
  return bytes.toString('utf8');
}
