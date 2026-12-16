/**
 * The hosted Struct CLI's edition of the shared observability commands: saved workspace logins
 * or STRUCT_TOKEN, the workspace's observability switch and the admin permission on its routes,
 * the full offline docs, and what only the hosted service has (`telemetry usage`, deployment
 * keys, agent keys).
 */

import { Option } from 'commander';
import { ApiKeyScope } from '../generated/cloud.js';
import { callAdmin } from '../api/admin.js';
import { callSetup } from '../api/setup.js';
import { type Credential as SavedCredential, resolveCredential } from '../auth/credentials.js';
import {
  API_KEYS,
  INGEST_KEYS,
  KEY_PRESETS,
  type KeyKind,
  type KeyPresets,
} from '../commands/keys.js';
import { telemetryUsageCommand, type TelemetryUsageOptions } from '../commands/telemetry-usage.js';
import bundledDocs from '../generated/bundled-docs.js';
import type { Access, Credential, Edition, Operation } from '../observability/edition.js';
import type { KeyExtras, TelemetryExtras } from '../observability/register.js';
import { CLOUD_TEXT } from './text.js';

export const CLOUD_EDITION: Edition = {
  credential: async () => (await resolveCredential()) as unknown as Credential,
  call<T>(operation: Operation<T>, credential: Credential, access?: Access): Promise<T> {
    const saved = credential as unknown as SavedCredential;
    if (access === 'keys') return callAdmin(operation, saved, 'key management');
    return callSetup(operation, saved);
  },
  docs: bundledDocs,
  text: CLOUD_TEXT,
};

/** `struct telemetry usage`: metered usage and this month's allowance. */
export const CLOUD_TELEMETRY: TelemetryExtras = {
  afterServices(telemetry) {
    telemetry
      .command('usage')
      .description(
        "How much telemetry the workspace has sent Struct, and this month's allowance (workspace admins)"
      )
      .option(
        '--month <YYYY-MM>',
        'an earlier calendar month in UTC, up to 24 months back (default: this month)'
      )
      .option(
        '--since <when>',
        'a range instead: an age (12h, 7d), a date (2026-10-01) or a time with a zone; at most 92 days'
      )
      .option('--until <when>', "the range's end (default: now)")
      .action(async (options: TelemetryUsageOptions) => {
        await telemetryUsageCommand(options);
      })
      .addHelpText(
        'after',
        `
Sizes are metered bytes, the billable figure: each request's body after decompression, as
Struct accepted it (1 GB is 1,000,000,000 bytes), with wire bytes, requests and total records.
The tables show metered and wire bytes and requests by signal and encoding (--json has the
rest). The allowance, its level (near from 80%, over from 100%) and any block on
ingest are always this calendar month's in UTC. Only the free plan includes an amount; no
prices are shown. Usage that cannot be read exits 1 with telemetry_usage_unavailable (or
telemetry_usage_busy: try again shortly), never zeros. Needs a workspace admin's login;
anyone else gets admin_required.`
      );
  },
};

/** Deployment keys: API keys that can record a deployment. */
const DEPLOY_KEYS: KeyKind = {
  name: 'deploy',
  manages: 'API keys for recording deployments',
  listed: 'deployment',
  noun: 'deployment key',
  env: 'STRUCT_DEPLOY_KEY',
  ingest: false,
  listScope: ApiKeyScope['deployments:write'],
};

// The existing --agent-key defaults predate dashboard access. Never broaden them.
const AGENT_SCOPES: ApiKeyScope[] = [
  'workspace:read',
  'telemetry:read',
  'monitors:read',
  'monitors:write',
  'observations:publish',
];
const READ_ONLY: ApiKeyScope[] = ['workspace:read', ...KEY_PRESETS['read-only'], 'dashboards:read'];
const CLOUD_PRESETS = {
  sdk: KEY_PRESETS.sdk,
  'telemetry-only': KEY_PRESETS['telemetry-only'],
  deployment: ['deployments:write'],
  'read-only': READ_ONLY,
  automation: [...READ_ONLY, 'monitors:write', 'observations:publish', 'dashboards:write'],
} satisfies KeyPresets;

/** Deployment keys between ingest and API keys, and `struct keys api create --agent-key`. */
export const CLOUD_KEYS: KeyExtras = {
  kinds: [INGEST_KEYS, DEPLOY_KEYS, API_KEYS],
  presets: CLOUD_PRESETS,
  apiCreateOptions(create) {
    create.addOption(
      new Option(
        '--agent-key',
        'use the original on-call scopes (no dashboard access). Explicit --scope values take precedence'
      )
        .conflicts('preset')
        .implies({ scope: AGENT_SCOPES })
    );
  },
};
