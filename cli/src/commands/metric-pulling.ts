/**
 * Cloud connection polling and Prometheus endpoints Struct scrapes in both modes.
 *
 * - `struct connections metric-polling status|enable|disable`: the cloud poll. Struct reads a
 *   listed set of AWS, Azure and Google Cloud metrics with each cloud connection's read-only
 *   credentials (`/api/connections/metric-polling`). The cloud provider bills those reads to the
 *   customer's own cloud account, and every command that shows or turns on polling says so.
 * - `struct connections metric-polling budget set|reset` and `scope enable|disable`: the
 *   workspace's own daily budget for a cloud, and one cloud scope turned off or on again.
 * - `struct scrape-endpoints presets|list|test|add|enable|disable|remove`: Prometheus endpoints
 *   Struct scrapes (`/api/metric-scrape-endpoints`): a managed service's metrics endpoint such as
 *   Supabase or Temporal Cloud, or any public one.
 *
 * A scrape endpoint's secret (a basic-auth password or a bearer token) has no value flag. It comes
 * from `STRUCT_SCRAPE_SECRET`, a variable named with `--secret-env`, a file (`--secret-file`),
 * stdin (`--secret-stdin`) or, in a terminal, a hidden prompt. It is sent to Struct and never
 * printed; Struct never returns it. Presets and what each needs come from the server
 * (`GET /api/metric-scrape-endpoints/presets`), so they always match it.
 *
 * Permissions and the endpoint's values (its URL, name, parameter values and sign-in) are checked
 * by the server. The CLI checks only what it needs to build the request: which secret to read,
 * and that the options fit the preset (`scrapeRequest`).
 */

import type { AxiosRequestConfig, AxiosResponse } from 'axios';
import { type Command, Option } from 'commander';
import {
  addScrapeEndpointMetricScrapeEndpointsPost,
  listScrapeEndpointsMetricScrapeEndpointsGet,
  listScrapePresetsMetricScrapeEndpointsPresetsGet,
  removeScrapeEndpointMetricScrapeEndpointsEndpointIdDelete,
  testScrapeEndpointMetricScrapeEndpointsTestPost,
  updateScrapeEndpointMetricScrapeEndpointsEndpointIdPatch,
} from '../observability/client.js';
import {
  getMetricPollingConnectionsMetricPollingGet,
  resetMetricPollingBudgetConnectionsMetricPollingBudgetsProviderDelete,
  setMetricPollingBudgetConnectionsMetricPollingBudgetsProviderPut,
  setMetricPollingConnectionsConnectionIdMetricPollingPut,
  setMetricPollingScopeConnectionsMetricPollingScopesPut,
} from '../generated/cloud.js';
import type {
  MetricPollingBudget,
  MetricPollingScope,
  MetricPollingScopeSetting,
  MetricPollingStatus,
  ScrapeEndpoint,
  ScrapeEndpointList,
  ScrapeEndpointRequest,
  ScrapePreset,
  ScrapeTestResult,
} from '../generated/cloud.js';
import { ApiError } from '../api/errors.js';
import { type Credential, edition, resolveCredential } from '../observability/edition.js';
import {
  canPrompt,
  CliError,
  confirm,
  info,
  isJsonOutput,
  plainText,
  result,
  usageError,
} from '../cli/runtime.js';
import { promptSecret, readSecretFile, readStdin } from '../cli/secrets.js';
import { resourceId } from '../cli/validation.js';
import { selectedCommand } from '../config/target.js';
import { table } from './monitors.js';

/** Where a scrape endpoint's secret comes from when no `--secret-*` option names another source. */
export const SCRAPE_SECRET_ENV = 'STRUCT_SCRAPE_SECRET';
/** The basic-auth username, for a preset that does not fix it, when `--username` is absent. */
export const SCRAPE_USERNAME_ENV = 'STRUCT_SCRAPE_USERNAME';

export const SCRAPE_AUTH_KINDS = ['none', 'basic', 'bearer'] as const;
type AuthKind = (typeof SCRAPE_AUTH_KINDS)[number];
/** The preset for any endpoint: `test` and `add` use it when no preset is named. */
const GENERIC_PRESET = 'generic';

const BILLING_NOTE =
  'The cloud provider bills these reads to your own cloud account, not to Struct.';

/** The clouds Struct polls, as `budget` and `scope` name them. */
export const POLLED_CLOUDS = ['aws', 'azure', 'gcp'] as const;
type PolledCloud = (typeof POLLED_CLOUDS)[number];
const CLOUD_NAMES: Record<string, string> = { aws: 'AWS', azure: 'Azure', gcp: 'Google Cloud' };
/** An AWS account id, an Azure subscription id or a Google Cloud project id, as `status` shows it. */
const SCOPE_ID = /^[A-Za-z0-9][A-Za-z0-9_.:-]{0,254}$/;
/** An AWS region, such as us-east-1. */
const REGION = /^[a-z]{2}(-[a-z0-9]+){1,4}$/;

/** An environment variable name, as `--secret-env` takes it. */
const ENV_NAME = /^[A-Za-z_][A-Za-z0-9_]{0,127}$/;
/** A preset key, and a parameter name a preset asks for. */
const KEY = /^[a-z][a-z0-9_]{0,63}$/;

/**
 * The selected server with this command's one credential. A validation error's entries are never
 * printed: a validator's message may quote the submitted value, and a request here carries a
 * credential.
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
    if (error.status === 422 && !typed && typeof error.detail !== 'string') {
      throw new ApiError(
        error.code,
        'The server rejected the request as invalid.',
        422,
        error.detail
      );
    }
    throw error;
  }
}

function count(value: number | null | undefined): string {
  return (value ?? 0).toLocaleString('en-US');
}

/** "just now", "5m ago", "3h ago", "2d ago"; "never" when there is no time. */
export function ago(time: string | null | undefined, now = Date.now()): string {
  const at = time ? Date.parse(time) : NaN;
  if (Number.isNaN(at)) return 'never';
  const seconds = Math.max(0, Math.floor((now - at) / 1000));
  if (seconds < 60) return 'just now';
  if (seconds < 3600) return `${Math.floor(seconds / 60)}m ago`;
  if (seconds < 86_400) return `${Math.floor(seconds / 3600)}h ago`;
  return `${Math.floor(seconds / 86_400)}d ago`;
}

function every(seconds: number): string {
  if (seconds % 60 !== 0) return `${seconds} seconds`;
  return seconds === 60 ? 'minute' : `${seconds / 60} minutes`;
}

// ── cloud polling ───────────────────────────────────────────────────────────

/** One sentence: whether the workspace is polled, and if not, what would change that. */
export function pollingState(status: MetricPollingStatus): string {
  const connections = status.connections ?? [];
  if (connections.length === 0) {
    return (
      'Metric polling has nothing to poll: no AWS, Azure or Google Cloud connection. ' +
      `Connect one with \`${selectedCommand()} connect aws\`, \`${selectedCommand()} connect azure\` or \`${selectedCommand()} connect gcp\`.`
    );
  }
  if (!status.eligible) {
    return (
      'Metric polling is off for every cloud connection. Turn one on with ' +
      `\`${selectedCommand()} connections metric-polling enable <id>\`.`
    );
  }
  const scopes = connections.flatMap((connection) => connection.scopes ?? []);
  if (scopes.length > 0 && scopes.every((scope) => scope.enabled === false)) {
    return (
      'Metric polling is on, but every scope Struct found is turned off. Turn one on with ' +
      `\`${selectedCommand()} connections metric-polling scope enable <cloud> <scope-id> [region]\`.`
    );
  }
  return status.polling
    ? 'Metric polling is running.'
    : 'Metric polling is on, but Struct attempted no pull in the last 15 minutes.';
}

function scopeLine(scope: MetricPollingScope): string {
  const where = [scope.scopeId, scope.region]
    .filter(Boolean)
    .map((part) => plainText(part as string));
  if (scope.enabled === false) {
    return `  ${where.join(' ')}  ·  turned off: not read, and monitors do not wait for it`;
  }
  const parts = [
    where.join(' '),
    `${count(scope.targets)} to pull`,
    scope.polledThrough ? `read through ${scope.polledThrough}` : 'nothing read yet',
    // A failed pull moves only lastAttemptAt, so this says "never" while every attempt fails.
    `last successful pull ${ago(scope.lastSuccessAt)}`,
  ];
  if (scope.dropped) {
    // A scope is read whole or not at all. When the budget can't cover it, the server says why
    // in lastError ("waiting for the daily budget: ..." or "over the daily budget: ...").
    const why = scope.lastError ? plainText(scope.lastError) : 'waiting for the daily budget';
    parts.push(`not read in the last cycle (${count(scope.dropped)} read(s)): ${why}`);
  } else if (scope.lastError) {
    parts.push(`last error: ${plainText(scope.lastError)}`);
  }
  return `  ${parts.join('  ·  ')}`;
}

function statusText(status: MetricPollingStatus): string {
  const connections = status.connections ?? [];
  const metrics = status.metrics ?? [];
  // Whose daily budget each cloud keeps to: the workspace's own, or Struct's default.
  const source = new Map((status.budgets ?? []).map((budget) => [budget.provider, budget.source]));
  const budgetCell = (provider: string, units: number): string => {
    const set = source.get(provider);
    return set ? `${count(units)} (${set === 'workspace' ? 'set' : 'default'})` : count(units);
  };
  // A budget the workspace set for a cloud it has not connected: the table shows budgets through
  // connections, so it is listed apart, or nothing would show that it is set.
  const connected = new Set(connections.map((connection) => connection.provider));
  const unconnected = (status.budgets ?? [])
    .filter((budget) => budget.source === 'workspace' && !connected.has(budget.provider))
    .map(
      (budget) =>
        `  ${cloudName(budget.provider)}: ${count(budget.dailyBudget)} ${plainText(budget.billingUnit)} ` +
        'a day (set); no connection yet'
    );
  const setBudgets = unconnected.length
    ? ['', 'Daily budgets set for clouds with no connection:', ...unconnected]
    : [];
  const lines = [pollingState(status)];
  if (connections.length === 0) return [...lines, ...setBudgets].join('\n');
  lines.push(
    `Each cloud connection is read every ${every(status.cadenceSeconds)}, as one point per ` +
      `${every(status.grainSeconds)}` +
      (status.polledThrough ? `; every series is complete through ${status.polledThrough}.` : '.'),
    BILLING_NOTE,
    '',
    table([
      ['ID', 'PROVIDER', 'NAME', 'POLLING', 'USED TODAY (UTC)', 'DAILY BUDGET'],
      ...connections.map((connection) => [
        plainText(connection.connectionId),
        plainText(connection.provider),
        plainText(connection.name),
        connection.enabled ? 'on' : 'off',
        `${count(connection.spentToday ?? 0)} ${plainText(connection.billingUnit)}`,
        budgetCell(connection.provider, connection.dailyBudget),
      ]),
    ])
  );
  lines.push(...setBudgets);
  for (const connection of connections) {
    const scopes = connection.scopes ?? [];
    if (scopes.length === 0) continue;
    lines.push('', `${plainText(connection.name)} (${plainText(connection.connectionId)}):`);
    lines.push(...scopes.map(scopeLine));
  }
  if (metrics.length) {
    const perProvider = new Map<string, number>();
    for (const metric of metrics) {
      perProvider.set(metric.provider, (perProvider.get(metric.provider) ?? 0) + 1);
    }
    const breakdown = [...perProvider].map(([provider, n]) => `${n} ${plainText(provider)}`);
    lines.push(
      '',
      `${metrics.length} metrics are pulled for each resource of their kind (${breakdown.join(', ')}). ` +
        `List them with \`${selectedCommand()} connections metric-polling status --metrics\`.`
    );
  }
  return lines.join('\n');
}

function metricsText(status: MetricPollingStatus): string {
  const metrics = status.metrics ?? [];
  if (metrics.length === 0) return 'No metrics are pulled: no cloud connection has polling on.';
  return table([
    ['METRIC', 'PROVIDER', 'RESOURCE KIND', 'CLOUD METRIC', 'AGGREGATION', 'UNIT'],
    ...metrics.map((metric) => [
      plainText(metric.name),
      plainText(metric.provider),
      plainText(metric.resourceKind),
      plainText(metric.cloudMetric),
      plainText(metric.aggregation),
      plainText(metric.unit ?? ''),
    ]),
  ]);
}

/** `struct connections metric-polling status [--metrics]`. `--json` prints the server's answer as is. */
export async function metricPollingStatusCommand(options: { metrics?: boolean }): Promise<void> {
  const credential = await resolveCredential();
  const status = await call(
    (request) => getMetricPollingConnectionsMetricPollingGet(request),
    credential
  );
  result(status, options.metrics ? metricsText(status) : statusText(status));
}

/** `struct connections metric-polling enable|disable <connection-id>`. */
export async function metricPollingSetCommand(id: string, enabled: boolean): Promise<void> {
  // Never repeated: a pasted secret (a key given in the id position) can land here.
  const connectionId = resourceId(id, 'connection');
  const credential = await resolveCredential();
  const connection = await call(
    (request) =>
      setMetricPollingConnectionsConnectionIdMetricPollingPut(connectionId, { enabled }, request),
    credential,
    {
      code: 'connection_not_found',
      message:
        'No AWS, Azure or Google Cloud connection with that id in this workspace. ' +
        `Run \`${selectedCommand()} connections metric-polling status\` to see them.`,
    }
  );
  const name = `${plainText(connection.name)} (${plainText(connection.provider)})`;
  const text = enabled
    ? [
        `Metric polling is on for ${name}.`,
        `${BILLING_NOTE} Billed in ${plainText(connection.billingUnit)}, up to ` +
          `${count(connection.dailyBudget)} a day (UTC) for the workspace on this cloud.`,
        `\`${selectedCommand()} connections metric-polling status\` says whether pulls are running.`,
      ]
    : [
        `Metric polling is off for ${name}: reads stop at the next cycle.`,
        'Metrics already stored stay until they expire. Turning it on again starts from the present.',
      ];
  result(connection, text.join('\n'));
}

/** `aws`, `azure` or `gcp`; never repeated otherwise, since a pasted secret can land here. */
function cloudArgument(value: string): PolledCloud {
  const cloud = value.trim().toLowerCase();
  if (!(POLLED_CLOUDS as readonly string[]).includes(cloud)) {
    throw usageError('The cloud is aws, azure or gcp.');
  }
  return cloud as PolledCloud;
}

function cloudName(provider: string): string {
  return CLOUD_NAMES[provider] ?? plainText(provider);
}

function budgetText(budget: MetricPollingBudget): string {
  const cloud = cloudName(budget.provider);
  const unit = plainText(budget.billingUnit);
  const lines = [
    budget.source === 'workspace'
      ? `The daily budget for ${cloud} is now ${count(budget.dailyBudget)} ${unit} a day (UTC) for the ` +
        `workspace. Struct's default is ${count(budget.defaultDailyBudget)}.`
      : `The daily budget for ${cloud} is Struct's default: ${count(budget.dailyBudget)} ${unit} a day (UTC) ` +
        'for the workspace.',
    BILLING_NOTE,
  ];
  const spent = budget.spentToday ?? 0;
  if (spent >= budget.dailyBudget) {
    lines.push(
      `Today's use, ${count(spent)} ${unit}, already reaches it: Struct reads nothing more on ${cloud} ` +
        'until 00:00 UTC. What was used today stays counted.'
    );
  }
  return lines.join('\n');
}

/**
 * `struct connections metric-polling budget set <cloud> <daily-units>`, and `budget reset <cloud>`
 * (`units` undefined). The range is the server's: from 1 to ten times Struct's default.
 */
export async function metricPollingBudgetCommand(
  cloudValue: string,
  units: string | undefined
): Promise<void> {
  const cloud = cloudArgument(cloudValue);
  let daily: number | undefined;
  if (units !== undefined) {
    daily = /^\d{1,15}$/.test(units) ? Number(units) : Number.NaN;
    if (!Number.isSafeInteger(daily) || daily < 1) {
      throw usageError(
        "The daily budget is a whole number of the cloud's billing unit, from 1, such as 500000."
      );
    }
  }
  const credential = await resolveCredential();
  const budget = await call(
    (request) =>
      daily === undefined
        ? resetMetricPollingBudgetConnectionsMetricPollingBudgetsProviderDelete(cloud, request)
        : setMetricPollingBudgetConnectionsMetricPollingBudgetsProviderPut(
            cloud,
            { dailyBudget: daily },
            request
          ),
    credential
  );
  result(budget, budgetText(budget));
}

function scopeName(setting: MetricPollingScopeSetting): string {
  return [cloudName(setting.provider), plainText(setting.scopeId), plainText(setting.region ?? '')]
    .filter(Boolean)
    .join(' ');
}

/**
 * `struct connections metric-polling scope enable|disable <cloud> <scope-id> [region]`: one cloud
 * scope, as `status` lists it, for the whole workspace. An AWS scope is an account and a region;
 * an Azure subscription and a Google Cloud project have no region.
 */
export async function metricPollingScopeCommand(
  cloudValue: string,
  scopeId: string,
  regionValue: string | undefined,
  enabled: boolean
): Promise<void> {
  const cloud = cloudArgument(cloudValue);
  // Neither is ever repeated: a pasted secret can land in either position.
  if (!SCOPE_ID.test(scopeId)) {
    throw usageError(
      `Invalid scope id. Copy it from \`${selectedCommand()} connections metric-polling status\`.`
    );
  }
  const region = regionValue?.trim() || undefined;
  if (region !== undefined && !REGION.test(region)) {
    throw usageError(
      `Invalid region. Copy it from \`${selectedCommand()} connections metric-polling status\`.`
    );
  }
  if (cloud === 'aws' && region === undefined) {
    throw usageError(
      'An AWS scope is an account and a region: give the region too, such as us-east-1.',
      'missing_fields'
    );
  }
  if (cloud !== 'aws' && region !== undefined) {
    throw usageError(`A ${CLOUD_NAMES[cloud]} scope has no region.`);
  }
  const credential = await resolveCredential();
  const setting = await call(
    (request) =>
      setMetricPollingScopeConnectionsMetricPollingScopesPut(
        { provider: cloud, scopeId, region: region ?? null, enabled },
        request
      ),
    credential,
    {
      code: 'scope_not_found',
      message:
        'Struct has not found that scope for this workspace. ' +
        `Run \`${selectedCommand()} connections metric-polling status\` to see the scopes it found.`,
    }
  );
  const name = scopeName(setting);
  const text = enabled
    ? [
        `Metric polling is on again for ${name}: Struct reads it from the present at the next ` +
          'cycle, not the minutes while it was off.',
        BILLING_NOTE,
      ]
    : [
        `Metric polling is off for ${name}, whichever connection reaches it: reads stop at the ` +
          'next cycle, and monitors no longer wait for it.',
        'Metrics already stored stay until they expire. Turning it on again starts from the present.',
      ];
  result(setting, text.join('\n'));
}

// ── scrape endpoints ────────────────────────────────────────────────────────

export interface ScrapeEndpointOptions {
  name?: string;
  url?: string;
  param?: string[];
  auth?: string;
  username?: string;
  secretEnv?: string;
  secretFile?: string;
  secretStdin?: boolean;
  /** `add` only. Commander sets `test: false` for `--no-test`. */
  test?: boolean;
  disabled?: boolean;
}

interface SecretSources {
  env?: NodeJS.ProcessEnv;
  stdin?: () => Promise<string>;
  readFile?: (path: string, source: string) => Promise<string>;
  prompt?: (label: string) => Promise<string>;
  canPrompt?: () => boolean;
}

/** One trailing newline (from `echo` or an editor) is not part of a secret. */
function withoutFinalNewline(value: string): string {
  return value.replace(/\r?\n$/, '');
}

/**
 * The endpoint's secret: stdin, a file or a named variable when one is given (exactly one),
 * otherwise `STRUCT_SCRAPE_SECRET`, otherwise a hidden prompt in a terminal. Without a terminal a
 * missing secret is a usage error naming the ways to give it. Nothing here repeats a name, a
 * path or a value: a pasted secret can land in any of them.
 */
export async function readScrapeSecret(
  options: Pick<ScrapeEndpointOptions, 'secretEnv' | 'secretFile' | 'secretStdin'>,
  what: string,
  {
    env = process.env,
    stdin = readStdin,
    readFile = readSecretFile,
    // Nothing is echoed as it is typed, not even a mask.
    prompt = promptSecret,
    canPrompt: mayPrompt = canPrompt,
  }: SecretSources = {}
): Promise<string> {
  const given = [
    options.secretStdin ? '--secret-stdin' : undefined,
    options.secretFile !== undefined ? '--secret-file' : undefined,
    options.secretEnv !== undefined ? '--secret-env' : undefined,
  ].filter(Boolean);
  if (given.length > 1) {
    throw usageError(`Give the secret one way: ${given.join(' or ')}, not both.`);
  }
  let secret: string | undefined;
  if (options.secretStdin) {
    secret = await stdin();
  } else if (options.secretFile !== undefined) {
    secret = withoutFinalNewline(await readFile(options.secretFile, '--secret-file'));
  } else if (options.secretEnv !== undefined) {
    if (!ENV_NAME.test(options.secretEnv)) {
      throw usageError(
        '--secret-env takes the name of an environment variable, such as SUPABASE_SECRET_KEY.'
      );
    }
    // An own string only: process.env also answers inherited names (constructor, __proto__).
    secret = Object.prototype.hasOwnProperty.call(env, options.secretEnv)
      ? env[options.secretEnv]
      : undefined;
    if (!secret) {
      throw usageError('The variable named by --secret-env is not set.', 'missing_secret');
    }
  } else if (env[SCRAPE_SECRET_ENV]) {
    secret = env[SCRAPE_SECRET_ENV];
  } else if (mayPrompt()) {
    secret = await prompt(what);
  }
  if (!secret) {
    throw usageError(
      `The secret is missing (${what}). Set ${SCRAPE_SECRET_ENV}, or use --secret-env <NAME>, ` +
        '--secret-file <path> or --secret-stdin. It is never given as a flag value.',
      'missing_secret'
    );
  }
  return secret;
}

function presetKey(value: string | undefined): string {
  const key = (value ?? GENERIC_PRESET).trim().toLowerCase().replace(/-/g, '_');
  if (!KEY.test(key)) {
    // Never repeated: a pasted secret can land here.
    throw usageError(
      `Unknown preset. Run \`${selectedCommand()} scrape-endpoints presets\` to see them.`
    );
  }
  return key;
}

async function findPreset(key: string, credential: Credential): Promise<ScrapePreset> {
  const { presets = [] } = await call(
    (request) => listScrapePresetsMetricScrapeEndpointsPresetsGet(request),
    credential
  );
  const preset = presets.find((candidate) => candidate.key === key);
  if (!preset) {
    throw usageError(
      `Unknown preset. Presets: ${presets.map((candidate) => candidate.key).join(', ')}.`
    );
  }
  return preset;
}

function parameters(preset: ScrapePreset, given: string[] | undefined): Record<string, string> {
  const wanted = preset.parameters ?? [];
  const example = wanted.map((name) => `--param ${name}=<value>`).join(' ');
  const values: Record<string, string> = {};
  for (const item of given ?? []) {
    const equals = item.indexOf('=');
    const name = equals > 0 ? item.slice(0, equals).trim().toLowerCase().replace(/-/g, '_') : '';
    const value = equals > 0 ? item.slice(equals + 1).trim() : '';
    if (!KEY.test(name) || !value) {
      throw usageError('--param takes name=value, for example --param project_ref=abcd1234.');
    }
    if (!wanted.includes(name)) {
      throw usageError(
        wanted.length
          ? `${plainText(preset.label)} takes ${example}, and no other --param.`
          : `${plainText(preset.label)} takes no --param.`
      );
    }
    values[name] = value;
  }
  const missing = wanted.filter((name) => !(name in values));
  if (missing.length) {
    throw usageError(
      `${plainText(preset.label)} needs ${missing.map((name) => `--param ${name}=<value>`).join(' ')}.`,
      'missing_fields'
    );
  }
  return values;
}

/**
 * The request for `test` and `add`, from the options, the environment and the server's preset.
 * Only what the CLI must decide is checked here (which secret to read, what the preset still
 * needs); the URL, the name and the values themselves are checked by the server.
 */
export async function scrapeRequest(
  preset: ScrapePreset,
  options: ScrapeEndpointOptions,
  sources: SecretSources = {}
): Promise<ScrapeEndpointRequest> {
  const env = sources.env ?? process.env;
  const label = plainText(preset.label);
  if (preset.url && options.url !== undefined) {
    throw usageError(`${label} has a fixed URL: --url is not an option for it.`);
  }
  if (!preset.url && !options.url?.trim()) {
    throw usageError(`${label} needs --url <endpoint URL>.`, 'missing_fields');
  }
  if (
    options.auth !== undefined &&
    !(SCRAPE_AUTH_KINDS as readonly string[]).includes(options.auth)
  ) {
    throw usageError(`--auth is one of: ${SCRAPE_AUTH_KINDS.join(', ')}.`);
  }
  if (preset.auth && options.auth !== undefined && options.auth !== preset.auth) {
    throw usageError(
      `${label} signs in with ${plainText(preset.auth)} credentials: leave --auth out.`
    );
  }
  const kind = (preset.auth ?? options.auth ?? 'none') as AuthKind;
  const secretGiven =
    options.secretStdin || options.secretFile !== undefined || options.secretEnv !== undefined;
  if (kind === 'none' && (secretGiven || options.username !== undefined)) {
    throw usageError('A secret or username needs --auth basic or --auth bearer.');
  }
  if (kind !== 'basic' && options.username !== undefined) {
    throw usageError('--username is for basic credentials only.');
  }
  if (preset.username && options.username !== undefined) {
    throw usageError(
      `${label} signs in as ${plainText(preset.username)}: --username is not an option for it.`
    );
  }
  const body: ScrapeEndpointRequest = {
    preset: preset.key,
    parameters: parameters(preset, options.param),
    enabled: !options.disabled,
    auth: { type: kind },
  };
  if (options.name !== undefined) body.name = options.name;
  if (options.url !== undefined) body.url = options.url.trim();
  if (kind === 'none') return body;

  let username: string | undefined;
  if (kind === 'basic' && !preset.username) {
    username = (options.username ?? env[SCRAPE_USERNAME_ENV] ?? '').trim();
    if (!username) {
      throw usageError(
        `${label} needs --username <name> (or ${SCRAPE_USERNAME_ENV}).`,
        'missing_fields'
      );
    }
  }
  const what = plainText(preset.secret || (kind === 'basic' ? 'the password' : 'the bearer token'));
  const secret = await readScrapeSecret(options, what, sources);
  body.auth =
    kind === 'basic'
      ? { type: 'basic', ...(username ? { username } : {}), password: secret }
      : { type: 'bearer', token: secret };
  return body;
}

function presetText(preset: ScrapePreset): string {
  const wanted = preset.parameters ?? [];
  // Only what every endpoint of the preset must be given. How it signs in is its own line: a
  // preset that leaves that open signs in with nothing unless --auth says otherwise.
  const needs = [
    ...wanted.map((name) => `--param ${name}=<value>`),
    ...(preset.url ? [] : ['--url <endpoint URL>']),
    // The server names an endpoint after its preset (supabase-<project_ref>, temporal-cloud, …);
    // a generic one has no such name, so the server refuses it without --name.
    ...(preset.key === GENERIC_PRESET ? ['--name <name>'] : []),
    ...(preset.auth === 'basic' && !preset.username ? ['--username <name>'] : []),
  ];
  const signIn = preset.auth
    ? `${preset.auth} credentials${preset.username ? `, user ${plainText(preset.username)}` : ''}`
    : 'none, or --auth basic with --username <name>, or --auth bearer';
  return [
    `${preset.key}  ${plainText(preset.label)}`,
    ...(preset.url ? [`  URL:     ${plainText(preset.url)}`] : []),
    `  Sign-in: ${signIn}`,
    `  Needs:   ${needs.length ? needs.join(' ') : 'only the secret'}`,
    ...(preset.secret ? [`  Secret:  ${plainText(preset.secret)}`] : []),
    ...(preset.docs ? [`  Docs:    ${plainText(preset.docs)}`] : []),
  ].join('\n');
}

/** `struct scrape-endpoints presets`: the services whose URL and sign-in Struct already knows. */
export async function scrapePresetsCommand(): Promise<void> {
  const credential = await resolveCredential();
  const list = await call(
    (request) => listScrapePresetsMetricScrapeEndpointsPresetsGet(request),
    credential
  );
  const presets = list.presets ?? [];
  result(
    list,
    [
      ...presets.map(presetText),
      `The secret comes from ${SCRAPE_SECRET_ENV}, --secret-env <NAME>, --secret-file <path> or ` +
        `--secret-stdin, never from a flag value. Check an endpoint with \`${selectedCommand()} scrape-endpoints test ` +
        '<preset> …` before `add`.',
    ].join('\n\n')
  );
}

function endpointState(endpoint: ScrapeEndpoint): string {
  if (!endpoint.enabled) return 'off';
  if (!endpoint.lastScrapeAt) return 'not scraped yet';
  return endpoint.lastError ? 'failing' : 'ok';
}

function listText(list: ScrapeEndpointList): string {
  const endpoints = list.endpoints ?? [];
  if (endpoints.length === 0) {
    return (
      `No scrape endpoints. See what Struct can scrape with \`${selectedCommand()} scrape-endpoints presets\`, ` +
      `then \`${selectedCommand()} scrape-endpoints add <preset> …\`.`
    );
  }
  const lines: string[] = [];
  if (!list.scraping) {
    lines.push('Struct scraped no endpoint in the last five minutes.');
  } else {
    lines.push(`Enabled endpoints are scraped every ${every(list.scrapeIntervalSeconds)}.`);
  }
  lines.push(
    `${endpoints.length} of ${list.maxEndpoints} endpoints.`,
    '',
    table([
      ['ID', 'NAME', 'PRESET', 'STATE', 'LAST SCRAPE', 'SAMPLES', 'LAST ERROR'],
      ...endpoints.map((endpoint) => [
        plainText(endpoint.id),
        plainText(endpoint.name),
        plainText(endpoint.preset),
        endpointState(endpoint),
        ago(endpoint.lastScrapeAt),
        endpoint.lastSamples == null ? '' : count(endpoint.lastSamples),
        plainText(endpoint.lastError ?? ''),
      ]),
    ])
  );
  return lines.join('\n');
}

/** `struct scrape-endpoints list`. Credentials are never returned by Struct. */
export async function scrapeListCommand(): Promise<void> {
  const credential = await resolveCredential();
  const list = await call(
    (request) => listScrapeEndpointsMetricScrapeEndpointsGet(request),
    credential
  );
  result(list, listText(list));
}

function testSummary(test: ScrapeTestResult): string[] {
  if (!test.ok) {
    return [
      `The scrape of ${plainText(test.name)} failed: ${plainText(test.error ?? 'no reason given')}.`,
    ];
  }
  const lines = [
    `The scrape of ${plainText(test.name)} answered in ${(test.durationSeconds ?? 0).toFixed(2)} s: ` +
      `${count(test.samples)} samples in ${count(test.metricCount)} metrics.`,
  ];
  const summaries = test.notAlertable ?? [];
  if (summaries.length) {
    lines.push(
      `${summaries.length} of them are Prometheus summaries: Struct can store them, but monitors cannot read them yet ` +
        `(${summaries.slice(0, 5).map(plainText).join(', ')}${summaries.length > 5 ? ', …' : ''}).`
    );
  }
  return lines;
}

async function buildRequest(
  preset: string | undefined,
  options: ScrapeEndpointOptions,
  credential: Credential
): Promise<ScrapeEndpointRequest> {
  return scrapeRequest(await findPreset(presetKey(preset), credential), options);
}

/**
 * `struct scrape-endpoints test [preset]`: one scrape with the values given, nothing saved. As
 * with `struct connections test`, `ok` says whether it worked and the exit code is 0 either way.
 */
export async function scrapeTestCommand(
  preset: string | undefined,
  options: ScrapeEndpointOptions
): Promise<void> {
  const credential = await resolveCredential();
  const body = await buildRequest(preset, options, credential);
  const test = await call(
    (request) => testScrapeEndpointMetricScrapeEndpointsTestPost(body, request),
    credential
  );
  const metrics = (test.metrics ?? []).slice(0, 20);
  result(
    test,
    [
      ...testSummary(test),
      `URL: ${plainText(test.url)}`,
      ...(metrics.length
        ? [
            '',
            table([
              ['METRIC', 'TYPE', 'SAMPLES'],
              ...metrics.map((metric) => [
                plainText(metric.name),
                plainText(metric.type),
                count(metric.samples),
              ]),
            ]),
            ...((test.metricCount ?? 0) > metrics.length
              ? [
                  `… and ${count((test.metricCount ?? 0) - metrics.length)} more (all of the first 100 with --json).`,
                ]
              : []),
          ]
        : []),
      '',
      'Nothing was saved.',
    ].join('\n')
  );
}

/**
 * `struct scrape-endpoints add [preset]`: scrape once, and store the endpoint only if that
 * worked. `--no-test` stores it unchecked (the server's add does not scrape). The result is
 * `{endpoint, test}`, `test` null when it was skipped.
 */
export async function scrapeAddCommand(
  preset: string | undefined,
  options: ScrapeEndpointOptions
): Promise<void> {
  // One credential for the test and the save: both must reach the same workspace.
  const credential = await resolveCredential();
  const body = await buildRequest(preset, options, credential);
  let test: ScrapeTestResult | null = null;
  if (options.test !== false) {
    test = await call(
      (request) => testScrapeEndpointMetricScrapeEndpointsTestPost(body, request),
      credential
    );
    if (!test.ok) {
      throw new CliError(
        'scrape_failed',
        `${testSummary(test)[0]} Nothing was saved. Fix it and run again, or store it unchecked with --no-test.`
      );
    }
  }
  const endpoint = await call(
    (request) => addScrapeEndpointMetricScrapeEndpointsPost(body, request),
    credential
  );
  result(
    { endpoint, test },
    [
      `Added scrape endpoint ${plainText(endpoint.name)}${endpoint.enabled ? '' : ' (off)'}.`,
      `ID: ${plainText(endpoint.id)}`,
      ...(test ? testSummary(test) : ['It was not scraped first (--no-test).']),
      `Its series carry service.name=${plainText(endpoint.name)}; \`up\` is 1 after a scrape that worked and 0 after one that failed.`,
      `See whether scrapes arrive with \`${selectedCommand()} scrape-endpoints list\`.`,
    ].join('\n')
  );
}

const ENDPOINT_NOT_FOUND = {
  code: 'endpoint_not_found',
  get message() {
    return `No scrape endpoint with that id in this ${edition().text.monitoringScope}. Run \`${selectedCommand()} scrape-endpoints list\` to see ids.`;
  },
};

/** `struct scrape-endpoints enable|disable <id>`. */
export async function scrapeSetEnabledCommand(id: string, enabled: boolean): Promise<void> {
  const endpointId = resourceId(id, 'scrape endpoint');
  const credential = await resolveCredential();
  const endpoint = await call(
    (request) =>
      updateScrapeEndpointMetricScrapeEndpointsEndpointIdPatch(endpointId, { enabled }, request),
    credential,
    ENDPOINT_NOT_FOUND
  );
  result(
    endpoint,
    enabled
      ? `Scraping is on for ${plainText(endpoint.name)}.`
      : `Scraping is off for ${plainText(endpoint.name)}. Its stored credentials are kept; ` +
          'a scrape that was missed cannot be read later.'
  );
}

/** `struct scrape-endpoints remove <id> [--yes]`: the endpoint and its stored credentials. */
export async function scrapeRemoveCommand(id: string, options: { yes?: boolean }): Promise<void> {
  const endpointId = resourceId(id, 'scrape endpoint');
  const note =
    'Removing a scrape endpoint deletes its stored credentials. Metrics already stored stay until they expire.';
  // One credential for the prompt and the removal: it must reach the workspace the person confirmed.
  const credential = await resolveCredential();
  if (!options.yes) {
    if (isJsonOutput() || !canPrompt()) {
      throw usageError(`${note} Pass --yes to confirm.`, 'confirmation_required');
    }
    info(note);
    if (!(await confirm(`Remove scrape endpoint ${endpointId}?`, 'Pass --yes to confirm.'))) {
      throw usageError('Cancelled. The endpoint is unchanged.', 'cancelled');
    }
  }
  await call(
    (request) => removeScrapeEndpointMetricScrapeEndpointsEndpointIdDelete(endpointId, request),
    credential,
    ENDPOINT_NOT_FOUND
  );
  result({ id: endpointId, removed: true }, `Removed scrape endpoint ${endpointId}.`);
}

// ── registration ────────────────────────────────────────────────────────────

const collect = (value: string, previous: string[] = []) => [...previous, value];

function endpointOptions(command: Command): Command {
  return command
    .argument('[preset]', `a preset from \`${edition().text.monitoringCommand} scrape-endpoints presets\` (default: generic)`)
    .option(
      '--name <name>',
      "the endpoint's name; it becomes service.name on every series (default: the preset's own; a generic endpoint needs one)"
    )
    .option(
      '--url <url>',
      'the scrape URL, without a query string, for a preset that does not fix it'
    )
    .option(
      '--param <name=value>',
      'a value the preset needs, such as project_ref=… (repeatable)',
      collect
    )
    .addOption(
      new Option(
        '--auth <kind>',
        'generic only: how the endpoint signs in (default: none)'
      ).choices(SCRAPE_AUTH_KINDS)
    )
    .option(
      '--username <name>',
      `basic credentials: the user, when the preset does not fix it (or ${SCRAPE_USERNAME_ENV})`
    )
    .option(
      '--secret-env <NAME>',
      `read the password or token from this environment variable (default: ${SCRAPE_SECRET_ENV})`
    )
    .option('--secret-file <path>', 'read the password or token from a file (at most 1 MiB)')
    .option('--secret-stdin', 'read the password or token from stdin');
}

const SECRET_HELP = `
The secret (a basic-auth password or a bearer token) is never a flag value. It comes from
${SCRAPE_SECRET_ENV}, a variable you name (--secret-env), a file (--secret-file), stdin
(--secret-stdin) or, in a terminal, a hidden prompt. Without a terminal a missing secret is an
error (exit 2, code missing_secret). Struct stores it encrypted and never returns it.`;

export function registerMetricPullingCommands(program: Command, connections: Command): void {
  const polling = connections
    .command('metric-polling')
    .description(
      'Cloud metric polling: metrics Struct pulls from AWS, Azure and Google Cloud connections'
    )
    .addHelpText(
      'after',
      `
Struct reads a listed set of metrics with each cloud connection's read-only credentials and
stores them as the workspace's own metrics. It runs when the connection's polling is on
(it is on unless turned off).
${BILLING_NOTE}`
    );
  polling
    .command('status')
    .description(
      'Show which cloud connections are polled, how far each has been read, errors, and what the reads cost today'
    )
    .option('--metrics', 'list the metrics that are pulled instead')
    .action(metricPollingStatusCommand);
  polling
    .command('enable')
    .description(
      'Turn metric polling on for one cloud connection (its reads are billed to your cloud account)'
    )
    .argument('<connection-id>', 'connection id from `struct connections metric-polling status`')
    .action(async (id: string) => {
      await metricPollingSetCommand(id, true);
    });
  polling
    .command('disable')
    .description('Turn metric polling off for one cloud connection')
    .argument('<connection-id>', 'connection id from `struct connections metric-polling status`')
    .action(async (id: string) => {
      await metricPollingSetCommand(id, false);
    });

  const budget = polling
    .command('budget')
    .description(
      "The workspace's daily budget for each cloud's reads, in that cloud's billing unit"
    )
    .addHelpText(
      'after',
      `
A budget is per cloud, for the whole workspace, from 1 to ten times Struct's default.
\`struct connections metric-polling status\` shows each cloud's budget and what was used today.
A scope the budget can't cover is read less often, whole, and monitors on its metrics wait for it.
A budget lowered below what was used today stops the reads on that cloud until 00:00 UTC.
${BILLING_NOTE}

Examples:
  struct connections metric-polling budget set aws 500000
  struct connections metric-polling budget reset aws`
    );
  budget
    .command('set')
    .description("Set the workspace's own daily budget for one cloud")
    .argument('<cloud>', 'aws, azure or gcp')
    .argument('<daily-units>', "the most of the cloud's billing unit a day (UTC), such as 500000")
    .action(async (cloud: string, units: string) => {
      await metricPollingBudgetCommand(cloud, units);
    });
  budget
    .command('reset')
    .description("Go back to Struct's default daily budget for one cloud")
    .argument('<cloud>', 'aws, azure or gcp')
    .action(async (cloud: string) => {
      await metricPollingBudgetCommand(cloud, undefined);
    });

  const scope = polling
    .command('scope')
    .description(
      'Turn one cloud scope (an AWS account and region, an Azure subscription or a Google Cloud project) off or on again'
    )
    .addHelpText(
      'after',
      `
A scope is turned off for the whole workspace, whichever connection reaches it. Off, Struct stops
reading it at the next cycle and monitors no longer wait for it. On again, it is read from the
present, not the minutes while it was off. \`struct connections metric-polling status\` lists the
scopes Struct found under each connection.

Examples:
  struct connections metric-polling scope disable aws 123456789012 eu-west-3
  struct connections metric-polling scope enable gcp acme-staging`
    );
  for (const [verb, enabled, description] of [
    ['disable', false, 'Turn metric polling off for one cloud scope'],
    [
      'enable',
      true,
      'Turn metric polling on again for one cloud scope (its reads are billed to your cloud account)',
    ],
  ] as const) {
    scope
      .command(verb)
      .description(description)
      .argument('<cloud>', 'aws, azure or gcp')
      .argument('<scope-id>', 'the AWS account, Azure subscription or Google Cloud project id')
      .argument('[region]', 'the AWS region; Azure and Google Cloud scopes have none')
      .action(async (cloud: string, scopeId: string, region: string | undefined) => {
        await metricPollingScopeCommand(cloud, scopeId, region, enabled);
      });
  }

  registerScrapeEndpointCommands(program);
}

export function registerScrapeEndpointCommands(program: Command): void {
  const { monitoringCommand: cmd, monitoringScope: place } = edition().text;
  const idHelp = `endpoint id from \`${cmd} scrape-endpoints list\``;
  const endpoints = program
    .command('scrape-endpoints')
    .description(
      'Prometheus metrics endpoints Struct scrapes itself: Supabase, Temporal Cloud, Redpanda Cloud, ' +
        'ClickHouse Cloud, or any public endpoint'
    )
    .addHelpText(
      'after',
      `
A scrape endpoint is a URL Struct fetches on a schedule (\`list\` shows how often) and stores as
${place === 'workspace'
  ? "the workspace's own metrics, with nothing installed. It is not a connection: agents do not query\nit, and it has no entry in `struct connections`."
  : 'metrics on your server. All commands require administrator access.\nSaving credentials needs a server encryption key.'} A scrape that was missed cannot be read later.
${SECRET_HELP}

Examples:
  ${cmd} scrape-endpoints presets
  ${SCRAPE_SECRET_ENV}=sb_secret_… ${cmd} scrape-endpoints test supabase --param project_ref=abcd1234
  ${SCRAPE_SECRET_ENV}=sb_secret_… ${cmd} scrape-endpoints add supabase --param project_ref=abcd1234
  ${cmd} scrape-endpoints add temporal_cloud --secret-env TEMPORAL_CLOUD_API_KEY
  ${cmd} scrape-endpoints add generic --url https://metrics.example.com/metrics --name billing-api
  ${cmd} scrape-endpoints list`
    );
  endpoints
    .command('presets')
    .description('List the services whose scrape URL and sign-in Struct knows, and what each needs')
    .action(scrapePresetsCommand);
  endpoints
    .command('list')
    .description(`List this ${place}'s scrape endpoints and how each one's last scrape went`)
    .action(scrapeListCommand);
  endpointOptions(
    endpoints
      .command('test')
      .description(
        'Scrape an endpoint once with the values given and show what came back; nothing is saved'
      )
  )
    .addHelpText(
      'after',
      `${SECRET_HELP}
The result's "ok" says whether the scrape worked; the exit code is 0 either way.`
    )
    .action(scrapeTestCommand);
  endpointOptions(
    endpoints
      .command('add')
      .description(
        'Scrape an endpoint once and, if that works, store it to be scraped from then on'
      )
  )
    .option('--no-test', 'store it without scraping it first')
    .option('--disabled', 'store it switched off')
    .addHelpText(
      'after',
      `${SECRET_HELP}
A scrape that fails stores nothing (exit 1, code scrape_failed). An endpoint's URL, name and
secret cannot be changed later: remove it and add it again.`
    )
    .action(scrapeAddCommand);
  endpoints
    .command('enable')
    .description('Turn scraping on for one endpoint')
    .argument('<id>', idHelp)
    .action(async (id: string) => {
      await scrapeSetEnabledCommand(id, true);
    });
  endpoints
    .command('disable')
    .description('Turn scraping off for one endpoint, keeping it and its stored credentials')
    .argument('<id>', idHelp)
    .action(async (id: string) => {
      await scrapeSetEnabledCommand(id, false);
    });
  endpoints
    .command('remove')
    .description('Remove an endpoint and its stored credentials')
    .argument('<id>', idHelp)
    .option('--yes', 'confirm without a prompt (required with --json or without a terminal)')
    .action(scrapeRemoveCommand);
}
