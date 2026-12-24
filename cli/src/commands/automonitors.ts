/**
 * `struct agent jobs monitoring ...`: read and change Auto Monitors settings, choose the
 * alert channels, turn Auto Monitors on or off, and per provider: opt it in or
 * out, set its settings and check its access.
 *
 * Commands use typed server operations to resolve channel names, join Struct's
 * Slack bot, prune the default channel and run the turn-on checks. The web wizard
 * still orchestrates its existing calls. Writes need the "configure" level
 * (`struct whoami --json` shows yours); members can read.
 * Each command resolves its credential once and uses it for every call, so a
 * workspace switch elsewhere mid-command cannot redirect a later write.
 */

import chalk from 'chalk';
import {
  addManagedMonitorsChannelManagedMonitorsChannelsPost,
  getAutoMonitorRouting,
  replayAutoMonitorSensitivity,
  updateAutoMonitorChannelRouting,
  updateManagedMonitorsMonitorRoutingManagedMonitorsMonitorsMonitorIdRoutingPut,
  checkManagedMonitorsProviderAccessManagedMonitorsProvidersProviderKeyCheckPost,
  enableManagedMonitorsManagedMonitorsEnablePost,
  getManagedMonitorsSettingsManagedMonitorsSettingsGet,
  patchManagedMonitorsProviderSettingsManagedMonitorsSettingsProvidersPatch,
  removeManagedMonitorsChannelManagedMonitorsChannelsChannelDelete,
  updateManagedMonitorsSettingsManagedMonitorsSettingsPut,
} from '../generated/cloud.js';
import type {
  ManagedMonitorsChannelChange,
  ManagedMonitorsProviderCheckResult,
  MonitorProvidersPatch,
  ManagedMonitorsSettings,
} from '../generated/cloud.js';
import { callSetupApi, setupCredential } from '../api/automonitors.js';
import type { Credential } from '../auth/credentials.js';
import {
  CliError,
  canPrompt,
  confirm,
  info,
  isJsonOutput,
  plainText,
  result,
  usageError,
} from '../cli/runtime.js';
import { channelLabel, channelPath } from '../cli/slack-channels.js';
import { integerOption, resourceId } from '../cli/validation.js';
import { selectedCommand, terminalCommand } from '../config/target.js';
import { TIMEOUTS } from '../constants.js';

export const DEPLOY_SOURCE_LABELS: Record<string, string> = {
  github: 'GitHub deployments',
  github_workflow: 'GitHub Actions workflow',
  custom: 'deployments API (webhook)',
};

export interface AlertChannelView {
  channelId: string;
  name: string | null;
  isPrivate: boolean;
  isDefault: boolean;
  description: string | null;
}

/** The alert channels as the server reports them, with the default and descriptions joined in. */
export function alertChannels(settings: ManagedMonitorsSettings): AlertChannelView[] {
  // Until channels are chosen, the list is the legacy Connections fallback, which
  // alerts use only while Auto Monitors is on (the web editor shows the same).
  if (!settings.monitoredChannelsOwned && !settings.enabled) {
    return [];
  }
  return (settings.monitoredChannels ?? []).map((channel) => ({
    channelId: channel.channelId,
    name: channel.name ?? null,
    isPrivate: channel.isPrivate ?? false,
    isDefault: settings.routingDefaultChannelId === channel.channelId,
    description: settings.routingDescriptions?.[channel.channelId] ?? null,
  }));
}

function providerSummary(settings: ManagedMonitorsSettings): string {
  const connected = Object.entries(settings.providersConnected ?? {}).filter(([, on]) => on);
  if (!connected.length) {
    return 'none connected';
  }
  const providers = (settings.providers ?? {}) as Record<
    string,
    { enabled?: boolean | null } | null
  >;
  return connected
    .map(([key]) => (providers[key]?.enabled === false ? `${key} (opted out)` : key))
    .join(', ');
}

function settingsText(settings: ManagedMonitorsSettings): string {
  const channels = alertChannels(settings);
  const source = settings.triggerSource ?? 'github';
  const workflow =
    source === 'github_workflow' ? `, workflow ${settings.githubWorkflowPath ?? 'not chosen'}` : '';
  return [
    `Auto Monitors: ${settings.enabled ? 'on' : 'off'}`,
    `Deploys: ${DEPLOY_SOURCE_LABELS[source] ?? source} (environment ${settings.githubEnvironment ?? 'production'}${workflow})`,
    `Alert channels: ${
      channels.length
        ? channels.map((c) => `${channelLabel(c)}${c.isDefault ? ' (default)' : ''}`).join(', ')
        : 'none'
    }`,
    `Providers: ${providerSummary(settings)}`,
  ].join('\n');
}

function getSettings(credential: Credential): Promise<ManagedMonitorsSettings> {
  return callSetupApi(getManagedMonitorsSettingsManagedMonitorsSettingsGet, credential);
}

function addChannel(
  credential: Credential,
  channel: string,
  options: { makeDefault?: boolean; description?: string }
): Promise<ManagedMonitorsChannelChange> {
  return callSetupApi(
    (request) =>
      addManagedMonitorsChannelManagedMonitorsChannelsPost(
        {
          channel,
          makeDefault: Boolean(options.makeDefault),
          ...(options.description !== undefined ? { description: options.description } : {}),
        },
        request
      ),
    credential
  );
}

function channelChangeNotice(change: ManagedMonitorsChannelChange): void {
  if (change.botJoined) {
    info(`Struct's Slack bot joined ${channelLabel(change.channel)}.`);
  }
}

export async function automonitorsSettingsGetCommand(): Promise<void> {
  const settings = await getSettings(await setupCredential());
  result(settings, settingsText(settings));
}

export interface SettingsSetOptions {
  alertChannel?: string;
  environment?: string;
  logGroups?: string;
  logFilter?: string;
  resourceGroup?: string;
  actionGroupId?: string;
  appInsightsResourceId?: string;
}

/** Azure's flags, by the `providers.azure` field each sets. An empty value clears it. */
const AZURE_FLAGS = [
  ['resourceGroup', '--resource-group', 'resourceGroup'],
  ['actionGroupId', '--action-group-id', 'actionGroupId'],
  ['appInsightsResourceId', '--app-insights-resource-id', 'appInsightsResourceId'],
] as const;

/** Auto Monitors provider keys (the server's `providers` map); the server refuses one it does not run. */
export const MONITOR_PROVIDERS = [
  'aws',
  'azure',
  'datadog',
  'gcp',
  'grafana',
  'sentry',
  'struct',
] as const;

/**
 * One provider's settings, as flags, mapped to its `providers` entry. Only the given fields change
 * on the server (`PATCH /managed-monitors/settings/providers`): other providers and fields stay.
 * Later providers add their flags here.
 */
function providerSettings(provider: string, options: SettingsSetOptions): Record<string, unknown> {
  const fields: Record<string, unknown> = {};
  if (options.logGroups !== undefined) {
    if (provider !== 'aws') {
      throw usageError(
        `--log-groups is an AWS setting: ${terminalCommand()} agent jobs monitoring settings set aws --log-groups g1,g2`
      );
    }
    fields.logGroupNames = options.logGroups
      .split(',')
      .map((name) => name.trim())
      .filter(Boolean);
  }
  if (options.logFilter !== undefined) {
    if (provider !== 'gcp') {
      throw usageError(
        `--log-filter is a Google Cloud setting: ${terminalCommand()} agent jobs monitoring settings set gcp --log-filter 'resource.type="cloud_run_revision"'`
      );
    }
    // A Cloud Logging filter fragment ANDed into the telemetry overview read; empty clears it.
    fields.logFilterScope = options.logFilter.trim() || null;
  }
  for (const [option, flag, field] of AZURE_FLAGS) {
    const value = options[option];
    if (value === undefined) {
      continue;
    }
    if (provider !== 'azure') {
      throw usageError(
        `${flag} is an Azure setting: ${terminalCommand()} agent jobs monitoring settings set azure ${flag} <value>`
      );
    }
    // The server checks the format; an empty value clears the setting.
    fields[field] = value.trim();
  }
  if (!Object.keys(fields).length) {
    const hints: Record<string, string> = {
      aws: 'Nothing to change for aws. Pass --log-groups g1,g2 (an empty value clears them).',
      azure:
        'Nothing to change for azure. Pass --resource-group, --action-group-id or ' +
        '--app-insights-resource-id (an empty value clears one).',
      gcp: "Nothing to change for gcp. Pass --log-filter '<Cloud Logging filter>' (an empty value clears it).",
    };
    throw usageError(hints[provider] ?? `No settings for ${provider} can be set here yet.`);
  }
  return fields;
}

async function patchProvider(
  credential: Credential,
  provider: string,
  fields: Record<string, unknown>
): Promise<ManagedMonitorsSettings> {
  return callSetupApi(
    (request) =>
      patchManagedMonitorsProviderSettingsManagedMonitorsSettingsProvidersPatch(
        { [provider]: fields } as MonitorProvidersPatch,
        request
      ),
    credential
  );
}

/** Connection keys that name an Auto Monitors provider differently (`struct connect gcloud`). */
const PROVIDER_ALIASES: Record<string, string> = { gcloud: 'gcp' };

function checkProvider(typed: string): string {
  const provider = PROVIDER_ALIASES[typed] ?? typed;
  if (!(MONITOR_PROVIDERS as readonly string[]).includes(provider)) {
    throw usageError(`Unknown provider. One of: ${MONITOR_PROVIDERS.join(', ')}.`);
  }
  return provider;
}

export async function automonitorsProviderSettingsSetCommand(
  typed: string,
  options: SettingsSetOptions
): Promise<void> {
  const provider = checkProvider(typed);
  if (options.alertChannel !== undefined || options.environment !== undefined) {
    throw usageError(
      '--alert-channel and --environment are workspace settings: run them without a provider.'
    );
  }
  const fields = providerSettings(provider, options);
  const settings = await patchProvider(await setupCredential(), provider, fields);
  const saved = ((settings.providers ?? {}) as Record<string, Record<string, unknown> | null>)[
    provider
  ];
  const groups = (saved?.logGroupNames as string[] | undefined) ?? [];
  const filter = saved?.logFilterScope as string | null | undefined;
  let text = `Saved ${provider} settings.`;
  if (provider === 'aws') {
    text = groups.length
      ? `AWS baselines read from: ${groups.join(', ')}.`
      : 'AWS log groups cleared.';
  } else if (provider === 'azure') {
    text = azureSettingsText(saved ?? {});
  } else if (provider === 'gcp' && options.logFilter !== undefined) {
    text = filter
      ? `Google Cloud Auto Monitors' telemetry overview now reads only logs matching: ${filter} (condition probes and charts do not apply it yet)`
      : "Google Cloud log filter cleared: Auto Monitors' telemetry overview reads HTTP request logs without an extra Cloud Logging filter.";
  }
  result({ settings }, text);
}

function azureSettingsText(saved: Record<string, unknown>): string {
  // Saved strings on one terminal line (older values may hold control characters); JSON keeps them as saved.
  const show = (value: unknown) =>
    typeof value === 'string' && value ? plainText(value) : 'not set';
  return [
    'Saved azure settings.',
    `Resource group: ${show(saved.resourceGroup)}`,
    `Action group: ${show(saved.actionGroupId)}`,
    `Application Insights: ${show(saved.appInsightsResourceId)}`,
  ].join('\n');
}

export async function automonitorsProvidersCommand(
  action: 'enable' | 'disable',
  typed: string
): Promise<void> {
  const provider = checkProvider(typed);
  const settings = await patchProvider(await setupCredential(), provider, {
    enabled: action === 'enable',
  });
  const connected = Boolean(settings.providersConnected?.[provider]);
  result(
    { settings, provider, enabled: action === 'enable', connected },
    action === 'enable'
      ? `${provider} runs automatically${connected ? '' : ' once it is connected'}.`
      : `${provider} opted out: Struct proposes monitors there but never creates them.`
  );
}

function checkText(check: ManagedMonitorsProviderCheckResult): string {
  const mark = (ok: boolean | null | undefined) =>
    ok === true ? 'ok' : ok === false ? 'FAILED' : 'unverified';
  return [
    `${check.ok ? 'OK' : 'NOT READY'}: ${check.providerKey}. ${check.summary}`,
    ...(check.checks ?? []).map((item) => `  ${item.label}: ${mark(item.ok)}`),
    ...(check.grantInstructions
      ? ['', 'To grant the missing access:', check.grantInstructions]
      : []),
  ].join('\n');
}

/** The access check the onboarding ring runs, live: connection, configuration, reads and writes. */
export async function automonitorsCheckCommand(provider: string): Promise<void> {
  const key = checkProvider(provider);
  // A live check makes several provider calls in turn (Grafana's each allow 20 s), so it gets the
  // connection-test timeout like `connections test`. Sent once: an expensive check is never repeated.
  const check = await callSetupApi(
    (request) =>
      checkManagedMonitorsProviderAccessManagedMonitorsProvidersProviderKeyCheckPost(key, {
        ...request,
        timeout: TIMEOUTS.CONNECTION_TEST_MS,
      }),
    await setupCredential()
  );
  result(check, checkText(check));
}

export async function automonitorsSettingsSetCommand(options: SettingsSetOptions): Promise<void> {
  if (options.logGroups !== undefined) {
    throw usageError(
      `--log-groups is an AWS setting: ${terminalCommand()} agent jobs monitoring settings set aws --log-groups g1,g2`
    );
  }
  if (options.logFilter !== undefined) {
    throw usageError(
      `--log-filter is a Google Cloud setting: ${terminalCommand()} agent jobs monitoring settings set gcp --log-filter '…'`
    );
  }
  for (const [option, flag] of AZURE_FLAGS) {
    if (options[option] !== undefined) {
      throw usageError(
        `${flag} is an Azure setting: ${terminalCommand()} agent jobs monitoring settings set azure ${flag} <value>`
      );
    }
  }
  const environment = options.environment?.trim();
  if (options.alertChannel === undefined && environment === undefined) {
    throw usageError(
      'Nothing to change. Pass --alert-channel <channel> and/or --environment <name>.'
    );
  }
  if (environment === '') {
    throw usageError('--environment needs a name, for example production.');
  }
  const credential = await setupCredential();
  let settings: ManagedMonitorsSettings | undefined;
  if (environment !== undefined) {
    settings = await callSetupApi(
      (request) =>
        updateManagedMonitorsSettingsManagedMonitorsSettingsPut(
          { githubEnvironment: environment },
          request
        ),
      credential
    );
  }
  let change: ManagedMonitorsChannelChange | undefined;
  if (options.alertChannel !== undefined) {
    try {
      change = await addChannel(credential, options.alertChannel, { makeDefault: true });
    } catch (error) {
      // The environment is already saved. Say so rather than only the refusal.
      // A failed response does not prove the channel is unchanged (the write may
      // have committed), and rolling back could overwrite a concurrent edit.
      throw environment === undefined ? error : partialSuccess(error, environment);
    }
    channelChangeNotice(change);
    settings = change.settings;
  }
  const final = settings as ManagedMonitorsSettings;
  result(
    {
      settings: final,
      ...(change ? { alertChannel: change.channel, botJoined: Boolean(change.botJoined) } : {}),
    },
    settingsText(final)
  );
}

/** A channel refusal after the environment was saved, keeping the refusal's code and exit code. */
function partialSuccess(error: unknown, environment: string): CliError {
  const reason = error instanceof Error ? error.message : String(error);
  const message = `The environment was saved as ${environment}, but the alert-channel change could not be confirmed: ${reason}`;
  return error instanceof CliError
    ? new CliError(error.code, message, error.exitCode, error.details)
    : new CliError('error', message);
}

export async function automonitorsEnableCommand(): Promise<void> {
  const enabled = await callSetupApi(
    enableManagedMonitorsManagedMonitorsEnablePost,
    await setupCredential()
  );
  const warnings = [...(enabled.warnings ?? [])];
  if (enabled.settings.coverageOnboardingError) {
    warnings.push(enabled.settings.coverageOnboardingError);
  }
  result({ ...enabled, warnings }, 'Auto Monitors is on.');
  if (!isJsonOutput()) {
    for (const warning of warnings) {
      info(chalk.yellow(`Warning: ${warning}`));
    }
  }
}

export async function automonitorsDisableCommand(options: { yes?: boolean }): Promise<void> {
  // One credential for the read, the prompt and the write: the write must reach
  // the workspace the person confirmed, whatever is selected meanwhile.
  const credential = await setupCredential();
  const current = await getSettings(credential);
  if (current.enabled) {
    if (!options.yes) {
      if (isJsonOutput() || !canPrompt()) {
        throw usageError(
          'Turning off Auto Monitors stops new monitors and alerts. Pass --yes to confirm.',
          'confirmation_required'
        );
      }
      const confirmed = await confirm('Turn off Auto Monitors?', 'Pass --yes to confirm.');
      if (!confirmed) {
        throw usageError('Cancelled. Auto Monitors is still on.', 'cancelled');
      }
    }
  }
  const settings = current.enabled
    ? await callSetupApi(
        (request) =>
          updateManagedMonitorsSettingsManagedMonitorsSettingsPut({ enabled: false }, request),
        credential
      )
    : current;
  result({ settings }, 'Auto Monitors is off.');
}

export async function automonitorsChannelsListCommand(): Promise<void> {
  const routing = await callSetupApi(
    (request) => getAutoMonitorRouting(undefined, request),
    await setupCredential()
  );
  const channels = routing.destinations.map((channel) => ({
    ...channel,
    isDefault: channel.channelId === routing.defaultChannelId,
  }));
  result(
    { channels, chosen: routing.monitoredChannelsOwned },
    channels.length
      ? channels
          .map(
            (c) =>
              `${channelLabel(c)}  ${c.channelId}${c.isDefault ? '  default' : ''}  sensitivity ${c.sensitivity}${c.description ? `\n    ${plainText(c.description)}` : ''}`
          )
          .join('\n')
      : `No alert channels. Add one with \`${selectedCommand()} agent jobs triage channels add <channel>\`.`
  );
}

export async function automonitorsChannelsSearchCommand(
  query: string | undefined,
  options: { cursor?: string }
): Promise<void> {
  const routing = await callSetupApi(
    (request) => getAutoMonitorRouting({ query, cursor: options.cursor }, request),
    await setupCredential()
  );
  const page = routing.eligible;
  const lines = page.channels.map((channel) => {
    const alerts = channel.alerts ? 'alerts on' : 'alerts off';
    const guidance = channel.description ? `\n    ${plainText(channel.description)}` : '';
    return `#${plainText(channel.name)}  ${channel.id}  ${alerts}  sensitivity ${channel.sensitivity}${guidance}`;
  });
  if (page.nextCursor) lines.push(`Next cursor: ${page.nextCursor}`);
  if (!page.channels.length && !page.connected) lines.push('Slack is not connected.');
  else if (!page.channels.length && !page.synced) lines.push('Slack channels are still syncing.');
  result(page, lines.join('\n') || 'No matching Slack channels.');
}

export async function automonitorsChannelsEditCommand(
  channel: string,
  options: { description?: string; sensitivity?: string }
): Promise<void> {
  const sensitivity = integerOption('--sensitivity', options.sensitivity, 0, 4);
  if (sensitivity === undefined && options.description === undefined)
    throw usageError('Give --description or --sensitivity.');
  const saved = await callSetupApi(
    (request) =>
      updateAutoMonitorChannelRouting(
        channelPath(channel),
        {
          routingDescription: options.description,
          sensitivity,
        },
        request
      ),
    await setupCredential()
  );
  result(saved.channel, `Saved routing for ${channelLabel(saved.channel)}.`);
}

export async function automonitorsChannelsDefaultCommand(channel: string | null): Promise<void> {
  const channelId = channel === null ? '' : resourceId(channel, 'channel');
  const saved = await callSetupApi(
    (request) =>
      updateManagedMonitorsSettingsManagedMonitorsSettingsPut(
        { routingDefaultChannelId: channelId },
        request
      ),
    await setupCredential()
  );
  result(
    { defaultChannelId: saved.routingDefaultChannelId ?? null },
    saved.routingDefaultChannelId
      ? `Default channel: ${saved.routingDefaultChannelId}`
      : 'Default channel cleared.'
  );
}

export async function automonitorsChannelsReplayCommand(
  channel: string,
  options: { level: string }
): Promise<void> {
  const level = integerOption('--level', options.level, 0, 4);
  if (level === undefined) throw usageError('Give a candidate --level from 0 to 4.');
  const replay = await callSetupApi(
    (request) => replayAutoMonitorSensitivity(resourceId(channel, 'channel'), { level }, request),
    await setupCredential()
  );
  result(
    replay,
    `${replay.notifiedEpisodes} of ${replay.scopedEpisodes} episodes would notify at level ${replay.level}.\n` +
      replay.alerts
        .map((event) => `${event.id}  ${event.wouldNotify ? 'notify' : 'hold'}`)
        .join('\n')
  );
}

export async function automonitorsMonitorRouteCommand(
  id: string,
  options: { channel: string }
): Promise<void> {
  const monitor = await callSetupApi(
    (request) =>
      updateManagedMonitorsMonitorRoutingManagedMonitorsMonitorsMonitorIdRoutingPut(
        resourceId(id, 'monitor'),
        { slackChannelId: resourceId(options.channel, 'channel') },
        request
      ),
    await setupCredential()
  );
  result(monitor, `Routed ${plainText(monitor.name)} to ${options.channel}.`);
}

export async function automonitorsChannelsAddCommand(
  channel: string,
  options: { default?: boolean; description?: string }
): Promise<void> {
  const change = await addChannel(await setupCredential(), channel, {
    makeDefault: options.default,
    description: options.description,
  });
  channelChangeNotice(change);
  const label = channelLabel(change.channel);
  result(
    change,
    change.changed
      ? `${label} receives Auto Monitors alerts${change.isDefault ? ' (default channel)' : ''}.`
      : `${label} already receives Auto Monitors alerts.`
  );
}

export async function automonitorsChannelsRemoveCommand(channel: string): Promise<void> {
  const credential = await setupCredential();
  const change = await callSetupApi(
    (request) =>
      removeManagedMonitorsChannelManagedMonitorsChannelsChannelDelete(
        channelPath(channel),
        request
      ),
    credential
  );
  const label = channelLabel(change.channel);
  const removed = change.changed
    ? `${label} no longer receives Auto Monitors alerts.`
    : `${label} was not an alert channel.`;
  result(
    change,
    change.guidanceKept
      ? `${removed}\nIts routing guidance was kept: Overwatch still reads it.`
      : removed
  );
}
