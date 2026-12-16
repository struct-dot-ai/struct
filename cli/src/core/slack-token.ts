/**
 * The bot token of the Slack channels that self-hosted mode's `notification-groups create
 * --channel` and `update --add-channel` add.
 *
 * The open-source server posts to Slack with the token each Slack destination holds (its config's
 * `botToken`): it has no Slack connection of its own, and no setting for a token. So the channels a
 * command's flags add carry one, read once: from the file `--slack-bot-token-file` names (`-` for
 * stdin), or else from `STRUCT_CLI_SLACK_BOT_TOKEN` in the CLI's environment, which only the CLI
 * reads. A flag that takes the token itself would leave it in shell history and process lists, so
 * there is none. One command gives every channel it adds the same token; channels with different
 * tokens are a `--file` job. The token is never printed, and the server never returns it.
 */

import type { Command } from 'commander';
import { ApiError } from '../api/errors.js';
import { readTextInput } from '../cli/input.js';
import { CliError, usageError } from '../cli/runtime.js';
import type { SlackChannelOptions } from '../commands/notification-groups.js';
import type { NotificationGroupExtras } from '../observability/register.js';

/** Where the CLI reads the token when no --slack-bot-token-file is given. The server never reads it. */
export const SLACK_BOT_TOKEN_ENV = 'STRUCT_CLI_SLACK_BOT_TOKEN';

const FLAG = '--slack-bot-token-file';
/** A token is a few dozen characters; a file much larger than that holds something else. */
const MAX_TOKEN_FILE_BYTES = 4096;

const fileOf = (options: SlackChannelOptions): string | undefined =>
  (options as { slackBotTokenFile?: string }).slackBotTokenFile;

/** The token for this command's channels: the file's, else the environment's, else none. */
async function token(options: SlackChannelOptions): Promise<string | undefined> {
  const file = fileOf(options);
  if (file === undefined) return process.env[SLACK_BOT_TOKEN_ENV]?.trim() || undefined;
  // A terminal would echo a pasted token and wait for end of input: refuse before reading.
  if (file === '-' && process.stdin.isTTY) {
    throw usageError(
      `Pipe the Slack bot token on stdin, or give ${FLAG} the path of a file that holds it.`,
      'slack_token_invalid'
    );
  }
  const where = file === '-' ? 'stdin' : file;
  const text = (
    await readTextInput(file, {
      maxBytes: MAX_TOKEN_FILE_BYTES,
      tooLarge: () =>
        usageError(
          `${where} is larger than a Slack bot token: give ${FLAG} a file that holds only the token.`,
          'slack_token_invalid'
        ),
    })
  ).trim();
  if (!text) throw usageError(`${where} holds no Slack bot token.`, 'slack_token_invalid');
  if (/\s/.test(text)) {
    throw usageError(
      `${where} holds more than a Slack bot token: give ${FLAG} a file that holds only the token.`,
      'slack_token_invalid'
    );
  }
  return text;
}

/** Whether the server refused a Slack destination for its missing bot token. */
function refusesMissingToken(error: unknown): boolean {
  if (!(error instanceof ApiError) || error.status !== 422 || !Array.isArray(error.detail)) {
    return false;
  }
  return error.detail.some((entry) => {
    const msg = (entry as { msg?: unknown } | null)?.msg;
    return typeof msg === 'string' && /\bbotToken\b/.test(msg) && /Field required/.test(msg);
  });
}

function tokenOption(command: Command, channels: string): void {
  command.option(
    `${FLAG} <path>`,
    `a file holding your Slack app's bot token (xoxb-...), or - for stdin, for the channels ` +
      `${channels} adds; without it, the CLI reads ${SLACK_BOT_TOKEN_ENV} (the server does not)`
  );
}

/** The self-hosted mode's additions to `struct notification-groups`: the Slack bot token. */
export const CORE_GROUPS: NotificationGroupExtras = {
  slack: {
    createFlags: (command) => tokenOption(command, '--channel'),
    updateFlags: (command) => tokenOption(command, '--add-channel'),
    flagged: (options) => fileOf(options) !== undefined,
    check(options, adding) {
      if (fileOf(options) !== undefined && adding === 0) {
        throw usageError(
          `${FLAG} gives the token to the Slack channels this command adds (--channel, ` +
            '--add-channel); add one, or give each channel its botToken with --file.'
        );
      }
    },
    async config(options): Promise<Record<string, string>> {
      const value = await token(options);
      return value === undefined ? {} : { botToken: value };
    },
    explain(error, options) {
      if (!refusesMissingToken(error)) return undefined;
      const refused = error as ApiError;
      const given =
        fileOf(options) !== undefined || Boolean(process.env[SLACK_BOT_TOKEN_ENV]?.trim());
      return new CliError(
        'slack_token_required',
        given
          ? `The server needs a Slack bot token for each Slack channel: ${refused.message}`
          : "Each Slack channel needs your Slack app's bot token (xoxb-...), which the server " +
              `posts with. Give it with ${FLAG} <path> (- for stdin), or set ${SLACK_BOT_TOKEN_ENV} ` +
              "in the CLI's environment (the server does not read it). Nothing was saved.",
        refused.exitCode
      );
    },
  },
};
