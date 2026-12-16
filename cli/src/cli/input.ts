/**
 * Reading a command's content argument: `--file <path>`, or `--file -` for stdin, as
 * UTF-8 text. Commands check emptiness and length themselves, since the limits differ.
 * Secrets are not read here: they have their own stdin readers that never echo.
 */

import { open } from 'node:fs/promises';
import { TextDecoder } from 'node:util';
import { CliError, usageError } from './runtime.js';

export interface TextInputOptions {
  strictUtf8?: boolean;
  /**
   * Refuse input longer than this many bytes while reading it, before it is all held in
   * memory (an endless pipe included). `tooLarge` is the error.
   */
  maxBytes?: number;
  tooLarge?: () => CliError;
}

/** UTF-8 bytes that can hold `characters` characters: at most four bytes each. */
export const utf8Bytes = (characters: number) => characters * 4;

async function readStdin(maxBytes: number, tooLarge: () => CliError): Promise<Buffer> {
  const chunks: Buffer[] = [];
  let total = 0;
  for await (const chunk of process.stdin) {
    const bytes = typeof chunk === 'string' ? Buffer.from(chunk) : (chunk as Buffer);
    total += bytes.length;
    if (total > maxBytes) {
      // Stop reading: a writer that never closes the pipe must not keep the command running.
      process.stdin.destroy();
      throw tooLarge();
    }
    chunks.push(bytes);
  }
  return Buffer.concat(chunks);
}

async function readFileBounded(
  file: string,
  maxBytes: number,
  tooLarge: () => CliError
): Promise<Buffer> {
  let handle;
  try {
    handle = await open(file, 'r');
  } catch (error) {
    const reason = (error as NodeJS.ErrnoException).code ?? 'unreadable';
    throw usageError(`Cannot read ${file} (${reason}).`, 'file_unreadable');
  }
  try {
    const chunks: Buffer[] = [];
    let total = 0;
    try {
      // Read in pieces rather than by the reported size: a pipe or device has none.
      for (;;) {
        const piece = Buffer.allocUnsafe(Math.min(1 << 16, maxBytes + 1 - total));
        const { bytesRead } = await handle.read(piece, 0, piece.length, null);
        if (bytesRead === 0) break;
        total += bytesRead;
        if (total > maxBytes) throw tooLarge();
        // A short read (a FIFO) would otherwise keep the whole 64 KiB buffer alive.
        chunks.push(bytesRead === piece.length ? piece : Buffer.from(piece.subarray(0, bytesRead)));
      }
    } catch (error) {
      if (error instanceof CliError) throw error;
      const reason = (error as NodeJS.ErrnoException).code ?? 'unreadable';
      throw usageError(`Cannot read ${file} (${reason}).`, 'file_unreadable');
    }
    return Buffer.concat(chunks);
  } finally {
    await handle.close();
  }
}

/**
 * The file's text, or all of stdin for `-`. A file that cannot be read is a usage error
 * (`file_unreadable`) naming the path and the system error code only.
 */
export async function readTextInput(
  file: string,
  { strictUtf8 = false, maxBytes = Infinity, tooLarge }: TextInputOptions = {}
): Promise<string> {
  const refuse = tooLarge ?? (() => usageError('The input is too large.', 'input_too_large'));
  const bytes =
    file === '-'
      ? await readStdin(maxBytes, refuse)
      : await readFileBounded(file, maxBytes, refuse);
  if (!strictUtf8) return bytes.toString('utf8');
  try {
    // Preserve a BOM as input too: only the server compiler decides whether it is valid SIL.
    return new TextDecoder('utf-8', { fatal: true, ignoreBOM: true }).decode(bytes);
  } catch {
    throw usageError('Input must contain valid UTF-8 text.', 'invalid_utf8');
  }
}
