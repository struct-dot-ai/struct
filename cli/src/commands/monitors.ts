/**
 * `struct monitors …`: Struct's own monitors (alert rules on telemetry sent to Struct), over the
 * typed `/api/monitors` routes. They need observability on for the workspace, not Auto Monitors:
 * a route's 404 "Not found" while observability is off becomes `observability_not_enabled`.
 *
 * Bodies for create, update and preview are the API's JSON (camelCase), read with `--file`
 * (`-` for stdin), so agents can build them from `struct monitors templates --json`. A condition
 * monitor's body is `{"name", "sourceType": "condition", "sourceConfig": {"condition": <document>,
 * "preset": null}}`: its threshold, window, cadence and group keys come from the document. Validation,
 * permission checks and webhook secret masking stay on the server; a monitor read never needs
 * the CLI to hide anything itself.
 */

import {
  createMonitorMonitorsPost,
  deleteMonitorMonitorsMonitorIdDelete,
  getMonitorMonitorsMonitorIdGet,
  getMonitorTimeseriesMonitorsMonitorIdTimeseriesGet,
  listMonitorFirings,
  listMonitorFiringsMonitorsMonitorIdFiringsGet,
  listMonitorsMonitorsGet,
  listMonitorTemplatesMonitorsTemplatesGet,
  previewMonitorMonitorsPreviewPost,
  resolveFiringMonitorsMonitorIdFiringsFiringIdResolvePost,
  silenceMonitorMonitorsMonitorIdSilencePost,
  unsilenceMonitorMonitorsMonitorIdSilenceDelete,
  updateMonitorMonitorsMonitorIdPut,
} from '../observability/client.js';
import type {
  Monitor,
  MonitorCreate,
  MonitorPreviewRequest,
  MonitorUpdate,
} from '../generated/cloud.js';
import {
  type Credential,
  edition,
  type Operation,
  resolveCredential,
} from '../observability/edition.js';
import { readTextInput } from '../cli/input.js';
import {
  canPrompt,
  CliError,
  confirm,
  info,
  isJsonOutput,
  plainText,
  result,
  shellArg,
  usageError,
} from '../cli/runtime.js';
import { parseSince } from '../cli/validation.js';
import { TIMEOUTS } from '../observability/timeouts.js';

export function call<T>(
  operation: Operation<T>,
  credential: Credential,
  timeout: number = TIMEOUTS.DEFAULT_REQUEST_MS
): Promise<T> {
  return edition().call(
    (request) => operation({ ...request, timeout }),
    credential,
    'observability'
  );
}

/**
 * A change that can run a check or send all-clears before Struct answers (create, update, delete,
 * resolve). With no answer, Struct may still have saved it, so say how to check (`check`) instead
 * of a bare network error; the CLI never sends the change again by itself.
 */
async function change<T>(
  operation: Operation<T>,
  credential: Credential,
  check: string
): Promise<T> {
  try {
    return await call(operation, credential, TIMEOUTS.MONITOR_CHANGE_MS);
  } catch (error) {
    if (error instanceof CliError && error.code === 'network_error') {
      throw new CliError(
        'network_error',
        `${error.message} Struct may still have saved the change: ${check} before trying again.`
      );
    }
    throw error;
  }
}

/** A JSON object from `--file`; the server validates its fields. */
export async function readBody<T>(
  file: string | undefined,
  command: string,
  noun = 'monitor'
): Promise<T> {
  if (!file) {
    throw usageError(
      `${command} needs --file <path> (or --file - for stdin) with the ${noun} as JSON.`
    );
  }
  const text = await readTextInput(file);
  let body: unknown;
  try {
    body = JSON.parse(text);
  } catch {
    throw usageError(`${file === '-' ? 'stdin' : file} is not valid JSON.`, 'invalid_json');
  }
  if (body === null || typeof body !== 'object' || Array.isArray(body)) {
    throw usageError(`The ${noun} JSON must be an object.`, 'invalid_json');
  }
  return body as T;
}

import { table } from '../cli/table.js';
import { selectedCommand, terminalCommand } from '../config/target.js';
export { table };

function monitorState(monitor: Monitor, now = Date.now()): string {
  if (!monitor.enabled) return 'disabled';
  if (monitor.silencedUntil && Date.parse(monitor.silencedUntil) > now) return 'silenced';
  // A monitor whose checks keep failing can't alert, whatever its state says.
  return monitor.health?.state === 'unhealthy'
    ? `${monitor.currentState}, can't run`
    : monitor.currentState;
}

/** Whether the monitor's checks run; an unhealthy one names its last error. */
function healthLine(monitor: Monitor): string {
  const health = monitor.health;
  if (health?.state !== 'unhealthy') {
    return health?.failedChecksInARow
      ? `healthy (${health.failedChecksInARow} failed check${health.failedChecksInARow === 1 ? '' : 's'} in a row)`
      : 'healthy';
  }
  const since = health.unhealthySince ? ` since ${health.unhealthySince}` : '';
  return `unhealthy${since}, ${health.failedChecksInARow} failed checks in a row: it can't alert until this is fixed. Last error: ${plainText(health.lastError ?? 'unknown')}`;
}

function source(monitor: Monitor): string {
  if (monitor.sourceType === 'condition') {
    // A condition expanded from a preset names it; a hand-written one is just a condition.
    const preset = (monitor.sourceConfig as { preset?: { id?: unknown } | null }).preset;
    return preset && typeof preset.id === 'string' ? `condition (${preset.id})` : 'condition';
  }
  // sourceConfig is stored as sent, with snake_case keys (`template_id`, `params`).
  const templateId = (monitor.sourceConfig as { template_id?: unknown }).template_id;
  return monitor.sourceType === 'template' && typeof templateId === 'string'
    ? templateId
    : monitor.sourceType;
}

type DetectLeaf = {
  kind?: unknown;
  on?: unknown;
  op?: unknown;
  value?: unknown;
  minShareOfGroups?: unknown;
};

function leafLine(leaf: DetectLeaf): string {
  const on = typeof leaf.on === 'string' ? leaf.on : '?';
  if (leaf.kind !== undefined && leaf.kind !== 'threshold') return `${String(leaf.kind)} on ${on}`;
  const share =
    typeof leaf.minShareOfGroups === 'number'
      ? ` in at least ${(leaf.minShareOfGroups * 100).toLocaleString('en-US', {
          maximumSignificantDigits: 15,
        })}% of groups`
      : '';
  return `${on} ${String(leaf.op)} ${String(leaf.value)}${share}`;
}

/** A condition monitor's detect in one line: `F1 > 5`, or `all(burn_5m > 14.4, burn_1h > 14.4)`. */
function conditionLine(monitor: Monitor): string | null {
  if (monitor.sourceType !== 'condition') return null;
  const condition = (monitor.sourceConfig as { condition?: { detect?: unknown } }).condition;
  const detect = condition?.detect;
  if (detect === null || typeof detect !== 'object') return 'condition';
  const { kind, conditions } = detect as DetectLeaf & { conditions?: unknown };
  if ((kind === 'all' || kind === 'any') && Array.isArray(conditions)) {
    return `${kind}(${conditions.map((leaf) => leafLine(leaf as DetectLeaf)).join(', ')})`;
  }
  return leafLine(detect as DetectLeaf);
}

/** The first sentence, so a table row stays readable; `--json` has the full text. */
function firstSentence(text: string): string {
  const end = text.search(/\.(\s|$)/);
  return end === -1 ? text : text.slice(0, end + 1);
}

/** Grouped results: the server returns at most 100 groups and says how many it left out. */
function groupsLine(shown: number, omitted: number | undefined): string {
  return `${shown} groups shown${omitted ? `; ${omitted} omitted` : ''}; --json shows the returned groups' buckets.`;
}

/** The comparison a monitor fires on; a condition's comes from its detect. */
function threshold(monitor: Monitor): string {
  const line = conditionLine(monitor);
  if (line !== null) return line;
  return monitor.threshold ? `${monitor.threshold.comparator} ${monitor.threshold.value}` : '-';
}

// ── Reads ──

/**
 * Ids go into the request path as is, so `<id>/silence` would call another route. Real ids
 * (UUIDs) come from `struct monitors list` and `firings`.
 */
function checkId(id: string, kind: 'monitor' | 'firing'): void {
  if (!/^[A-Za-z0-9][A-Za-z0-9-]{0,63}$/.test(id)) {
    const from =
      kind === 'monitor'
        ? `${terminalCommand()} monitors list`
        : `${terminalCommand()} monitors firings <monitor-id>`;
    throw usageError(`Give a ${kind} id (from \`${from}\`).`, 'invalid_id');
  }
}

export async function monitorsListCommand(): Promise<void> {
  const credential = await resolveCredential();
  const { monitors } = await call(
    (request) => listMonitorsMonitorsGet(undefined, request),
    credential
  );
  if (isJsonOutput()) {
    result({ monitors });
    return;
  }
  if (monitors.length === 0) {
    info(`No monitors yet. Start from \`${selectedCommand()} monitors templates\`.`);
    return;
  }
  result(
    null,
    table([
      ['ID', 'NAME', 'STATE', 'SEVERITY', 'SOURCE', 'THRESHOLD'],
      ...monitors.map((monitor) => [
        monitor.id,
        plainText(monitor.name),
        monitorState(monitor),
        monitor.severity,
        plainText(source(monitor)),
        plainText(threshold(monitor)),
      ]),
    ])
  );
}

export async function monitorsGetCommand(id: string): Promise<void> {
  checkId(id, 'monitor');
  const credential = await resolveCredential();
  const monitor = await call((request) => getMonitorMonitorsMonitorIdGet(id, request), credential);
  result(
    monitor,
    [
      `${plainText(monitor.name)} (${monitor.id})`,
      `State:     ${monitorState(monitor)}${monitor.silencedUntil ? ` (silenced until ${monitor.silencedUntil})` : ''}`,
      `Health:    ${healthLine(monitor)}`,
      `Severity:  ${monitor.severity}`,
      `Source:    ${plainText(source(monitor))}`,
      `${monitor.sourceType === 'condition' ? 'Fires on: ' : 'Threshold:'} ${plainText(threshold(monitor))}, every ${monitor.cadenceSeconds}s over ${monitor.evaluationWindowSeconds}s` +
        (monitor.forSeconds ? `, for ${monitor.forSeconds}s` : ''),
      `Channels:  ${(monitor.deliveryConfigs ?? []).map((entry) => entry.type).join(', ') || 'none'}`,
      `Groups:    ${(monitor.notificationGroupIds ?? []).join(', ') || 'none'}`,
      `Full configuration: ${selectedCommand()} monitors get <id> --json`,
    ].join('\n')
  );
}

export async function monitorsTemplatesCommand(): Promise<void> {
  const credential = await resolveCredential();
  const { templates } = await call(listMonitorTemplatesMonitorsTemplatesGet, credential);
  result(
    { templates },
    table([
      ['TEMPLATE', 'CATEGORY', 'DEFAULT THRESHOLD', 'DESCRIPTION'],
      ...templates.map((template) => [
        template.id,
        template.category,
        `${template.recommendedThreshold.comparator} ${template.recommendedThreshold.value}`,
        firstSentence(plainText(template.description)),
      ]),
    ])
  );
}

export interface MonitorsFiringsOptions {
  limit?: string;
  page?: string;
  open?: boolean;
  all?: boolean;
  since?: string;
}

function positive(value: string | undefined, flag: string, fallback: number, max: number): number {
  if (value === undefined) return fallback;
  const parsed = Number(value);
  if (!Number.isInteger(parsed) || parsed < 1 || parsed > max) {
    throw usageError(`${flag} must be a whole number from 1 to ${max}.`);
  }
  return parsed;
}

export async function monitorsFiringsCommand(
  id: string | undefined,
  options: MonitorsFiringsOptions
): Promise<void> {
  if (id !== undefined) checkId(id, 'monitor');
  if (options.open && options.all) {
    throw usageError('Choose one of --open or --all.');
  }
  const limit = positive(options.limit, '--limit', 50, 200);
  const page = positive(options.page, '--page', 1, 100_000);
  const since = options.since === undefined ? undefined : parseSince(options.since);
  const credential = await resolveCredential();
  const paging = { limit, offset: (page - 1) * limit };
  const response =
    id !== undefined && !options.open && !options.all && since === undefined
      ? await call(
          (request) => listMonitorFiringsMonitorsMonitorIdFiringsGet(id, paging, request),
          credential
        )
      : await call(
          (request) =>
            listMonitorFirings(
              {
                ...paging,
                monitor_id: id,
                open_only: options.open ? true : options.all ? false : undefined,
                since,
              },
              request
            ),
          credential
        );
  if (isJsonOutput()) {
    result(response);
    return;
  }
  if (response.firings.length === 0) {
    info('No firings.');
    return;
  }
  result(
    null,
    table([
      ['FIRING', ...(id === undefined ? ['MONITOR'] : []), 'STATE', 'STARTED', 'ENDED', 'VALUE'],
      ...response.firings.map((firing) => [
        firing.id,
        ...(id === undefined
          ? [plainText(String('monitorName' in firing ? firing.monitorName : firing.monitorId))]
          : []),
        firing.state,
        firing.startedAt,
        firing.endedAt ?? 'open',
        firing.queryValue === null || firing.queryValue === undefined
          ? '-'
          : String(firing.queryValue),
      ]),
    ])
  );
  if (response.hasMore) info(`More firings: --limit ${limit} --page ${page + 1}`);
}

const DURATION = /^(\d{1,6})([smhd])$/;
const DURATION_SECONDS = { s: 1, m: 60, h: 3600, d: 86_400 } as const;

/** `30m`, `6h`, `7d` as seconds; undefined when the flag is not given. */
function durationSeconds(value: string | undefined, flag: string): number | undefined {
  if (value === undefined) return undefined;
  const match = DURATION.exec(value);
  if (!match) throw usageError(`${flag} must be a duration such as 30m, 6h or 7d.`);
  return Number(match[1]) * DURATION_SECONDS[match[2] as keyof typeof DURATION_SECONDS];
}

export interface MonitorsChartOptions {
  window?: string;
  bucket?: string;
}

export async function monitorsChartCommand(
  id: string,
  options: MonitorsChartOptions
): Promise<void> {
  checkId(id, 'monitor');
  const windowSeconds = durationSeconds(options.window, '--window');
  const bucketSeconds = durationSeconds(options.bucket, '--bucket');
  const credential = await resolveCredential();
  const chart = await call(
    (request) =>
      getMonitorTimeseriesMonitorsMonitorIdTimeseriesGet(
        id,
        { window_seconds: windowSeconds, bucket_seconds: bucketSeconds },
        request
      ),
    credential,
    TIMEOUTS.MONITOR_QUERY_MS
  );
  if (isJsonOutput()) {
    result(chart);
    return;
  }
  if (chart.queryError) {
    throw new CliError(
      'query_failed',
      `The monitor's query failed: ${plainText(chart.queryError)}`
    );
  }
  const lines = [
    (chart.threshold
      ? `Threshold ${chart.threshold.comparator} ${chart.threshold.value}; `
      : 'No threshold line; ') +
      `one bucket every ${chart.bucketSeconds}s over ${chart.windowSeconds}s.`,
    table([
      ['TIME', 'VALUE'],
      ...chart.buckets.map((bucket) => [
        bucket.at,
        bucket.value === null || bucket.value === undefined ? '-' : String(bucket.value),
      ]),
    ]),
  ];
  if (chart.firings.length > 0) {
    lines.push(
      `Firings in the window: ${chart.firings
        .map((firing) => `${firing.state} from ${firing.startedAt} to ${firing.endedAt ?? 'now'}`)
        .join('; ')}`
    );
  }
  const groups = chart.groups ?? [];
  if (groups.length > 0) {
    lines.push(groupsLine(groups.length, chart.groupsTruncated));
  }
  result(null, lines.join('\n'));
}

// ── Changes ──

export interface MonitorsBodyOptions {
  file?: string;
}

export async function monitorsPreviewCommand(options: MonitorsBodyOptions): Promise<void> {
  const body = await readBody<MonitorPreviewRequest>(
    options.file,
    `${terminalCommand()} monitors preview`
  );
  const credential = await resolveCredential();
  const preview = await call<import('../generated/cloud.js').MonitorPreviewResult>(
    (request) => previewMonitorMonitorsPreviewPost(body, request),
    credential,
    TIMEOUTS.MONITOR_QUERY_MS
  );
  if (isJsonOutput()) {
    result(preview);
    return;
  }
  if (preview.query.error) {
    throw new CliError(
      'query_failed',
      `The monitor's query failed: ${plainText(preview.query.error)}`
    );
  }
  const { summary } = preview;
  result(
    null,
    [
      `Would have fired ${summary.wouldHaveFiredCount ?? 0} time${summary.wouldHaveFiredCount === 1 ? '' : 's'}` +
        (preview.windowSeconds ? ` in the last ${Math.round(preview.windowSeconds / 3600)}h` : '') +
        (summary.mostRecentFiringAt ? `, most recently at ${summary.mostRecentFiringAt}` : '') +
        '.',
      (preview.groups ?? []).length > 0
        ? groupsLine((preview.groups ?? []).length, summary.groupsTruncated)
        : `${preview.buckets.length} bucket${preview.buckets.length === 1 ? '' : 's'} of ${preview.bucketSeconds}s; --json shows ${preview.buckets.length === 1 ? 'it' : 'them'}.`,
      // A condition's queries: raw rows or a rollup, with the planner's row estimate.
      ...((preview.plans ?? []).length > 0
        ? [
            `Queries: ${(preview.plans ?? [])
              .map(
                (plan) =>
                  `${plainText(plan.query)} on ${plainText(plan.source)}` +
                  (plan.estimatedRows != null ? ` (about ${plan.estimatedRows} rows)` : '')
              )
              .join(', ')}.`,
          ]
        : []),
      ...(preview.cardPreview
        ? [
            `Alert preview: [${plainText(preview.cardPreview.heading)}] ${plainText(preview.cardPreview.headline)} (${plainText(preview.cardPreview.byline)})`,
            ...(preview.cardPreview.note ? [`Note: ${plainText(preview.cardPreview.note)}`] : []),
            ...(preview.cardPreview.warnings ?? []).map((w) => `Warning: ${plainText(w)}`),
          ]
        : []),
    ].join('\n')
  );
}

export async function monitorsCreateCommand(options: MonitorsBodyOptions): Promise<void> {
  const body = await readBody<MonitorCreate>(options.file, `${terminalCommand()} monitors create`);
  const credential = await resolveCredential();
  const monitor = await change(
    (request) => createMonitorMonitorsPost(body, request),
    credential,
    `check with \`${terminalCommand()} monitors list\``
  );
  result(monitor, `Created monitor "${plainText(monitor.name)}" (${monitor.id}).`);
}

export async function monitorsUpdateCommand(
  id: string,
  options: MonitorsBodyOptions
): Promise<void> {
  checkId(id, 'monitor');
  const body = await readBody<MonitorUpdate>(options.file, `${terminalCommand()} monitors update`);
  const credential = await resolveCredential();
  const monitor = await change(
    (request) => updateMonitorMonitorsMonitorIdPut(id, body, request),
    credential,
    `check with \`${terminalCommand()} monitors get ${shellArg(id)} --json\``
  );
  result(monitor, `Updated monitor "${plainText(monitor.name)}" (${monitor.id}).`);
}

export interface MonitorsDeleteOptions {
  yes?: boolean;
}

export async function monitorsDeleteCommand(
  id: string,
  options: MonitorsDeleteOptions
): Promise<void> {
  checkId(id, 'monitor');
  const credential = await resolveCredential();
  if (!options.yes) {
    // Name the monitor in the question only when someone is there to answer it.
    const question = canPrompt()
      ? `Delete monitor "${plainText(
          (await call((request) => getMonitorMonitorsMonitorIdGet(id, request), credential)).name
        )}"? Open alerts are closed and their channels told.`
      : `Delete monitor ${id}?`;
    const ok = await confirm(question, 'Pass --yes to delete without asking.');
    if (!ok) throw new CliError('cancelled', 'Nothing was deleted.');
  }
  await change(
    (request) => deleteMonitorMonitorsMonitorIdDelete(id, request),
    credential,
    `check with \`${terminalCommand()} monitors get ${shellArg(id)}\` (not_found means it was deleted)`
  );
  result({ deleted: true, id }, `Deleted monitor ${id}.`);
}

export interface MonitorsSilenceOptions {
  for?: string;
  until?: string;
  reason?: string;
}

/**
 * True only for an ISO date that exists: `Date.parse` rolls 2026-11-31 (or 11/31/2026) over
 * into December.
 */
function isCalendarDate(value: string): boolean {
  const match = /^(\d{4})-(\d{2})-(\d{2})T/.exec(value);
  if (!match) return false;
  const [year, month, day] = [Number(match[1]), Number(match[2]), Number(match[3])];
  const date = new Date(Date.UTC(year, month - 1, day));
  return date.getUTCMonth() === month - 1 && date.getUTCDate() === day;
}

/** `--for 2h` from now, or `--until` a time with a zone; exactly one of them. */
export function silencedUntil(options: MonitorsSilenceOptions, now = Date.now()): string {
  if ((options.for === undefined) === (options.until === undefined)) {
    throw usageError('Pass exactly one of --for (such as 2h) or --until (a time with a zone).');
  }
  if (options.for !== undefined) {
    const seconds = durationSeconds(options.for, '--for') ?? 0;
    if (seconds < 1) throw usageError('--for must be longer than 0.');
    return new Date(now + seconds * 1000).toISOString();
  }
  const until = options.until ?? '';
  const parsed = /(?:Z|[+-]\d{2}:?\d{2})$/.test(until) ? Date.parse(until) : Number.NaN;
  if (Number.isNaN(parsed) || !isCalendarDate(until)) {
    throw usageError('--until must be a valid ISO time with a zone, such as 2026-11-01T09:00:00Z.');
  }
  return new Date(parsed).toISOString();
}

export async function monitorsSilenceCommand(
  id: string,
  options: MonitorsSilenceOptions
): Promise<void> {
  checkId(id, 'monitor');
  const until = silencedUntil(options);
  const credential = await resolveCredential();
  const silence = await call(
    (request) =>
      silenceMonitorMonitorsMonitorIdSilencePost(
        id,
        { silencedUntil: until, reason: options.reason },
        request
      ),
    credential
  );
  result(
    silence,
    `Silenced monitor ${id} until ${silence.silencedUntil}. No new evaluations start until then.`
  );
}

export async function monitorsUnsilenceCommand(id: string): Promise<void> {
  checkId(id, 'monitor');
  const credential = await resolveCredential();
  await call((request) => unsilenceMonitorMonitorsMonitorIdSilenceDelete(id, request), credential);
  result({ unsilenced: true, id }, `Monitor ${id} is no longer silenced.`);
}

export interface MonitorsResolveOptions {
  reason?: string;
}

export async function monitorsResolveCommand(
  monitorId: string,
  firingId: string,
  options: MonitorsResolveOptions
): Promise<void> {
  checkId(monitorId, 'monitor');
  checkId(firingId, 'firing');
  const credential = await resolveCredential();
  const firing = await change(
    (request) =>
      resolveFiringMonitorsMonitorIdFiringsFiringIdResolvePost(
        monitorId,
        firingId,
        { reason: options.reason },
        request
      ),
    credential,
    `find firing ${shellArg(firingId)} in \`${terminalCommand()} monitors firings ${shellArg(monitorId)} --json\` (add --page 2, 3, … while hasMore is true until you find it; resolved means it was closed)`
  );
  result(firing, `Resolved firing ${firing.id}.`);
}
