/**
 * `struct keys list` shows effective permissions across API and legacy ingest keys.
 * `struct keys <kind> list|create|revoke` retains each existing view and its JSON type.
 * Presets supply scopes at creation; only a key created with selected pairs can change
 * them with `grant|ungrant`. The ingest shortcut still defaults to every pair.
 *
 * - Calls are `keys` access (`edition().call`): a mode may check more before reporting a refusal.
 * - Lists carry metadata only. `create` returns the secret once: with --json it is the
 *   `token` field; otherwise it is the only thing printed on stdout, so
 *   `KEY=$(struct keys ingest create --name sdk)` works.
 */

import {
  addIngestKeyObservationGrantIngestKeysKeyIdObservationGrantsPost,
  addObservationGrantApiKeysKeyIdObservationGrantsPost,
  createApiKeyApiKeysPost,
  createIngestKeyIngestKeysPost,
  listApiKeysApiKeysGet,
  listIngestKeysIngestKeysGet,
  removeIngestKeyObservationGrantIngestKeysKeyIdObservationGrantsGrantIdDelete,
  removeObservationGrantApiKeysKeyIdObservationGrantsGrantIdDelete,
  revokeApiKeyApiKeysKeyIdDelete,
  revokeIngestKeyIngestKeysKeyIdDelete,
} from '../observability/client.js';
import type {
  ApiKeyScope,
  ApiKey,
  ApiKeyWithSecret,
  IngestKey,
  IngestKeyWithSecret,
  ObservationReadGrant,
} from '../generated/cloud.js';
import { ApiError } from '../api/errors.js';
import {
  type Credential,
  edition,
  type Operation,
  resolveCredential,
} from '../observability/edition.js';
import { CliError, info, isJsonOutput, plainText, result, usageError } from '../cli/runtime.js';
import { integerOption } from '../cli/validation.js';
import { selectedCommand, terminalCommand } from '../config/target.js';

/** One kind of key, managed with `struct keys <name>`. */
export interface KeyKind {
  /** The command (`struct keys <name>`), and `type` in --json output. */
  name: string;
  /** What `struct keys <name>` manages, after "Manage ". */
  manages: string;
  /** Its keys in `list`'s description: "List <listed> keys". */
  listed: string;
  /** One key, in messages: "ingest key". */
  noun: string;
  /** The variable its secret is usually kept in, suggested once when a key is created. */
  env?: string;
  /** Its keys are ingest keys (`/api/ingest-keys`); otherwise API keys (`/api/api-keys`). */
  ingest: boolean;
  /** API keys listed under this kind: only those with this scope, shown without their scopes. */
  listScope?: ApiKeyScope;
  /** `grant` and `ungrant`: its keys read configured observations for pairs that can change. */
  pairs?: { label: string };
}

export const INGEST_KEYS: KeyKind = {
  name: 'ingest',
  manages: 'SDK keys made with the ingest shortcut, including legacy ingest keys',
  listed: 'ingest',
  noun: 'ingest key',
  env: 'STRUCT_INGEST_KEY',
  ingest: true,
  pairs: { label: 'Ingest key' },
};

export const API_KEYS: KeyKind = {
  name: 'api',
  manages: 'API keys by scope or preset',
  listed: 'API',
  noun: 'API key',
  ingest: false,
  pairs: { label: 'API key' },
};

/** Scope defaults supported by both modes. The Cloud mode adds its own permissions. */
export type KeyPresets = Record<string, ApiKeyScope[]>;
export const KEY_PRESETS = {
  sdk: ['telemetry:write', 'observations:read'],
  'telemetry-only': ['telemetry:write'],
  'read-only': ['telemetry:read', 'monitors:read'],
  automation: ['telemetry:read', 'monitors:read', 'monitors:write', 'observations:publish'],
} satisfies KeyPresets;

/** Key ids are path segments: refuse anything that could change the request path. */
const KEY_ID = /^[A-Za-z0-9_-]{1,128}$/;

export interface KeysListOptions {
  all?: boolean;
  limit?: string;
  page?: string;
}

export interface KeysCreateOptions {
  name?: string;
  description?: string;
  expiresAt?: string;
  /** `struct keys api` only. */
  preset?: string;
  scope?: string[];
  allServices?: boolean;
  /** `struct keys api` and `struct keys ingest`. */
  grant?: string[];
}

async function keyCall<T>(
  operation: Operation<T>,
  credential: Credential,
  notFound?: string
): Promise<T> {
  try {
    return await edition().call(operation, credential, 'keys');
  } catch (error) {
    if (notFound && error instanceof ApiError && error.status === 404) {
      throw new CliError('key_not_found', notFound);
    }
    throw error;
  }
}

/** `--expires-at` as ISO 8601 UTC; Struct refuses a time that is not in the future. */
export function parseExpiresAt(value: string): string {
  const shape =
    /^(\d{4})-(\d{2})-(\d{2})(?:T\d{2}:\d{2}(?::\d{2}(?:\.\d{1,9})?)?(?:Z|[+-]\d{2}:?\d{2}))?$/i;
  const parts = shape.exec(value);
  // Date.parse rolls impossible days over (2027-02-30 becomes March 2): refuse them instead.
  const daysInMonth = parts
    ? new Date(Date.UTC(Number(parts[1]), Number(parts[2]), 0)).getUTCDate()
    : 0;
  const parsed =
    parts &&
    Number(parts[2]) >= 1 &&
    Number(parts[2]) <= 12 &&
    Number(parts[3]) >= 1 &&
    Number(parts[3]) <= daysInMonth
      ? Date.parse(value.length === 10 ? `${value}T00:00:00Z` : value)
      : NaN;
  if (Number.isNaN(parsed)) {
    throw usageError(
      '--expires-at must be a date such as 2027-01-31 (UTC midnight) or a time with a zone such as 2027-01-31T09:00:00Z.'
    );
  }
  return new Date(parsed).toISOString();
}

/** `service:environment`, split at the last colon: a service name is the freer of the two. */
export function parsePair(value: string): { serviceName: string; environment: string } {
  const colon = value.lastIndexOf(':');
  const serviceName = value.slice(0, Math.max(colon, 0)).trim();
  const environment = value.slice(colon + 1).trim();
  if (colon < 0 || !serviceName || !environment) {
    throw usageError(
      `"${plainText(value)}" must look like checkout-api:production (service:environment).`
    );
  }
  return { serviceName, environment };
}

type ListedKey = ApiKey | IngestKey;

function isExpired(key: ListedKey, now = Date.now()): boolean {
  return !!key.expiresAt && Date.parse(key.expiresAt) <= now;
}

function describePairs(grants: ObservationReadGrant[] | undefined): string {
  return (grants ?? [])
    .map((grant) => `${plainText(grant.serviceName)}:${plainText(grant.environment)} (${grant.id})`)
    .join(', ');
}

function describePermissions(key: ListedKey): string {
  const ingest = key.tokenType === 'ingest_key';
  const scopes = 'scopes' in key ? `  scopes ${key.scopes.join(',')}` : '';
  const manage = ingest && scopes ? `  manage with \`${selectedCommand()} keys ingest\`` : '';
  // Older API responses only carry grants. An empty list never means every pair.
  const mode = 'observationReads' in key ? key.observationReads : undefined;
  let reads = describePairs(key.observationGrants);
  if (mode === 'every_pair') reads = 'every service and environment';
  if (mode === 'none')
    reads = ingest ? 'no configuration (made before signing)' : 'no configuration';
  if (mode === 'granted_pairs' && !reads) {
    reads = `no pairs (add one with \`${selectedCommand()} keys ${ingest ? 'ingest' : 'api'} grant\`)`;
  }
  return `${describeKey(key)}${scopes}${reads ? `  reads ${reads}` : ''}${manage}`;
}

function describeKey(key: ListedKey): string {
  const expiry = key.expiresAt
    ? `${isExpired(key) ? 'expired' : 'expires'} ${key.expiresAt}`
    : 'never expires';
  const description = key.description ? ` — ${plainText(key.description)}` : '';
  return `${key.id}  ${plainText(key.name)}  ${key.prefix}…  created ${key.createdAt}  ${expiry}${description}`;
}

export async function keysListCommand(
  kind: KeyKind | undefined,
  options: KeysListOptions
): Promise<void> {
  const params = {
    active_only: !options.all,
    page: integerOption('--page', options.page, 0, 100_000) ?? 0,
    limit: integerOption('--limit', options.limit, 1, 100) ?? 20,
  };
  const credential = await resolveCredential();
  if (kind?.ingest) {
    const page = await keyCall(
      (request) => listIngestKeysIngestKeysGet(params, request),
      credential
    );
    printKeys(kind, options, page, describePermissions);
    return;
  }
  // Only the unqualified list asks for the combined page. Never merge two pages locally.
  const scoped = {
    ...params,
    ...(!kind ? { include_ingest: true } : {}),
    ...(kind?.listScope ? { scope: kind.listScope } : {}),
  };
  const page = await keyCall((request) => listApiKeysApiKeysGet(scoped, request), credential);
  printKeys(kind ?? API_KEYS, options, page, kind?.listScope ? describeKey : describePermissions);
}

function printKeys<K extends ListedKey>(
  kind: KeyKind,
  options: KeysListOptions,
  page: { data: K[]; pagination: { page: number; has_next: boolean } },
  describe: (key: K) => string
): void {
  const keys = page.data.map((key) => ({ ...key, expired: isExpired(key) }));
  if (isJsonOutput()) {
    result({ type: kind.name, keys, pagination: page.pagination });
    return;
  }
  if (keys.length === 0) {
    info(
      options.all
        ? `No ${kind.noun}s.`
        : `No active ${kind.noun}s. Use --all to include expired ones.`
    );
    return;
  }
  result(null, keys.map(describe).join('\n'));
  if (page.pagination.has_next) {
    info(`More keys: run again with --page ${page.pagination.page + 1}.`);
  }
}

function apiScopes(options: KeysCreateOptions, presets: KeyPresets): ApiKeyScope[] | undefined {
  const { preset, scope, grant, allServices } = options;
  // Keep existing --scope and --grant requests (including future scopes) server-validated.
  const explicit = scope as ApiKeyScope[] | undefined;
  if (!preset && !allServices) return explicit;
  if (preset === 'custom' && !scope?.length) {
    throw usageError('--preset custom needs at least one --scope.');
  }
  if (preset && preset !== 'custom' && scope?.length) {
    throw usageError('Use --preset custom or omit --preset to choose individual scopes.');
  }
  const scopes = preset && preset !== 'custom' ? presets[preset] : explicit;
  const reads = scopes?.includes('observations:read');
  if (allServices && !reads) {
    throw usageError('--all-services requires observations:read (for example --preset sdk).');
  }
  if (grant?.length && !reads) {
    throw usageError('--grant requires a preset or scope with observations:read.');
  }
  if (reads && !grant?.length && !allServices) {
    throw usageError(
      'With observations:read, choose --grant <service:environment> or --all-services.'
    );
  }
  return scopes;
}

export async function keysCreateCommand(
  kind: KeyKind,
  options: KeysCreateOptions,
  presets: KeyPresets
): Promise<void> {
  const name = options.name?.trim();
  if (!name) {
    throw usageError('--name is required, for example: --name "production SDK".');
  }
  // Struct limits characters (code points), not UTF-16 units.
  if ([...name].length > 255) throw usageError('--name must be at most 255 characters.');
  if (options.description !== undefined && [...options.description].length > 1000) {
    throw usageError('--description must be at most 1000 characters.');
  }
  const pairs = options.grant?.length ? { observationGrants: options.grant.map(parsePair) } : {};
  const body = {
    name,
    ...(options.description !== undefined ? { description: options.description } : {}),
    ...(options.expiresAt !== undefined ? { expiresAt: parseExpiresAt(options.expiresAt) } : {}),
  };
  const scopes = apiScopes(options, presets);
  const scoped = {
    ...body,
    ...(scopes?.length ? { scopes } : {}),
    ...(options.allServices ? { observationReads: 'every_pair' as const } : {}),
    ...pairs,
  };
  const credential = await resolveCredential();
  const created = await keyCall<IngestKeyWithSecret | ApiKeyWithSecret>(
    (request) =>
      kind.ingest
        ? createIngestKeyIngestKeysPost({ ...body, ...pairs }, request)
        : createApiKeyApiKeysPost(scoped, request),
    credential
  );
  if (isJsonOutput()) {
    // The one time Struct returns the secret: the caller must store `token` now.
    result({ type: kind.name, ...created });
    return;
  }
  info(`Created ${kind.noun} "${plainText(created.name)}" (${created.id}).`);
  const env = kind.env ?? (scopes?.includes('telemetry:write') ? 'STRUCT_INGEST_KEY' : undefined);
  info(
    `Store it now${env ? ` (for example as ${env})` : ''}; Struct will not show it again. ` +
      `Revoke it with \`${selectedCommand()} keys ${kind.name} revoke ${created.id}\`.`
  );
  result(null, created.token);
}

export async function keysRevokeCommand(kind: KeyKind, id: string): Promise<void> {
  checkId(id, 'a key id', kind);
  const credential = await resolveCredential();
  const label = kind.noun;
  await keyCall(
    (request) =>
      kind.ingest
        ? revokeIngestKeyIngestKeysKeyIdDelete(id, request)
        : revokeApiKeyApiKeysKeyIdDelete(id, request),
    credential,
    `No ${label} ${id}${edition().text.keysScope}. Run \`${terminalCommand()} keys ${kind.name} list\` to find one.`
  );
  info(`Revoked ${label} ${id}.`);
  // Ingest keys and API keys can read configured observations (a key listed under a kind with a
  // list scope can hold other scopes too).
  info('Running processes keep any observations they already installed; stop those first.');
  result({ type: kind.name, id, revoked: true });
}

function checkId(id: string, label: string, kind: KeyKind): void {
  if (!KEY_ID.test(id)) {
    throw usageError(
      `"${plainText(id)}" is not ${label}. Run \`${terminalCommand()} keys ${kind.name} list\` to find one.`
    );
  }
}

/** `kind` is one whose keys read pairs that can change (`kind.pairs`). */
export async function keysGrantCommand(kind: KeyKind, id: string, pair: string): Promise<void> {
  checkId(id, 'a key id', kind);
  const body = parsePair(pair);
  const credential = await resolveCredential();
  const label = kind.pairs?.label;
  const grant = await keyCall(
    (request) =>
      kind.ingest
        ? addIngestKeyObservationGrantIngestKeysKeyIdObservationGrantsPost(id, body, request)
        : addObservationGrantApiKeysKeyIdObservationGrantsPost(id, body, request),
    credential,
    `No live ${kind.noun} ${id}${edition().text.keysScope}. Run \`${terminalCommand()} keys ${kind.name} list\` to find one.`
  );
  info(`${label} ${id} can read ${plainText(grant.serviceName)}:${plainText(grant.environment)}.`);
  result({ type: kind.name, keyId: id, grant }, grant.id);
}

/** `kind` is one whose keys read pairs that can change (`kind.pairs`). */
export async function keysUngrantCommand(
  kind: KeyKind,
  id: string,
  grantId: string
): Promise<void> {
  checkId(id, 'a key id', kind);
  checkId(grantId, 'a grant id', kind);
  const credential = await resolveCredential();
  await keyCall(
    (request) =>
      kind.ingest
        ? removeIngestKeyObservationGrantIngestKeysKeyIdObservationGrantsGrantIdDelete(
            id,
            grantId,
            request
          )
        : removeObservationGrantApiKeysKeyIdObservationGrantsGrantIdDelete(id, grantId, request),
    credential,
    `No grant ${grantId} on ${kind.noun} ${id}. Run \`${terminalCommand()} keys ${kind.name} list\` to find one.`
  );
  info(
    `${kind.pairs?.label} ${id} can no longer read that pair, and with no pair left it reads nothing.` +
      ' Running processes keep what they already installed.'
  );
  result({ type: kind.name, keyId: id, grantId, removed: true });
}
