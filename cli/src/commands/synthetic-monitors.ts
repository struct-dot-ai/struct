/**
 * `struct synthetic-monitors`: the GET or HEAD requests Struct sends on a schedule
 * (`/api/synthetic-monitors`).
 *
 * A header value is a secret and has no value flag. Headers come from environment variables the
 * caller names (`--header-env Name=VARIABLE`), a JSON file (`--headers-file`) or JSON on stdin
 * (`--headers-stdin`). Struct stores the values encrypted and reads each header back as its name
 * with a masked value; `update --keep-header Name` sends that mask back, which keeps the stored
 * value.
 */

import type { AxiosRequestConfig, AxiosResponse } from 'axios';
import { type Command, Option } from 'commander';
import {
  addSyntheticMonitorSyntheticMonitorsPost,
  getSyntheticMonitorSyntheticMonitorsMonitorIdGet,
  listSyntheticMonitorsSyntheticMonitorsGet,
  removeSyntheticMonitorSyntheticMonitorsMonitorIdDelete,
  runSyntheticMonitorSyntheticMonitorsMonitorIdRunPost,
  testSyntheticMonitorSyntheticMonitorsTestPost,
  updateSyntheticMonitorSyntheticMonitorsMonitorIdPatch,
  updateMonitorMonitorsMonitorIdPut,
} from '../observability/client.js';
import type {
  SyntheticMonitor,
  SyntheticMonitorAssertions,
  SyntheticMonitorCreate,
  SyntheticMonitorList,
  SyntheticMonitorRunResult,
  SyntheticMonitorUpdate,
} from '../generated/cloud.js';
import { ApiError } from '../api/errors.js';
import { type Credential, edition, resolveCredential } from '../observability/edition.js';
import {
  canPrompt,
  confirm,
  info,
  isJsonOutput,
  plainText,
  result,
  usageError,
} from '../cli/runtime.js';
import { resourceId } from '../cli/validation.js';
import { selectedCommand, selection } from '../config/target.js';
import { TIMEOUTS } from '../constants.js';
import { readSecretFile, readStdin } from '../cli/secrets.js';
import { ago } from './metric-pulling.js';
import { table } from './monitors.js';

/** What a stored header value reads as; sent back in an update, it keeps the stored value. */
export const MASKED_HEADER_VALUE = '********';
export const SYNTHETIC_METHODS = ['GET', 'HEAD'] as const;
/** `--interval` values and the seconds each is. */
export const SYNTHETIC_INTERVALS = { '1m': 60, '5m': 300, '15m': 900, '1h': 3600 } as const;
type Interval = keyof typeof SYNTHETIC_INTERVALS;

/** An environment variable name, as `--header-env` takes it. */
const ENV_NAME = /^[A-Za-z_][A-Za-z0-9_]{0,127}$/;
/** An HTTP header name. The server checks which names it accepts. */
const HEADER_NAME = /^[A-Za-z0-9!#$%&'*+.^_`|~-]{1,128}$/;

const NOT_FOUND = {
  code: 'synthetic_monitor_not_found',
  get message() {
    return `No synthetic monitor with that id in this ${edition().text.monitoringScope}. Run \`${selectedCommand()} synthetic-monitors list\` to see ids.`;
  },
};

/**
 * The selected server with this command's one credential. A validation error's entries are never
 * printed: a request here can carry a header value, which is a secret.
 */
async function call<T>(
  operation: (options: AxiosRequestConfig) => Promise<AxiosResponse<T>>,
  credential: Credential,
  notFound?: { code: string; message: string }
): Promise<T> {
  try {
    return await edition().call(operation, credential);
  } catch (error) {
    if (!(error instanceof ApiError)) throw error;
    const typed = typeof (error.detail as { code?: unknown } | null)?.code === 'string';
    if (notFound && error.status === 404 && !typed) {
      throw new ApiError(notFound.code, notFound.message, 404, error.detail);
    }
    if (error.status === 422 && !typed) {
      throw new ApiError(
        error.code,
        `The server rejected the request as invalid; check the values against \`${selectedCommand()} synthetic-monitors add --help\`.`,
        422,
        null
      );
    }
    throw error;
  }
}

/**
 * A body as the JSON text that is sent, with request options that say it is JSON. Given an
 * object, axios first copies it key by key into a plain object, which drops a header named
 * `__proto__` (a valid HTTP header name); text is sent as it is.
 */
function asJson<T>(body: T, request: AxiosRequestConfig): [T, AxiosRequestConfig] {
  return [
    JSON.stringify(body) as unknown as T,
    { ...request, headers: { ...request.headers, 'Content-Type': 'application/json' } },
  ];
}

/** The refusals that are the synthetic monitor's own: nothing of the update was stored. */
const OWN_REFUSALS = new Set([
  'invalid_synthetic_monitor',
  'unsafe_synthetic_monitor_url',
  'synthetic_monitor_name_taken',
  'synthetic_monitor_changed',
  NOT_FOUND.code,
]);

const ALERT_REFUSALS = new Map([
  ['monitor_check_unavailable', 503],
  ['monitor_check_failed', 400],
  ['monitor_check_too_heavy', 400],
  ['monitor_changed_during_check', 409],
  ['invalid_condition', 400],
  ['presentation_required', 400],
]);

/**
 * An update's error that came from its alert, with what that means said after it. The server
 * stores the synthetic monitor's own change and then brings its alert in step; when the alert
 * is refused it answers with the alert's own error, whose words ("nothing was changed") are true
 * of the alert only.
 */
function fromItsAlert(error: unknown, enabled?: boolean | null): ApiError | undefined {
  if (!(error instanceof ApiError) || OWN_REFUSALS.has(error.code)) return undefined;
  if (selection.mode === 'self-hosted') {
    if (ALERT_REFUSALS.get(error.code) !== error.status) return undefined;
    const saved =
      enabled === true
        ? 'The synthetic monitor is enabled. Scheduled requests can run.'
        : enabled === false
          ? 'The synthetic monitor is disabled. Scheduled requests have stopped.'
          : 'Struct saved the synthetic monitor settings.';
    const reason =
      error.code === 'monitor_check_unavailable'
        ? 'The alert check is unavailable. Try the same command again in a minute.'
        : `Resolve the alert error, then run the same command again. Alert error: ${error.message}`;
    return new ApiError(
      error.code,
      `${saved} Struct could not save its alert. ${reason}`,
      error.status,
      error.detail,
      error.exitCode,
      error.details,
      error.retryAfterSeconds
    );
  }
  if (enabled !== undefined || ![400, 409, 429, 503].includes(error.status)) return undefined;
  return new ApiError(
    error.code,
    `${error.message} That answer is from its alert: the synthetic monitor's own change is saved. ` +
      'Run the same command again to bring the alert in step.',
    error.status,
    error.detail
  );
}

// ── options ──────────────────────────────────────────────────────────────

export interface DefinitionOptions {
  name?: string;
  url?: string;
  method?: string;
  interval?: string;
  timeout?: string;
  status?: string[];
  maxDurationMs?: string;
  bodyContains?: string;
  notify?: string[];
  alert?: boolean;
  disabled?: boolean;
  headerEnv?: string[];
  headersFile?: string;
  headersStdin?: boolean;
  keepHeader?: string[];
  headers?: boolean;
}

function wholeNumber(value: string, flag: string, least: number, most: number): number {
  if (!/^\d{1,6}$/.test(value)) throw usageError(`${flag} takes a whole number.`);
  const number = Number(value);
  if (number < least || number > most) {
    throw usageError(`${flag} takes a number from ${least} to ${most}.`);
  }
  return number;
}

function headerName(name: string, flag: string): string {
  if (!HEADER_NAME.test(name))
    throw usageError(`${flag} names a header that is not a valid HTTP header name.`);
  return name;
}

/** Headers from a JSON object of name to value. The text is a secret: nothing of it is printed. */
function headersFromJson(text: string, source: string): Record<string, string> {
  let parsed: unknown;
  try {
    parsed = JSON.parse(text);
  } catch {
    throw usageError(
      `${source} must hold a JSON object of header names to values.`,
      'invalid_headers'
    );
  }
  if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) {
    throw usageError(
      `${source} must hold a JSON object of header names to values.`,
      'invalid_headers'
    );
  }
  // No prototype: `__proto__` is a valid header name, and on an ordinary object setting it stores nothing.
  const headers: Record<string, string> = Object.create(null);
  for (const [name, value] of Object.entries(parsed)) {
    if (!HEADER_NAME.test(name) || typeof value !== 'string') {
      throw usageError(
        `${source} must hold a JSON object of header names to values: every name a valid HTTP header name, every value a string.`,
        'invalid_headers'
      );
    }
    headers[name] = value;
  }
  return headers;
}

/**
 * The headers the options name, or `undefined` when they name none (an update then leaves the
 * stored headers alone). A value is read from an environment variable, a file or stdin, never
 * from a flag.
 */
export async function headersFrom(
  options: DefinitionOptions,
  environment: NodeJS.ProcessEnv = process.env,
  stdin: () => Promise<string> = readStdin
): Promise<Record<string, string> | undefined> {
  const sources = [
    options.headerEnv?.length || options.keepHeader?.length,
    options.headersFile,
    options.headersStdin,
  ].filter(Boolean).length;
  if (options.headers === false) {
    if (sources)
      throw usageError('--no-headers removes every header: pass no other header option with it.');
    return {};
  }
  if (sources > 1) {
    throw usageError(
      'Give the headers one way: --header-env (with --keep-header), --headers-file or --headers-stdin.'
    );
  }
  if (options.headersFile) {
    return headersFromJson(
      await readSecretFile(options.headersFile, '--headers-file'),
      '--headers-file'
    );
  }
  if (options.headersStdin) return headersFromJson(await stdin(), 'stdin');
  if (!options.headerEnv?.length && !options.keepHeader?.length) return undefined;
  // No prototype: `__proto__` is a valid header name, and on an ordinary object setting it stores nothing.
  const headers: Record<string, string> = Object.create(null);
  for (const pair of options.headerEnv ?? []) {
    const at = pair.indexOf('=');
    const name = headerName(at > 0 ? pair.slice(0, at) : '', '--header-env');
    const variable = pair.slice(at + 1);
    if (!ENV_NAME.test(variable)) {
      throw usageError(
        '--header-env takes Name=VARIABLE: the header name, then the environment variable that holds its value.'
      );
    }
    // Its own entry only: a name such as `toString` is not a variable that happens to be set.
    const value = Object.prototype.hasOwnProperty.call(environment, variable)
      ? environment[variable]
      : undefined;
    if (!value) {
      throw usageError(
        // The name is not repeated: a key pasted where the variable's name belongs would be printed.
        'The environment variable named by --header-env is not set or is empty.',
        'missing_secret'
      );
    }
    headers[name] = value;
  }
  for (const name of options.keepHeader ?? []) {
    headers[headerName(name, '--keep-header')] = MASKED_HEADER_VALUE;
  }
  return headers;
}

function assertionsFrom(options: DefinitionOptions): SyntheticMonitorAssertions | undefined {
  if (
    !options.status?.length &&
    options.maxDurationMs === undefined &&
    options.bodyContains === undefined
  ) {
    return undefined;
  }
  return {
    ...(options.status?.length ? { statuses: options.status } : {}),
    ...(options.maxDurationMs === undefined
      ? {}
      : { maxDurationMs: wholeNumber(options.maxDurationMs, '--max-duration-ms', 1, 20000) }),
    ...(options.bodyContains === undefined ? {} : { bodyContains: options.bodyContains }),
  };
}

function methodFrom(options: DefinitionOptions): 'GET' | 'HEAD' | undefined {
  if (options.method === undefined) return undefined;
  const method = options.method.toUpperCase();
  if (method !== 'GET' && method !== 'HEAD') throw usageError('--method takes GET or HEAD.');
  return method;
}

function intervalFrom(options: DefinitionOptions): 60 | 300 | 900 | 3600 | undefined {
  if (options.interval === undefined) return undefined;
  if (!(options.interval in SYNTHETIC_INTERVALS))
    throw usageError('--interval takes 1m, 5m, 15m or 1h.');
  return SYNTHETIC_INTERVALS[options.interval as Interval];
}

/** The request of `add` and `test`: what the options give, with the server's defaults for the rest. */
export async function createRequest(
  options: DefinitionOptions,
  environment: NodeJS.ProcessEnv = process.env,
  stdin: () => Promise<string> = readStdin
): Promise<SyntheticMonitorCreate> {
  if (!options.url) throw usageError('Pass --url: the public http or https URL to request.');
  const headers = await headersFrom(options, environment, stdin);
  const assertions = assertionsFrom(options);
  const method = methodFrom(options);
  const intervalSeconds = intervalFrom(options);
  return {
    name: options.name ?? '',
    url: options.url,
    ...(method ? { method } : {}),
    ...(headers ? { headers } : {}),
    ...(intervalSeconds ? { intervalSeconds } : {}),
    ...(options.timeout === undefined
      ? {}
      : { timeoutSeconds: wholeNumber(options.timeout, '--timeout', 1, 20) }),
    ...(assertions ? { assertions } : {}),
    ...(options.disabled ? { enabled: false } : {}),
    ...(options.alert === false ? { alert: false } : {}),
    ...(options.notify?.length ? { notificationGroupIds: options.notify } : {}),
  };
}

// ── text ─────────────────────────────────────────────────────────────────

const everyText = (seconds: number): string =>
  seconds % 3600 === 0 ? `${seconds / 3600} h` : `${seconds / 60} min`;

function state(monitor: SyntheticMonitor): string {
  if (!monitor.enabled) return 'off';
  if (!monitor.lastRunAt) return 'not run yet';
  return monitor.consecutiveFailures > 0 ? 'failing' : 'passing';
}

function listText(list: SyntheticMonitorList): string {
  const monitors = list.monitors ?? [];
  if (monitors.length === 0) {
    return (
      `No synthetic monitors. Check an endpoint with \`${selectedCommand()} synthetic-monitors test --url …\`, ` +
      `then store it with \`${selectedCommand()} synthetic-monitors add --name … --url …\`.`
    );
  }
  const lines: string[] = [];
  lines.push(
    `${monitors.length} of ${list.maxMonitors} synthetic monitors.`,
    '',
    table([
      ['ID', 'NAME', 'URL', 'EVERY', 'STATE', 'LAST RUN', 'FAILED IN A ROW', 'LAST ERROR'],
      ...monitors.map((monitor) => [
        plainText(monitor.id),
        plainText(monitor.name),
        plainText(`${monitor.method} ${monitor.url}`),
        everyText(monitor.intervalSeconds),
        state(monitor),
        ago(monitor.lastRunAt),
        String(monitor.consecutiveFailures),
        plainText(monitor.lastError ?? ''),
      ]),
    ])
  );
  return lines.join('\n');
}

function monitorText(monitor: SyntheticMonitor): string {
  const assertions = monitor.assertions;
  const passes = [
    `status ${(assertions.statuses ?? []).map((status) => plainText(status)).join(', ')}`,
    ...(assertions.maxDurationMs ? [`within ${assertions.maxDurationMs} ms`] : []),
    ...(assertions.bodyContains ? ['the body contains the text'] : []),
  ].join('; ');
  const headers = Object.keys(monitor.headers ?? {});
  return [
    `${plainText(monitor.name)} (${plainText(monitor.id)}): ${state(monitor)}`,
    `Request: ${monitor.method} ${plainText(monitor.url)} every ${everyText(monitor.intervalSeconds)}, ` +
      `${monitor.timeoutSeconds} s an attempt`,
    `A pass: ${passes}`,
    `Headers: ${headers.length ? headers.map((name) => plainText(name)).join(', ') : 'none'} (values are never shown)`,
    `Last run: ${monitor.lastRunAt ? ago(monitor.lastRunAt) : 'none yet'}` +
      (monitor.lastStatusCode ? `, HTTP ${monitor.lastStatusCode}` : '') +
      (monitor.lastError ? `, ${plainText(monitor.lastError)}` : ''),
    `Failed runs in a row: ${monitor.consecutiveFailures} (its alert fires at 2)`,
    monitor.alertMonitorId
      ? `Alert: monitor ${plainText(monitor.alertMonitorId)} (\`${selectedCommand()} monitors get ${plainText(monitor.alertMonitorId)}\`)`
      : 'Alert: none',
  ].join('\n');
}

function runText(run: SyntheticMonitorRunResult): string[] {
  const attempts = run.attempts === 1 ? '1 attempt' : `${run.attempts} attempts`;
  const status = run.statusCode ? ` with HTTP ${run.statusCode}` : '';
  return run.passed
    ? [`Passed in ${run.durationSeconds.toFixed(2)} s${status} (${attempts}).`]
    : [
        `Failed${status} after ${attempts}: ${plainText(run.errorType ?? 'error')}: ` +
          `${plainText(run.error ?? 'no reason given')}.`,
      ];
}

const NOTHING_STORED =
  'Nothing was stored: no metric, and its alert neither fires nor resolves on this.';

// ── commands ─────────────────────────────────────────────────────────────

/** `struct synthetic-monitors list`. Header values are never returned by Struct. */
export async function syntheticListCommand(): Promise<void> {
  const credential = await resolveCredential();
  const list = await call(
    (request) => listSyntheticMonitorsSyntheticMonitorsGet(request),
    credential
  );
  result(list, listText(list));
}

/** `struct synthetic-monitors get <id>`. */
export async function syntheticGetCommand(id: string): Promise<void> {
  const monitorId = resourceId(id, 'synthetic monitor');
  const credential = await resolveCredential();
  const monitor = await call(
    (request) => getSyntheticMonitorSyntheticMonitorsMonitorIdGet(monitorId, request),
    credential,
    NOT_FOUND
  );
  result(monitor, monitorText(monitor));
}

export async function syntheticClearNotifyCommand(id: string): Promise<void> {
  const monitorId = resourceId(id, 'synthetic monitor');
  const credential = await resolveCredential();
  const check = await call(
    (request) => getSyntheticMonitorSyntheticMonitorsMonitorIdGet(monitorId, request),
    credential,
    NOT_FOUND
  );
  if (check.alertMonitorId) {
    const ruleId = resourceId(check.alertMonitorId, 'alert rule');
    try {
      await call(
        (request) =>
          updateMonitorMonitorsMonitorIdPut(ruleId, { notificationGroupIds: [] }, request),
        credential
      );
      result(
        { id: check.id, alertMonitorId: ruleId, notificationGroupIds: [] },
        `Cleared notification group attachments on alert rule ${ruleId}.`
      );
      return;
    } catch (error) {
      if (
        !(error instanceof ApiError && error.status === 404 && error.detail === 'Monitor not found')
      )
        throw error;
    }
  }
  result(
    { id: check.id, alertMonitorId: null, notificationGroupIds: [] },
    'No live alert rule. There are no notification group attachments to clear.'
  );
}

/** `struct synthetic-monitors test --url …`: one run of a definition, nothing stored. */
export async function syntheticTestCommand(options: DefinitionOptions): Promise<void> {
  const body = await createRequest({ ...options, name: options.name ?? 'test' });
  const credential = await resolveCredential();
  const run = await call(
    // A run can outlast the default request timeout; it is never sent twice.
    (request) =>
      testSyntheticMonitorSyntheticMonitorsTestPost(
        ...asJson(body, { ...request, timeout: TIMEOUTS.SYNTHETIC_RUN_MS })
      ),
    credential
  );
  result(run, [...runText(run), 'Nothing was stored.'].join('\n'));
}

/** `struct synthetic-monitors add --name … --url …`. It is not run first: `test` does that. */
export async function syntheticAddCommand(options: DefinitionOptions): Promise<void> {
  if (!options.name) {
    throw usageError(`Pass --name: what to call it, unique in the ${edition().text.monitoringScope}.`);
  }
  const body = await createRequest(options);
  const credential = await resolveCredential();
  const monitor = await call(
    (request) => addSyntheticMonitorSyntheticMonitorsPost(...asJson(body, request)),
    credential
  );
  result(
    monitor,
    [
      `Added synthetic monitor ${plainText(monitor.name)} (${plainText(monitor.id)})${monitor.enabled ? '' : ' (off)'}.`,
      monitor.enabled
        ? `Struct requests ${plainText(monitor.url)} every ${everyText(monitor.intervalSeconds)}; its first run usually comes within about a minute.`
        : `It is off: turn it on with \`${selectedCommand()} synthetic-monitors enable ${plainText(monitor.id)}\`.`,
      monitor.alertMonitorId
        ? `Its alert (monitor ${plainText(monitor.alertMonitorId)}) fires after two failed runs in a row.`
        : 'It has no alert.',
      `See how its runs go with \`${selectedCommand()} synthetic-monitors list\`.`,
    ].join('\n')
  );
}

/** `struct synthetic-monitors update <id> …`: only what is given changes. */
export async function syntheticUpdateCommand(
  id: string,
  options: DefinitionOptions
): Promise<void> {
  const monitorId = resourceId(id, 'synthetic monitor');
  const headers = await headersFrom(options);
  const assertions = assertionsFrom(options);
  const method = methodFrom(options);
  const intervalSeconds = intervalFrom(options);
  const body: SyntheticMonitorUpdate = {
    ...(options.name === undefined ? {} : { name: options.name }),
    ...(options.url === undefined ? {} : { url: options.url }),
    ...(method ? { method } : {}),
    ...(headers ? { headers } : {}),
    ...(intervalSeconds ? { intervalSeconds } : {}),
    ...(options.timeout === undefined
      ? {}
      : { timeoutSeconds: wholeNumber(options.timeout, '--timeout', 1, 20) }),
    ...(assertions ? { assertions } : {}),
    ...(options.alert === undefined ? {} : { alert: options.alert }),
    ...(options.notify?.length ? { notificationGroupIds: options.notify } : {}),
  };
  if (Object.keys(body).length === 0) {
    throw usageError(
      `Nothing to change: pass at least one option. See \`${selectedCommand()} synthetic-monitors update --help\`.`
    );
  }
  const monitor = await patchSynthetic(monitorId, body);
  result(monitor, `Updated synthetic monitor ${plainText(monitor.name)}.\n${monitorText(monitor)}`);
}

async function patchSynthetic(
  monitorId: string,
  body: SyntheticMonitorUpdate
): Promise<SyntheticMonitor> {
  const credential = await resolveCredential();
  try {
    return await call(
      (request) =>
        updateSyntheticMonitorSyntheticMonitorsMonitorIdPatch(monitorId, ...asJson(body, request)),
      credential,
      NOT_FOUND
    );
  } catch (error) {
    throw fromItsAlert(error, body.enabled) ?? error;
  }
}

/** `struct synthetic-monitors enable|disable <id>`. */
export async function syntheticSetEnabledCommand(id: string, enabled: boolean): Promise<void> {
  const monitorId = resourceId(id, 'synthetic monitor');
  const monitor = await patchSynthetic(monitorId, { enabled });
  result(
    monitor,
    enabled
      ? `${plainText(monitor.name)} is on. Scheduled runs follow its schedule.`
      : `${plainText(monitor.name)} is off. Scheduled runs are stopped; its stored headers are kept.`
  );
}

/** `struct synthetic-monitors run <id>`: one run now, nothing stored. */
export async function syntheticRunCommand(id: string): Promise<void> {
  const monitorId = resourceId(id, 'synthetic monitor');
  const credential = await resolveCredential();
  const run = await call(
    (request) =>
      runSyntheticMonitorSyntheticMonitorsMonitorIdRunPost(monitorId, {
        ...request,
        timeout: TIMEOUTS.SYNTHETIC_RUN_MS,
      }),
    credential,
    NOT_FOUND
  );
  result(run, [...runText(run), NOTHING_STORED].join('\n'));
}

/** `struct synthetic-monitors remove <id> [--yes]`: it, its alert and its stored headers. */
export async function syntheticRemoveCommand(
  id: string,
  options: { yes?: boolean }
): Promise<void> {
  const monitorId = resourceId(id, 'synthetic monitor');
  const note =
    'Removing a synthetic monitor deletes its alert and its stored headers. Metrics already stored stay until they expire.';
  // One credential for the prompt and the removal: it must reach the workspace the person confirmed.
  const credential = await resolveCredential();
  if (!options.yes) {
    if (isJsonOutput() || !canPrompt()) {
      throw usageError(`${note} Pass --yes to confirm.`, 'confirmation_required');
    }
    info(note);
    if (!(await confirm(`Remove synthetic monitor ${monitorId}?`, 'Pass --yes to confirm.'))) {
      throw usageError('Cancelled. The synthetic monitor is unchanged.', 'cancelled');
    }
  }
  await call(
    (request) => removeSyntheticMonitorSyntheticMonitorsMonitorIdDelete(monitorId, request),
    credential,
    NOT_FOUND
  );
  result({ id: monitorId, removed: true }, `Removed synthetic monitor ${monitorId}.`);
}

// ── registration ─────────────────────────────────────────────────────────

const collect = (value: string, previous: string[] = []) => [...previous, value];

function definitionOptions(command: Command, { update }: { update: boolean }): Command {
  command
    .option(
      '--name <name>',
      `what to call it, unique in the ${edition().text.monitoringScope} (1 to 100 characters)`
    )
    .option(
      '--url <url>',
      'the public http or https URL to request; it is shown to every reader, so put a secret in a header'
    )
    .addOption(
      new Option('--method <method>', 'GET (the default) or HEAD').choices([...SYNTHETIC_METHODS])
    )
    .addOption(
      new Option('--interval <interval>', 'how often it runs (default: 1m)').choices(
        Object.keys(SYNTHETIC_INTERVALS)
      )
    )
    .option('--timeout <seconds>', 'how long one attempt may take, 1 to 20 (default: 10)')
    .option(
      '--status <status>',
      'an accepted status, a code such as 200 or a class such as 2xx (repeatable; default: 2xx)',
      collect
    )
    .option('--max-duration-ms <ms>', 'the longest an answer may take, 1 to 20000')
    .option('--body-contains <text>', 'a text the body must contain (GET only)')
    .option(
      '--header-env <Name=VARIABLE>',
      'a request header whose value is read from an environment variable (repeatable)',
      collect
    )
    .option(
      '--headers-file <path>',
      'read the headers from a file: a JSON object of names to values (at most 1 MiB)'
    )
    .option('--headers-stdin', 'read the headers from stdin: a JSON object of names to values')
    .option('--notify <group-id>', 'a notification group its alert notifies (repeatable)', collect);
  if (update) {
    command
      .option(
        '--keep-header <name>',
        'with --header-env: keep this header with the value Struct has stored (repeatable)',
        collect
      )
      .option('--no-headers', 'remove every header')
      .option('--alert', 'create its alert if it has none')
      .option('--no-alert', 'delete its alert');
  } else {
    command
      .option('--no-alert', 'create no alert')
      .option('--disabled', 'store it without running it');
  }
  return command;
}

const HEADERS_HELP = `
A header value is never a flag value. Name an environment variable for each header
(--header-env X-Api-Key=CHECKOUT_API_KEY), or give them all as a JSON object in a file
(--headers-file) or on stdin (--headers-stdin). Struct stores the values encrypted and never
returns them.`;

export function registerSyntheticMonitorCommands(program: Command): void {
  const { monitoringCommand: cmd, monitoringScope, syntheticAccess } = edition().text;
  const idHelp = `synthetic monitor id from \`${cmd} synthetic-monitors list\``;
  const monitors = program
    .command('synthetic-monitors')
    .description(
      'Synthetic monitors: GET or HEAD requests Struct sends to your public endpoints on a schedule'
    )
    .addHelpText(
      'after',
      `
A synthetic monitor tells you from outside whether an endpoint answers. Each run is stored as the
${monitoringScope}'s metrics (synthetic.monitor.success, .duration, .attempts, .tls.days_remaining), and
its alert, an ordinary monitor, fires after two failed runs in a row. A failed attempt is tried
once more before the run counts as failed. ${syntheticAccess} \`update\` changes only what you give; if it answers
with an error from the alert, the synthetic monitor's own change is stored, and running the same
command again brings the alert in step.
${HEADERS_HELP}

Examples:
  ${cmd} synthetic-monitors test --url https://api.example.com/health
  ${cmd} synthetic-monitors add --name checkout-api --url https://api.example.com/health --interval 5m
  CHECKOUT_API_KEY=… ${cmd} synthetic-monitors add --name checkout-api --url https://api.example.com/health \\
      --header-env X-Api-Key=CHECKOUT_API_KEY --status 200 --max-duration-ms 2000
  ${cmd} synthetic-monitors list
  ${cmd} synthetic-monitors run <id>`
    );
  monitors
    .command('list')
    .description("List the synthetic monitors and how each one's last run went")
    .action(syntheticListCommand);
  monitors
    .command('get')
    .description(
      'Show one synthetic monitor: its request, what a pass is, its last run and its alert'
    )
    .argument('<id>', idHelp)
    .action(syntheticGetCommand);
  monitors
    .command('clear-notify')
    .description("Clear all notification groups on the check's generated alert rule")
    .argument('<id>', 'synthetic monitor id')
    .action(syntheticClearNotifyCommand);
  definitionOptions(
    monitors
      .command('test')
      .description('Make one run of a definition now and show how it went; nothing is stored')
      .addHelpText('after', HEADERS_HELP),
    { update: false }
  ).action(syntheticTestCommand);
  definitionOptions(
    monitors
      .command('add')
      .description(
        'Store a synthetic monitor and create its alert; it is not run first (use `test` for that)'
      )
      .addHelpText('after', HEADERS_HELP),
    { update: false }
  ).action(syntheticAddCommand);
  definitionOptions(
    monitors
      .command('update')
      .description('Change a synthetic monitor; only what is given changes')
      .argument('<id>', idHelp)
      .addHelpText(
        'after',
        `
Header options replace every header. To keep one, name it with --keep-header: Struct keeps the
value it has stored. --status, --max-duration-ms and --body-contains are one group: giving any of
them replaces all three.
${HEADERS_HELP}`
      ),
    { update: true }
  ).action(syntheticUpdateCommand);
  for (const [verb, enabled, description] of [
    [
      'enable',
      true,
      'Turn a synthetic monitor on, and its alert if it has one; scheduled runs follow its schedule',
    ],
    [
      'disable',
      false,
      'Turn a synthetic monitor off, and its alert if it has one; its stored headers are kept',
    ],
  ] as const) {
    monitors
      .command(verb)
      .description(description)
      .argument('<id>', idHelp)
      .action(async (id: string) => {
        await syntheticSetEnabledCommand(id, enabled);
      });
  }
  monitors
    .command('run')
    .description('Make one run of a stored synthetic monitor now; nothing is stored')
    .argument('<id>', idHelp)
    .action(syntheticRunCommand);
  monitors
    .command('remove')
    .description('Remove a synthetic monitor, its alert and its stored headers')
    .argument('<id>', idHelp)
    .option('--yes', 'do not ask for confirmation')
    .action(syntheticRemoveCommand);
}
