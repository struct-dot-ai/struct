import { cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { MemoryRouter, Route, Routes } from 'react-router-dom';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { SloPage } from './SloPage';
import type { SloBudget } from '../dashboards/models';
import type { SloDetail } from '../dashboards/models';
import {
  fakes,
  groupList,
  monitorsKey,
  refused,
  seed,
  sloKey,
  SloTestProvider,
  testClient,
} from './test/source';

const state = {
  detail: null as unknown,
  /** The SLO read's last error, kept beside its last answer as react-query keeps both. */
  detailError: null as unknown,
  /** The monitors list, for the burn monitors' health; undefined until it is read. */
  monitors: undefined as unknown[] | undefined,
  groups: 'read' as 'read' | 'loading' | 'failed',
  refetchGroups: vi.fn(),
};

const readBudget: SloBudget = {
  asOf: '2026-12-08T12:00:00Z',
  windowStart: '2026-11-08T12:00:00Z',
  total: 86400,
  bad: 86,
  allowedBad: 432,
  attainedPercent: 99.9,
  budgetLeftPercent: 80,
  burn1h: 0.2,
  burn6h: 0.2,
  exhaustedInSeconds: null,
  error: null,
};

function detail(overrides: Partial<SloDetail> = {}): SloDetail {
  return {
    id: 's1',
    name: 'Search availability',
    service: 'search-api',
    filter: null,
    indicator: 'availability',
    latencyThresholdMs: null,
    targetPercent: 99.9,
    windowDays: 30,
    enabled: true,
    notificationGroupIds: ['g1'],
    noDataBehavior: 'alert',
    noDataThresholdSeconds: 600,
    alerts: [],
    budget: readBudget,
    firstCountedAt: '2026-10-01T00:00:00Z',
    budgetSeries: [],
    burnSeries: [],
    usedBy: [],
    firings: [],
    ...overrides,
  } as unknown as SloDetail;
}

function burnAlert(kind: 'fast' | 'slow', overrides: Record<string, unknown> = {}) {
  return {
    kind,
    monitorId: `m-${kind}`,
    severity: kind === 'fast' ? 'critical' : 'warning',
    burnRate: kind === 'fast' ? 14.4 : 6,
    budgetPercent: kind === 'fast' ? 2 : 5,
    longWindowSeconds: kind === 'fast' ? 3600 : 21600,
    shortWindowSeconds: kind === 'fast' ? 300 : 1800,
    cadenceSeconds: 300,
    enabled: true,
    state: 'inactive',
    silencedUntil: null,
    ...overrides,
  };
}

function firing(
  id: string,
  state: string,
  startedAt: string,
  endedAt: string | null,
  evaluationDetails: Record<string, unknown> | null = null
) {
  return {
    id,
    monitorId: 'm-fast',
    monitorName: 'SLO Search availability: fast burn',
    state,
    startedAt,
    endedAt,
    evaluationDetails,
    fingerprint: id,
  };
}

const unhealthy = (id: string) => ({
  id,
  health: { state: 'unhealthy', failedChecksInARow: 3, lastError: 'ClickHouse timed out' },
});

/** What a fact at the top of the page says, by its label. */
const fact = (label: string) => screen.getByRole('group', { name: label });

function show() {
  const client = testClient();
  seed(client, sloKey('s1'), state.detail, state.detailError ?? undefined);
  if (state.monitors) seed(client, monitorsKey, { monitors: state.monitors });
  const f = fakes({
    groups: () => groupList([{ id: 'g1', name: 'SLO alerts' }], state.groups, state.refetchGroups),
  });
  return render(
    <SloTestProvider client={client} f={f}>
      <MemoryRouter initialEntries={['/monitors/slos/s1']}>
        <Routes>
          <Route path="/monitors/slos/:sloId" element={<SloPage />} />
        </Routes>
      </MemoryRouter>
    </SloTestProvider>
  );
}

beforeEach(() => {
  state.detail = detail();
  state.detailError = null;
  state.monitors = undefined;
  state.groups = 'read';
});

describe('SloPage', () => {
  it('names the bad requests that have no route', () => {
    state.detail = detail({
      usedBy: [
        { route: '/v1/search', bad: 30, budgetPercent: 7 },
        { route: '', bad: 12, budgetPercent: 3 },
      ],
    });
    show();
    const table = screen.getByRole('table', { name: 'What used the budget' });
    const rows = within(table).getAllByRole('row').slice(1);
    expect(within(rows[0]).getByText('/v1/search')).toBeInTheDocument();
    expect(within(rows[1]).getByText('No route')).toBeInTheDocument();
  });

  it('says the budget could not be read, and stands no zero in for it', () => {
    state.detail = detail({
      windowDays: 90,
      budget: {
        ...readBudget,
        total: null,
        bad: null,
        allowedBad: null,
        attainedPercent: null,
        budgetLeftPercent: null,
        burn1h: null,
        burn6h: null,
        error: 'The requests older than 30 days could not be read: rollups start Nov 20.',
      },
    });
    show();
    expect(
      screen.getByText(/Could not read the budget: The requests older than 30 days/)
    ).toBeInTheDocument();
    expect(screen.getByText('could not read')).toBeInTheDocument();
    expect(screen.getByText('Could not read what used the budget.')).toBeInTheDocument();
    expect(screen.queryByText(/failed of/)).not.toBeInTheDocument();
    expect(screen.queryByText('nothing in the last hour')).not.toBeInTheDocument();
    expect(screen.queryByText('Burn rate, last 6 hours')).not.toBeInTheDocument();
  });

  it('says what used the budget could not be read when failures were counted but none listed', () => {
    // The route breakdown is read apart from the budget: when that read fails, `usedBy` is empty.
    state.detail = detail({ usedBy: [] });
    show();
    expect(screen.getByText('Could not read what used the budget.')).toBeInTheDocument();
    expect(screen.queryByText('Nothing failed in this window.')).not.toBeInTheDocument();
    cleanup();
    state.detail = detail({
      usedBy: [],
      budget: { ...readBudget, bad: 0, budgetLeftPercent: 100 },
    });
    show();
    expect(screen.getByText('Nothing failed in this window.')).toBeInTheDocument();
  });

  it("says Can't run for a burn alert whose monitor can't run, whatever its last state", () => {
    state.detail = detail({
      alerts: [burnAlert('fast'), burnAlert('slow', { state: 'firing' })],
    } as Partial<SloDetail>);
    state.monitors = [unhealthy('m-fast'), unhealthy('m-slow')];
    show();
    const rows = within(screen.getByRole('table', { name: 'Burn alerts' }))
      .getAllByRole('row')
      .slice(1);
    expect(within(rows[0]).getByText('Can’t run')).toBeInTheDocument();
    expect(within(rows[1]).getByText('Can’t run')).toBeInTheDocument();
    expect(within(fact('State')).getByText('Can’t run')).toBeInTheDocument();
  });

  it("lets a healthy firing alert lead an SLO whose other alert can't run", () => {
    state.detail = detail({
      alerts: [burnAlert('fast'), burnAlert('slow', { state: 'firing' })],
    } as Partial<SloDetail>);
    state.monitors = [unhealthy('m-fast')];
    show();
    expect(within(fact('State')).getByText('Firing')).toBeInTheDocument();
  });

  it('lists only alerts as firings, and says how many rows did not fire', () => {
    state.detail = detail({
      alerts: [burnAlert('fast')],
      firings: [
        firing('cantrun-open', 'unhealthy', '2026-12-08T11:30:00Z', null, {
          unhealthy: { error: 'ClickHouse timed out' },
        }),
        firing('cantrun-closed', 'resolved', '2026-12-08T10:00:00Z', '2026-12-08T10:30:00Z', {
          unhealthy: { error: 'ClickHouse timed out' },
        }),
        firing('gap', 'no_data', '2026-12-08T09:00:00Z', '2026-12-08T09:10:00Z'),
        firing('fired', 'resolved', '2026-12-07T08:00:00Z', '2026-12-07T08:20:00Z', { peak: 20 }),
      ],
    } as Partial<SloDetail>);
    show();
    const rows = within(screen.getByRole('table', { name: 'Firings' }))
      .getAllByRole('row')
      .slice(1);
    expect(rows).toHaveLength(1);
    expect(within(rows[0]).getByRole('link')).toHaveAttribute(
      'href',
      '/monitors/m-fast?firing=fired'
    );
    expect(
      screen.getByText(
        'Not listed: 3 rows that did not fire, such as missing data, a failed check or Can’t run. Each burn alert’s page shows them.'
      )
    ).toBeInTheDocument();
    const alertRow = within(screen.getByRole('table', { name: 'Burn alerts' }))
      .getAllByRole('row')
      .slice(1)[0];
    expect(within(alertRow).getByText(/^Dec 7 08:00 UTC, for 20 min$/)).toBeInTheDocument();
  });

  it('opens Explore on the server spans the SLO counts', () => {
    show();
    const href = screen.getByRole('link', { name: 'Open in Explore' }).getAttribute('href') ?? '';
    expect(new URL(href, 'https://app.test').searchParams.get('q')).toContain(
      "service.name = 'search-api' AND (kind = 'server'"
    );
  });

  it('says the SLO is not there once its read answers 404, over an earlier answer, with no actions', () => {
    const gone = refused(404, 'SLO not found');
    state.detailError = gone;
    show();
    expect(screen.getByText('This SLO is not there any more')).toBeInTheDocument();
    expect(screen.queryByRole('link', { name: 'Edit' })).not.toBeInTheDocument();
    expect(screen.queryByRole('heading', { name: 'Search availability' })).not.toBeInTheDocument();
  });

  it('says where the alerts send while the groups load, when they fail with Try again, and names a missing one', () => {
    state.groups = 'loading';
    show();
    expect(within(fact('Sends to')).getByText('Loading groups')).toBeInTheDocument();
    cleanup();

    state.groups = 'failed';
    show();
    expect(within(fact('Sends to')).getByText('Could not load groups')).toBeInTheDocument();
    fireEvent.click(within(fact('Sends to')).getByRole('button', { name: 'Try again' }));
    expect(state.refetchGroups).toHaveBeenCalled();
    cleanup();

    state.groups = 'read';
    state.detail = detail({ notificationGroupIds: ['g1', 'g-gone'] });
    show();
    expect(
      within(fact('Sends to')).getByText('SLO alerts, A group that no longer exists')
    ).toBeInTheDocument();
  });
});
