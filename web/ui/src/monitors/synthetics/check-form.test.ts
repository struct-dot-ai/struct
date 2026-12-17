import { describe, expect, it } from 'vitest';
import {
  changedFields,
  checkErrors,
  createRequest,
  definitionChanged,
  formOfCheck,
  markedCount,
  MASKED_VALUE,
  NEW_CHECK,
  problemOf,
  testRequest,
  updateRequest,
  urlProblem,
  type CheckForm,
} from './check-form';
import type { RequestFailure } from './source';
import type { SyntheticMonitor } from './models';

const stored: SyntheticMonitor = {
  id: 'c1',
  name: 'Checkout API health',
  url: 'https://api.example.com/health',
  method: 'GET',
  headers: { 'X-Api-Key': '********' },
  intervalSeconds: 60,
  timeoutSeconds: 10,
  assertions: { statuses: ['2xx'], maxDurationMs: 2000, bodyContains: null },
  locations: ['us-west'],
  enabled: true,
  alertMonitorId: 'r1',
  severity: 'warning',
  consecutiveFailures: 0,
};

const groupName = (id: string) => ({ g1: 'Payments on-call', g2: 'Web team' })[id] ?? id;

function refused(status: number, detail: unknown): RequestFailure {
  if (Array.isArray(detail)) {
    return { status, issues: detail };
  }
  const { code, message } = detail as { code: string; message: string };
  return { status, code, message };
}

describe('the check form', () => {
  it('opens a stored check with its header names, no values, and its rule’s groups', () => {
    const form = formOfCheck(stored, { notificationGroupIds: ['g1'] });
    expect(form).toMatchObject({
      name: 'Checkout API health',
      maxMs: '2000',
      text: '',
      alert: true,
      severity: 'warning',
      groupIds: ['g1'],
    });
    expect(form.headers).toEqual([
      expect.objectContaining({ name: 'X-Api-Key', value: '', stored: 'X-Api-Key', typed: false }),
    ]);
  });

  it('marks an empty name or URL only once Create or Test was pressed', () => {
    expect(checkErrors(NEW_CHECK, { tried: false })).toEqual({ headers: [] });
    const tried = checkErrors(NEW_CHECK, { tried: true });
    expect(tried.name).toBe('A check needs a name.');
    expect(tried.url).toBe('A check needs a URL.');
  });

  it('refuses what the server refuses, each under its field', () => {
    const form: CheckForm = {
      ...NEW_CHECK,
      name: 'Docs',
      method: 'HEAD',
      url: 'http://localhost:8080/health',
      statuses: [],
      maxMs: '25000',
      text: 'ok',
      headers: [
        { key: 'a', name: 'User-Agent', value: 'x', stored: null, typed: true },
        { key: 'b', name: '', value: 'x', stored: null, typed: true },
      ],
    };
    const errors = checkErrors(form, { tried: true, otherNames: ['Docs'], limit: 50 });
    expect(errors).toEqual({
      name: 'A check named “Docs” already exists.',
      url: 'The URL must be public, with no sign-in details or fragment in it.',
      statuses: 'Pick at least one status.',
      maxMs: 'From 1 to 20,000 ms.',
      text: 'A HEAD request has no body to look in: use GET, or leave the text out.',
      count: 'This workspace has 50 checks, the most it can have.',
      headers: [
        'The User-Agent header is set by Struct and can’t be changed.',
        'A header needs a name.',
      ],
    });
    expect(markedCount(errors)).toBe(7);
    expect(urlProblem('ftp://example.com')).toBe('The URL must start with https:// or http://.');
    expect(urlProblem('https://user:pw@example.com/')).toBeDefined();
    expect(urlProblem('https://example.com/health?x=1')).toBeUndefined();
  });

  it('leaves where a URL points to the server when it may allow networks of its own', () => {
    expect(urlProblem('http://127.0.0.1:8080/health', false)).toBeUndefined();
    expect(urlProblem('http://status.internal/health', false)).toBeUndefined();
    expect(urlProblem('http://127.0.0.1:8080/health')).toBeDefined();
    expect(urlProblem('ftp://127.0.0.1/', false)).toBe(
      'The URL must start with https:// or http://.'
    );
    expect(urlProblem('https://user:pw@127.0.0.1/', false)).toBeDefined();
    expect(urlProblem('https://example.com/#top', false)).toBeDefined();
  });

  it('creates with severity and groups only when it alerts', () => {
    const form = {
      ...NEW_CHECK,
      name: ' Docs ',
      url: 'https://docs.example.com',
      groupIds: ['g1'],
    };
    expect(createRequest(form)).toMatchObject({
      name: 'Docs',
      alert: true,
      severity: 'critical',
      notificationGroupIds: ['g1'],
      assertions: { statuses: ['2xx'], maxDurationMs: null, bodyContains: null },
    });
    const quiet = createRequest({ ...form, alert: false });
    expect(quiet.notificationGroupIds).toEqual([]);
    expect(quiet).not.toHaveProperty('severity');
  });

  it('sends only what an edit changed, a stored header masked so it is kept', () => {
    const initial = formOfCheck(stored, { notificationGroupIds: ['g1'] });
    expect(updateRequest(initial, initial)).toEqual({});
    const renamed = { ...initial, name: 'Checkout health', severity: 'critical' as const };
    expect(updateRequest(initial, renamed)).toEqual({
      name: 'Checkout health',
      severity: 'critical',
    });
    const withHeader = {
      ...initial,
      headers: [
        ...initial.headers,
        { key: 'n', name: 'X-Trace', value: 'on', stored: null, typed: true },
      ],
    };
    expect(updateRequest(initial, withHeader)).toEqual({
      headers: { 'X-Api-Key': MASKED_VALUE, 'X-Trace': 'on' },
    });
    expect(updateRequest(initial, { ...initial, alert: false, groupIds: [] })).toEqual({
      alert: false,
    });
    expect(updateRequest(initial, { ...initial, groupIds: ['g2', 'g1'] })).toEqual({
      notificationGroupIds: ['g2', 'g1'],
    });
  });

  it('runs a test only with every stored header value typed over', () => {
    const initial = formOfCheck(stored, undefined);
    expect(definitionChanged(initial, { ...initial, name: 'Renamed' })).toBe(false);
    const changed = { ...initial, url: 'https://api.example.com/healthz' };
    expect(definitionChanged(initial, changed)).toBe(true);
    expect(testRequest(changed)).toBeNull();
    const typed = {
      ...changed,
      headers: [{ ...changed.headers[0], value: 'secret', typed: true }],
    };
    expect(testRequest(typed)?.headers).toEqual({ 'X-Api-Key': 'secret' });
    expect(testRequest({ ...NEW_CHECK, url: 'https://docs.example.com' })?.name).toBe('Test');
  });

  it('tells a name that is not public from one that only starts like one', () => {
    for (const url of [
      'https://localhost-status.example.com/health',
      'https://10.example.com',
      'https://internal.example.com',
      'http://8.8.8.8/',
      'https://[2606:4700::1111]/',
      'https://example.com./health',
    ]) {
      expect(urlProblem(url), url).toBeUndefined();
    }
    for (const url of [
      'http://localhost:8080/health',
      'https://LOCALHOST/',
      'http://metadata.google.internal/',
      'https://kubernetes.default.svc/',
      'https://printer.local/',
      'https://api.internal/',
      'https://router.home.arpa/',
      'https://intranet/',
      'http://127.0.0.1/',
      'http://0x7f.1/',
      'http://2130706433/',
      'http://10.1.2.3/',
      'http://100.64.0.1/',
      'http://169.254.169.254/latest/meta-data',
      'http://192.0.2.10/',
      'http://[::1]/',
      'http://[fd00::1]/',
      'http://[::ffff:127.0.0.1]/',
      'https://example.com:0/',
    ]) {
      expect(urlProblem(url), url).toBe(
        'The URL must be public, with no sign-in details or fragment in it.'
      );
    }
    expect(urlProblem(`https://example.com/${'a'.repeat(2000)}`)).toBe(
      'A URL can be 2,000 characters at most.'
    );
  });

  it('keeps an untouched stored value apart from a value typed empty', () => {
    const initial = formOfCheck(stored, undefined);
    const emptied = {
      ...initial,
      url: 'https://api.example.com/healthz',
      headers: [{ ...initial.headers[0], value: '', typed: true }],
    };
    expect(testRequest(emptied)?.headers).toEqual({ 'X-Api-Key': '' });
    expect(updateRequest(initial, emptied).headers).toEqual({ 'X-Api-Key': '' });
    expect(updateRequest(initial, { ...initial, name: 'Renamed' })).toEqual({ name: 'Renamed' });
    const added = {
      ...NEW_CHECK,
      name: 'Docs',
      url: 'https://docs.example.com',
      headers: [{ key: 'n', name: 'X-Empty', value: '', stored: null, typed: true }],
    };
    expect(checkErrors(added, { tried: true }).headers).toEqual([undefined]);
    expect(createRequest(added).headers).toEqual({ 'X-Empty': '' });
  });

  it('holds the server’s limits on a URL and on an alert’s groups', () => {
    const groups = Array.from({ length: 21 }, (_, index) => `g${index}`);
    const form = { ...NEW_CHECK, name: 'Docs', url: 'https://docs.example.com', groupIds: groups };
    expect(checkErrors(form, { tried: true }).groups).toBe(
      'An alert can send to 20 groups at most.'
    );
    expect(checkErrors({ ...form, alert: false }, { tried: true }).groups).toBeUndefined();
    expect(
      checkErrors({ ...form, groupIds: groups.slice(1) }, { tried: true }).groups
    ).toBeUndefined();
  });

  it('counts a change by its value, never by how it reads, and never says a header value', () => {
    const initial = formOfCheck(stored, { notificationGroupIds: ['g1'] });
    const keys = (form: CheckForm) => changedFields(initial, form, groupName).map((c) => c.key);
    expect(keys({ ...initial, url: 'http://api.example.com/health' })).toEqual(['request']);
    expect(keys({ ...initial, text: 'none' })).toEqual(['text']);
    expect(keys({ ...initial, url: ' https://api.example.com/health ' })).toEqual([]);
    const retyped = changedFields(
      initial,
      { ...initial, headers: [{ ...initial.headers[0], value: 'secret', typed: true }] },
      groupName
    );
    expect(retyped).toEqual([
      { key: 'headers', label: 'Headers', was: 'X-Api-Key', now: 'X-Api-Key, new value' },
    ]);
    expect(JSON.stringify(retyped)).not.toContain('secret');
  });

  it('names each changed field with what it was, for "was" and the Leave dialog', () => {
    const initial = formOfCheck(stored, { notificationGroupIds: ['g1'] });
    const form = { ...initial, intervalSeconds: 300 as const, groupIds: ['g2'] };
    expect(changedFields(initial, form, groupName)).toEqual([
      { key: 'every', label: 'Runs every', was: '1 min', now: '5 min' },
      { key: 'groups', label: 'Sends to', was: 'Payments on-call', now: 'Web team' },
    ]);
  });

  it('puts the server’s refusal on its field', () => {
    const form = { ...NEW_CHECK, name: 'Docs' };
    expect(
      problemOf(refused(409, { code: 'synthetic_monitor_name_taken', message: 'taken' }), form, 'x')
    ).toEqual({ field: 'name', message: 'A check named “Docs” already exists.' });
    expect(
      problemOf(refused(400, { code: 'unsafe_synthetic_monitor_url', message: '' }), form, 'x')
        .field
    ).toBe('url');
    expect(
      problemOf(
        refused(400, {
          code: 'invalid_synthetic_monitor',
          message: 'Header 2 has the same name as an earlier header.',
        }),
        form,
        'x'
      )
    ).toMatchObject({ field: 'headers', header: 1 });
    expect(
      problemOf(refused(422, [{ msg: 'Input should be less than or equal to 20' }]), form, 'x')
    ).toEqual({ message: 'Input should be less than or equal to 20' });
    expect(
      problemOf(
        refused(422, [{ loc: ['body', 'url'], msg: 'String should have at most 2000 characters' }]),
        form,
        'x'
      )
    ).toEqual({ field: 'url', message: 'String should have at most 2000 characters' });
    expect(
      problemOf(
        refused(422, [
          { loc: ['body', 'notificationGroupIds'], msg: 'List should have at most 20 items' },
        ]),
        form,
        'x'
      ).field
    ).toBe('groups');
    expect(
      problemOf(
        refused(422, [{ loc: ['body', 'assertions', 'maxDurationMs'], msg: 'Too long' }]),
        form,
        'x'
      ).field
    ).toBe('maxMs');
    const withHeader = {
      ...form,
      headers: [{ key: 'h', name: 'X-Trace', value: 'on', stored: null, typed: true }],
    };
    expect(
      problemOf(
        refused(422, [{ loc: ['body', 'headers', 'x-trace'], msg: 'Bad value' }]),
        withHeader,
        'x'
      )
    ).toEqual({ field: 'headers', header: 0, message: 'Bad value' });
    expect(problemOf({}, form, 'Could not create the check.')).toEqual({
      message: 'Could not create the check.',
    });
  });
});
