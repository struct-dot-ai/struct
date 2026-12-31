/**
 * `struct dashboards list|get|create|update|delete|restore`: saved `struct.dashboard/v1`
 * documents, over the typed `/api/dashboards` operations. Struct keeps each version's text as
 * written, checks every save against the workspace's telemetry and runs each panel once; the
 * CLI prints what each panel showed and how each of its queries was read (rollups or raw rows,
 * rows read, seconds). `get` prints the document, so `get > d.json`, an edit and
 * `update --file d.json` round-trip. The server validates each document and checks access.
 * Every refusal keeps the server’s `code`.
 */

import { type Command, Option } from 'commander';
import {
  createDashboard,
  deleteDashboard,
  getDashboard,
  listDashboards,
  restoreDashboard,
  updateDashboard,
} from '../observability/client.js';
import type { DashboardIssue, DashboardPanelRead, ListDashboardsParams } from '../generated/cloud.js';
import { ApiError, maybeSavedError, toCliError, writeMayHaveSaved } from '../api/errors.js';
import {
  type Credential,
  edition,
  type Operation,
  resolveCredential,
} from '../observability/edition.js';
import { readTextInput, utf8Bytes } from '../cli/input.js';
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
import { integerOption } from '../cli/validation.js';
import { selectedCommand } from '../config/target.js';
import { TIMEOUTS } from '../constants.js';

type DashboardList = Awaited<ReturnType<typeof listDashboards>>['data'];
type DashboardSummary = Awaited<ReturnType<typeof deleteDashboard>>['data'];
type DashboardSaveResult = Awaited<ReturnType<typeof createDashboard>>['data'];
type DashboardDetail = Awaited<ReturnType<typeof getDashboard>>['data'];

export const DASHBOARD_VISIBILITIES = ['team', 'private'] as const;
type DashboardVisibility = (typeof DASHBOARD_VISIBILITIES)[number];

/** Ids and slugs are path segments: refuse anything that could change the request path. */
const DASHBOARD_ID = /^[A-Za-z0-9_-]{1,128}$/;
/** `DASHBOARD_MAX_TEXT_CHARS` on the server; longer is a 413 there, refused here first. */
const MAX_DOCUMENT_CHARS = 500_000;

export interface DashboardsListOptions {
  search?: string;
  folder?: string;
  visibility?: DashboardVisibility;
  deleted?: boolean;
  limit?: string;
  cursor?: string;
}

export interface DashboardsGetOptions {
  version?: string;
}

export interface DashboardsCreateOptions {
  file?: string;
  dryRun?: boolean;
}

export interface DashboardsUpdateOptions extends DashboardsCreateOptions {
  expectedVersion?: string;
}

export interface DashboardsDeleteOptions {
  yes?: boolean;
  expectedVersion?: string;
}

/** Fixed text: the value is not repeated, since a pasted secret can be mistaken for an id. */
function dashboardId(value: string): string {
  if (!DASHBOARD_ID.test(value)) {
    throw usageError(
      `Not a dashboard id or slug. Run \`${selectedCommand()} dashboards list\` to find one.`,
      'invalid_id'
    );
  }
  return value;
}

const issueLine = (issue: DashboardIssue) =>
  `  ${plainText(issue.where || '/')}: ${plainText(issue.problem)}`;

/**
 * Every refusal keeps the server's code (`dashboard_not_found`, `dashboard_conflict`, …).
 * A document Struct can't save (`dashboard_invalid`) lists each
 * problem at its JSON Pointer, in the message and as `errors`/`warnings` in the JSON error.
 */
function dashboardError(error: unknown): unknown {
  const mapped = toCliError(error);
  if (!(mapped instanceof ApiError) || mapped.code !== 'dashboard_invalid') return mapped;
  const detail = mapped.detail as { errors?: DashboardIssue[]; warnings?: DashboardIssue[] };
  const errors = detail.errors ?? [];
  const warnings = detail.warnings ?? [];
  return new CliError(
    mapped.code,
    [
      plainText(mapped.message),
      ...errors.map(issueLine),
      ...(warnings.length ? ['Warnings:', ...warnings.map(issueLine)] : []),
    ].join('\n'),
    mapped.exitCode,
    { errors, warnings }
  );
}

async function call<T>(
  operation: Operation<T>,
  credential?: Credential,
  timeout: number = TIMEOUTS.DEFAULT_REQUEST_MS
): Promise<T> {
  try {
    return await edition().call(
      (request) => operation({ ...request, timeout }),
      credential ?? (await resolveCredential())
    );
  } catch (error) {
    throw dashboardError(error);
  }
}

/**
 * A save runs the panels' queries before Struct answers. With no answer, or a 5xx that isn't
 * Struct's own refusal (`writeMayHaveSaved`), Struct may still have saved it, so say how to
 * check (`check`); the CLI never sends the save again by itself. A dry run saves nothing.
 */
async function save(
  operation: Operation<DashboardSaveResult>,
  credential: Credential,
  dryRun: boolean,
  check: string
): Promise<DashboardSaveResult> {
  try {
    return await call(operation, credential, TIMEOUTS.DASHBOARD_SAVE_MS);
  } catch (error) {
    if (!dryRun && writeMayHaveSaved(error)) throw maybeSavedError(error, 'the dashboard', check);
    throw error;
  }
}

const tooLarge = (length?: number) =>
  usageError(
    `The dashboard is ${length === undefined ? 'over 500,000' : length.toLocaleString('en-US')} characters; dashboards hold at most 500,000.`,
    'dashboard_too_large'
  );

/** The document's text exactly as written: Struct stores it as given. */
async function readDocument(file: string | undefined, command: string): Promise<string> {
  if (!file) {
    throw usageError(
      `${command} needs --file <path> (or --file - for stdin) with the dashboard as JSON.`
    );
  }
  const text = await readTextInput(file, {
    strictUtf8: true,
    maxBytes: utf8Bytes(MAX_DOCUMENT_CHARS),
    tooLarge: () => tooLarge(),
  });
  if (!text.trim()) throw usageError('The dashboard file is empty.', 'file_empty');
  // Characters as the server counts them (code points), not UTF-16 units.
  const length = [...text].length;
  if (length > MAX_DOCUMENT_CHARS) throw tooLarge(length);
  let parsed: unknown;
  try {
    parsed = JSON.parse(text);
  } catch {
    throw usageError(`${file === '-' ? 'stdin' : file} is not valid JSON.`, 'invalid_json');
  }
  if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) {
    throw usageError('The dashboard JSON must be an object.', 'invalid_json');
  }
  return text;
}

const day = (iso: string) => iso.replace('T', ' ').slice(0, 16);

function nextListCommand(
  params: ListDashboardsParams,
  limitGiven: boolean,
  cursor: string
): string {
  return [
    `${selectedCommand()} dashboards list`,
    ...(params.search ? [`--search ${shellArg(params.search)}`] : []),
    ...(params.folder ? [`--folder ${shellArg(params.folder)}`] : []),
    ...(params.visibility ? [`--visibility ${params.visibility}`] : []),
    ...(params.deleted ? ['--deleted'] : []),
    ...(limitGiven ? [`--limit ${params.limit}`] : []),
    `--cursor ${shellArg(cursor)}`,
  ].join(' ');
}

/** Sent as given: Struct matches a folder exactly, spaces included. Lengths in code points. */
function textOption(flag: string, value: string | undefined, max: number): string | undefined {
  if (value === undefined) return undefined;
  if (!value.trim() || [...value].length > max) {
    throw usageError(`${flag} must be 1 to ${max} characters.`);
  }
  return value;
}

export async function dashboardsListCommand(options: DashboardsListOptions): Promise<void> {
  if (options.cursor === '') throw usageError('--cursor cannot be empty.');
  const search = textOption('--search', options.search, 200);
  const folder = textOption('--folder', options.folder, 120);
  const params: ListDashboardsParams = {
    ...(search ? { search } : {}),
    ...(folder ? { folder } : {}),
    ...(options.visibility ? { visibility: options.visibility } : {}),
    ...(options.deleted ? { deleted: true } : {}),
    ...(options.cursor !== undefined ? { cursor: options.cursor } : {}),
    limit: integerOption('--limit', options.limit, 1, 100) ?? 25,
  };
  const page = await call<DashboardList>((request) => listDashboards(params, request));
  const lines = page.dashboards.map((item) =>
    [
      item.id,
      day(options.deleted && item.deletedAt ? item.deletedAt : item.updatedAt),
      item.visibility,
      `v${item.latestVersion}`,
      `${item.panelCount} panel${item.panelCount === 1 ? '' : 's'}`,
      plainText(item.folder ? `${item.folder}/${item.title}` : item.title),
    ].join('  ')
  );
  result(page, lines.length ? lines.join('\n') : undefined);
  if (!isJsonOutput()) {
    if (!lines.length) info(options.deleted ? 'No deleted dashboards.' : 'No dashboards found.');
    if (page.nextCursor) {
      info(`More: ${nextListCommand(params, options.limit !== undefined, page.nextCursor)}`);
    }
  }
}

/** The title the version itself saved; the dashboard's title is the latest version's. */
function versionTitle(detail: DashboardDetail): string {
  try {
    const { title } = JSON.parse(detail.documentText) as { title?: unknown };
    if (typeof title === 'string' && title.trim()) return title;
  } catch {
    // Not a JSON object: the dashboard's title.
  }
  return detail.dashboard.title;
}

export async function dashboardsGetCommand(
  id: string,
  options: DashboardsGetOptions
): Promise<void> {
  const target = dashboardId(id);
  const version = integerOption('--version', options.version, 1, 1_000_000);
  const detail = await call<DashboardDetail>((request) =>
    getDashboard(target, version === undefined ? undefined : { version }, request)
  );
  // Text mode: the document is the data (stdout), byte for byte with no newline added, so
  // `get > d.json` saves exactly what Struct stores; the description is for the reader (stderr).
  if (isJsonOutput()) result(detail);
  else process.stdout.write(detail.documentText);
  if (!isJsonOutput()) {
    const { dashboard, version: saved } = detail;
    info(
      [
        `\n${plainText(versionTitle(detail))}`,
        `${dashboard.visibility}, version ${saved.version} of ${dashboard.latestVersion}, saved ${day(saved.savedAt)} UTC by ${plainText(saved.author.name)}`,
        dashboard.link,
      ].join('\n')
    );
  }
}

const STATUS_WIDTH = 'timed_out'.length;

const SOURCES = { rollup: 'rollups', raw: 'raw rows', mixed: 'rollups and raw rows' } as const;

/** How the save check read one query of a panel (DASH-SAVE-PLAN): where from, what ClickHouse
 * reported it reading, whether the dashboard read budget stopped it, and why raw rows. */
function readText(read: DashboardPanelRead): string {
  const parts = [
    read.source ? SOURCES[read.source] : 'not planned',
    ...(read.readRows != null
      ? [`${read.readRows.toLocaleString('en-US')} rows read in ${read.seconds ?? 0} s`]
      : []),
    ...(read.stopped ? [`stopped at the dashboard ${read.stopped} limit`] : []),
  ];
  const why = read.reason ? ` (${plainText(read.reason)})` : '';
  return `${plainText(read.query)}: ${parts.join(', ')}${why}`;
}

/** The save's outcome, panel by panel, then the link: what the person reviews. */
function saveText(outcome: DashboardSaveResult, created: boolean): string {
  const { dashboard } = outcome;
  const name = dashboard
    ? `"${plainText(dashboard.dashboard.title)}" (${dashboard.dashboard.id})`
    : 'the dashboard';
  const version = dashboard?.version.version;
  let headline: string;
  if (outcome.dryRun) {
    headline = !outcome.changed
      ? `Dry run: ${name} already matches version ${version}; nothing would change.`
      : created
        ? 'Dry run: the dashboard can be created; nothing was saved.'
        : `Dry run: would save version ${(dashboard?.dashboard.latestVersion ?? 0) + 1} of ${name}; nothing was saved.`;
  } else if (!outcome.changed) {
    headline = `No change: ${name} is already at version ${version}.`;
  } else {
    headline = created ? `Created ${name}, version 1.` : `Saved version ${version} of ${name}.`;
  }
  const width = Math.max(0, ...outcome.panels.map((panel) => panel.panelId.length));
  const under = ' '.repeat(2 + width + 2);
  const panels = outcome.panels.flatMap((panel) => [
    [
      `  ${plainText(panel.panelId).padEnd(width)}`,
      panel.status.padEnd(STATUS_WIDTH),
      ...(panel.message ? [plainText(panel.message)] : []),
    ]
      .join('  ')
      .trimEnd(),
    ...(panel.reads ?? []).map((read) => under + readText(read)),
  ]);
  const changes = outcome.changes?.summary;
  return [
    headline,
    ...(panels.length ? ['Panels:', ...panels] : []),
    ...(changes
      ? [`Changes: ${changes.added} added, ${changes.removed} removed, ${changes.changed} changed.`]
      : []),
    ...(outcome.link ? [outcome.link] : []),
  ].join('\n');
}

function printSave(outcome: DashboardSaveResult, created: boolean): void {
  result(outcome, saveText(outcome, created));
  if (!isJsonOutput() && outcome.warnings.length) {
    info(['Warnings:', ...outcome.warnings.map(issueLine)].join('\n'));
  }
}

export async function dashboardsCreateCommand(options: DashboardsCreateOptions): Promise<void> {
  const document = await readDocument(options.file, `${selectedCommand()} dashboards create`);
  const dryRun = options.dryRun === true;
  const credential = await resolveCredential();
  const outcome = await save(
    (request) => createDashboard({ document, dryRun }, request),
    credential,
    dryRun,
    `check with \`${selectedCommand()} dashboards list\``
  );
  printSave(outcome, true);
}

export async function dashboardsUpdateCommand(
  id: string,
  options: DashboardsUpdateOptions
): Promise<void> {
  const target = dashboardId(id);
  const expectedVersion = integerOption(
    '--expected-version',
    options.expectedVersion,
    1,
    1_000_000
  );
  if (expectedVersion === undefined) {
    throw usageError(
      `--expected-version is required: the latest version you reviewed (\`${selectedCommand()} dashboards get <id> --json\` shows it).`
    );
  }
  const document = await readDocument(options.file, `${selectedCommand()} dashboards update`);
  const dryRun = options.dryRun === true;
  const credential = await resolveCredential();
  const outcome = await save(
    (request) => updateDashboard(target, { document, expectedVersion, dryRun }, request),
    credential,
    dryRun,
    `check with \`${selectedCommand()} dashboards get ${target} --json\``
  );
  printSave(outcome, false);
}

/**
 * Delete (restorable for 30 days). Struct deletes only if the latest version is the one
 * reviewed: `--expected-version`, or else the latest version this command reads just before
 * the delete. The read also turns a slug into the id the delete needs. One login for both.
 */
export async function dashboardsDeleteCommand(
  id: string,
  options: DashboardsDeleteOptions
): Promise<void> {
  const target = dashboardId(id);
  const expected = integerOption('--expected-version', options.expectedVersion, 1, 1_000_000);
  const credential = await resolveCredential();
  const { dashboard: current } = await call<DashboardDetail>(
    (request) => getDashboard(target, undefined, request),
    credential
  );
  if (!options.yes) {
    const ok = await confirm(
      canPrompt()
        ? `Delete dashboard "${plainText(current.title)}"? It can be restored for 30 days.`
        : `Delete dashboard ${current.id}?`,
      'Pass --yes to delete without asking.'
    );
    if (!ok) throw new CliError('cancelled', 'Nothing was deleted.');
  }
  const deleted = await call<DashboardSummary>(
    (request) =>
      deleteDashboard(current.id, { expectedVersion: expected ?? current.latestVersion }, request),
    credential
  );
  result(
    deleted,
    `Deleted "${plainText(deleted.title)}" (${deleted.id}). Restore it within 30 days with \`${selectedCommand()} dashboards restore ${deleted.id}\`.`
  );
}

export async function dashboardsRestoreCommand(id: string): Promise<void> {
  const target = dashboardId(id);
  const restored = await call<DashboardSummary>((request) => restoreDashboard(target, request));
  result(
    restored,
    `Restored "${plainText(restored.title)}" (${restored.id}) at version ${restored.latestVersion}.\n${restored.link}`
  );
}

export function registerDashboardCommands(program: Command): void {
  const { monitoringCommand: cmd, dashboardAccess, dashboardVisibility } = edition().text;
  const dashboards = program
    .command('dashboards')
    .description(
      'Saved dashboards: struct.dashboard/v1 documents, checked against your telemetry on every save'
    )
    .addHelpText(
      'after',
      `
Every save checks the document and runs each panel's queries once, then reports each panel:
has_data, empty, error, timed_out or not_run. A panel without data never blocks the save; an
invalid document does (dashboard_invalid, with each problem at its JSON Pointer).
${dashboardAccess}`
    );
  dashboards
    .command('list')
    .description('List dashboards you can read, most recently changed first')
    .option('--search <words>', 'only dashboards with these words in the title or folder')
    .option('--folder <folder>', 'only dashboards in this folder')
    .addOption(
      new Option('--visibility <visibility>', 'only team or private dashboards').choices(
        DASHBOARD_VISIBILITIES
      )
    )
    .option('--deleted', 'list deleted dashboards you can restore instead')
    .option('--limit <n>', 'how many to show, 1 to 100 (default: 25)')
    .option('--cursor <cursor>', 'continue from the nextCursor of an earlier page')
    .action(async (options: DashboardsListOptions) => {
      await dashboardsListCommand(options);
    });
  dashboards
    .command('get')
    .description('Print a dashboard: its JSON document on stdout, or the full answer with --json')
    .argument('<id>', 'dashboard id or slug')
    .option('--version <n>', 'a saved version instead of the latest')
    .action(async (id: string, options: DashboardsGetOptions) => {
      await dashboardsGetCommand(id, options);
    });
  dashboards
    .command('create')
    .description('Save a new dashboard from a struct.dashboard/v1 JSON file')
    .option('--file <path>', 'the dashboard document (required; - reads stdin)')
    .option('--dry-run', 'check the document and run its panels without saving')
    .addHelpText(
      'after',
      `
${dashboardVisibility}
Try it first:
  ${cmd} dashboards create --file dashboard.json --dry-run`
    )
    .action(async (options: DashboardsCreateOptions) => {
      await dashboardsCreateCommand(options);
    });
  dashboards
    .command('update')
    .description('Save the whole document as a new version of a dashboard')
    .argument('<id>', 'dashboard id or slug')
    .option('--file <path>', 'the whole dashboard document (required; - reads stdin)')
    .option(
      '--expected-version <n>',
      'the latest version you reviewed (required); refused if the dashboard changed since'
    )
    .option('--dry-run', 'check the document and show what would change, without saving')
    .addHelpText(
      'after',
      `
Struct saves the version only if the dashboard is still at --expected-version
(dashboard_conflict otherwise). Take the document and version from the same answer:
  ${cmd} dashboards get <id> --json > d.json
  jq -j .documentText d.json > dashboard.json   # then edit dashboard.json
  ${cmd} dashboards update <id> --file dashboard.json --expected-version "$(jq .version.version d.json)" --dry-run`
    )
    .action(async (id: string, options: DashboardsUpdateOptions) => {
      await dashboardsUpdateCommand(id, options);
    });
  dashboards
    .command('delete')
    .description('Delete a dashboard; it can be restored for 30 days')
    .argument('<id>', 'dashboard id or slug')
    .option('--yes', 'delete without asking (required without a terminal)')
    .option(
      '--expected-version <n>',
      'the latest version you reviewed; refused if the dashboard changed since (default: the latest now)'
    )
    .action(async (id: string, options: DashboardsDeleteOptions) => {
      await dashboardsDeleteCommand(id, options);
    });
  dashboards
    .command('restore')
    .description('Restore a dashboard deleted in the last 30 days, with every version')
    .argument('<id>', `dashboard id, from \`${cmd} dashboards list --deleted\``)
    .action(async (id: string) => {
      await dashboardsRestoreCommand(id);
    });
}
