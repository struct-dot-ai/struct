/**
 * `struct telemetry usage`: how much telemetry the workspace has sent Struct, and its allowance.
 *
 * A read over `GET /api/telemetry/usage`, for workspace admins (as the Usage tab is; the server
 * checks it, the CLI never pre-checks roles). Shows the period's metered bytes (the billable
 * figure: request bodies after decompression), wire bytes, requests and records, by signal and by
 * encoding, then this calendar month's (UTC) Observability plan (Free, Team or Enterprise) with its
 * included amount, what billing has counted against it and Team's estimated usage charge, the
 * workspace's own monthly cap (when an admin set one in Settings) and block.
 * Sizes use decimal units, as the plans do: 1 GB is 1,000,000,000 bytes.
 * It buys nothing: Team is bought or cancelled only by a workspace admin in the web app, after an
 * exact price preview. With `--json`, prints the server's answer as one line.
 */

import { getTelemetryUsage } from '../generated/cloud.js';
import type {
  TelemetryAllowance,
  TelemetryIngestBlock,
  TelemetryPlan,
  TelemetryUsage,
  TelemetryWorkspaceCap,
} from '../generated/cloud.js';
import { ApiError } from '../api/errors.js';
import { callSetup } from '../api/setup.js';
import { resolveCredential } from '../auth/credentials.js';
import { CliError, isJsonOutput, plainText, result, usageError } from '../cli/runtime.js';
import { TIMEOUTS } from '../constants.js';
import { parseSince } from './artifacts.js';

export interface TelemetryUsageOptions {
  month?: string;
  since?: string;
  until?: string;
}

const MONTH = /^\d{4}-(0[1-9]|1[0-2])$/;

/** The query the options ask for. Bounds (how far back, how long a range) are the server's. */
export function usageQuery(
  options: TelemetryUsageOptions,
  now = Date.now()
): { month?: string; start?: string; end?: string } {
  if (options.month !== undefined && (options.since !== undefined || options.until !== undefined)) {
    throw usageError('Give --month, or --since (and --until), not both.');
  }
  if (options.until !== undefined && options.since === undefined) {
    throw usageError('--until needs --since.');
  }
  if (options.month !== undefined) {
    if (!MONTH.test(options.month)) {
      throw usageError('--month is a calendar month in UTC written YYYY-MM, such as 2026-10.');
    }
    return { month: options.month };
  }
  if (options.since !== undefined) {
    return {
      start: parseSince(options.since, now),
      end:
        options.until === undefined ? new Date(now).toISOString() : untilTime(options.until, now),
    };
  }
  return {};
}

/** `--until` takes what `--since` takes; its refusal names `--until`. */
function untilTime(value: string, now: number): string {
  try {
    return parseSince(value, now);
  } catch (error) {
    if (error instanceof CliError && error.code === 'usage_error') {
      throw usageError(error.message.replace(/^--since\b/, '--until'));
    }
    throw error;
  }
}

/** Decimal units, as the allowance is written. */
export function sizeText(bytes: number): string {
  if (bytes >= 1_000_000_000) return `${(bytes / 1_000_000_000).toFixed(2)} GB`;
  if (bytes >= 1_000_000) return `${(bytes / 1_000_000).toFixed(1)} MB`;
  if (bytes >= 1_000) return `${(bytes / 1_000).toFixed(1)} kB`;
  return `${bytes} B`;
}

const day = (iso: string) => iso.slice(0, 10);
const minute = (iso: string) => `${iso.slice(0, 10)} ${iso.slice(11, 16)} UTC`;

function periodLine(usage: TelemetryUsage): string {
  const { kind, start, end } = usage.period;
  if (kind === 'current_month') return `This calendar month (UTC), from ${day(start)} so far`;
  if (kind === 'month') {
    const label = new Date(start).toLocaleString('en-US', {
      month: 'long',
      year: 'numeric',
      timeZone: 'UTC',
    });
    return `${label} (UTC)`;
  }
  return `From ${minute(start)} to ${minute(end)}`;
}

interface UsageRow {
  name: string;
  meteredBytes: number;
  wireBytes: number;
  requests: number;
}

function table(header: string, rows: UsageRow[]): string[] {
  const cells = [
    [header, 'METERED', 'WIRE', 'REQUESTS'],
    ...rows.map((row) => [
      plainText(row.name) || '(none)',
      sizeText(row.meteredBytes),
      sizeText(row.wireBytes),
      row.requests.toLocaleString('en-US'),
    ]),
  ];
  const widths = cells[0].map((_, column) => Math.max(...cells.map((row) => row[column].length)));
  return cells.map((row) =>
    row
      .map((cell, column) => cell.padEnd(widths[column]))
      .join('  ')
      .trimEnd()
  );
}

// About the allowance only: whether telemetry is accepted is the Ingest line's to say, and a paid
// workspace can be blocked at a cap of its own.
const PLAN_LINES: Record<string, string> = {
  paid: 'Plan: paid. No included amount is set, so the plan itself sets no monthly limit.',
  exempt: 'Plan: billing does not apply to this workspace, so no allowance applies.',
  billing_disabled: 'Plan: billing is off on this Struct server, so no allowance applies.',
  unclaimed:
    'Plan: nobody has claimed this workspace yet; the monthly allowance applies once it is claimed.',
  unknown: 'Plan: unknown (Struct could not learn it), so no included amount is shown.',
};

const BLOCK_REASONS: Record<string, string> = {
  free_allowance: ' (the free allowance is used up)',
  // The cause of the recorded block: after a raise it can outlast the cap shown above.
  workspace_cap: " (the workspace's own monthly cap caused this block)",
};

const money = (cents: number) => `$${(cents / 100).toFixed(2)}`;

function levelText(usedBytes: number, includedBytes: number): string {
  if (usedBytes >= includedBytes) return ': over the included amount';
  return usedBytes * 100 >= includedBytes * 80 ? ': near the included amount' : '';
}

/** This month's Observability plan, as billed: its included amount and Team's estimated charge. */
export function planLines(plan: TelemetryPlan): string[] {
  const included = plan.includedBytes;
  if (plan.tier === 'contract') {
    return [
      'Plan: Enterprise (a contract with Struct; the contract sets the price).',
      included !== null && included !== undefined && included > 0
        ? `This month: ${sizeText(plan.usedBytes)} of ${sizeText(included)} included.`
        : `This month: ${sizeText(plan.usedBytes)} counted.`,
    ];
  }
  const includedBytes = included ?? 0;
  const share = includedBytes > 0 ? Math.floor((plan.usedBytes * 100) / includedBytes) : 0;
  const lines =
    plan.tier === 'team'
      ? [
          `Plan: Team, ${money(plan.monthlyPriceCents ?? 0)} a month with ${sizeText(includedBytes)} ` +
            `included each calendar month (UTC), then ${money(plan.overageCentsPerGb ?? 0)} per GB.`,
          `This month: ${sizeText(plan.usedBytes)} of ${sizeText(includedBytes)} (${share}%).`,
          `Estimated usage charge so far: ${money(plan.estimatedUsageChargeCents ?? 0)} for ` +
            `${(plan.overageGb ?? 0).toLocaleString('en-US')} GB past the included amount ` +
            '(before tax, on top of the monthly price).',
        ]
      : [
          `Plan: Free, ${sizeText(includedBytes)} included each calendar month (UTC).`,
          `This month: ${sizeText(plan.usedBytes)} of ${sizeText(includedBytes)} (${share}%)` +
            `${includedBytes > 0 ? levelText(plan.usedBytes, includedBytes) : ''}.`,
        ];
  if (plan.countedByBilling) {
    lines.push("Counted as billed, up to about an hour behind this month's usage in Struct.");
  }
  return lines;
}

/** The plan (or allowance), cap and block lines: always about this calendar month (UTC). */
export function allowanceLines(
  allowance: TelemetryAllowance,
  block: TelemetryIngestBlock,
  cap?: TelemetryWorkspaceCap | null,
  plan?: TelemetryPlan | null
): string[] {
  const lines: string[] = [];
  const included = allowance.includedBytes;
  if (plan) {
    lines.push(...planLines(plan));
    lines.push('Change the plan in Struct: Settings, Plan (workspace admins).');
  } else if (included !== null && included !== undefined && included > 0) {
    const share = Math.floor((allowance.usedBytes * 100) / included);
    const state =
      allowance.level === 'over'
        ? ': over the included amount'
        : allowance.level === 'near'
          ? ': near the included amount'
          : '';
    lines.push(`Plan: free, ${sizeText(included)} included each calendar month (UTC).`);
    lines.push(
      `This month: ${sizeText(allowance.usedBytes)} of ${sizeText(included)} (${share}%)${state}.`
    );
  } else {
    lines.push(PLAN_LINES[allowance.planKind] ?? PLAN_LINES.unknown);
    lines.push(`This month: ${sizeText(allowance.usedBytes)} sent.`);
  }
  const capBytes = cap?.capBytes;
  if (capBytes !== null && capBytes !== undefined && capBytes > 0) {
    // Struct enforces a workspace's own cap only where billing applies, as the web card says.
    const unenforced = allowance.planKind === 'exempt' || allowance.planKind === 'billing_disabled';
    lines.push(
      `Cap: ${sizeText(capBytes)} each calendar month (UTC), set by a workspace admin; ` +
        (unenforced
          ? 'Struct does not enforce it while billing does not apply to this workspace.'
          : 'past it telemetry is refused with 429 until the month ends or the cap is raised.')
    );
  }
  if (block.blocked && block.blockedUntil) {
    const why = (block.reason && BLOCK_REASONS[block.reason]) ?? '';
    lines.push(`Ingest: blocked until ${minute(block.blockedUntil)}${why}.`);
  } else {
    lines.push('Ingest: not blocked.');
  }
  return lines;
}

export function usageText(usage: TelemetryUsage): string {
  const totals = usage.totals;
  const records = totals.recordsPartial
    ? `${totals.records.toLocaleString('en-US')} (partial: ` +
      `${(totals.requests - totals.requestsWithRecordCount).toLocaleString('en-US')} requests, ` +
      'such as JSON bodies, carried no record count)'
    : totals.records.toLocaleString('en-US');
  return [
    periodLine(usage),
    `Metered:  ${sizeText(totals.meteredBytes)} (request bodies after decompression; the billable figure)`,
    `Wire:     ${sizeText(totals.wireBytes)}`,
    `Requests: ${totals.requests.toLocaleString('en-US')}`,
    `Records:  ${records}`,
    '',
    ...(usage.bySignal.length
      ? [
          ...table(
            'SIGNAL',
            usage.bySignal.map((row) => ({ ...row, name: row.signal }))
          ),
          '',
          ...table(
            'ENCODING',
            usage.byEncoding.map((row) => ({ ...row, name: row.encoding }))
          ),
          '',
        ]
      : []),
    ...allowanceLines(usage.allowance, usage.block, usage.cap, usage.plan),
  ].join('\n');
}

/** Refusals that need a clearer word than the server's generic one. */
function refined(error: unknown): unknown {
  if (error instanceof ApiError && error.code === 'admin_required') {
    return new CliError(
      'admin_required',
      'Only workspace admins can read telemetry usage. Ask an admin of this workspace, or log in as one.'
    );
  }
  return error;
}

export async function telemetryUsageCommand(options: TelemetryUsageOptions): Promise<void> {
  const query = usageQuery(options);
  const credential = await resolveCredential();
  let usage: TelemetryUsage;
  try {
    usage = await callSetup(
      (request) => getTelemetryUsage(query, { ...request, timeout: TIMEOUTS.TELEMETRY_USAGE_MS }),
      credential
    );
  } catch (error) {
    throw refined(error);
  }
  if (isJsonOutput()) {
    result(usage);
    return;
  }
  result(null, usageText(usage));
}
