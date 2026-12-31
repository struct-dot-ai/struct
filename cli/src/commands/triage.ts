/**
 * `struct agent jobs triage ...`: which Slack channels Struct watches, and when it
 * investigates on its own.
 *
 * Every command is one call to a typed API. The server resolves channel
 * names, joins Struct's Slack bot, and writes Auto Monitors and the Slack
 * connection in the right order, changing only the one channel, so the CLI
 * and the web app never overwrite each other. Changes need the "configure"
 * level (`struct whoami --json` shows yours); members can read.
 */

import {
  addSlackTriageChannelTriageSlackChannelsPost,
  getSlackTriageTriageSlackGet,
  removeSlackTriageChannelTriageSlackChannelsChannelDelete,
  updateSlackTriageChannelTriageSlackChannelsChannelPatch,
} from '../generated/cloud.js';
import type {
  SlackTriageChannel,
  SlackTriageChannelChange,
  SlackTriageChannelUpdate,
  SlackTriageView,
} from '../generated/cloud.js';
import { callSetup } from '../api/setup.js';
import { resolveCredential } from '../auth/credentials.js';
import { info, result, usageError } from '../cli/runtime.js';
import { channelLabel, channelPath } from '../cli/slack-channels.js';
import { selectedCommand } from '../config/target.js';

export const TRIAGE_SOURCES = ['slack'] as const;
export type TriageSource = (typeof TRIAGE_SOURCES)[number];

function onOff(value: boolean | undefined): string {
  return value ? 'on' : 'off';
}

function channelLine(channel: SlackTriageChannel, width: number): string {
  const parts = [
    channelLabel(channel).padEnd(width),
    `Ambient: ${onOff(channel.autoInvestigate).padEnd(3)}`,
    `Alerts: ${onOff(channel.alerts)}`,
  ];
  if (channel.includeKeywords?.length) parts.push(`include: ${channel.includeKeywords.join(', ')}`);
  if (channel.excludeKeywords?.length) parts.push(`exclude: ${channel.excludeKeywords.join(', ')}`);
  return parts.join('  ');
}

function viewText(view: SlackTriageView): string {
  if (!view.slackConnected) {
    return 'Slack is not connected. Connect it under Connections in the Struct web app.';
  }
  const autoMonitors = view.autoMonitorsAvailable
    ? `Auto Monitors: ${onOff(view.autoMonitorsEnabled)}`
    : 'Auto Monitors: not available';
  const channels = view.channels ?? [];
  if (!channels.length) {
    return `Slack triage: no channels yet (${autoMonitors}).\nAdd one with \`${selectedCommand()} agent jobs triage slack add <#channel>\`.`;
  }
  const width = Math.max(...channels.map((channel) => channelLabel(channel).length));
  return [
    `Slack triage (${autoMonitors})`,
    ...channels.map((channel) => channelLine(channel, width)),
  ].join('\n');
}

function botNotice(change: SlackTriageChannelChange): void {
  if (change.botJoined) {
    info(`Struct's Slack bot joined ${channelLabel(change.channel)}.`);
  }
}

export async function triageGetCommand(source: TriageSource): Promise<void> {
  const credential = await resolveCredential();
  if (source === 'slack') {
    const view = await callSetup(getSlackTriageTriageSlackGet, credential);
    result(view, viewText(view));
  }
}

export interface SlackAddOptions {
  /** False only with --no-investigate. */
  investigate?: boolean;
}

export async function triageSlackAddCommand(
  channel: string,
  options: SlackAddOptions
): Promise<void> {
  if (!channel.trim()) {
    throw usageError('Give a channel id, #name or Slack link.');
  }
  const credential = await resolveCredential();
  const change = await callSetup(
    (request) =>
      addSlackTriageChannelTriageSlackChannelsPost(
        {
          channel: channel.trim(),
          // Omitted: on for a new channel, unchanged for one already in triage.
          ...(options.investigate === false ? { autoInvestigate: false } : {}),
        },
        request
      ),
    credential
  );
  botNotice(change);
  const label = channelLabel(change.channel);
  const setting = `ambient ${onOff(change.channel.autoInvestigate)}`;
  result(
    change,
    change.changed
      ? `Added ${label} to Slack triage (${setting}).`
      : `${label} is already in Slack triage (${setting}).`
  );
}

export interface SlackSetOptions {
  investigate?: 'on' | 'off';
  include?: string;
  exclude?: string;
}

/** "a, b,,c" → ["a", "b", "c"]; an empty value clears the list. */
export function parseKeywords(value: string): string[] {
  return value
    .split(',')
    .map((keyword) => keyword.trim())
    .filter(Boolean);
}

export async function triageSlackSetCommand(
  channel: string,
  options: SlackSetOptions
): Promise<void> {
  const update: SlackTriageChannelUpdate = {};
  if (options.investigate !== undefined) update.autoInvestigate = options.investigate === 'on';
  if (options.include !== undefined) update.includeKeywords = parseKeywords(options.include);
  if (options.exclude !== undefined) update.excludeKeywords = parseKeywords(options.exclude);
  if (!Object.keys(update).length) {
    throw usageError(
      'Nothing to change. Pass --investigate on|off, --include k1,k2 and/or --exclude k1,k2.'
    );
  }
  const path = channelPath(channel);
  const credential = await resolveCredential();
  const change = await callSetup(
    (request) => updateSlackTriageChannelTriageSlackChannelsChannelPatch(path, update, request),
    credential
  );
  const width = channelLabel(change.channel).length;
  result(
    change,
    `${change.changed ? 'Saved' : 'No change'}: ${channelLine(change.channel, width)}`
  );
}

export async function triageSlackRemoveCommand(channel: string): Promise<void> {
  const path = channelPath(channel);
  const credential = await resolveCredential();
  const change = await callSetup(
    (request) => removeSlackTriageChannelTriageSlackChannelsChannelDelete(path, request),
    credential
  );
  const label = channelLabel(change.channel);
  result(
    change,
    change.changed ? `Removed ${label} from Slack triage.` : `${label} was not in Slack triage.`
  );
}
