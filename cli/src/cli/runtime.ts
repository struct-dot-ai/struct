/**
 * Agent-first conventions shared by every command: output streams, JSON mode,
 * exit codes, and prompt rules.
 *
 * - stdout carries only command data. With --json it carries JSON Lines: one
 *   compact JSON document per line. The last line is always the final document:
 *   the result, or {"error":{"code","message"}} on failure. Only commands that
 *   wait for a person (login, `orgs switch` starting a login, `connect <app>` for the
 *   browser connects) print earlier lines, each {"status":"waiting_for_human",...}: login's
 *   carry `method` (browser or device), connect's carry `provider`, `sessionId` and, for a
 *   choice to make in the browser, `step`. `telemetry query --all` prints its rows first, one JSON
 *   object per line, then its final document. Every other command prints exactly one document.
 * - stderr carries progress, notices, and plain-text errors.
 */

import chalk from 'chalk';

export const ExitCode = {
  Success: 0,
  Error: 1,
  Usage: 2,
  // A person must check a value Struct read before it is trusted (an SSH bastion's host key): the
  // error carries it (`sshHostKeyFingerprint`); run again with it once checked.
  CheckRequired: 3,
  AuthRequired: 4,
} as const;

export type ExitCodeValue = (typeof ExitCode)[keyof typeof ExitCode];

export class CliError extends Error {
  /** `details`: extra fields for the `--json` error document, next to code and message. */
  constructor(
    readonly code: string,
    message: string,
    readonly exitCode: ExitCodeValue = ExitCode.Error,
    readonly details: Record<string, unknown> = {}
  ) {
    super(message);
    this.name = 'CliError';
  }
}

export function usageError(message: string, code = 'usage_error'): CliError {
  return new CliError(code, message, ExitCode.Usage);
}

export function authRequiredError(message: string): CliError {
  return new CliError('auth_required', message, ExitCode.AuthRequired);
}

let jsonOutput = false;

export function setJsonOutput(enabled: boolean): void {
  jsonOutput = enabled;
}

export function isJsonOutput(): boolean {
  return jsonOutput;
}

/** Progress and notices for people. Never stdout, so data stays parseable. */
export function info(message = ''): void {
  console.error(message);
}

/** Print a command result: `data` as one JSON line with --json, otherwise `text` (if any). */
export function result(data: unknown, text?: string): void {
  if (jsonOutput) {
    console.log(JSON.stringify(data));
  } else if (text !== undefined) {
    console.log(text);
  }
}

/**
 * Like `result`, for a server's JSON text: with --json it prints `json` unchanged on one line,
 * so numbers a JavaScript parser would change (1.0, -0.0, integers beyond 2^53) keep their text.
 */
export function resultJson(json: string, text?: string): void {
  if (jsonOutput) {
    // A JSON string can't hold a raw line break, so these are whitespace between tokens.
    console.log(json.replace(/[\r\n]+/g, ''));
  } else if (text !== undefined) {
    console.log(text);
  }
}

/**
 * With --json, print a `waiting_for_human` line before the command starts
 * waiting, so an agent can pass the link on. The final result follows later.
 */
export function waitingEvent(data: Record<string, unknown>): void {
  if (jsonOutput) {
    console.log(JSON.stringify({ status: 'waiting_for_human', ...data }));
  }
}

/**
 * Arguments the CLI passes to an MCP client's command line: fixed words and the
 * validated MCP URL. Nothing in them is special to a shell or to cmd.exe.
 */
export const PLAIN_ARGUMENT = /^[A-Za-z0-9_.:/@[\]-]+$/;

/** Quote a value for a copy-pasteable shell command. */
export function shellArg(value: string): string {
  return /^[\w@%+=:,./-]+$/.test(value) ? value : `'${value.replace(/'/g, `'\\''`)}'`;
}

/**
 * Text from Struct or another service on one terminal line: control characters and line or
 * paragraph separators become spaces, so a name or detail cannot fake other output.
 */
export function plainText(text: string): string {
  return text.replace(/[\p{Cc}\u2028\u2029]+/gu, ' ');
}

/** Report an error in the selected format and return its exit code. */
export function reportError(error: unknown): ExitCodeValue {
  const cliError =
    error instanceof CliError
      ? error
      : new CliError('error', error instanceof Error ? error.message : String(error));
  if (jsonOutput) {
    console.log(
      JSON.stringify({
        error: { ...cliError.details, code: cliError.code, message: cliError.message },
      })
    );
  } else {
    console.error(chalk.red(`Error: ${cliError.message}`));
  }
  return cliError.exitCode;
}

/** STRUCT_PROMPT_DISABLED turns off every interactive step, including browser approval. */
export function promptsDisabled(env: NodeJS.ProcessEnv = process.env): boolean {
  const value = env.STRUCT_PROMPT_DISABLED?.trim().toLowerCase();
  return Boolean(value) && value !== '0' && value !== 'false';
}

/** Terminal prompts need a person on both stdin and stdout. */
export function canPrompt(): boolean {
  return !promptsDisabled() && Boolean(process.stdin.isTTY) && Boolean(process.stdout.isTTY);
}

/**
 * Ask a yes/no question on stderr. Without a terminal, fail fast with a usage
 * error that tells the caller how to proceed instead of waiting for input.
 */
export async function confirm(question: string, withoutTerminal: string): Promise<boolean> {
  if (!canPrompt()) {
    throw usageError(
      `Cannot ask "${question}" without an interactive terminal. ${withoutTerminal}`,
      'prompt_required'
    );
  }
  const { default: inquirer } = await import('inquirer');
  const prompt = inquirer.createPromptModule({ output: process.stderr });
  const { answer } = await prompt<{ answer: boolean }>([
    { type: 'confirm', name: 'answer', message: question, default: false },
  ]);
  return answer;
}

/** Browser approval waits for a person, so STRUCT_PROMPT_DISABLED refuses it up front. */
export function requireBrowserApproval(command: string): void {
  if (promptsDisabled()) {
    throw authRequiredError(
      `Struct needs browser approval. Run \`${command}\` with STRUCT_PROMPT_DISABLED unset.`
    );
  }
}
