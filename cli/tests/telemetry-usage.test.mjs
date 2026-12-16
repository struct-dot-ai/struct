/** `struct telemetry usage` against a local API fixture (built CLI, no terminal). */
import assert from 'node:assert/strict';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';
import { sizeText, usageQuery } from '../dist/commands/telemetry-usage.js';

let struct;
let home;
let queries;

const TOKEN = 'at-admin';

function counts(meteredBytes, wireBytes, requests, records, requestsWithRecordCount) {
  return { meteredBytes, wireBytes, requests, records, requestsWithRecordCount };
}

function usage(overrides = {}) {
  return {
    period: {
      kind: 'current_month',
      start: '2026-11-01T00:00:00Z',
      end: '2026-12-01T00:00:00Z',
    },
    totals: { ...counts(850_000_000, 110_000_000, 42, 300, 30), recordsPartial: true },
    bySignal: [
      { signal: 'traces', ...counts(700_000_000, 90_000_000, 30, 300, 30) },
      { signal: 'logs', ...counts(150_000_000, 20_000_000, 12, 0, 0) },
    ],
    byEncoding: [
      { encoding: 'proto', ...counts(700_000_000, 90_000_000, 30, 300, 30) },
      { encoding: 'json', ...counts(150_000_000, 20_000_000, 12, 0, 0) },
    ],
    series: { granularity: 'day', points: [] },
    allowance: {
      monthStart: '2026-11-01T00:00:00Z',
      monthEnd: '2026-12-01T00:00:00Z',
      planKind: 'free',
      includedBytes: 1_000_000_000,
      usedBytes: 850_000_000,
      level: 'near',
    },
    cap: { capBytes: null, blocking: false },
    block: { blocked: false, blockedUntil: null, reason: null },
    ...overrides,
  };
}

beforeEach(async () => {
  struct = await startStruct();
  struct.state.envTokens = { [TOKEN]: 't-acme' };
  home = await tempHome();
  queries = [];
});

afterEach(async () => {
  await struct.close();
  await removeHome(home);
});

function serve(response) {
  struct.state.api = async ({ method, path, query, grant }) => {
    if (method !== 'GET' || path !== '/api/telemetry/usage' || !grant) return undefined;
    queries.push(Object.fromEntries(query));
    return typeof response === 'function' ? response() : { body: response };
  };
}

const run = (args) => runCli(args, { home, server: struct.origin(), env: { STRUCT_TOKEN: TOKEN } });

test('usage prints sizes, the breakdowns and this month allowance, and the answer as JSON', async () => {
  const body = usage();
  serve(body);

  const text = await run(['telemetry', 'usage']);
  assert.equal(text.code, 0, text.stderr);
  assert.equal(
    text.stdout,
    [
      'This calendar month (UTC), from 2026-11-01 so far',
      'Metered:  850.0 MB (request bodies after decompression; the billable figure)',
      'Wire:     110.0 MB',
      'Requests: 42',
      'Records:  300 (partial: 12 requests, such as JSON bodies, carried no record count)',
      '',
      'SIGNAL  METERED   WIRE     REQUESTS',
      'traces  700.0 MB  90.0 MB  30',
      'logs    150.0 MB  20.0 MB  12',
      '',
      'ENCODING  METERED   WIRE     REQUESTS',
      'proto     700.0 MB  90.0 MB  30',
      'json      150.0 MB  20.0 MB  12',
      '',
      'Plan: free, 1.00 GB included each calendar month (UTC).',
      'This month: 850.0 MB of 1.00 GB (85%): near the included amount.',
      'Ingest: not blocked.',
      '',
    ].join('\n')
  );
  assert.deepEqual(queries[0], {});

  const json = await run(['telemetry', 'usage', '--json']);
  assert.equal(json.code, 0);
  assert.equal(json.lines.length, 1);
  assert.deepEqual(JSON.parse(json.stdout), body);
});

function plan(overrides = {}) {
  return {
    tier: 'free',
    name: 'Free',
    includedBytes: 10_000_000_000,
    usedBytes: 9_000_000_000,
    countedByBilling: true,
    resetsAt: '2026-12-01T00:00:00Z',
    monthlyPriceCents: 0,
    overageCentsPerGb: null,
    overageGb: null,
    estimatedUsageChargeCents: null,
    ...overrides,
  };
}

test('the Observability plan prints as billed: Free, Team with its estimated charge, Enterprise', async () => {
  serve(usage({ plan: plan() }));
  const free = await run(['telemetry', 'usage']);
  assert.equal(free.code, 0, free.stderr);
  assert.match(free.stdout, /^Plan: Free, 10\.00 GB included each calendar month \(UTC\)\.$/m);
  assert.match(
    free.stdout,
    /^This month: 9\.00 GB of 10\.00 GB \(90%\): near the included amount\.$/m
  );
  assert.match(
    free.stdout,
    /^Counted as billed, up to about an hour behind this month's usage in Struct\.$/m
  );
  assert.match(free.stdout, /^Change the plan in Struct: Settings, Plan \(workspace admins\)\.$/m);
  assert.doesNotMatch(free.stdout, /^Plan: free,/m);

  serve(
    usage({
      allowance: { ...usage().allowance, planKind: 'paid', includedBytes: null, level: 'ok' },
      plan: plan({
        tier: 'team',
        name: 'Team',
        includedBytes: 100_000_000_000,
        usedBytes: 124_500_000_000,
        monthlyPriceCents: 4000,
        overageCentsPerGb: 40,
        overageGb: 25,
        estimatedUsageChargeCents: 1000,
      }),
    })
  );
  const team = await run(['telemetry', 'usage']);
  assert.equal(team.code, 0, team.stderr);
  assert.match(
    team.stdout,
    /^Plan: Team, \$40\.00 a month with 100\.00 GB included each calendar month \(UTC\), then \$0\.40 per GB\.$/m
  );
  assert.match(team.stdout, /^This month: 124\.50 GB of 100\.00 GB \(124%\)\.$/m);
  assert.match(
    team.stdout,
    /^Estimated usage charge so far: \$10\.00 for 25 GB past the included amount \(before tax, on top of the monthly price\)\.$/m
  );

  serve(
    usage({
      allowance: { ...usage().allowance, planKind: 'paid', includedBytes: null, level: 'ok' },
      plan: plan({
        tier: 'contract',
        name: 'Enterprise',
        includedBytes: null,
        usedBytes: 3_000_000_000,
        monthlyPriceCents: null,
      }),
    })
  );
  const contract = await run(['telemetry', 'usage']);
  assert.equal(contract.code, 0, contract.stderr);
  assert.match(
    contract.stdout,
    /^Plan: Enterprise \(a contract with Struct; the contract sets the price\)\.$/m
  );
  assert.match(contract.stdout, /^This month: 3\.00 GB counted\.$/m);
  assert.doesNotMatch(contract.stdout, /\$/);
});

test('over the allowance and blocked, a paid plan, and an earlier month read clearly', async () => {
  serve(
    usage({
      allowance: { ...usage().allowance, usedBytes: 1_200_000_000, level: 'over' },
      block: { blocked: true, blockedUntil: '2026-12-01T00:00:00Z', reason: 'free_allowance' },
    })
  );
  const over = await run(['telemetry', 'usage']);
  assert.equal(over.code, 0);
  assert.match(
    over.stdout,
    /^This month: 1\.20 GB of 1\.00 GB \(120%\): over the included amount\.$/m
  );
  assert.match(
    over.stdout,
    /^Ingest: blocked until 2026-12-01 00:00 UTC \(the free allowance is used up\)\.$/m
  );

  serve(
    usage({
      period: { kind: 'month', start: '2026-10-01T00:00:00Z', end: '2026-11-01T00:00:00Z' },
      allowance: { ...usage().allowance, planKind: 'paid', includedBytes: null, level: 'ok' },
    })
  );
  const paid = await run(['telemetry', 'usage', '--month', '2026-10']);
  assert.equal(paid.code, 0);
  assert.match(paid.stdout, /^October 2026 \(UTC\)$/m);
  assert.match(paid.stdout, /^Plan: paid\. No included amount is set/m);
  assert.match(paid.stdout, /^This month: 850\.0 MB sent\.$/m);
  assert.doesNotMatch(paid.stdout, /\$|price/i);
  assert.deepEqual(queries.at(-1), { month: '2026-10' });
});

test('the workspace cap and a block it caused are said plainly, and no cap prints no cap line', async () => {
  serve(
    usage({
      allowance: {
        ...usage().allowance,
        planKind: 'paid',
        includedBytes: null,
        usedBytes: 50_000_000_000,
        level: 'ok',
      },
      cap: { capBytes: 50_000_000_000, blocking: true },
      block: { blocked: true, blockedUntil: '2026-12-01T00:00:00Z', reason: 'workspace_cap' },
    })
  );
  const capped = await run(['telemetry', 'usage']);
  assert.equal(capped.code, 0, capped.stderr);
  assert.match(
    capped.stdout,
    /^Cap: 50\.00 GB each calendar month \(UTC\), set by a workspace admin; past it telemetry is refused with 429 until the month ends or the cap is raised\.$/m
  );
  assert.match(
    capped.stdout,
    /^Ingest: blocked until 2026-12-01 00:00 UTC \(the workspace's own monthly cap caused this block\)\.$/m
  );
  // The plan line speaks of the allowance only, so it never contradicts the block.
  assert.match(
    capped.stdout,
    /^Plan: paid\. No included amount is set, so the plan itself sets no monthly limit\.$/m
  );
  assert.doesNotMatch(capped.stdout, /accepted/);

  serve(usage());
  assert.doesNotMatch((await run(['telemetry', 'usage'])).stdout, /^Cap:/m);

  // Where billing does not apply, a saved cap is shown but not promised: the job skips it.
  for (const planKind of ['exempt', 'billing_disabled']) {
    serve(
      usage({
        allowance: { ...usage().allowance, planKind, includedBytes: null, level: 'ok' },
        cap: { capBytes: 50_000_000_000, blocking: false },
      })
    );
    const unenforced = await run(['telemetry', 'usage']);
    assert.match(
      unenforced.stdout,
      /^Cap: 50\.00 GB each calendar month \(UTC\), set by a workspace admin; Struct does not enforce it while billing does not apply to this workspace\.$/m
    );
    assert.doesNotMatch(unenforced.stdout, /refused with 429/);
  }
});

test('the period comes from --month or --since; a malformed one is a usage error before any request', async () => {
  serve(usage());

  assert.equal((await run(['telemetry', 'usage', '--since', '7d'])).code, 0);
  const range = queries.at(-1);
  assert.ok(range.start && range.end);
  assert.equal(Date.parse(range.end) - Date.parse(range.start), 7 * 86_400_000);

  for (const args of [
    ['--month', '2026-13'],
    ['--month', '2026-10', '--since', '7d'],
    ['--until', '2026-11-01'],
  ]) {
    const refused = await run(['telemetry', 'usage', ...args, '--json']);
    assert.equal(refused.code, 2, args.join(' '));
    assert.equal(JSON.parse(refused.stdout).error.code, 'usage_error');
  }
  // A malformed --until is named as --until, not as --since.
  const until = await run(['telemetry', 'usage', '--since', '7d', '--until', 'soon', '--json']);
  assert.equal(until.code, 2);
  assert.match(JSON.parse(until.stdout).error.message, /^--until must be/);
  assert.equal(queries.length, 1);
});

test('an unreadable or busy usage store exits 1 with its code, never zeros', async () => {
  for (const [code, message] of [
    [
      'telemetry_usage_unavailable',
      'Struct could not read telemetry usage right now. Try again in a few minutes.',
    ],
    ['telemetry_usage_busy', "Struct's usage reads are busy right now. Try again in a minute."],
  ]) {
    serve(() => ({ status: 503, body: { detail: { code, message } } }));
    const json = await run(['telemetry', 'usage', '--json']);
    assert.equal(json.code, 1);
    assert.deepEqual(JSON.parse(json.stdout).error, { code, message });

    const text = await run(['telemetry', 'usage']);
    assert.equal(text.code, 1);
    assert.equal(text.stdout, '');
    assert.match(text.stderr, new RegExp(message.replace(/[.?]/g, '\\$&')));
  }
});

test('a member is told only admins can read usage; a period the server refuses keeps its code', async () => {
  serve(() => ({
    status: 403,
    body: { detail: { code: 'admin_required', message: 'Only workspace admins can do this.' } },
  }));
  const member = await run(['telemetry', 'usage', '--json']);
  assert.equal(member.code, 1);
  const { error } = JSON.parse(member.stdout);
  assert.equal(error.code, 'admin_required');
  assert.match(error.message, /Only workspace admins can read telemetry usage/);

  serve(() => ({
    status: 400,
    body: { detail: { code: 'invalid_period', message: 'That month has not started yet.' } },
  }));
  const future = await run(['telemetry', 'usage', '--month', '2027-01', '--json']);
  assert.equal(future.code, 1);
  assert.deepEqual(JSON.parse(future.stdout).error, {
    code: 'invalid_period',
    message: 'That month has not started yet.',
  });
});

test('sizes are decimal and the query follows the options', () => {
  assert.equal(sizeText(999), '999 B');
  assert.equal(sizeText(1_500), '1.5 kB');
  assert.equal(sizeText(800_000_000), '800.0 MB');
  assert.equal(sizeText(1_000_000_000), '1.00 GB');
  const now = Date.parse('2026-11-18T09:30:00Z');
  assert.deepEqual(usageQuery({}, now), {});
  assert.deepEqual(usageQuery({ month: '2026-02' }, now), { month: '2026-02' });
  assert.deepEqual(usageQuery({ since: '2026-11-01', until: '2026-11-08' }, now), {
    start: '2026-11-01T00:00:00.000Z',
    end: '2026-11-08T00:00:00.000Z',
  });
});
