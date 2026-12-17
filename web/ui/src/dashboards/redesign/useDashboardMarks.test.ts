import { describe, expect, it } from 'vitest';
import { deployMarks, firingMarks, markWindow } from './useDashboardMarks';
import type { MonitorFiringListItem } from '../../monitors/models';

const firing = (over: Partial<MonitorFiringListItem>): MonitorFiringListItem => ({
  id: 'f',
  monitorId: 'm1',
  monitorName: 'Checkout error rate',
  state: 'firing',
  startedAt: '2026-12-08T10:40:00Z',
  fingerprint: 'x',
  ...over,
});

describe('the marks a dashboard reads', () => {
  it('reads a relative window as ending now, and an absolute one as written', () => {
    const now = Date.parse('2026-12-08T11:00:00Z');
    expect(markWindow({ range: '3h' }, now)).toEqual({
      since: '2026-12-08T08:00:00.000Z',
      until: '2026-12-08T11:00:00.000Z',
    });
    expect(markWindow({ from: '2026-12-08T10:00:00Z', to: '2026-12-08T10:30:00Z' }, now)).toEqual({
      since: '2026-12-08T10:00:00Z',
      until: '2026-12-08T10:30:00Z',
    });
  });

  it('names a deploy by what went where, and when in UTC', () => {
    expect(
      deployMarks(
        {
          deployments: [
            {
              id: 'd1',
              source: 'github',
              repository: 'acme/checkout-api',
              environment: 'production',
              sha: '1a2b3c4d5e6f',
              status: 'success',
              deployedAt: '2026-12-08T10:20:00Z',
            },
          ],
          hasMore: false,
          limit: 50,
          offset: 0,
        } as Parameters<typeof deployMarks>[0],
        Date.parse('2026-12-08T00:00:00Z'),
        Date.parse('2026-12-11T00:00:00Z')
      )
    ).toEqual([
      {
        key: 'deploy:d1',
        kind: 'deploy',
        at: Date.parse('2026-12-08T10:20:00Z'),
        name: 'acme/checkout-api 1a2b3c4 to production',
        when: 'Deployed Dec 8, 10:20 UTC',
      },
    ]);
  });

  it('marks a deploy that arrived as one record per job once, at its first, with its span', () => {
    const job = (id: string, deployedAt: string) => ({
      id,
      source: 'github' as const,
      repository: 'acme/checkout-api',
      environment: 'staging',
      sha: '905308d1a2b3',
      status: 'success' as const,
      deployedAt,
    });
    expect(
      deployMarks(
        {
          deployments: [
            job('d3', '2026-12-10T17:31:00Z'),
            job('d2', '2026-12-10T17:18:12Z'),
            job('d1', '2026-12-10T17:17:41Z'),
          ],
          hasMore: false,
          limit: 50,
          offset: 0,
        } as Parameters<typeof deployMarks>[0],
        Date.parse('2026-12-08T00:00:00Z'),
        Date.parse('2026-12-11T00:00:00Z')
      )
    ).toEqual([
      {
        key: 'deploy:d1',
        kind: 'deploy',
        at: Date.parse('2026-12-10T17:17:41Z'),
        name: 'acme/checkout-api 905308d to staging',
        when: 'Deployed Dec 10, 17:17 to 17:31 UTC',
      },
    ]);
  });

  it('marks firings that fired in the window, by monitor and group, linked to the monitor', () => {
    const since = Date.parse('2026-12-08T10:00:00Z');
    const marks = firingMarks(
      {
        firings: [
          firing({ id: 'open' }),
          firing({
            id: 'over',
            state: 'resolved',
            startedAt: '2026-12-08T09:30:00Z',
            endedAt: '2026-12-08T10:05:00Z',
            recoveringSince: '2026-12-08T10:03:00Z',
            groupDimensions: { 'service.name': 'checkout-api', region: 'eu' },
          }),
          firing({
            id: 'before',
            state: 'resolved',
            startedAt: '2026-12-08T09:00:00Z',
            endedAt: '2026-12-08T09:59:00Z',
          }),
          firing({ id: 'pending', state: 'pending' }),
          // A pending group that stopped reporting closes as expired without having fired.
          firing({
            id: 'never-fired',
            state: 'expired',
            startedAt: '2026-12-08T10:10:00Z',
            endedAt: '2026-12-08T10:20:00Z',
          }),
          // An unhealthy episode closed by hand keeps its marker and is not a firing.
          firing({
            id: 'unhealthy',
            state: 'resolved',
            startedAt: '2026-12-08T10:10:00Z',
            endedAt: '2026-12-08T10:20:00Z',
            recoveringSince: '2026-12-08T10:15:00Z',
            evaluationDetails: { unhealthy: true, resolved_reason: 'manual' },
          }),
          firing({ id: 'no-data', state: 'no_data' }),
        ],
        hasMore: false,
        limit: 50,
        offset: 0,
      } as Parameters<typeof firingMarks>[0],
      since
    );
    expect(marks.map(({ key, name, when, href, end }) => ({ key, name, when, href, end }))).toEqual(
      [
        {
          key: 'firing:open',
          name: 'Checkout error rate',
          when: 'Firing since Dec 8, 10:40 UTC',
          href: '/monitors/m1',
          end: null,
        },
        {
          key: 'firing:over',
          name: 'Checkout error rate · checkout-api, eu',
          when: 'Fired Dec 8, 09:30 to 10:05 UTC',
          href: '/monitors/m1',
          end: Date.parse('2026-12-08T10:05:00Z'),
        },
      ]
    );
  });
});
