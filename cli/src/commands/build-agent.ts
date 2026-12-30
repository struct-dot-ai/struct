/**
 * `struct agent jobs build settings show|set` and `keys set|remove`: who writes the fix
 * (Struct Build Agent, Cursor, Devin or Inspect), when Struct opens a pull request,
 * and the external providers' API keys.
 *
 * The server enforces every rule: changing settings needs the admin setup
 * permission, and selecting Cursor or Devin needs their credentials
 * (`cursor_api_key_required`, `devin_api_key_required`, `devin_org_id_required`).
 * Inspect additionally requires rollout enablement, an API key and workspace
 * subdomain (`inspect_not_enabled`, `inspect_api_key_required`,
 * `inspect_workspace_required`).
 * Keys are write-only: they come from an environment variable, stdin or a hidden
 * prompt, are sent once, and are never printed. Struct answers only whether one is
 * stored. Removing the selected provider's key switches Fix to the Struct Build Agent
 * (the server's `notice` is shown).
 */

import {
  getBuildAgentSettingsBuildAgentSettingsGet,
  updateBuildAgentSettingsBuildAgentSettingsPut,
} from '../generated/cloud.js';
import type {
  BuildAgentSettings,
  BuildAgentSettingsUpdate,
  BuildAgentSettingsUpdateResult,
} from '../generated/cloud.js';
import { ApiError } from '../api/errors.js';
import { callSetup } from '../api/setup.js';
import { resolveCredential } from '../auth/credentials.js';
import { canPrompt, CliError, info, result, usageError } from '../cli/runtime.js';
import { promptSecret } from '../cli/secrets.js';
import { selectedCommand } from '../config/target.js';

export const BUILD_PROVIDERS = ['struct', 'cursor', 'devin', 'inspect'] as const;
export const BUILD_TRIGGERS = ['manual', 'auto'] as const;
export const BUILD_CONFIDENCES = ['4', '5'] as const;

const PROVIDER_NAMES: Record<string, string> = {
  struct: 'Struct Build Agent',
  cursor: 'Cursor',
  devin: 'Devin',
  inspect: 'Inspect',
};

const TRIGGER_NAMES: Record<string, string> = {
  manual: 'when asked',
  auto: 'automatically',
};

const CONFIDENCE_NAMES: Record<string, string> = {
  '4': 'Very Likely or higher (4+)',
  '5': 'Definite (5)',
};

const SCOPE_NAMES: Record<string, string> = {
  slack_channel: 'Slack channel',
  linear_team: 'Linear team',
  asana_project: 'Asana project',
  jira_project: 'Jira project',
};

export const KEY_PROVIDERS = ['cursor', 'devin', 'inspect'] as const;
type KeyProvider = (typeof KEY_PROVIDERS)[number];

/** Where each provider's key comes from, and the request field that carries it. */
const KEYS: Record<
  KeyProvider,
  { name: string; envVar: string; field: 'cursorApiKey' | 'devinApiKey' | 'inspectApiKey' }
> = {
  cursor: { name: 'Cursor API key', envVar: 'CURSOR_API_KEY', field: 'cursorApiKey' },
  devin: { name: 'Devin API key', envVar: 'DEVIN_API_KEY', field: 'devinApiKey' },
  inspect: { name: 'Inspect API key', envVar: 'INSPECT_API_KEY', field: 'inspectApiKey' },
};

/** How to supply what a refused provider selection was missing. */
const PREREQUISITE_HINTS: Record<string, string> = {
  cursor_api_key_required: `Set CURSOR_API_KEY and run this command again, or run \`${selectedCommand()} agent jobs build keys set cursor\` first.`,
  devin_api_key_required: `Set DEVIN_API_KEY and run this command again, or run \`${selectedCommand()} agent jobs build keys set devin\` first.`,
  inspect_api_key_required: `Set INSPECT_API_KEY or run \`${selectedCommand()} agent jobs build keys set inspect\` first.`,
  inspect_workspace_required: 'Pass --inspect-workspace with the subdomain from your Inspect URL.',
  devin_org_id_required: 'Pass --devin-org-id org-… as well.',
};

function describe(settings: BuildAgentSettings): string {
  const sources = settings.autoBuildDestinations ?? [];
  const lines = [
    `Agent: ${PROVIDER_NAMES[settings.provider] ?? settings.provider} (${settings.provider})`,
    `Opens pull requests: ${TRIGGER_NAMES[settings.triggerMode] ?? settings.triggerMode} (${settings.triggerMode})`,
    `Minimum confidence for automatic pull requests: ${
      CONFIDENCE_NAMES[settings.minConfidence] ?? settings.minConfidence
    }`,
    `Sources that open pull requests automatically: ${
      sources.length === 0
        ? 'every monitored source'
        : sources
            .map(
              (source) => `${SCOPE_NAMES[source.scopeType] ?? source.scopeType} ${source.scopeId}`
            )
            .join(', ')
    }`,
    `Cursor API key: ${settings.cursorApiKeyConfigured ? 'configured' : 'not set'}`,
    `Devin API key: ${settings.devinApiKeyConfigured ? 'configured' : 'not set'}`,
    `Devin organization ID: ${settings.devinOrgId ?? 'not set'}`,
    `Inspect API key: ${settings.inspectApiKeyConfigured ? 'configured' : 'not set'}`,
    `Inspect workspace: ${settings.inspectWorkspace ?? 'not set'}`,
  ];
  return lines.join('\n');
}

function output(settings: BuildAgentSettings): Record<string, unknown> {
  return { ...settings, providerName: PROVIDER_NAMES[settings.provider] ?? settings.provider };
}

export async function buildAgentSettingsShowCommand(): Promise<void> {
  const credential = await resolveCredential();
  const settings = await callSetup(getBuildAgentSettingsBuildAgentSettingsGet, credential);
  result(output(settings), describe(settings));
}

/** Save an update and print the result. Error messages never include the update's values. */
async function saveSettings(update: BuildAgentSettingsUpdate, saved: string): Promise<void> {
  const credential = await resolveCredential();
  let settings: BuildAgentSettingsUpdateResult;
  try {
    settings = await callSetup(
      (requestOptions) => updateBuildAgentSettingsBuildAgentSettingsPut(update, requestOptions),
      credential
    );
  } catch (error) {
    const hint = error instanceof ApiError ? PREREQUISITE_HINTS[error.code] : undefined;
    if (error instanceof ApiError && hint) {
      throw new CliError(error.code, `${error.message} ${hint}`);
    }
    throw error;
  }
  if (settings.notice) info(settings.notice);
  result(output(settings), `${saved}\n${describe(settings)}`);
}

export interface BuildAgentSettingsSetOptions {
  provider?: (typeof BUILD_PROVIDERS)[number];
  trigger?: (typeof BUILD_TRIGGERS)[number];
  minConfidence?: (typeof BUILD_CONFIDENCES)[number];
  devinOrgId?: string;
  inspectWorkspace?: string;
}

export async function buildAgentSettingsSetCommand(
  options: BuildAgentSettingsSetOptions,
  env: NodeJS.ProcessEnv = process.env
): Promise<void> {
  const update: BuildAgentSettingsUpdate = {};
  if (options.provider) update.provider = options.provider;
  if (options.trigger) update.triggerMode = options.trigger;
  if (options.minConfidence) update.minConfidence = options.minConfidence;
  if (options.devinOrgId !== undefined) {
    if (!options.devinOrgId.trim()) {
      throw usageError('--devin-org-id needs a nonempty organization ID.');
    }
    update.devinOrgId = options.devinOrgId.trim();
  }
  if (options.inspectWorkspace !== undefined) {
    if (!options.inspectWorkspace.trim())
      throw usageError('--inspect-workspace needs a subdomain, such as acme.');
    update.inspectWorkspace = options.inspectWorkspace.trim();
  }
  if (Object.keys(update).length === 0) {
    throw usageError(
      'Nothing to change. Pass --provider, --trigger, --min-confidence, --devin-org-id or --inspect-workspace.'
    );
  }
  // Selecting an external provider sends its key from the environment in the same write.
  if (
    options.provider === 'cursor' ||
    options.provider === 'devin' ||
    options.provider === 'inspect'
  ) {
    const key = KEYS[options.provider];
    const value = env[key.envVar]?.trim();
    if (value) {
      update[key.field] = value;
      info(`Sending the ${key.name} from ${key.envVar}.`);
    }
  }
  await saveSettings(update, 'Saved Fix settings.');
}

export interface BuildAgentKeysSetOptions {
  stdin?: boolean;
}

async function readStdin(): Promise<string> {
  const chunks: Buffer[] = [];
  for await (const chunk of process.stdin) {
    chunks.push(typeof chunk === 'string' ? Buffer.from(chunk) : chunk);
  }
  return Buffer.concat(chunks).toString('utf8');
}

/** The key from stdin (--stdin), its environment variable, or a hidden prompt in a terminal. */
async function readKey(
  provider: KeyProvider,
  options: BuildAgentKeysSetOptions,
  env: NodeJS.ProcessEnv
): Promise<string> {
  const key = KEYS[provider];
  let value: string | undefined;
  if (options.stdin) {
    // A terminal would echo a pasted key; only piped input is read (like `login --with-token`).
    if (process.stdin.isTTY) {
      throw usageError(
        'Pipe the key on stdin, or omit --stdin to use the hidden prompt.',
        'key_required'
      );
    }
    value = await readStdin();
  } else if (env[key.envVar]?.trim()) {
    value = env[key.envVar];
  } else if (canPrompt()) {
    value = await promptSecret(key.name, { mask: '*' });
  } else {
    throw usageError(
      `Give the ${key.name} in ${key.envVar} or on stdin with --stdin.`,
      'key_required'
    );
  }
  const trimmed = value?.trim() ?? '';
  if (!trimmed) {
    throw usageError(`The ${key.name} is empty.`, 'key_required');
  }
  return trimmed;
}

export async function buildAgentKeysSetCommand(
  provider: KeyProvider,
  options: BuildAgentKeysSetOptions,
  env: NodeJS.ProcessEnv = process.env
): Promise<void> {
  const key = KEYS[provider];
  const value = await readKey(provider, options, env);
  await saveSettings({ [key.field]: value }, `Saved the ${key.name}.`);
}

export async function buildAgentKeysRemoveCommand(provider: KeyProvider): Promise<void> {
  const key = KEYS[provider];
  await saveSettings({ [key.field]: '' }, `Removed the ${key.name}.`);
}
