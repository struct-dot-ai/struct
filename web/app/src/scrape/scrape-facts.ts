import type { StateLookKey } from 'struct-web-ui/monitors';
import { durationWords } from 'struct-web-ui/monitors';

/** An endpoint as `GET /api/metric-scrape-endpoints` reads it: never its sign-in. */
export type ScrapeEndpoint = {
  id: string;
  name: string;
  url: string;
  preset: string | null;
  authType: 'none' | 'basic' | 'bearer' | null;
  enabled: boolean;
  lastScrapeAt: string | null;
  lastSuccessAt: string | null;
  lastError: string | null;
  lastSamples: number | null;
};

export type ScrapeEndpointList = {
  observabilityEnabled: boolean;
  /** Whether an endpoint was scraped lately: the evaluator that scrapes them is running. */
  scraping: boolean;
  scrapeIntervalSeconds: number;
  maxEndpoints: number;
  endpoints: ScrapeEndpoint[];
};

/** A service whose endpoint's URL and sign-in are fixed, or `generic` for any other. */
export type ScrapePreset = {
  key: string;
  label: string;
  auth: 'basic' | 'bearer' | null;
  url: string | null;
  parameters: string[];
  username: string | null;
  secret: string;
  docs: string;
};

/** What one test scrape found; nothing of it is stored. */
export type ScrapeTestResult = {
  ok: boolean;
  error: string | null;
  name: string;
  url: string;
  durationSeconds: number;
  samples: number;
  metricCount: number;
  metrics: { name: string; type: string; samples: number }[];
  notAlertable: string[];
};

export type ScrapeRequest = {
  preset: string;
  name?: string;
  url?: string;
  parameters?: Record<string, string>;
  auth?: {
    type?: 'none' | 'basic' | 'bearer';
    username?: string;
    password?: string;
    token?: string;
  };
  enabled?: boolean;
};

export type AuthType = 'none' | 'basic' | 'bearer';

/** The add form: the preset, and what it asks for. */
export type EndpointForm = {
  preset: string;
  name: string;
  url: string;
  parameters: Record<string, string>;
  authType: AuthType;
  username: string;
  secret: string;
};

export const NEW_ENDPOINT: EndpointForm = {
  preset: 'generic',
  name: '',
  url: '',
  parameters: {},
  authType: 'none',
  username: '',
  secret: '',
};

function at(value: string | null | undefined): number {
  return value ? Date.parse(value) : Number.NaN;
}

function count(n: number, word: string): string {
  return `${n.toLocaleString('en-US')} ${word}${n === 1 ? '' : 's'}`;
}

/** An endpoint's state as its row shows it: off, failing (its last scrape failed), not yet, OK. */
export function endpointState(endpoint: ScrapeEndpoint): {
  look: StateLookKey;
  word: string;
  note: string | null;
} {
  if (!endpoint.enabled) {
    return { look: 'off', word: 'Off', note: null };
  }
  const last = at(endpoint.lastScrapeAt);
  if (!Number.isFinite(last)) {
    return { look: 'nodata', word: 'No scrape yet', note: null };
  }
  const success = at(endpoint.lastSuccessAt);
  if (endpoint.lastError && !(success >= last)) {
    return { look: 'cantrun', word: 'Failing', note: endpoint.lastError };
  }
  return {
    look: 'ok',
    word: 'OK',
    note: endpoint.lastSamples === null ? null : count(endpoint.lastSamples, 'sample'),
  };
}

/** "2 min ago", or "Never". */
export function lastScrapeText(endpoint: ScrapeEndpoint, now: number): string {
  const last = at(endpoint.lastScrapeAt);
  if (!Number.isFinite(last)) {
    return 'Never';
  }
  const ago = Math.max(0, now - last);
  return ago < 60_000 ? 'Just now' : `${durationWords(ago)} ago`;
}

/** The auth a preset fixes, or the one picked for an endpoint whose preset fixes none. */
export function authOf(form: EndpointForm, preset: ScrapePreset | undefined): AuthType {
  return preset?.auth ?? form.authType;
}

/** What the form refuses before the server is asked, by field. */
export function endpointErrors(
  form: EndpointForm,
  preset: ScrapePreset | undefined,
  tried: boolean
): Partial<Record<'name' | 'url' | 'username' | 'secret' | `parameter:${string}`, string>> {
  const errors: Partial<Record<string, string>> = {};
  if (!preset) {
    return errors;
  }
  const name = form.name.trim();
  if (name && !/^[A-Za-z0-9._-]{1,100}$/.test(name)) {
    errors.name = 'Use letters, digits, dots, hyphens and underscores, 100 at most.';
  } else if (!name && tried && preset.key === 'generic') {
    errors.name = 'An endpoint needs a name: it becomes the service name of its metrics.';
  }
  if (!preset.url) {
    const url = form.url.trim();
    if (!url) {
      if (tried) errors.url = 'An endpoint needs a URL.';
    } else if (!/^https?:\/\//i.test(url)) {
      errors.url = 'The URL must start with https:// or http://.';
    }
  }
  for (const parameter of preset.parameters) {
    if (tried && !form.parameters[parameter]?.trim()) {
      errors[`parameter:${parameter}`] = 'Required.';
    }
  }
  const auth = authOf(form, preset);
  if (auth === 'basic' && !preset.username && tried && !form.username.trim()) {
    errors.username = 'A basic sign-in needs a username.';
  }
  if (auth !== 'none' && tried && !form.secret) {
    errors.secret = auth === 'basic' ? 'A basic sign-in needs a password.' : 'Give the token.';
  }
  return errors;
}

/** The request for the form: only what its preset asks for, the secret as its sign-in needs it. */
export function requestOf(form: EndpointForm, preset: ScrapePreset | undefined): ScrapeRequest {
  const out: ScrapeRequest = { preset: form.preset };
  if (form.name.trim()) {
    out.name = form.name.trim();
  }
  if (!preset?.url && form.url.trim()) {
    out.url = form.url.trim();
  }
  const parameters = Object.fromEntries(
    (preset?.parameters ?? []).map((name) => [name, form.parameters[name]?.trim() ?? ''])
  );
  if (Object.keys(parameters).length > 0) {
    out.parameters = parameters;
  }
  const auth = authOf(form, preset);
  if (auth === 'basic') {
    out.auth = {
      type: 'basic',
      ...(preset?.username ? {} : { username: form.username.trim() }),
      password: form.secret,
    };
  } else if (auth === 'bearer') {
    out.auth = { type: 'bearer', token: form.secret };
  } else {
    out.auth = { type: 'none' };
  }
  return out;
}

/** "Read 1,204 samples of 38 metrics in 0.21 s." */
export function testSummary(result: ScrapeTestResult): string {
  if (!result.ok) {
    return result.error ?? 'The scrape failed.';
  }
  return `Read ${count(result.samples, 'sample')} of ${count(result.metricCount, 'metric')} in ${result.durationSeconds.toFixed(2)} s.`;
}
