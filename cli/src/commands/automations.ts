/**
 * `struct agent automations …`: run a Struct agent on a schedule and deliver the result to
 * Slack and/or email.
 *
 * Every command is a thin layer over the typed `/api/scheduled-agents` routes. The
 * server owns the rules: it validates the cron (five fields, occurrences at least an hour apart), the IANA
 * timezone and email addresses, resolves `#channel` names, joins Struct's Slack bot to
 * public channels (or refuses an archived channel or a private one without the bot), and computes the next run.
 * The CLI only turns `--daily`/`--weekly` into a cron expression and shows what the
 * server says; it does no next-run maths. Any member can use automations when the
 * workspace's plan includes them (`plan_required` otherwise).
 */

import type { AxiosRequestConfig, AxiosResponse } from 'axios';
import {
  createScheduledAgentScheduledAgentsPost,
  deleteScheduledAgentScheduledAgentsAgentIdDelete,
  getScheduledAgentScheduledAgentsAgentIdGet,
  listScheduledAgentPresetsScheduledAgentsPresetsGet,
  listScheduledAgentRunsScheduledAgentsAgentIdRunsGet,
  listScheduledAgentsScheduledAgentsGet,
  triggerScheduledAgentScheduledAgentsAgentIdTriggerPost,
  updateScheduledAgentScheduledAgentsAgentIdPut,
} from '../generated/cloud.js';
import type {
  CreateScheduledAgentRequest,
  ScheduledAgent,
  ScheduledAgentRun,
  UpdateScheduledAgentRequest,
} from '../generated/cloud.js';
import { ApiError } from '../api/errors.js';
import { callSetup } from '../api/setup.js';
import { type Credential, resolveCredential } from '../auth/credentials.js';
import { readTextInput } from '../cli/input.js';
import { CliError, confirm, info, plainText, result, usageError } from '../cli/runtime.js';
import { integerOption } from '../cli/validation.js';
import { selectedCommand, terminalCommand } from '../config/target.js';
import { TIMEOUTS } from '../constants.js';

type Scope = NonNullable<CreateScheduledAgentRequest['scopes']>[number];
type Target = NonNullable<CreateScheduledAgentRequest['deliveryTargets']>[number];
/** A target as the API returns it (email `to` is always a list). */
type StoredTarget = NonNullable<ScheduledAgent['deliveryTargets']>[number];

/** Extra guidance for the server's typed refusals, in CLI terms. */
const REFUSAL_HINTS: Record<string, string> = {
  plan_required: "Automations are not on your workspace's plan.",
  slack_not_connected: `Run \`${terminalCommand()} connect slack\`.`,
  invalid_agent_type: `Run \`${terminalCommand()} agent automations presets\` to see them.`,
  automation_not_found: `Run \`${terminalCommand()} agent automations list\` to see the ids.`,
  run_in_progress: 'Wait for it to finish, then try again.',
};

async function call<T>(
  operation: (options: AxiosRequestConfig) => Promise<AxiosResponse<T>>,
  credential: Credential
): Promise<T> {
  try {
    return await callSetup(operation, credential);
  } catch (error) {
    const hint = error instanceof ApiError ? REFUSAL_HINTS[error.code] : undefined;
    throw hint && error instanceof ApiError
      ? new CliError(error.code, `${error.message} ${hint}`)
      : error;
  }
}

/** Restrict ids to safe URL path characters; real ids come from the automations list. */
function automationId(id: string): string {
  const value = id.trim();
  if (!/^[A-Za-z0-9][A-Za-z0-9-]{0,63}$/.test(value)) {
    throw usageError(
      `Give an automation id (from \`${terminalCommand()} agent automations list\`).`,
      'invalid_id'
    );
  }
  return value;
}

// --- Display -----------------------------------------------------------------------
// Text mode prints server- and user-provided strings (ids, titles, channels, scope ids,
// emails, instructions, error text) only after plainText (one line) or blockText
// (multi-line), so a stored value cannot clear or forge terminal output. JSON stays raw.

/** Multi-line text with control characters removed (newlines and tabs kept). */
function blockText(text: string): string {
  return text.replace(/[\p{Cc}\u2028\u2029]/gu, (c) => (c === '\n' || c === '\t' ? c : ' '));
}

function sourceLabel(agent: ScheduledAgent): string {
  const scopes = agent.scopes ?? [];
  if (scopes.length === 0) return 'all sources';
  return scopes
    .map((scope) => {
      switch (scope.sourceType) {
        case 'slack':
          return `slack:${scope.scopeConfig.channelId}`;
        case 'asana':
          return `asana:${scope.scopeConfig.projectGid}`;
        case 'jira':
          return `jira:${scope.scopeConfig.projectKey}`;
        case 'linear':
          return `linear:${scope.scopeConfig.teamId}`;
        case 'github':
          return `github:${scope.scopeConfig.owner}/${scope.scopeConfig.repo}`;
      }
    })
    .join(', ');
}

function deliveryLabel(agent: ScheduledAgent): string {
  const targets = agent.deliveryTargets ?? [];
  if (targets.length === 0) return 'nowhere';
  return targets
    .map((target) =>
      target.deliveryType === 'slack'
        ? `slack:${target.config.channelId}`
        : `email:${target.config.to.join(',')}`
    )
    .join(', ');
}

function title(agent: ScheduledAgent): string {
  return plainText(agent.title?.trim() || '(untitled)');
}

function listLine(agent: ScheduledAgent): string {
  return [
    plainText(agent.id),
    agent.enabled ? 'on ' : 'off',
    title(agent),
    `| ${plainText(agent.scheduleDescription)}`,
    `| next: ${plainText(agent.nextRunAt ?? '-')}`,
    `| deliver: ${plainText(deliveryLabel(agent))}`,
  ].join('  ');
}

function details(agent: ScheduledAgent): string {
  const lines = [
    `${title(agent)}  (${agent.enabled ? 'on' : 'off'})`,
    `id:        ${plainText(agent.id)}`,
    `schedule:  ${plainText(agent.scheduleDescription)}`,
    `cron:      ${plainText(agent.cronExpression)}`,
    `timezone:  ${plainText(agent.timezone)}`,
    `next run:  ${plainText(agent.nextRunAt ?? '- (off)')}`,
    `source:    ${plainText(sourceLabel(agent))}`,
    `deliver:   ${plainText(deliveryLabel(agent))}`,
  ];
  for (const target of agent.deliveryTargets ?? []) {
    if (target.deliveryType === 'email' && target.config.subject) {
      lines.push(`subject:   ${plainText(target.config.subject)}`);
    }
  }
  lines.push(
    `preset:    ${plainText(agent.agentType)}`,
    `created:   ${plainText(agent.createdAt)}`,
    '',
    'instructions:'
  );
  lines.push(blockText(agent.instructions || agent.customPrompt || agent.taskPrompt || ''));
  return lines.join('\n');
}

function duration(run: ScheduledAgentRun): string {
  if (!run.completedAt) return '';
  const seconds = Math.max(
    0,
    Math.round((Date.parse(run.completedAt) - Date.parse(run.startedAt)) / 1000)
  );
  return seconds < 60 ? `${seconds}s` : `${Math.floor(seconds / 60)}m ${seconds % 60}s`;
}

function runLine(run: ScheduledAgentRun): string {
  const parts = [plainText(run.startedAt), plainText(run.status).padEnd(20)];
  const took = duration(run);
  if (took) parts.push(took);
  if (run.output?.slackPermalink) parts.push(plainText(run.output.slackPermalink));
  if (run.errorMessage) parts.push(plainText(run.errorMessage));
  return parts.join('  ');
}

// --- Flags ----------------------------------------------------------------------------

const WEEKDAYS: Record<string, number> = {
  sun: 0,
  mon: 1,
  tue: 2,
  wed: 3,
  thu: 4,
  fri: 5,
  sat: 6,
};

const WEEKLY =
  /^(sun(?:day)?|mon(?:day)?|tue(?:sday)?|wed(?:nesday)?|thu(?:rsday)?|fri(?:day)?|sat(?:urday)?)@(\d{1,2}:\d{2})$/;

/** HH:MM (24-hour); the whole value must be the time, nothing before or after it. */
function clock(value: string, flag: string): { hour: number; minute: number } {
  const match = /^(\d{1,2}):(\d{2})$/.exec(value);
  const hour = match ? Number(match[1]) : NaN;
  const minute = match ? Number(match[2]) : NaN;
  if (!match || hour > 23 || minute > 59) {
    throw usageError(`${flag} takes a 24-hour time such as 09:00.`);
  }
  return { hour, minute };
}

export interface ScheduleOptions {
  cron?: string;
  daily?: string;
  weekly?: string;
}

/**
 * The cron expression for `--cron`, `--daily HH:MM` or `--weekly day@HH:MM` (a direct
 * mapping, no date maths), or undefined when none is given. The server validates it.
 */
export function cronFromOptions(options: ScheduleOptions): string | undefined {
  const given = [options.cron, options.daily, options.weekly].filter((v) => v !== undefined);
  if (given.length > 1) {
    throw usageError('Pass one of --cron, --daily or --weekly.');
  }
  if (options.cron !== undefined) {
    const cron = options.cron.trim().split(/\s+/).join(' ');
    if (!cron) throw usageError('--cron needs a cron expression such as "0 9 * * 1".');
    return cron;
  }
  if (options.daily !== undefined) {
    const { hour, minute } = clock(options.daily.trim(), '--daily');
    return `${minute} ${hour} * * *`;
  }
  if (options.weekly !== undefined) {
    // The whole argument must match: `mon@09:00@17:00` or `monsoon@09:00` are typos the
    // server cannot see once they become a valid cron.
    const match = WEEKLY.exec(options.weekly.trim().toLowerCase());
    const weekday = WEEKDAYS[match?.[1]?.slice(0, 3) ?? ''];
    const time = match?.[2];
    if (weekday === undefined || time === undefined) {
      throw usageError('--weekly takes a day and a time such as mon@09:00.');
    }
    const { hour, minute } = clock(time, '--weekly');
    return `${minute} ${hour} * * ${weekday}`;
  }
  return undefined;
}

/** This machine's IANA timezone (what `--tz` defaults to on create). */
export function machineTimezone(): string {
  return Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC';
}

function slackSource(value: string): Scope {
  const match = /^slack:(.+)$/i.exec(value.trim());
  const channel = match?.[1]?.trim();
  if (!channel) {
    throw usageError(
      '--source takes slack:<#channel or channel id>, for example slack:#incidents.'
    );
  }
  return { sourceType: 'slack', scopeConfig: { channelId: channel } };
}

function emails(value: string): string[] {
  const list = value
    .split(/[\s,;]+/)
    .map((address) => address.trim())
    .filter(Boolean);
  if (list.length === 0) throw usageError('--deliver-email needs at least one address.');
  return list;
}

/** One Slack target per channel in `--deliver-slack` (repeat it, or give a comma list). */
function slackTargets(values: string[]): Target[] {
  const refs = values.flatMap((value) => value.split(',')).map((ref) => ref.trim());
  if (refs.length === 0 || refs.some((ref) => !ref)) {
    throw usageError('--deliver-slack needs a #channel or channel id.');
  }
  return [...new Set(refs)].map((ref) => ({ deliveryType: 'slack', config: { channelId: ref } }));
}

function emailTarget(to: string[], subject: string | undefined): Target {
  const trimmed = subject?.trim();
  return { deliveryType: 'email', config: { to, ...(trimmed ? { subject: trimmed } : {}) } };
}

export interface AutomationFlags extends ScheduleOptions {
  title?: string;
  instructionsFile?: string;
  preset?: string;
  source?: string;
  allSources?: boolean;
  /** Channels (the flag repeats or takes a comma list), or false for `--no-deliver-slack` (edit). */
  deliverSlack?: string[] | false;
  /** Addresses, or false for `--no-deliver-email` (edit). */
  deliverEmail?: string | false;
  emailSubject?: string;
  tz?: string;
}

function checkSourceFlags(options: AutomationFlags): void {
  if (options.source !== undefined && options.allSources) {
    throw usageError('Pass --source or --all-sources, not both.');
  }
}

// --- Commands -------------------------------------------------------------------------

export async function automationsListCommand(): Promise<void> {
  const credential = await resolveCredential();
  const automations = await call(listScheduledAgentsScheduledAgentsGet, credential);
  result(
    { automations },
    automations.length
      ? automations.map(listLine).join('\n')
      : `No automations yet. Create one with \`${selectedCommand()} agent automations create\`.`
  );
}

export async function automationsShowCommand(id: string): Promise<void> {
  const agentId = automationId(id);
  const credential = await resolveCredential();
  const agent = await call(
    (request) => getScheduledAgentScheduledAgentsAgentIdGet(agentId, request),
    credential
  );
  result(agent, details(agent));
}

export interface RunsOptions {
  limit?: string;
}

export async function automationsRunsCommand(id: string, options: RunsOptions): Promise<void> {
  const agentId = automationId(id);
  const limit = integerOption('--limit', options.limit, 1, 50) ?? 10;
  const credential = await resolveCredential();
  const runs = await call(
    (request) => listScheduledAgentRunsScheduledAgentsAgentIdRunsGet(agentId, { limit }, request),
    credential
  );
  result({ id: agentId, runs }, runs.length ? runs.map(runLine).join('\n') : 'No runs yet.');
}

export async function automationsPresetsCommand(): Promise<void> {
  const credential = await resolveCredential();
  const presets = await call(listScheduledAgentPresetsScheduledAgentsPresetsGet, credential);
  result(
    { presets },
    presets.map((preset) => `${plainText(preset.id)}  ${plainText(preset.label)}`).join('\n')
  );
}

export async function automationsCreateCommand(options: AutomationFlags): Promise<void> {
  checkSourceFlags(options);
  const cron = cronFromOptions(options);
  if (cron === undefined) {
    throw usageError('Give a schedule: --cron "0 9 * * 1", --daily 09:00 or --weekly mon@09:00.');
  }
  if (options.instructionsFile === undefined && options.preset === undefined) {
    throw usageError('Give instructions: --instructions-file <path> or --preset <id>.');
  }
  if (options.deliverSlack === false || options.deliverEmail === false) {
    throw usageError('--no-deliver-slack and --no-deliver-email only apply to edit.');
  }
  if (options.emailSubject !== undefined && options.deliverEmail === undefined) {
    throw usageError('--email-subject needs --deliver-email.');
  }
  const targets: Target[] = [];
  if (options.deliverSlack !== undefined) targets.push(...slackTargets(options.deliverSlack));
  if (options.deliverEmail !== undefined) {
    targets.push(emailTarget(emails(options.deliverEmail), options.emailSubject));
  }
  if (targets.length === 0) {
    throw usageError(
      'Choose where to deliver: --deliver-slack <#channel> and/or --deliver-email <a@x,b@y>.'
    );
  }
  const instructions =
    options.instructionsFile !== undefined
      ? await readTextInput(options.instructionsFile)
      : undefined;
  const body: CreateScheduledAgentRequest = {
    agentType: options.preset?.trim() || 'custom',
    cronExpression: cron,
    // Always sent: the server defaults to UTC only when a client leaves it out. The machine
    // timezone stands in only when --tz is omitted; an explicit blank goes to the server,
    // which refuses it (invalid_timezone), as edit does.
    timezone: options.tz === undefined ? machineTimezone() : options.tz.trim(),
    deliveryTargets: targets,
    scopes: options.source !== undefined ? [slackSource(options.source)] : [],
    ...(instructions !== undefined ? { instructions } : {}),
    ...(options.title?.trim() ? { title: options.title.trim() } : {}),
  };
  const credential = await resolveCredential();
  const created = await call(
    (request) => createScheduledAgentScheduledAgentsPost(body, request),
    credential
  );
  result(created, `Created ${listLine(created)}`);
}

/**
 * The delivery targets after an edit. The API replaces them as a set, so every target of
 * a kind the command does not name is kept as it is (an automation made through the API
 * or MCP may have several of each kind):
 *
 * - `--deliver-slack` replaces all Slack targets with the given channel(s);
 * - `--deliver-email` replaces all email targets with one for the given addresses, keeping
 *   the subject of the first existing one unless `--email-subject` is given;
 * - `--email-subject` alone applies to every email target (`""` clears it);
 * - `--no-deliver-slack` / `--no-deliver-email` remove every target of that kind.
 */
export function editedTargets(current: StoredTarget[], options: AutomationFlags): Target[] {
  const slackChanged = options.deliverSlack !== undefined;
  const emailChanged = options.deliverEmail !== undefined;
  const existingEmail = current.filter((t) => t.deliveryType === 'email');
  if (options.deliverEmail === false && options.emailSubject !== undefined) {
    throw usageError('--email-subject cannot go with --no-deliver-email.');
  }
  if (!emailChanged && options.emailSubject !== undefined && existingEmail.length === 0) {
    throw usageError('--email-subject needs --deliver-email (no email delivery yet).');
  }
  const kept = current.flatMap((target): Target[] => {
    if (target.deliveryType === 'slack') return slackChanged ? [] : [target];
    if (emailChanged) return [];
    return options.emailSubject === undefined
      ? [target]
      : [emailTarget(target.config.to, options.emailSubject)];
  });
  const added: Target[] = [];
  if (Array.isArray(options.deliverSlack)) added.push(...slackTargets(options.deliverSlack));
  if (typeof options.deliverEmail === 'string') {
    const first = existingEmail[0];
    const keptSubject =
      first?.deliveryType === 'email' ? (first.config.subject ?? undefined) : undefined;
    added.push(emailTarget(emails(options.deliverEmail), options.emailSubject ?? keptSubject));
  }
  return [...kept, ...added];
}

export async function automationsEditCommand(id: string, options: AutomationFlags): Promise<void> {
  const agentId = automationId(id);
  checkSourceFlags(options);
  const cron = cronFromOptions(options);
  const body: UpdateScheduledAgentRequest = {};
  if (options.title !== undefined) body.title = options.title.trim() || null;
  if (cron !== undefined) body.cronExpression = cron;
  if (options.tz !== undefined) body.timezone = options.tz.trim();
  if (options.preset !== undefined) body.agentType = options.preset.trim();
  if (options.instructionsFile !== undefined) {
    body.instructions = await readTextInput(options.instructionsFile);
  }
  if (options.allSources) body.scopes = [];
  if (options.source !== undefined) body.scopes = [slackSource(options.source)];

  const credential = await resolveCredential();
  const changesDelivery =
    options.deliverSlack !== undefined ||
    options.deliverEmail !== undefined ||
    options.emailSubject !== undefined;
  if (changesDelivery) {
    const current = await call(
      (request) => getScheduledAgentScheduledAgentsAgentIdGet(agentId, request),
      credential
    );
    body.deliveryTargets = editedTargets(current.deliveryTargets ?? [], options);
  }
  if (Object.keys(body).length === 0) {
    throw usageError(
      `Nothing to change. Pass at least one flag (see \`${terminalCommand()} agent automations edit --help\`).`
    );
  }
  const updated = await call(
    (request) => updateScheduledAgentScheduledAgentsAgentIdPut(agentId, body, request),
    credential
  );
  result(updated, `Saved ${listLine(updated)}`);
}

async function setEnabled(id: string, enabled: boolean): Promise<void> {
  const agentId = automationId(id);
  const credential = await resolveCredential();
  const updated = await call(
    (request) => updateScheduledAgentScheduledAgentsAgentIdPut(agentId, { enabled }, request),
    credential
  );
  result(
    updated,
    enabled
      ? `Turned on ${title(updated)}. Next run: ${plainText(updated.nextRunAt ?? '-')}`
      : `Turned off ${title(updated)}.`
  );
}

export async function automationsEnableCommand(id: string): Promise<void> {
  await setEnabled(id, true);
}

export async function automationsDisableCommand(id: string): Promise<void> {
  await setEnabled(id, false);
}

export async function automationsRunCommand(id: string): Promise<void> {
  const agentId = automationId(id);
  const credential = await resolveCredential();
  const started = await call(
    (request) => triggerScheduledAgentScheduledAgentsAgentIdTriggerPost(agentId, request),
    credential
  );
  result(
    { id: agentId, ...started },
    `Started a run. Check it with \`${selectedCommand()} agent automations runs ${agentId}\`.`
  );
}

export interface DeleteOptions {
  yes?: boolean;
}

/** Retries for a delete the server could not finish safely (it keeps the automation). */
const DELETE_RETRY_DELAYS_MS = [1000, 3000];

export async function automationsDeleteCommand(id: string, options: DeleteOptions): Promise<void> {
  const agentId = automationId(id);
  const credential = await resolveCredential();
  if (!options.yes) {
    const ok = await confirm(
      `Delete automation ${agentId}? Its past runs stop showing in Struct.`,
      'Pass --yes to delete without asking.'
    );
    if (!ok) throw new CliError('cancelled', 'Nothing was deleted.');
  }
  for (let attempt = 0; ; attempt++) {
    try {
      await call(
        // Longer than other requests: the server may wait 30 s for a run to drain first.
        (request) =>
          deleteScheduledAgentScheduledAgentsAgentIdDelete(agentId, {
            ...request,
            timeout: TIMEOUTS.AUTOMATION_DELETE_MS,
          }),
        credential
      );
      break;
    } catch (error) {
      // Only the server's own "not deleted, try again" (503) is retried. A timeout or a lost
      // connection is ambiguous (the delete may have happened), so it is reported, not resent.
      const retry = error instanceof ApiError && error.status === 503;
      if (!retry || attempt >= DELETE_RETRY_DELAYS_MS.length) throw error;
      info('Struct could not delete it yet; trying again…');
      await new Promise((resolve) => setTimeout(resolve, DELETE_RETRY_DELAYS_MS[attempt]));
    }
  }
  result({ deleted: true, id: agentId }, `Deleted automation ${agentId}.`);
}
