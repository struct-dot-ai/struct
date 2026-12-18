import { describe, expect, it } from 'vitest';
import {
  alertShareText,
  changedMeanwhile,
  draftChanges,
  draftErrors,
  draftFromSlo,
  emptyDraft,
  previewRequest,
  rebaseDraft,
  toCreate,
  toUpdate,
  type SloDraft,
} from './slo-form';
import { refused } from './test/source';
import { changeEffects, firedWords, placeRefusal } from './slo-form-effects';
import type { SloDetail } from '../dashboards/models';

const draft = (overrides: Partial<SloDraft> = {}): SloDraft => ({
  ...emptyDraft(),
  service: 'ledger-api',
  groupIds: ['g1'],
  ...overrides,
});

const detail = {
  id: 's1',
  name: 'Ledger availability',
  service: 'ledger-api',
  filter: "http.route = '/v1/entries'",
  indicator: 'availability',
  latencyThresholdMs: null,
  targetPercent: 99.5,
  windowDays: 30,
  enabled: true,
  notificationGroupIds: ['g1'],
  noDataBehavior: 'alert',
  noDataThresholdSeconds: 600,
  alerts: [
    {
      kind: 'fast',
      monitorId: 'm1',
      severity: 'critical',
      burnRate: 14.4,
      budgetPercent: 2,
      longWindowSeconds: 3600,
      shortWindowSeconds: 300,
      cadenceSeconds: 300,
    },
    {
      kind: 'slow',
      monitorId: 'm2',
      severity: 'warning',
      burnRate: 6,
      budgetPercent: 5,
      longWindowSeconds: 21600,
      shortWindowSeconds: 1800,
      cadenceSeconds: 300,
    },
  ],
  budget: {
    asOf: '2026-12-08T12:00:00Z',
    windowStart: '2026-11-08T12:00:00Z',
    total: 100000,
    bad: 200,
    allowedBad: 500,
    attainedPercent: 99.8,
    budgetLeftPercent: 60,
    burn1h: 2,
    burn6h: 1,
    exhaustedInSeconds: null,
    error: null,
  },
  budgetSeries: [],
  burnSeries: [],
  usedBy: [],
  firings: [
    {
      id: 'f1',
      monitorId: 'm1',
      state: 'firing',
      startedAt: '2026-12-08T11:00:00Z',
      endedAt: null,
      fingerprint: 'x',
      monitorName: 'SLO Ledger availability: fast burn',
    },
  ],
} as unknown as SloDetail;

describe('draftErrors', () => {
  it('marks an empty required field only once Create was pressed', () => {
    const empty = { ...emptyDraft(), target: '' };
    expect(draftErrors(empty, { tried: false, editing: false })).toEqual({});
    expect(draftErrors(empty, { tried: true, editing: false })).toEqual({
      service: 'Choose the service it counts.',
      target: 'An SLO needs a target.',
      groupIds: 'Add at least one notification group before creating the SLO.',
    });
  });

  it('refuses a target of 100, a non-number, and more than three decimals', () => {
    const error = (target: string) =>
      draftErrors(draft({ target }), { tried: true, editing: false }).target;
    expect(error('100')).toBe('A target of 100% leaves no budget. Use a number below 100.');
    expect(error('abc')).toBe('The target is a percentage, such as 99.9.');
    expect(error('99.9999')).toBe('Use at most three decimals, such as 99.95.');
    expect(error('99.95')).toBeUndefined();
  });

  it('holds a latency SLO to 1 to 60,000 ms and to 30 days', () => {
    const errors = draftErrors(draft({ indicator: 'latency', latencyMs: '0', windowDays: 90 }), {
      tried: true,
      editing: true,
    });
    expect(errors.latencyMs).toBe('From 1 to 60,000 ms.');
    expect(errors.windowDays).toMatch(/7 or 30 days/);
  });

  it('caps a filter at 1,000 characters, as sent (trimmed), and previews none longer', () => {
    const at = (length: number) => draft({ filter: ` ${'x'.repeat(length)} ` });
    expect(draftErrors(at(1000), { tried: false, editing: false }).filter).toBeUndefined();
    expect(draftErrors(at(1001), { tried: false, editing: false }).filter).toBe(
      'A filter can be 1,000 characters at most.'
    );
    expect(previewRequest(at(1001))).toBeNull();
  });

  it('caps a name at 100 characters', () => {
    expect(
      draftErrors(draft({ name: 'x'.repeat(101) }), { tried: false, editing: false }).name
    ).toBe('A name can be 100 characters at most.');
  });

  it('refuses an unnamed SLO whose service would make too long a name', () => {
    const long = 's'.repeat(100);
    expect(draftErrors(draft({ service: long }), { tried: false, editing: false }).name).toBe(
      'Named after its service, it would be over 100 characters. Type a shorter name.'
    );
    expect(
      draftErrors(draft({ service: long, name: 'Ledger' }), { tried: false, editing: false }).name
    ).toBeUndefined();
  });
});

describe('what the form sends', () => {
  it('names an unnamed SLO after what it counts', () => {
    expect(toCreate(draft()).name).toBe('ledger-api availability');
    expect(toCreate(draft({ indicator: 'latency', latencyMs: '500' }))).toMatchObject({
      name: 'ledger-api at most 500 ms',
      indicator: 'latency',
      latencyThresholdMs: 500,
      noDataBehavior: 'alert',
      noDataThresholdSeconds: 600,
    });
  });

  it('sends only what changed, and clears a filter with null', () => {
    const saved = draftFromSlo(detail);
    expect(toUpdate({ ...saved, target: '99.9', filter: '' }, saved)).toEqual({
      targetPercent: 99.9,
      filter: null,
    });
    expect(toUpdate(saved, saved)).toEqual({});
  });

  it('starts a copy under "… copy"', () => {
    expect(draftFromSlo(detail, true).name).toBe('Ledger availability copy');
  });

  it('cuts a long name so " copy" still fits in 100 characters', () => {
    const long = { ...detail, name: 'x'.repeat(100) };
    expect(draftFromSlo(long, true).name).toBe(`${'x'.repeat(95)} copy`);
  });

  it('keeps a no-data wait it has no choice for, on a copy too', () => {
    const fiveMinutes = { ...detail, noDataThresholdSeconds: 300 };
    expect(draftFromSlo(fiveMinutes).noData).toEqual({ behavior: 'alert', thresholdSeconds: 300 });
    expect(toCreate(draftFromSlo(fiveMinutes, true))).toMatchObject({
      noDataBehavior: 'alert',
      noDataThresholdSeconds: 300,
    });
    const saved = draftFromSlo(fiveMinutes);
    expect(toUpdate(saved, saved)).toEqual({});
    expect(
      toUpdate({ ...saved, noData: { behavior: 'alert', thresholdSeconds: 600 } }, saved)
    ).toEqual({ noDataBehavior: 'alert', noDataThresholdSeconds: 600 });
  });

  it('finds the fields changed both in the form and elsewhere, and keeps the form over the rest', () => {
    const base = draftFromSlo(detail);
    const mine = { ...base, target: '99.9', filter: '' };
    // Elsewhere: the same target changed to another value, the same filter cleared, a new name.
    const fresh = { ...base, target: '99', filter: '', name: 'Ledger' };
    expect(changedMeanwhile(mine, base, fresh)).toEqual(['target']);
    expect(changedMeanwhile(mine, base, base)).toEqual([]);
    expect(rebaseDraft(mine, base, fresh)).toEqual({ ...fresh, target: '99.9' });
  });

  it('sends what is good as one choice: the indicator with its threshold', () => {
    const saved = draftFromSlo({ ...detail, indicator: 'latency', latencyThresholdMs: 500 });
    expect(toUpdate({ ...saved, latencyMs: '700' }, saved)).toEqual({
      indicator: 'latency',
      latencyThresholdMs: 700,
    });
    expect(toUpdate({ ...saved, indicator: 'availability' }, saved)).toEqual({
      indicator: 'availability',
    });
  });

  it('keeps a threshold typed here when the indicator was saved elsewhere, and says so', () => {
    // Latency at 500 ms, 700 typed here; elsewhere the SLO became an availability one.
    const base = draftFromSlo({ ...detail, indicator: 'latency', latencyThresholdMs: 500 });
    const mine = { ...base, latencyMs: '700' };
    const fresh = draftFromSlo(detail);
    expect(changedMeanwhile(mine, base, fresh)).toEqual(['good']);
    const kept = rebaseDraft(mine, base, fresh);
    expect(kept).toMatchObject({ indicator: 'latency', latencyMs: '700', filter: fresh.filter });
    // Saved again over the SLO as it is now: both, so the server keeps the threshold.
    expect(toUpdate(kept, fresh)).toEqual({ indicator: 'latency', latencyThresholdMs: 700 });
  });

  it('keeps an indicator chosen here when the threshold was saved elsewhere, with what was typed', () => {
    const base = draftFromSlo({ ...detail, indicator: 'latency', latencyThresholdMs: 500 });
    const mine = { ...base, indicator: 'availability' as const };
    const fresh = draftFromSlo({ ...detail, indicator: 'latency', latencyThresholdMs: 600 });
    expect(changedMeanwhile(mine, base, fresh)).toEqual(['good']);
    const kept = rebaseDraft(mine, base, fresh);
    expect(kept).toMatchObject({ indicator: 'availability', latencyMs: '500' });
    expect(toUpdate(kept, fresh)).toEqual({ indicator: 'availability' });
  });

  it('decides a change of groups by their ids, and says it apart when the names read alike', () => {
    const names: Record<string, string> = { ab: 'A, B', a: 'A', b: 'B', a2: 'A' };
    const name = (id: string) => names[id];
    const saved = { ...draftFromSlo(detail), groupIds: ['ab'] };
    const two = { ...saved, groupIds: ['a', 'b'] };
    expect(toUpdate(two, saved)).toEqual({ notificationGroupIds: ['a', 'b'] });
    expect(draftChanges(two, saved, name)).toEqual([
      { label: 'Sends to', was: 'A, B (1 group)', now: 'A, B (2 groups)' },
    ]);
    const other = { ...saved, groupIds: ['a'] };
    expect(draftChanges({ ...other, groupIds: ['a2'] }, other, name)).toEqual([
      { label: 'Sends to', was: 'A', now: 'A (other groups of the same names)' },
    ]);
    expect(draftChanges(saved, saved, name)).toEqual([]);
  });

  it('previews only a definition it can read', () => {
    expect(previewRequest(draft({ target: '100' }))).toBeNull();
    expect(previewRequest(draft({ filter: " http.route = '/x' " }))).toEqual({
      service: 'ledger-api',
      filter: "http.route = '/x'",
      indicator: 'availability',
      latencyThresholdMs: null,
      targetPercent: 99.9,
    });
  });

  it('lists each change as was and now', () => {
    const saved = draftFromSlo(detail);
    expect(
      draftChanges({ ...saved, target: '99.9', fastSeverity: 'warning' }, saved, () => 'Ops')
    ).toEqual([
      { label: 'Target', was: '99.5% over 30 days', now: '99.9% over 30 days' },
      { label: 'Fast burn', was: 'Critical', now: 'Warning' },
    ]);
  });

  it('says what share of the window an alert uses', () => {
    expect(alertShareText(14.4, 1, 30)).toBe('2% of the budget in 1 hour');
    expect(alertShareText(6, 6, 7)).toBe('21% of the budget in 6 hours');
  });
});

describe('placeRefusal', () => {
  it('puts a refusal under the field it names', () => {
    expect(
      placeRefusal(refused(409, { code: 'slo_name_taken', message: 'Another SLO has this name.' }))
    ).toEqual({
      field: 'name',
      text: 'Another SLO has this name.',
    });
    expect(
      placeRefusal(
        refused(400, { code: 'invalid_slo', message: 'Could not read this filter (x).' })
      ).field
    ).toBe('filter');
    expect(placeRefusal(refused(503, 'The monitor check is unavailable.'))).toEqual({
      field: 'form',
      text: 'The monitor check is unavailable.',
    });
    expect(placeRefusal(new Error('offline'))).toEqual({
      field: 'form',
      text: 'Could not save. Try again.',
    });
  });

  it('puts a request the schema of the API refused under the field it names, in its words', () => {
    expect(
      placeRefusal(
        refused(422, [
          {
            type: 'string_too_long',
            loc: ['body', 'filter'],
            msg: 'String should have at most 1000 characters',
          },
        ])
      )
    ).toEqual({ field: 'filter', text: 'String should have at most 1000 characters.' });
    expect(
      placeRefusal(
        refused(422, [{ loc: ['body', 'latencyThresholdMs'], msg: 'Input should be an integer' }])
      )
    ).toEqual({ field: 'latencyMs', text: 'Input should be an integer.' });
    expect(placeRefusal(refused(422, [{ loc: ['body'], msg: 'Field required' }]))).toEqual({
      field: 'form',
      text: 'Field required.',
    });
  });

  it('says below the fields that another change is being saved, so the save can be sent again', () => {
    expect(
      placeRefusal(
        refused(409, {
          code: 'slo_busy',
          message: 'Another change to this SLO is being saved. Try again in a moment.',
        })
      )
    ).toEqual({
      field: 'form',
      text: 'Another change to this SLO is being saved. Try again in a moment.',
    });
  });
});

describe('changeEffects', () => {
  it('works out the budget and burn a new target gives', () => {
    const saved = draftFromSlo(detail);
    expect(changeEffects({ ...saved, target: '99.9' }, saved, detail)).toEqual([
      { label: 'Budget left', text: '0%, 100% over, was 60%' },
      { label: 'Burning at', text: '10.0×, was 2.0×' },
      { label: 'Open now', text: '1 firing' },
    ]);
  });

  it('works nothing out from a budget it could not read', () => {
    const saved = draftFromSlo(detail);
    const unread = {
      ...detail,
      budget: {
        ...detail.budget,
        total: null,
        bad: null,
        allowedBad: null,
        attainedPercent: null,
        budgetLeftPercent: null,
        burn1h: null,
        burn6h: null,
        error: 'The requests older than 30 days could not be read: timeout.',
      },
    } as unknown as SloDetail;
    expect(changeEffects({ ...saved, target: '99.9' }, saved, unread)).toEqual([
      { label: 'Open now', text: '1 firing' },
    ]);
  });

  it('does not guess when what it counts changes', () => {
    const saved = draftFromSlo(detail);
    expect(changeEffects({ ...saved, filter: '' }, saved, detail)[0]).toEqual({
      label: 'Budget left',
      text: 'Counted again over 30 days once saved',
    });
  });

  it('counts the alerts firing now, not the open rows that are not alerts', () => {
    const saved = draftFromSlo(detail);
    const open = (id: string, state: string, evaluationDetails: unknown = null) => ({
      ...detail.firings[0],
      id,
      state,
      evaluationDetails,
    });
    const busy = {
      ...detail,
      firings: [
        open('f1', 'firing'),
        open('cantrun', 'unhealthy', { unhealthy: { error: 'x' } }),
        open('waiting', 'pending'),
        open('gap', 'no_data'),
      ],
    } as unknown as SloDetail;
    expect(changeEffects({ ...saved, filter: '' }, saved, busy)).toContainEqual({
      label: 'Open now',
      text: '1 firing',
    });
  });
});

describe('firedWords', () => {
  const now = Date.parse('2026-12-08T12:00:00Z');
  it('says whether and when both alerts would have fired', () => {
    expect(firedWords([], now)).toBe('Would not have fired');
    expect(
      firedWords(
        [{ startedAt: '2026-12-06T10:00:00Z', endedAt: '2026-12-06T12:00:00Z', peakBurn: 20 }],
        now
      )
    ).toBe('Would have fired once: Dec 6 10:00 UTC, for 2 h');
  });
});
