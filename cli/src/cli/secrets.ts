/**
 * The hidden prompt every command uses to ask for a secret in a terminal.
 *
 * Callers decide whether a prompt may be shown (`canPrompt`) and which source of the secret wins;
 * this only asks. The question goes to stderr, so stdout keeps only command data, and what is
 * typed is never shown: `mask` is echoed once per character typed (`'*'`), or nothing at all when
 * it is left out.
 */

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
