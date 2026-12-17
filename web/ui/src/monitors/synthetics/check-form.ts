import { SEVERITY_WORDS } from '../shared/severity';
import { everyText } from './check-facts';
import { failureMessage, type RequestFailure } from './source';
import type { Monitor } from '../models';
import type { SyntheticMonitor, SyntheticMonitorCreate, SyntheticMonitorUpdate } from './models';

// The limits the server holds a check to.
export const METHODS = ['GET', 'HEAD'] as const;
export const INTERVALS = [60, 300, 900, 3600] as const;
export const TIMEOUTS = [1, 2, 5, 10, 15, 20] as const;
export const SEVERITIES = ['info', 'warning', 'critical'] as const;
export const STATUS_CHOICES = [
  '2xx',
  '3xx',
  '200',
  '201',
  '204',
  '301',
  '302',
  '401',
  '403',
  '404',
  '500',
];
export const MAX_HEADERS = 20;
export const MAX_STATUSES = 10;
export const MAX_TEXT = 256;
export const MAX_NAME = 100;
export const MAX_MS = 20_000;
/** The server's limits on a URL's length and an alert's groups. */
export const MAX_URL = 2_000;
export const MAX_GROUPS = 20;
/** A stored header value as the server reads it back; sent back, it keeps the stored value. */
export const MASKED_VALUE = '********';

export type Method = (typeof METHODS)[number];
export type Interval = (typeof INTERVALS)[number];
export type Severity = (typeof SEVERITIES)[number];

export type HeaderRow = {
  /** For React only; never sent. */
  key: string;
  name: string;
  /** What the person typed, which may be empty: the server accepts an empty value. */
  value: string;
  /** The name its stored value is kept under; null for a header added on this form. */
  stored: string | null;
  /**
   * Whether `value` was typed. A stored header not typed over keeps its stored value; one typed
   * over, even to empty, sends what was typed. Always true for a header added on this form.
   */
  typed: boolean;
};

export type CheckForm = {
  name: string;
  method: Method;
  url: string;
  headers: HeaderRow[];
  intervalSeconds: Interval;
  timeoutSeconds: number;
  statuses: string[];
  maxMs: string;
  text: string;
  alert: boolean;
  severity: Severity;
  groupIds: string[];
};

/** A new check: GET, every minute, 10 s a try, any 2xx, alerting as Critical to no group yet. */
export const NEW_CHECK: CheckForm = {
  name: '',
  method: 'GET',
  url: '',
  headers: [],
  intervalSeconds: 60,
  timeoutSeconds: 10,
  statuses: ['2xx'],
  maxMs: '',
  text: '',
  alert: true,
  severity: 'critical',
  groupIds: [],
};

let lastKey = 0;
export function headerKey(): string {
  lastKey += 1;
  return `header-${lastKey}`;
}

/** The form as a stored check opens it: its headers by name, their values not shown. */
export function formOfCheck(
  check: SyntheticMonitor,
  rule: Pick<Monitor, 'notificationGroupIds'> | undefined
): CheckForm {
  const interval = INTERVALS.find((value) => value === check.intervalSeconds) ?? 60;
  return {
    name: check.name,
    method: check.method === 'HEAD' ? 'HEAD' : 'GET',
    url: check.url,
    headers: Object.keys(check.headers ?? {}).map((name) => ({
      key: headerKey(),
      name,
      value: '',
      stored: name,
      typed: false,
    })),
    intervalSeconds: interval,
    timeoutSeconds: check.timeoutSeconds,
    statuses: [...(check.assertions.statuses ?? ['2xx'])],
    maxMs: check.assertions.maxDurationMs ? String(check.assertions.maxDurationMs) : '',
    text: check.assertions.bodyContains ?? '',
    alert: Boolean(check.alertMonitorId),
    severity: check.severity ?? 'critical',
    groupIds: [...(rule?.notificationGroupIds ?? [])],
  };
}

export type CheckErrors = {
  name?: string;
  url?: string;
  /** One per header row, in order. */
  headers: Array<string | undefined>;
  statuses?: string;
  maxMs?: string;
  text?: string;
  groups?: string;
  /** The workspace is at its limit: a new check cannot be made. */
  count?: string;
};

/** Names the server refuses before any lookup. */
const BLOCKED_HOSTS = new Set([
  'localhost',
  'metadata',
  'metadata.google.internal',
  'metadata.googleapis.com',
  'kubernetes',
  'kubernetes.default',
  'kubernetes.default.svc',
  'instance-data',
]);
/** Suffixes that are not public DNS. */
const BLOCKED_SUFFIXES = [
  '.localhost',
  '.local',
  '.localdomain',
  '.internal',
  '.intranet',
  '.lan',
  '.home.arpa',
  '.alt',
];

/**
 * An IPv4 address that is not public: this network, private, shared (CGNAT), this host,
 * link-local, the documentation and benchmark ranges, multicast and reserved. The server has the
 * last word.
 */
function privateIPv4(host: string): boolean {
  const parts = /^(\d+)\.(\d+)\.(\d+)\.(\d+)$/.exec(host)?.slice(1).map(Number);
  if (!parts || parts.some((part) => part > 255)) {
    return false;
  }
  const [a, b, c] = parts;
  return (
    a === 0 ||
    a === 10 ||
    a === 127 ||
    (a === 100 && b >= 64 && b <= 127) ||
    (a === 169 && b === 254) ||
    (a === 172 && b >= 16 && b <= 31) ||
    (a === 192 && b === 168) ||
    (a === 192 && b === 0 && (c === 0 || c === 2)) ||
    (a === 198 && (b === 18 || b === 19)) ||
    (a === 198 && b === 51 && c === 100) ||
    (a === 203 && b === 0 && c === 113) ||
    a >= 224
  );
}

/**
 * An IPv6 address that is not public: unspecified, this host, unique local, link-local,
 * multicast, documentation, or an IPv4 one written as IPv6 that is not public.
 */
function privateIPv6(host: string): boolean {
  const address = host.replace(/^\[|\]$/g, '').toLowerCase();
  const mapped = /^::ffff:([0-9a-f]{1,4}):([0-9a-f]{1,4})$/.exec(address);
  if (mapped) {
    const high = parseInt(mapped[1], 16);
    const low = parseInt(mapped[2], 16);
    return privateIPv4(`${high >> 8}.${high & 255}.${low >> 8}.${low & 255}`);
  }
  return (
    address === '::' ||
    address === '::1' ||
    /^f[c-f]/.test(address) ||
    address.startsWith('2001:db8:')
  );
}

const NOT_PUBLIC = 'The URL must be public, with no sign-in details or fragment in it.';

/**
 * Why a URL cannot be monitored, said before the server is asked. Only what the server refuses
 * without looking the name up is said here: a name it refuses (`localhost`, `.internal`), a name
 * of one label, an address literal in a private range. The server also looks the name up, and its
 * refusal lands on this field. With `publicOnly` false (a server that may allow networks of its
 * own), only the form of the URL is checked here, and the server judges where it points.
 */
export function urlProblem(url: string, publicOnly = true): string | undefined {
  const value = url.trim();
  if (!/^https?:\/\//i.test(value)) {
    return 'The URL must start with https:// or http://.';
  }
  if (value.length > MAX_URL) {
    return `A URL can be ${MAX_URL.toLocaleString('en-US')} characters at most.`;
  }
  if (value.includes('#') || /\s/.test(value)) {
    return NOT_PUBLIC;
  }
  let parsed: URL;
  try {
    parsed = new URL(value);
  } catch {
    return NOT_PUBLIC;
  }
  // The URL parser writes an address's every spelling one way (`0x7f.1` is 127.0.0.1).
  const host = parsed.hostname.toLowerCase().replace(/\.$/, '');
  if (!host || parsed.username || parsed.password || parsed.port === '0') {
    return NOT_PUBLIC;
  }
  if (!publicOnly) {
    return undefined;
  }
  if (host.startsWith('[')) {
    return privateIPv6(host) ? NOT_PUBLIC : undefined;
  }
  if (
    BLOCKED_HOSTS.has(host) ||
    BLOCKED_SUFFIXES.some((suffix) => host.endsWith(suffix) || host === suffix.slice(1)) ||
    !host.includes('.') ||
    privateIPv4(host)
  ) {
    return NOT_PUBLIC;
  }
  return undefined;
}

const OWN_HEADERS: Record<string, string> = {
  'user-agent': 'User-Agent',
  'accept-encoding': 'Accept-Encoding',
};

function headerProblem(row: HeaderRow, earlier: readonly HeaderRow[]) {
  const name = row.name.trim();
  if (!name) {
    return 'A header needs a name.';
  }
  const own = OWN_HEADERS[name.toLowerCase()];
  if (own) {
    return `The ${own} header is set by Struct and can’t be changed.`;
  }
  if (earlier.some((other) => other.name.trim().toLowerCase() === name.toLowerCase())) {
    return 'Another header has this name.';
  }
  if (row.typed && (row.value !== row.value.trim() || /[^\x20-\x7e\t]/.test(row.value))) {
    return 'A value must be plain text, without spaces at its ends.';
  }
  if (row.stored !== null && !row.typed && row.stored.toLowerCase() !== name.toLowerCase()) {
    return 'Type its value: a renamed header keeps no stored value.';
  }
  return undefined;
}

/**
 * What the form refuses, each said under its field. An empty name or URL is marked only once
 * Create, Save or Test was pressed (`tried`).
 */
export function checkErrors(
  form: CheckForm,
  options: {
    tried: boolean;
    /** The workspace's other checks' names, when known. */
    otherNames?: readonly string[];
    /** The workspace's limit, when a new check would pass it. */
    limit?: number;
    /** Whether a URL must be public before the server is asked (`urlProblem`). */
    publicOnly?: boolean;
  }
): CheckErrors {
  const { tried, otherNames = [], limit, publicOnly = true } = options;
  const errors: CheckErrors = {
    headers: form.headers.map((row, index) => headerProblem(row, form.headers.slice(0, index))),
  };
  const name = form.name.trim();
  if (!name) {
    errors.name = tried ? 'A check needs a name.' : undefined;
  } else if (name.length > MAX_NAME) {
    errors.name = `A name can be ${MAX_NAME} characters at most.`;
  } else if (otherNames.includes(name)) {
    errors.name = `A check named “${name}” already exists.`;
  }
  if (!form.url.trim()) {
    errors.url = tried ? 'A check needs a URL.' : undefined;
  } else {
    errors.url = urlProblem(form.url, publicOnly);
  }
  if (form.statuses.length < 1) {
    errors.statuses = 'Pick at least one status.';
  }
  const maxMs = form.maxMs.trim();
  if (maxMs && !(/^\d+$/.test(maxMs) && Number(maxMs) >= 1 && Number(maxMs) <= MAX_MS)) {
    errors.maxMs = 'From 1 to 20,000 ms.';
  }
  if (form.text && form.method === 'HEAD') {
    errors.text = 'A HEAD request has no body to look in: use GET, or leave the text out.';
  } else if (form.text.length > MAX_TEXT) {
    errors.text = `The text can be ${MAX_TEXT} characters at most.`;
  }
  if (form.alert && form.groupIds.length > MAX_GROUPS) {
    errors.groups = `An alert can send to ${MAX_GROUPS} groups at most.`;
  }
  if (limit !== undefined) {
    errors.count = `This workspace has ${limit} checks, the most it can have.`;
  }
  return errors;
}

/** How many fields are marked. */
export function markedCount(errors: CheckErrors): number {
  const fields = [
    errors.name,
    errors.url,
    errors.statuses,
    errors.maxMs,
    errors.text,
    errors.groups,
  ];
  return [...fields, ...errors.headers].filter(Boolean).length;
}

/** Whether the definition a run needs is complete and refused nowhere (a name is not needed). */
export function canRun(form: CheckForm, errors: CheckErrors): boolean {
  return (
    Boolean(form.url.trim()) &&
    !errors.url &&
    !errors.statuses &&
    !errors.maxMs &&
    !errors.text &&
    errors.headers.every((problem) => !problem)
  );
}

function headersOut(form: CheckForm): Record<string, string> {
  return Object.fromEntries(
    form.headers.map((row) => [
      row.name.trim(),
      row.stored !== null && !row.typed ? MASKED_VALUE : row.value,
    ])
  );
}

function assertionsOut(form: CheckForm) {
  const maxMs = form.maxMs.trim();
  return {
    statuses: [...form.statuses],
    maxDurationMs: maxMs ? Number(maxMs) : null,
    bodyContains: form.text ? form.text : null,
  };
}

/** The create request for the form. Severity and groups go only with an alert. */
export function createRequest(form: CheckForm): SyntheticMonitorCreate {
  return {
    name: form.name.trim(),
    url: form.url.trim(),
    method: form.method,
    headers: headersOut(form),
    intervalSeconds: form.intervalSeconds,
    timeoutSeconds: form.timeoutSeconds,
    assertions: assertionsOut(form),
    alert: form.alert,
    notificationGroupIds: form.alert ? [...form.groupIds] : [],
    ...(form.alert ? { severity: form.severity } : {}),
  };
}

function headersKey(form: CheckForm): string {
  return JSON.stringify(
    form.headers.map((row) => [row.name.trim(), row.typed ? row.value : null, row.stored])
  );
}

function assertionsKey(form: CheckForm): string {
  return JSON.stringify(assertionsOut(form));
}

function sameSet(a: readonly string[], b: readonly string[]): boolean {
  return a.length === b.length && a.every((item) => b.includes(item));
}

/** Whether what one run sends or judges changed: a run of the stored check would differ. */
export function definitionChanged(initial: CheckForm, form: CheckForm): boolean {
  return (
    form.url.trim() !== initial.url ||
    form.method !== initial.method ||
    form.timeoutSeconds !== initial.timeoutSeconds ||
    headersKey(form) !== headersKey(initial) ||
    assertionsKey(form) !== assertionsKey(initial)
  );
}

/**
 * The update for an edit: only what changed, so the alert rule's severity and groups change only
 * when the form changed them. Headers go as a whole; a stored value not typed over
 * goes masked and is kept.
 */
export function updateRequest(initial: CheckForm, form: CheckForm): SyntheticMonitorUpdate {
  const out: SyntheticMonitorUpdate = {};
  if (form.name.trim() !== initial.name) {
    out.name = form.name.trim();
  }
  if (form.url.trim() !== initial.url) {
    out.url = form.url.trim();
  }
  if (form.method !== initial.method) {
    out.method = form.method;
  }
  if (headersKey(form) !== headersKey(initial)) {
    out.headers = headersOut(form);
  }
  if (form.intervalSeconds !== initial.intervalSeconds) {
    out.intervalSeconds = form.intervalSeconds;
  }
  if (form.timeoutSeconds !== initial.timeoutSeconds) {
    out.timeoutSeconds = form.timeoutSeconds;
  }
  if (assertionsKey(form) !== assertionsKey(initial)) {
    out.assertions = assertionsOut(form);
  }
  if (form.alert !== initial.alert) {
    out.alert = form.alert;
  }
  if (form.alert) {
    if (!initial.alert || form.severity !== initial.severity) {
      out.severity = form.severity;
    }
    if (!initial.alert || !sameSet(form.groupIds, initial.groupIds)) {
      out.notificationGroupIds = [...form.groupIds];
    }
  }
  return out;
}

/**
 * The definition a test runs: null while a stored header value is not typed over, since a test
 * cannot read stored values (retype it to run with changes).
 */
export function testRequest(form: CheckForm): SyntheticMonitorCreate | null {
  if (form.headers.some((row) => row.stored !== null && !row.typed)) {
    return null;
  }
  const name = form.name.trim();
  return { ...createRequest(form), name: name && name.length <= MAX_NAME ? name : 'Test' };
}

export const FIELD_LABELS = {
  request: 'Request',
  headers: 'Headers',
  every: 'Runs every',
  timeout: 'Each try',
  statuses: 'Status',
  maxMs: 'Answers within',
  text: 'Body contains',
  alert: 'Alerts',
  groups: 'Sends to',
  name: 'Name',
} as const;

export type FieldKey = keyof typeof FIELD_LABELS;

/** Each field in words, as "was …" and the Leave dialog say it. */
export function describeForm(
  form: CheckForm,
  groupName: (id: string) => string
): Record<FieldKey, string> {
  // A header's value is never said, only that one was typed.
  const headers = form.headers
    .map((row) => `${row.name.trim()}${row.typed ? ', new value' : ''}`)
    .join('; ');
  return {
    request: `${form.method} ${form.url.trim()}`,
    headers: headers || 'none',
    every: everyText(form.intervalSeconds),
    timeout: `${form.timeoutSeconds} s`,
    statuses: form.statuses.join(', ') || 'none',
    maxMs: form.maxMs.trim()
      ? `${Number(form.maxMs.trim()).toLocaleString('en-US')} ms`
      : 'no limit',
    text: form.text ? `“${form.text}”` : 'none',
    alert: form.alert ? `on, as ${SEVERITY_WORDS[form.severity]}` : 'off',
    groups: form.groupIds.map(groupName).join(', ') || 'No group',
    name: form.name.trim(),
  };
}

export type FieldChange = { key: FieldKey; label: string; was: string; now: string };

/**
 * The fields whose values changed, judged as `updateRequest` judges them, so a change is never
 * missed because two values read alike.
 */
function changedKeys(initial: CheckForm, form: CheckForm): Set<FieldKey> {
  const keys = new Set<FieldKey>();
  const was = assertionsOut(initial);
  const now = assertionsOut(form);
  if (form.url.trim() !== initial.url || form.method !== initial.method) {
    keys.add('request');
  }
  if (headersKey(form) !== headersKey(initial)) {
    keys.add('headers');
  }
  if (form.intervalSeconds !== initial.intervalSeconds) {
    keys.add('every');
  }
  if (form.timeoutSeconds !== initial.timeoutSeconds) {
    keys.add('timeout');
  }
  if (JSON.stringify(now.statuses) !== JSON.stringify(was.statuses)) {
    keys.add('statuses');
  }
  if (now.maxDurationMs !== was.maxDurationMs) {
    keys.add('maxMs');
  }
  if (now.bodyContains !== was.bodyContains) {
    keys.add('text');
  }
  if (form.alert !== initial.alert || (form.alert && form.severity !== initial.severity)) {
    keys.add('alert');
  }
  if (form.alert && !sameSet(form.groupIds, initial.groupIds)) {
    keys.add('groups');
  }
  if (form.name.trim() !== initial.name) {
    keys.add('name');
  }
  return keys;
}

/** The fields an edit changed, in the form's order, each with what it was and is in words. */
export function changedFields(
  initial: CheckForm,
  form: CheckForm,
  groupName: (id: string) => string
): FieldChange[] {
  const changed = changedKeys(initial, form);
  const was = describeForm(initial, groupName);
  const now = describeForm(form, groupName);
  return (Object.keys(FIELD_LABELS) as FieldKey[])
    .filter((key) => changed.has(key))
    .map((key) => ({ key, label: FIELD_LABELS[key], was: was[key], now: now[key] }));
}

/** Where a refused save or test belongs: a field, one header, or the form as a whole. */
export type Problem = {
  field?: 'name' | 'url' | 'headers' | 'statuses' | 'text' | 'maxMs' | 'groups' | 'count';
  /** The header's place, from 0, when the refusal names one. */
  header?: number;
  message: string;
};

/** A request field the server names in a 422's `loc`, and the form field it belongs to. */
const LOCATED: Record<string, Problem['field']> = {
  name: 'name',
  url: 'url',
  headers: 'headers',
  statuses: 'statuses',
  bodyContains: 'text',
  body_contains: 'text',
  maxDurationMs: 'maxMs',
  max_duration_ms: 'maxMs',
  notificationGroupIds: 'groups',
  notification_group_ids: 'groups',
};

/**
 * A 422 of request validation: its first refusal on a field its `loc` names, a header found by
 * its name (the request sends headers by name), or every refusal above the form.
 */
function validationProblem(failure: RequestFailure, form: CheckForm): Problem | undefined {
  const detail = failure.issues;
  if (!Array.isArray(detail)) {
    return undefined;
  }
  const items = detail
    .filter((item): item is { msg: string; loc?: unknown } =>
      Boolean(
        item && typeof item === 'object' && typeof (item as { msg?: unknown }).msg === 'string'
      )
    )
    .map((item) => {
      const loc = Array.isArray(item.loc) ? item.loc : [];
      const named = loc.filter((part): part is string => typeof part === 'string');
      const field = named.map((part) => LOCATED[part]).find(Boolean);
      if (field !== 'headers') {
        return { field, message: item.msg };
      }
      // The part after `headers` is the header's name; without a row of that name it goes above.
      const name = named[named.indexOf('headers') + 1]?.toLowerCase();
      const header = form.headers.findIndex((row) => row.name.trim().toLowerCase() === name);
      return header >= 0
        ? { field, header, message: item.msg }
        : { field: undefined, message: item.msg };
    });
  if (items.length === 0) {
    return undefined;
  }
  const placed = items.find((item) => item.field);
  return placed ?? { message: items.map((item) => item.message).join(' ') };
}

/** A refused save or test, placed on the field it is about: the server's one refusal. */
export function problemOf(failure: RequestFailure, form: CheckForm, fallback: string): Problem {
  const typed = failure.code ? { code: failure.code, message: failure.message ?? '' } : undefined;
  if (typed?.code === 'synthetic_monitor_name_taken') {
    return { field: 'name', message: `A check named “${form.name.trim()}” already exists.` };
  }
  if (typed?.code === 'unsafe_synthetic_monitor_url') {
    return {
      field: 'url',
      message: 'The URL must be public, with no sign-in details or fragment in it.',
    };
  }
  if (typed?.code === 'invalid_synthetic_monitor') {
    const message = typed.message;
    const place = /^Header (\d+)\b/.exec(message);
    if (place) {
      return { field: 'headers', header: Number(place[1]) - 1, message };
    }
    const own = /^The ([\w-]+) header is set by Struct/.exec(message);
    if (own) {
      const index = form.headers.findIndex(
        (row) => row.name.trim().toLowerCase() === own[1].toLowerCase()
      );
      return { field: 'headers', header: index >= 0 ? index : undefined, message };
    }
    if (message.includes('HEAD request has no body')) {
      return { field: 'text', message };
    }
    if (/\bstatus/i.test(message)) {
      return { field: 'statuses', message };
    }
    if (message.endsWith('synthetic monitors.')) {
      return { field: 'count', message };
    }
    return { message };
  }
  if (failure.status === 422) {
    return validationProblem(failure, form) ?? { message: fallback };
  }
  return { message: failureMessage(failure, fallback) };
}
