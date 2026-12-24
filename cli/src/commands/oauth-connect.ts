/**
 * `struct connect <app>`: connect a browser-OAuth app, including Notion MCP.
 *
 * A thin layer over connect sessions (`POST /api/connect-sessions`, polled with
 * `GET /api/connect-sessions/{id}`). The CLI prints the link first (with --json a
 * `{"status":"waiting_for_human","url":…}` line), opens a browser when it can, and
 * waits. The person signs in to Struct as the user this CLI is logged in as, approves
 * the app on the provider's page, and the result comes back here. Struct checks the
 * browser, the user, the workspace and the role; the CLI never sees a provider token.
 */

import chalk from 'chalk';
import type { Command } from 'commander';
import {
  createConnectSessionConnectSessionsPost,
  getConnectSessionConnectSessionsSessionIdGet,
} from '../generated/cloud.js';
import type {
  ConnectSession,
  ConnectProvider,
} from '../generated/cloud.js';
import { callSetup } from '../api/setup.js';
import { openBrowser } from '../auth/oauth-flow.js';
import { type Credential, resolveCredential } from '../auth/credentials.js';
import { MIN_REQUEST_MS, pollUntil } from '../cli/poll.js';
import {
  CliError,
  info,
  isJsonOutput,
  result,
  shellArg,
  usageError,
  waitingEvent,
} from '../cli/runtime.js';
import { isRepository, parseTimeoutSeconds } from '../cli/validation.js';
import { selectedCommand, terminalCommand } from '../config/target.js';
import { TIMEOUTS } from '../constants.js';
import { headlessReason } from './login.js';
import { setGitHubRepository } from './oauth-apps.js';
import { readNotionSettings } from './notion.js';

export const OAUTH_CONNECT_PROVIDERS = [
  'github',
  'slack',
  'sentry',
  'pagerduty',
  'linear',
  'jira',
  'asana',
  'notion',
] as const;
export type OAuthConnectProvider = (typeof OAUTH_CONNECT_PROVIDERS)[number];

const NAMES: Record<OAuthConnectProvider, string> = {
  github: 'GitHub',
  slack: 'Slack',
  sentry: 'Sentry',
  pagerduty: 'PagerDuty',
  linear: 'Linear',
  jira: 'Jira',
  asana: 'Asana',
  notion: 'Notion',
};

/** The flag that picks one of several orgs, sites or workspaces, per provider. */
const OPTION_FLAGS: Partial<
  Record<OAuthConnectProvider, { flag: string; key: OptionKey; what: string }>
> = {
  github: {
    flag: '--org',
    key: 'org',
    what: 'GitHub account or organization the Struct app is installed on',
  },
  sentry: { flag: '--org', key: 'org', what: 'Sentry organization (slug or name)' },
  jira: { flag: '--site', key: 'site', what: 'Jira site (name or URL, e.g. acme.atlassian.net)' },
  asana: { flag: '--workspace', key: 'workspace', what: 'Asana workspace (name)' },
};
type OptionKey = 'org' | 'site' | 'workspace';

const FINAL = new Set(['connected', 'already_connected', 'failed', 'expired', 'cancelled']);
const DEFAULT_TIMEOUT_SECONDS = 600;

export interface OAuthConnectOptions {
  reauth?: boolean;
  org?: string;
  site?: string;
  workspace?: string;
  repo?: string;
  /** false with --no-browser */
  browser?: boolean;
  timeout?: string;
}

function parseTimeout(value: string | undefined): number {
  const timeoutMs = parseTimeoutSeconds(value, DEFAULT_TIMEOUT_SECONDS);
  if (timeoutMs === null) {
    throw usageError('--timeout must be a whole number of seconds between 1 and 3600.');
  }
  return timeoutMs;
}

function account(session: ConnectSession): string {
  const connection = session.connection;
  return connection?.account ? ` (${connection.account})` : '';
}

function optionList(session: ConnectSession): string {
  return (session.options ?? [])
    .map((option) => `  ${option.label}${option.detail ? ` (${option.detail})` : ''}`)
    .join('\n');
}

/** Poll until the session is final, the deadline passes, or polling itself fails for good. */
async function waitForSession(
  session: ConnectSession,
  credential: Credential,
  deadline: number,
  provider: OAuthConnectProvider
): Promise<ConnectSession> {
  const id = session.id ?? '';
  let current = session;
  let toldToChoose = false;
  const timedOut = () =>
    new CliError(
      'timeout',
      `Stopped waiting for ${NAMES[provider]}. If you finished in the browser, run \`${terminalCommand()} connections list\` to check; otherwise run the command again.`
    );
  return pollUntil(
    (timeLeft) =>
      callSetup((options) => {
        // callSetup may first renew the login (awaited in full, so nothing keeps running
        // afterwards): the time left is measured again right before sending.
        const left = timeLeft();
        if (left < MIN_REQUEST_MS) return Promise.reject(timedOut());
        return getConnectSessionConnectSessionsSessionIdGet(id, {
          ...options, // the pinned credential's headers and base URL
          // No request outlives the deadline.
          timeout: Math.min(options.timeout ?? TIMEOUTS.DEFAULT_REQUEST_MS, left),
        });
      }, credential),
    {
      deadline,
      timedOut,
      intervalMs: () => Math.max(50, Math.round((current.pollInterval ?? 2) * 1000)),
      isFinal: (polled) => {
        current = polled;
        if (current.status === 'needs_selection' && !toldToChoose) {
          toldToChoose = true;
          waitingEvent({ provider, step: 'choose', sessionId: id, options: current.options ?? [] });
          info(
            chalk.bold(
              `Your ${NAMES[provider]} login offers several choices. Choose one in the browser:`
            )
          );
          info(optionList(current));
          const flag = OPTION_FLAGS[provider]?.flag;
          if (flag) info(chalk.dim(`(Next time, pass ${flag} <name> to choose here.)`));
        }
        return FINAL.has(current.status);
      },
    }
  );
}

function failure(session: ConnectSession, provider: OAuthConnectProvider): CliError {
  if (session.status === 'cancelled') {
    return new CliError(
      'cancelled',
      `The choice was cancelled in the browser, so ${NAMES[provider]} was not connected. Run the command again.`
    );
  }
  if (session.status === 'expired') {
    return new CliError(
      'session_expired',
      `The ${NAMES[provider]} connect link expired before it was finished. Run the command again.`
    );
  }
  const error = session.error;
  const options = session.options ?? [];
  let message = error?.message ?? `Connecting ${NAMES[provider]} failed.`;
  if (error?.code === 'option_not_found' && options.length) {
    message += `\nIt can reach:\n${optionList(session)}`;
  }
  return new CliError(error?.code ?? 'connect_failed', message, 1, {
    provider,
    ...(options.length ? { options } : {}),
  });
}

export async function oauthConnectCommand(
  provider: OAuthConnectProvider,
  options: OAuthConnectOptions
): Promise<void> {
  const optionFlag = OPTION_FLAGS[provider];
  for (const key of ['org', 'site', 'workspace'] as const) {
    if (options[key] !== undefined && optionFlag?.key !== key) {
      throw usageError(
        optionFlag
          ? `${terminalCommand()} connect ${provider} takes ${optionFlag.flag}, not --${key}.`
          : `${terminalCommand()} connect ${provider} connects one workspace per approval and takes no --${key}.`
      );
    }
  }
  if (options.repo !== undefined && provider !== 'github') {
    throw usageError(`--repo is only for ${terminalCommand()} connect github.`);
  }
  if (options.repo !== undefined && !isRepository(options.repo)) {
    throw usageError('--repo takes owner/name, for example acme/api.');
  }
  const timeoutMs = parseTimeout(options.timeout);
  const option = optionFlag ? options[optionFlag.key] : undefined;
  const credential = await resolveCredential();

  const started = await callSetup(
    (request) =>
      createConnectSessionConnectSessionsPost(
        {
          provider: provider as ConnectProvider,
          reauth: Boolean(options.reauth),
          ...(option !== undefined ? { option } : {}),
        },
        request
      ),
    credential
  );

  let final: ConnectSession = started;
  if (started.status !== 'already_connected') {
    const url = started.url ?? '';
    const deadline = Date.now() + timeoutMs;
    const headless = options.browser === false ? 'disabled' : headlessReason();
    // The link first, so an agent can pass it on while a browser opens.
    waitingEvent({ provider, url, expiresAt: started.expiresAt, sessionId: started.id });
    const opened = !headless && (await openBrowser(url));
    info(
      chalk.bold(
        opened
          ? `Opened this link in your browser to connect ${NAMES[provider]}:`
          : `Open this link in a browser to connect ${NAMES[provider]}:`
      )
    );
    info(`  ${url}`);
    info(
      chalk.dim(
        'Sign in to Struct as the same user this CLI is logged in as. The link works once, in one browser, for 10 minutes.\n\nWaiting...'
      )
    );
    final = await waitForSession(started, credential, deadline, provider);
    if (final.status !== 'connected') throw failure(final, provider);
  }

  const repository = options.repo ? await setGitHubRepository(options.repo, credential) : undefined;
  const already = final.status === 'already_connected';
  const lines = [
    already
      ? `${NAMES[provider]} is already connected to Struct${account(final)}. Run with --reauth to reconnect.`
      : `${NAMES[provider]} is connected to Struct${account(final)}.`,
    ...(repository ? [`Default repository: ${repository.fullName}`] : []),
  ];
  let configurationRequired: boolean | null = null;
  if (provider === 'notion' && final.connection?.id) {
    const id = shellArg(final.connection.id);
    lines.push(`Connection: ${final.connection.id}`);
    try {
      configurationRequired = !(await readNotionSettings(final.connection.id, credential))
        .configured;
    } catch {
      // Authorization already succeeded. A failed settings read must not imply otherwise.
      lines.push(`Could not check page scope. Run: ${selectedCommand()} connections show ${id}`);
    }
    if (configurationRequired) {
      lines.push(
        'Authorization complete. Choose page roots before agents can read Notion.',
        `Browse: ${selectedCommand()} notion pages ${id} --scope workspace`,
        `Save: ${selectedCommand()} notion configure ${id} --root <page-id> --mode read`
      );
    } else if (configurationRequired === false) {
      lines.push(
        `Page scope is configured. Check access: ${selectedCommand()} connections test ${id}`
      );
    }
  }
  if (!isJsonOutput()) info();
  result(
    {
      status: final.status,
      provider,
      connection: final.connection ?? null,
      ...(provider === 'notion' ? { configurationRequired } : {}),
      ...(final.workspaceName ? { workspace: final.workspaceName } : {}),
      ...(repository ? { repository } : {}),
    },
    lines.join('\n')
  );
}

/** Register `struct connect <provider>` for the browser-OAuth apps on the `connect` command group. */
export function registerOAuthConnectCommands(connect: Command): void {
  for (const provider of OAUTH_CONNECT_PROVIDERS) {
    const optionFlag = OPTION_FLAGS[provider];
    const command = connect
      .command(provider)
      // `connect` allows extra words for API-key flags; a browser connect takes none.
      .allowExcessArguments(false)
      .description(
        `Connect ${NAMES[provider]}${['linear', 'jira', 'asana'].includes(provider) ? ' (Pro plan)' : ''}: ` +
          'approve Struct in a browser (prints the link, then waits)'
      )
      .option(
        '--reauth',
        'reconnect an existing connection, for example to approve new permissions'
      );
    if (optionFlag) {
      command.option(
        `${optionFlag.flag} <name>`,
        `the ${optionFlag.what} to connect when your login reaches several (otherwise you choose in the browser)`
      );
    }
    if (provider === 'github') {
      command.option(
        '--repo <owner/name>',
        'then set the default repository (one the app can access), also when GitHub is already connected'
      );
    }
    command
      .option('--no-browser', 'only print the link; do not open a browser')
      .option('--timeout <seconds>', 'how long to wait for the browser (default 600)')
      .addHelpText(
        'after',
        `
Open the link in a browser signed in to Struct as the user this CLI is logged in as;
it works once, in that one browser, for 10 minutes. With --json the first line is
{"status":"waiting_for_human","url":...}. Already connected? It says so; GitHub still applies
--repo if supplied. Use --reauth to reconnect. Changing connections needs the configure level.`
      )
      .action(async (opts: OAuthConnectOptions, command: Command) => {
        // Commander keeps the API-key connect's options (--agent, --name, --stdin, ...) on the
        // parent `connect` command; none of them means anything to a browser connect.
        const parentOptions = Object.entries(command.parent?.opts() ?? {})
          .filter(([, value]) => value !== undefined)
          .map(([key]) => `--${key.replace(/[A-Z]/g, (letter) => `-${letter.toLowerCase()}`)}`);
        if (parentOptions.length) {
          throw usageError(
            `${terminalCommand()} connect ${provider} connects in a browser and takes no ${parentOptions.join(', ')}. ` +
              `Run \`${terminalCommand()} connect ${provider} --help\` for its options.`
          );
        }
        await oauthConnectCommand(provider, opts);
      });
  }
}
