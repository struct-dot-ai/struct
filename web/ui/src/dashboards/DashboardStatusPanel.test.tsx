import { act, render, screen, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { DashboardStatusPanel } from './DashboardStatusPanel';
import type { MonitorEvaluationGroup } from './models';
import type { MonitorEvaluationQueryResult } from './models';
import type { MonitorEvaluationResult } from './models';

const readAt = '2026-11-28T22:00:00Z';
const evaluatedAt = '2026-11-28T21:59:00Z';
const future = (ms: number) => new Date(Date.parse(readAt) + ms).toISOString();

const group = (overrides: Partial<MonitorEvaluationGroup> = {}): MonitorEvaluationGroup => ({
  groupId: 'opaque-group-key',
  kind: 'group',
  serviceName: 'Checkout',
  evaluatedAt,
  state: 'current',
  outcome: 'clear',
  ...overrides,
});

const monitor = (overrides: Partial<MonitorEvaluationResult> = {}): MonitorEvaluationResult => ({
  monitorId: 'monitor-1',
  name: 'Checkout latency',
  state: 'evaluated',
  evaluatedAt,
  completedAt: '2026-11-28T21:59:58Z',
  freshness: 'fresh',
  freshUntil: future(60_000),
  groups: [group()],
  coverage: {},
  ...overrides,
});

const response = (
  overrides: Partial<MonitorEvaluationQueryResult> = {}
): MonitorEvaluationQueryResult => ({
  readAt,
  monitors: [],
  coverage: {},
  ...overrides,
});

afterEach(() => vi.useRealTimers());

describe('DashboardStatusPanel', () => {
  it('shows exact attribution and evidence times without exposing group IDs or suggesting health', () => {
    const data = monitor({
      groups: [
        group(),
        group({
          groupId: 'private-aggregate',
          kind: 'aggregate',
          serviceName: null,
          outcome: 'missing',
        }),
      ],
    });
    const { container } = render(
      <DashboardStatusPanel
        evidence={response({ monitors: [data] })}
        services={undefined}
        requestStartedAt={performance.now()}
      />
    );

    expect(screen.getByRole('heading', { name: 'Checkout latency' })).toBeVisible();
    expect(screen.getByText(/independent of the dashboard time range/)).toBeVisible();
    expect(screen.getByText('Last read').querySelector('time')).toHaveAttribute('datetime', readAt);
    expect(screen.getByText('Evidence at').querySelector('time')).toHaveAttribute(
      'datetime',
      evaluatedAt
    );
    const observations = within(screen.getByRole('list', { name: 'Evaluation observations' }));
    expect(observations.getByText('Checkout')).toBeVisible();
    expect(observations.getByText('No breach')).toBeVisible();
    expect(observations.getByText('Aggregate · Service attribution unknown')).toBeVisible();
    expect(observations.getByText('Missing')).toBeVisible();
    expect(observations.queryByText(/healthy/i)).not.toBeInTheDocument();
    expect(container).not.toHaveTextContent(/opaque-group-key|private-aggregate/);
    expect(container.querySelector(`time[datetime="${data.completedAt}"]`)).not.toBeInTheDocument();
  });

  it('retires current verdicts at their server-relative deadlines and keeps absence as last read', async () => {
    vi.useFakeTimers({ toFake: ['performance', 'setTimeout', 'clearTimeout'] });
    const requestStartedAt = performance.now();
    vi.advanceTimersByTime(500);
    const data = response({
      monitors: [
        monitor({
          freshUntil: future(1000),
          groups: [
            group({ outcome: 'breach' }),
            group({ groupId: 'absent', state: 'absent', outcome: null, absentSince: evaluatedAt }),
          ],
        }),
        monitor({ monitorId: 'monitor-2', name: 'Checkout errors', freshUntil: future(2000) }),
      ],
    });
    const { rerender } = render(
      <DashboardStatusPanel
        evidence={data}
        services={undefined}
        requestStartedAt={requestStartedAt}
      />
    );

    await act(() => vi.advanceTimersByTime(499));
    expect(screen.getByText('Breach')).toHaveClass('text-status-strong');
    await act(() => vi.advanceTimersByTime(1));
    expect(screen.queryByText('Breach')).not.toBeInTheDocument();
    expect(screen.getByText('Stale evidence')).toBeVisible();
    expect(screen.getByText('No breach')).toBeVisible();
    await act(() => vi.advanceTimersByTime(1000));
    expect(screen.queryByText('No breach')).not.toBeInTheDocument();
    expect(screen.getAllByText('Stale evidence')).toHaveLength(2);
    expect(screen.getByText('Absent at last read')).toBeVisible();
    expect(screen.getByText('Absent since').querySelector('time')).toHaveAttribute(
      'datetime',
      evaluatedAt
    );

    rerender(
      <DashboardStatusPanel
        evidence={data}
        services={undefined}
        requestStartedAt={performance.now()}
      />
    );
    expect(screen.getByText('Breach')).toHaveClass('text-status-strong');
    expect(screen.getByText('No breach')).toBeVisible();
  });

  it('shows server-fresh cached evidence as stale when it has already expired', () => {
    vi.useFakeTimers({ toFake: ['performance', 'setTimeout', 'clearTimeout'] });
    const requestStartedAt = performance.now();
    vi.advanceTimersByTime(1000);
    const data = response({ monitors: [monitor({ freshUntil: future(1000) })] });

    render(
      <DashboardStatusPanel
        evidence={data}
        services={undefined}
        requestStartedAt={requestStartedAt}
      />
    );

    expect(screen.getByText('Stale evidence')).toBeVisible();
    expect(screen.queryByText('No breach')).not.toBeInTheDocument();
  });

  it('keeps monitor and observation states distinct', () => {
    const distinct: MonitorEvaluationResult[] = [
      monitor({
        name: 'Missing samples',
        state: 'no_data',
        groups: [group({ outcome: 'missing' })],
      }),
      monitor({
        name: 'Stale result',
        state: 'evaluated',
        freshness: 'stale',
        groups: [group({ state: 'stale', outcome: null })],
      }),
      monitor({
        name: 'Rolling error rate',
        state: 'error',
        freshness: 'unknown',
        evaluatedAt: null,
        lastSuccessAt: evaluatedAt,
        groups: [group({ state: 'unavailable', outcome: null })],
      }),
      monitor({
        name: 'Disabled monitor',
        state: 'disabled',
        freshness: 'unknown',
        evaluatedAt: null,
        groups: [],
      }),
      monitor({
        name: 'Unsupported monitor',
        state: 'unsupported',
        freshness: 'unknown',
        evaluatedAt: null,
        groups: [],
      }),
      monitor({
        name: 'New monitor',
        state: 'unevaluated',
        freshness: 'unknown',
        evaluatedAt: null,
        groups: [],
      }),
    ].map((item, index) => ({ ...item, monitorId: `${index}` }));
    render(
      <DashboardStatusPanel
        evidence={response({ monitors: distinct })}
        services={undefined}
        requestStartedAt={performance.now()}
      />
    );

    for (const text of [
      'No data',
      'Missing',
      'Stale evidence',
      'Evaluation error',
      'Evidence unavailable',
      'Disabled',
      'Unsupported',
      'Not yet evaluated',
    ]) {
      expect(screen.getByText(text)).toBeVisible();
    }
    expect(screen.getByText('Last successful evidence at').querySelector('time')).toHaveAttribute(
      'datetime',
      evaluatedAt
    );
    expect(screen.queryByText('No breach')).not.toBeInTheDocument();
  });

  it.each([
    ['no_observed_exact_match', 'No exact service match was observed at the last read.'],
    [
      'unknown_attribution',
      'No exact service match could be confirmed: service attribution is unknown.',
    ],
    ['incomplete', 'No monitor evidence returned; coverage is incomplete.'],
    ['unfiltered', 'No monitors returned at the last read.'],
  ] as const)('shows a distinct empty message for %s', (selectionStatus, message) => {
    render(
      <DashboardStatusPanel
        evidence={response({ coverage: { selectionStatus } })}
        services={selectionStatus === 'unfiltered' ? undefined : ['Checkout']}
        requestStartedAt={performance.now()}
      />
    );
    expect(screen.getByRole('status')).toHaveTextContent(message);
  });

  it('shows coverage limits without claiming per-service completeness or exposing cursors', () => {
    const data = response({
      monitors: [
        monitor({
          nextGroupCursor: 'private-group-cursor',
          limitations: ['band_learning'],
          coverage: { evaluationLimited: true, moreResults: true },
          groups: [group({ kind: 'aggregate' })],
        }),
      ],
      nextCursor: 'private-monitor-cursor',
      coverage: {
        selectionStatus: 'matched',
        partial: true,
        unknownAttribution: true,
        missingProjection: true,
        absenceExpired: true,
        absenceOverflow: true,
        scanLimited: true,
        aggregateOnly: true,
      },
    });
    const { container } = render(
      <DashboardStatusPanel
        evidence={data}
        services={['Checkout', 'checkout']}
        requestStartedAt={performance.now()}
      />
    );

    expect(screen.getByText(/don’t establish coverage for every selected service/)).toBeVisible();
    expect(
      screen.getByText(/Only a preview of this monitor’s observations is shown/)
    ).toHaveTextContent('The anomaly baseline is still learning.');
    expect(screen.getByText(/More monitors aren’t shown/)).toHaveTextContent(
      'Only aggregate evidence is available'
    );
    for (const note of [
      'The monitor scan did not complete.',
      'Some stored evidence could not be included.',
      'Some service attribution is unknown.',
      'Not all absent groups were retained.',
      'Some retained absences had expired at the last read.',
    ]) {
      expect(screen.getByText(/More monitors aren’t shown/)).toHaveTextContent(note);
    }
    expect(container).not.toHaveTextContent(/private-group-cursor|private-monitor-cursor/);
    expect(screen.queryByRole('button')).not.toBeInTheDocument();
  });
});
