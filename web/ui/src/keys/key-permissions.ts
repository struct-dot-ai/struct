/** A permission a key can hold, as the API names it. A server may support only some of them. */
export type ApiKeyScope =
  | 'deployments:write'
  | 'telemetry:write'
  | 'observations:read'
  | 'workspace:read'
  | 'telemetry:read'
  | 'monitors:read'
  | 'monitors:write'
  | 'observations:publish'
  | 'dashboards:read'
  | 'dashboards:write';

/** A service and environment whose Observation configuration a key may read. */
export type ObservationPair = { serviceName: string; environment: string };

// Only scopes are sent to Struct. Purpose is a shortcut for choosing them, not
// a property of a key or a source of permissions when displaying existing keys.
const READ_ONLY: ApiKeyScope[] = [
  'workspace:read',
  'telemetry:read',
  'monitors:read',
  'dashboards:read',
];
const AUTOMATION: ApiKeyScope[] = [
  ...READ_ONLY,
  'monitors:write',
  'observations:publish',
  'dashboards:write',
];
export const SDK_SCOPES: ApiKeyScope[] = ['telemetry:write', 'observations:read'];
export const DEPLOYMENT_SCOPES: ApiKeyScope[] = ['deployments:write'];
export const AUTOMATION_SCOPES: ReadonlySet<ApiKeyScope> = new Set(AUTOMATION);
export const RUNTIME_SCOPES: ReadonlySet<ApiKeyScope> = new Set(SDK_SCOPES);

type Preset = { id: string; label: string; help: string; scopes: ApiKeyScope[] | null };

const PRESETS: Preset[] = [
  {
    id: 'sdk',
    label: 'SDK & instrumentation',
    help: 'Send telemetry and read Observation configurations.',
    scopes: SDK_SCOPES,
  },
  {
    id: 'telemetry',
    label: 'Telemetry only',
    help: 'Send traces, logs and metrics without reading configurations.',
    scopes: ['telemetry:write'],
  },
  {
    id: 'deployment',
    label: 'Deployment',
    help: 'Record releases from a deploy script or CI.',
    scopes: DEPLOYMENT_SCOPES,
  },
  {
    id: 'read-only',
    label: 'Read-only',
    help: 'Inspect the workspace, telemetry, monitors and dashboards.',
    scopes: READ_ONLY,
  },
  {
    id: 'automation',
    label: 'Automation & MCP',
    help: 'Read workspace data, manage monitors and dashboards, publish Observations.',
    scopes: AUTOMATION,
  },
  {
    id: 'custom',
    label: 'Custom',
    help: 'Adjust individual permissions from the current selection.',
    scopes: null,
  },
];

/** The scopes of `wanted` that `supported` has, in their own order. */
export function supportedScopes(wanted: ApiKeyScope[], supported: readonly ApiKeyScope[]) {
  return wanted.filter((scope) => supported.includes(scope));
}

/**
 * The purposes the create form offers, each with the scopes it asks for. The SDK's key is made by
 * the ingest route, so it needs none of `supported`; a purpose left with no scope is not offered.
 */
export function presetsFor(supported: readonly ApiKeyScope[]): Preset[] {
  return PRESETS.map((preset) =>
    preset.scopes && preset.id !== 'sdk'
      ? { ...preset, scopes: supportedScopes(preset.scopes, supported) }
      : preset
  ).filter(({ scopes }) => scopes?.length !== 0);
}

/** The purpose a key's scopes match, whether or not the form offers it here. */
export function purposeFor(scopes: ApiKeyScope[], supported: readonly ApiKeyScope[]): string {
  const preset = [...presetsFor(supported), ...PRESETS].find(
    (p) => p.scopes?.length === scopes.length && p.scopes.every((scope) => scopes.includes(scope))
  );
  return preset?.label ?? 'Custom';
}

type ScopeGroup = {
  id: string;
  title: string;
  options: Array<{ scope: ApiKeyScope; label: string }>;
};

const SCOPE_GROUPS: ScopeGroup[] = [
  {
    id: 'deployments',
    title: 'Deployments',
    options: [{ scope: 'deployments:write', label: 'Record deployments' }],
  },
  {
    id: 'runtime',
    title: 'Runtime SDK',
    options: [
      { scope: 'telemetry:write', label: 'Send telemetry' },
      { scope: 'observations:read', label: 'Read configured observations' },
    ],
  },
  {
    id: 'automation',
    title: 'Workspace automation',
    options: [
      { scope: 'workspace:read', label: 'Read workspace identity' },
      { scope: 'telemetry:read', label: 'Read telemetry' },
      { scope: 'monitors:read', label: 'Read monitors' },
      { scope: 'monitors:write', label: 'Manage monitors' },
      { scope: 'observations:publish', label: 'Publish and verify observations' },
      { scope: 'dashboards:read', label: 'Read dashboards' },
      { scope: 'dashboards:write', label: 'Manage dashboards' },
    ],
  },
];

/** The groups of single permissions Custom offers, without what `supported` lacks. */
export function scopeGroupsFor(supported: readonly ApiKeyScope[]): ScopeGroup[] {
  return SCOPE_GROUPS.map((group) => ({
    ...group,
    options: group.options.filter(({ scope }) => supported.includes(scope)),
  })).filter(({ options }) => options.length > 0);
}

export const EMPTY_PAIR: ObservationPair = { serviceName: '', environment: '' };

export function cleanPair(pair: ObservationPair): ObservationPair {
  return { serviceName: pair.serviceName.trim(), environment: pair.environment.trim() };
}

// Matches the server's check: 1 to 255 characters (code points, not the UTF-16 units `maxLength`
// would count), and nothing unprintable, such as a tab pasted into a name.
const UNPRINTABLE = /\p{C}|[^\P{Z} ]/u;

function isValidName(value: string): boolean {
  const length = Array.from(value).length;
  return length > 0 && length <= 255 && !UNPRINTABLE.test(value);
}

export function isCompletePair(pair: ObservationPair): boolean {
  const clean = cleanPair(pair);
  return isValidName(clean.serviceName) && isValidName(clean.environment);
}
