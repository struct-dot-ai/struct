import { describe, expect, it } from 'vitest';
import { firedSpans, isAlertRow, lastFiredText, sloExploreHref } from './slo-page';
import type { MonitorFiringListItem } from '../monitors/models';

const NOW = Date.parse('2026-12-08T12:00:00Z');

function row(
  id: string,
  state: string,
  startedAt: string,
  endedAt: string | null,
  evaluationDetails: Record<string, unknown> | null = null
): MonitorFiringListItem {
  return {
    id,
    monitorId: 'm-fast',
    monitorName: 'SLO Ledger: fast burn',
    state,
    startedAt,
    endedAt,
    evaluationDetails,
    fingerprint: id,
  } as unknown as MonitorFiringListItem;
}

// Newest first, as the server sorts them: a Can't run episode still open, one closed, a data gap
// and a failed check, a pending that ended without firing, then the one real fire.
const history = [
  row('cantrun-open', 'unhealthy', '2026-12-08T11:30:00Z', null, {
    unhealthy: { error: 'ClickHouse timed out' },
  }),
  row('cantrun-closed', 'resolved', '2026-12-08T10:00:00Z', '2026-12-08T10:30:00Z', {
    unhealthy: { error: 'ClickHouse timed out' },
  }),
  row('gap', 'no_data', '2026-12-08T09:00:00Z', '2026-12-08T09:10:00Z'),
  row('failed', 'evaluation_error', '2026-12-08T08:00:00Z', '2026-12-08T08:05:00Z'),
  row('pending-ended', 'pending', '2026-12-08T07:00:00Z', '2026-12-08T07:05:00Z'),
  row('fired', 'resolved', '2026-12-07T08:00:00Z', '2026-12-07T08:20:00Z', { peak: 20 }),
];

describe('sloExploreHref', () => {
  it('opens the server spans of its service, as the SLO counts them, within its filter', () => {
    const filterOf = (href: string) => {
      const document = new URL(href, 'https://app.test').searchParams.get('q') ?? '{}';
      return (JSON.parse(document) as { queries?: Array<{ filter?: string }> }).queries?.[0]
        ?.filter;
    };
    expect(filterOf(sloExploreHref({ service: 'ledger-api', filter: null }))).toBe(
      "service.name = 'ledger-api' AND (kind = 'server')"
    );
    expect(
      filterOf(sloExploreHref({ service: 'ledger-api', filter: "http.route = '/v1/entries'" }))
    ).toBe("service.name = 'ledger-api' AND (kind = 'server' AND (http.route = '/v1/entries'))");
  });
});

describe("an SLO's firings", () => {
  it('keeps alert rows only: fires, resolved and expired ones, and a pending one still open', () => {
    expect(history.filter(isAlertRow).map((firing) => firing.id)).toEqual(['fired']);
    expect(isAlertRow(row('waiting', 'pending', '2026-12-08T11:58:00Z', null))).toBe(true);
    expect(
      isAlertRow(row('expired', 'expired', '2026-12-08T11:00:00Z', '2026-12-08T11:30:00Z'))
    ).toBe(true);
  });

  it('shades only what fired, and takes Last fired from it, never from a newer row that did not fire', () => {
    expect(firedSpans(history, NOW)).toEqual([
      { from: Date.parse('2026-12-07T08:00:00Z'), to: Date.parse('2026-12-07T08:20:00Z') },
    ]);
    expect(lastFiredText({ monitorId: 'm-fast' }, history, NOW)).toBe(
      'Dec 7 08:00 UTC, for 20 min'
    );
    expect(lastFiredText({ monitorId: 'm-fast' }, history.slice(0, 5), NOW)).toBe('Not in 30 days');
  });
});
