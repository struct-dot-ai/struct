import { describe, expect, it } from 'vitest';
import {
  endpointErrors,
  endpointState,
  lastScrapeText,
  NEW_ENDPOINT,
  requestOf,
  testSummary,
  type ScrapeEndpoint,
  type ScrapePreset,
} from './scrape-facts';

const NOW = Date.parse('2026-12-17T10:00:00Z');
const endpoint: ScrapeEndpoint = {
  id: 'e1',
  name: 'checkout-api',
  url: 'https://checkout.example.com/metrics',
  preset: 'generic',
  authType: 'none',
  enabled: true,
  lastScrapeAt: '2026-12-17T09:58:00Z',
  lastSuccessAt: '2026-12-17T09:58:00Z',
  lastError: null,
  lastSamples: 1204,
};
const generic: ScrapePreset = {
  key: 'generic',
  label: 'Any Prometheus endpoint',
  auth: null,
  url: null,
  parameters: [],
  username: null,
  secret: 'Basic or bearer credentials, or none',
  docs: 'https://prometheus.io/docs/instrumenting/exposition_formats/',
};
const supabase: ScrapePreset = {
  key: 'supabase',
  label: 'Supabase',
  auth: 'basic',
  url: 'https://{project_ref}.supabase.co/customer/v1/privileged/metrics',
  parameters: ['project_ref'],
  username: 'service_role',
  secret: 'The project secret API key',
  docs: 'https://supabase.com/docs/guides/telemetry/metrics',
};

describe('scrape endpoints', () => {
  it('says each endpoint’s state from its last scrape', () => {
    expect(endpointState(endpoint)).toEqual({ look: 'ok', word: 'OK', note: '1,204 samples' });
    expect(endpointState({ ...endpoint, enabled: false }).word).toBe('Off');
    expect(endpointState({ ...endpoint, lastScrapeAt: null }).word).toBe('No scrape yet');
    expect(
      endpointState({
        ...endpoint,
        lastScrapeAt: '2026-12-17T09:59:00Z',
        lastError: 'connection refused',
      })
    ).toEqual({ look: 'cantrun', word: 'Failing', note: 'connection refused' });
    expect(lastScrapeText(endpoint, NOW)).toBe('2 min ago');
    expect(lastScrapeText({ ...endpoint, lastScrapeAt: null }, NOW)).toBe('Never');
  });

  it('asks a generic endpoint for its name, URL and the sign-in picked', () => {
    expect(endpointErrors(NEW_ENDPOINT, generic, true)).toMatchObject({
      name: expect.any(String),
      url: 'An endpoint needs a URL.',
    });
    const form = {
      ...NEW_ENDPOINT,
      name: 'checkout-api',
      url: 'https://checkout.example.com/metrics',
      authType: 'bearer' as const,
      secret: 'token-value',
    };
    expect(endpointErrors(form, generic, true)).toEqual({});
    expect(requestOf(form, generic)).toEqual({
      preset: 'generic',
      name: 'checkout-api',
      url: 'https://checkout.example.com/metrics',
      auth: { type: 'bearer', token: 'token-value' },
    });
    expect(endpointErrors({ ...form, name: 'two words' }, generic, false).name).toBeDefined();
  });

  it('sends only what a preset asks for, its fixed username left to the server', () => {
    const form = {
      ...NEW_ENDPOINT,
      preset: 'supabase',
      url: 'https://ignored.example.com',
      parameters: { project_ref: 'abc123' },
      secret: 'sb_secret_value',
    };
    expect(endpointErrors({ ...form, parameters: {} }, supabase, true)).toEqual({
      'parameter:project_ref': 'Required.',
    });
    expect(requestOf(form, supabase)).toEqual({
      preset: 'supabase',
      parameters: { project_ref: 'abc123' },
      auth: { type: 'basic', password: 'sb_secret_value' },
    });
  });

  it('sums up a test scrape', () => {
    const result = {
      ok: true,
      error: null,
      name: 'checkout-api',
      url: endpoint.url,
      durationSeconds: 0.214,
      samples: 1204,
      metricCount: 38,
      metrics: [],
      notAlertable: [],
    };
    expect(testSummary(result)).toBe('Read 1,204 samples of 38 metrics in 0.21 s.');
    expect(testSummary({ ...result, ok: false, error: 'The endpoint answered 401.' })).toBe(
      'The endpoint answered 401.'
    );
  });
});
