import type { QueryClient } from '@tanstack/react-query';
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { MemoryRouter } from 'react-router-dom';
import { toast } from 'sonner';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { SlosTab } from './SlosTab';
import { useSloActions } from './useSloActions';
import type { SloSummary } from '../dashboards/models';
import {
  fakes,
  monitorsKey,
  refused,
  seed,
  sloKey,
  slosKey,
  SloTestProvider,
  testClient,
  type Fakes,
} from './test/source';

const state = {
  slos: [] as SloSummary[],
  error: null as { message: string } | null,
  keepRows: false,
  /** The monitors list, for the burn monitors' health; undefined until it is read. */
  monitors: undefined as unknown[] | undefined,
};
let f: Fakes = fakes();

vi.mock('sonner', () => ({ toast: { success: vi.fn(), error: vi.fn() } }));

function slo(
  id: string,
  name: string,
  left: number | null,
  extra: Partial<SloSummary> = {}
): SloSummary {
  return {
    id,
    name,
    service: 'ledger-api',
    filter: null,
    indicator: 'availability',
    latencyThresholdMs: null,
    targetPercent: 99.5,
    windowDays: 30,
    enabled: true,
    notificationGroupIds: ['g1'],
    alerts: [
      {
        kind: 'fast',
        monitorId: `${id}-f`,
        name: `SLO ${name}: fast burn`,
        severity: 'critical',
        burnRate: 14.4,
        budgetPercent: 2,
        longWindowSeconds: 3600,
        shortWindowSeconds: 300,
        cadenceSeconds: 300,
        enabled: true,
        state: 'inactive',
      },
      {
        kind: 'slow',
        monitorId: `${id}-s`,
        name: `SLO ${name}: slow burn`,
        severity: 'warning',
        burnRate: 6,
        budgetPercent: 5,
        longWindowSeconds: 21600,
        shortWindowSeconds: 1800,
        cadenceSeconds: 300,
        enabled: true,
        state: 'inactive',
      },
    ],
    budget: {
      asOf: '2026-12-08T12:00:00Z',
      windowStart: '2026-11-08T12:00:00Z',
      total: left === null ? 0 : 86400,
      bad: 86,
      allowedBad: 432,
      attainedPercent: 99.9,
      budgetLeftPercent: left,
      burn1h: 0.2,
      burn6h: 0.2,
      exhaustedInSeconds: null,
      error: null,
    },
    ...extra,
  };
}

function renderWith(
  ui: React.ReactNode,
  path = '/monitors?tab=slos',
  client: QueryClient = testClient()
) {
  if (state.error) {
    seed(client, slosKey, state.keepRows ? { slos: state.slos } : undefined, state.error);
  } else {
    seed(client, slosKey, { slos: state.slos });
  }
  if (state.monitors) seed(client, monitorsKey, { monitors: state.monitors });
  return render(
    <SloTestProvider client={client} f={f}>
      <MemoryRouter initialEntries={[path]}>{ui}</MemoryRouter>
    </SloTestProvider>
  );
}

beforeEach(() => {
  state.slos = [];
  state.error = null;
  state.keepRows = false;
  state.monitors = undefined;
  vi.clearAllMocks();
  f = fakes();
});

/** A write that answers only when told to. */
function slowWrite() {
  let answer: (value: unknown) => void = () => undefined;
  f.api.updateSlo.mockImplementationOnce(
    () =>
      new Promise((resolve) => {
        answer = resolve as (value: unknown) => void;
      })
  );
  return () => answer({ data: null });
}

async function openRowMenu(name: string) {
  fireEvent.keyDown(screen.getByRole('button', { name: `More for ${name}` }), { key: 'Enter' });
  return screen.findByRole('menu');
}

describe('SlosTab', () => {
  it('says a failed read failed, with Try again, instead of an empty list', async () => {
    state.error = { message: 'Network Error' };
    renderWith(<SlosTab tabs={null} />);
    expect(screen.getByText('Could not load SLOs')).toBeInTheDocument();
    expect(screen.queryByText('No SLOs yet')).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: /try again/i }));
    await waitFor(() => expect(f.api.listSlos).toHaveBeenCalled());
  });

  it('keeps the last rows when a refresh fails, and says so', () => {
    state.slos = [slo('a', 'Ledger availability', 80)];
    state.error = { message: 'Network Error' };
    state.keepRows = true;
    renderWith(<SlosTab tabs={null} />);
    expect(screen.getByRole('alert')).toHaveTextContent('Could not refresh SLOs');
    expect(screen.getByRole('link', { name: 'Ledger availability' })).toBeInTheDocument();
  });

  it('lists the furthest over first, says how far, and counts what is out of budget', () => {
    state.slos = [
      slo('a', 'Ledger availability', 80),
      slo('b', 'Search strict', -312),
      slo('c', 'New one', null),
    ];
    renderWith(<SlosTab tabs={null} />);
    const rows = within(screen.getByRole('table', { name: 'SLOs' }))
      .getAllByRole('row')
      .slice(1);
    expect(rows.map((row) => within(row).getAllByRole('link')[0].textContent)).toEqual([
      'Search strict',
      'Ledger availability',
      'New one',
    ]);
    expect(within(rows[0]).getByText('312% over')).toBeInTheDocument();
    expect(within(rows[2]).getByText('Nothing counted yet')).toBeInTheDocument();
    expect(screen.getByText('1 out of budget')).toBeInTheDocument();
  });

  it('says there are none, or that none match the search', () => {
    const { unmount } = renderWith(<SlosTab tabs={null} />);
    expect(screen.getByText('No SLOs yet')).toBeInTheDocument();
    unmount();
    state.slos = [slo('a', 'Ledger availability', 80)];
    renderWith(<SlosTab tabs={null} />, '/monitors?tab=slos&q=nothing');
    expect(screen.getByText('No SLOs match')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Clear filters' }));
    expect(screen.getByRole('link', { name: 'Ledger availability' })).toBeInTheDocument();
  });

  it('says a refresh failed above No SLOs yet, and above No SLOs match', async () => {
    state.error = { message: 'Network Error' };
    state.keepRows = true;
    const { unmount } = renderWith(<SlosTab tabs={null} />);
    expect(screen.getByRole('alert')).toHaveTextContent(
      'Could not refresh SLOs. These are from the last read.'
    );
    expect(screen.getByText('No SLOs yet')).toBeInTheDocument();
    unmount();
    state.slos = [slo('a', 'Ledger availability', 80)];
    renderWith(<SlosTab tabs={null} />, '/monitors?tab=slos&q=nothing');
    const alert = screen.getByRole('alert');
    expect(alert).toHaveTextContent('Could not refresh SLOs');
    expect(screen.getByText('No SLOs match')).toBeInTheDocument();
    fireEvent.click(within(alert).getByRole('button', { name: 'Try again' }));
    await waitFor(() => expect(f.api.listSlos).toHaveBeenCalled());
  });

  it('offers End silence while one alert is still silenced, and ends only that one', async () => {
    const partly = slo('a', 'Ledger availability', 80);
    partly.alerts[0] = {
      ...partly.alerts[0],
      silencedUntil: new Date(Date.now() + 3_600_000).toISOString(),
    };
    state.slos = [partly];
    renderWith(<SlosTab tabs={null} />);
    const row = screen.getByRole('link', { name: 'Ledger availability' }).closest('tr');
    expect(row).not.toBeNull();
    expect(within(row as HTMLElement).getByText('OK')).toBeInTheDocument();
    fireEvent.keyDown(screen.getByRole('button', { name: 'More for Ledger availability' }), {
      key: 'Enter',
    });
    const menu = await screen.findByRole('menu');
    expect(within(menu).getByRole('menuitem', { name: 'Silence for 1 hour' })).toBeInTheDocument();
    fireEvent.click(within(menu).getByRole('menuitem', { name: 'End silence' }));
    await waitFor(() => expect(f.silence?.endSilence).toHaveBeenCalledTimes(1));
    expect(f.silence?.endSilence).toHaveBeenCalledWith([expect.objectContaining({ id: 'a-f' })]);
    expect(f.silence?.silence).not.toHaveBeenCalled();
  });

  it("says Can't run for an SLO whose burn monitor can't run, though its last state is OK", () => {
    state.slos = [slo('a', 'Ledger availability', 80)];
    state.monitors = [{ id: 'a-s', health: { state: 'unhealthy', failedChecksInARow: 3 } }];
    renderWith(<SlosTab tabs={null} />);
    const row = screen.getByRole('link', { name: 'Ledger availability' }).closest('tr');
    expect(within(row as HTMLElement).getByText('Can’t run')).toBeInTheDocument();
  });

  it('turns an SLO on with one request while the first runs, and offers no other write meanwhile', async () => {
    state.slos = [slo('a', 'Ledger availability', 80, { enabled: false })];
    const answer = slowWrite();
    renderWith(<SlosTab tabs={null} />);
    let menu = await openRowMenu('Ledger availability');
    fireEvent.click(within(menu).getByRole('menuitem', { name: 'Turn on' }));
    await waitFor(() => expect(f.api.updateSlo).toHaveBeenCalledTimes(1));

    menu = await openRowMenu('Ledger availability');
    expect(within(menu).getByRole('menuitem', { name: 'Turn on' })).toHaveAttribute(
      'aria-disabled',
      'true'
    );
    expect(within(menu).getByRole('menuitem', { name: 'Delete' })).toHaveAttribute(
      'aria-disabled',
      'true'
    );
    fireEvent.click(within(menu).getByRole('menuitem', { name: 'Turn on' }));
    expect(f.api.updateSlo).toHaveBeenCalledTimes(1);
    expect(f.api.updateSlo).toHaveBeenCalledWith('a', { enabled: true }, expect.anything());
    answer();
    await waitFor(() =>
      expect(toast.success).toHaveBeenCalledWith('Turned on Ledger availability')
    );
  });
});

function Ask({ target, onDeleted }: { target: SloSummary; onDeleted: () => void }) {
  const actions = useSloActions({ onDeleted });
  return (
    <>
      <button type="button" onClick={() => actions.askDelete(target)}>
        ask delete
      </button>
      <button type="button" onClick={() => actions.askTurnOff(target)}>
        ask off
      </button>
      <button type="button" onClick={() => actions.turnOn(target)}>
        turn on
      </button>
      {actions.dialog}
    </>
  );
}

describe('useSloActions', () => {
  it('counts a delete that finds the SLO gone as done, and sends it once', async () => {
    f.api.deleteSlo.mockRejectedValue(refused(404, 'SLO not found'));
    const onDeleted = vi.fn();
    renderWith(<Ask target={slo('a', 'Ledger availability', 80)} onDeleted={onDeleted} />);
    fireEvent.click(screen.getByRole('button', { name: 'ask delete' }));
    const dialog = await screen.findByRole('dialog');
    const confirm = within(dialog).getByRole('button', { name: 'Delete' });
    fireEvent.click(confirm);
    fireEvent.click(confirm);
    await waitFor(() => expect(onDeleted).toHaveBeenCalledTimes(1));
    expect(f.api.deleteSlo).toHaveBeenCalledTimes(1);
  });

  it('keeps the dialog open when another change is being saved, and sends again on Delete', async () => {
    f.api.deleteSlo.mockRejectedValueOnce(
      refused(409, {
        code: 'slo_busy',
        message: 'Another change to this SLO is being saved. Try again in a moment.',
      })
    );
    f.api.deleteSlo.mockResolvedValueOnce({ data: null });
    const onDeleted = vi.fn();
    renderWith(<Ask target={slo('a', 'Ledger availability', 80)} onDeleted={onDeleted} />);
    fireEvent.click(screen.getByRole('button', { name: 'ask delete' }));
    const dialog = await screen.findByRole('dialog');
    fireEvent.click(within(dialog).getByRole('button', { name: 'Delete' }));
    expect(
      await within(dialog).findByText(
        'Another change to this SLO is being saved. Try again in a moment.'
      )
    ).toBeInTheDocument();
    expect(onDeleted).not.toHaveBeenCalled();
    fireEvent.click(within(dialog).getByRole('button', { name: 'Delete' }));
    await waitFor(() => expect(onDeleted).toHaveBeenCalledTimes(1));
    expect(f.api.deleteSlo).toHaveBeenCalledTimes(2);
  });

  it('drops the read of a deleted SLO, so its page opened again reads it afresh', async () => {
    f.api.deleteSlo.mockResolvedValue({ data: null });
    const client = testClient();
    client.setQueryData(sloKey('a'), { id: 'a', name: 'Ledger availability' });
    const onDeleted = vi.fn();
    renderWith(
      <Ask target={slo('a', 'Ledger availability', 80)} onDeleted={onDeleted} />,
      '/monitors/slos/a',
      client
    );
    fireEvent.click(screen.getByRole('button', { name: 'ask delete' }));
    const dialog = await screen.findByRole('dialog');
    fireEvent.click(within(dialog).getByRole('button', { name: 'Delete' }));
    await waitFor(() => expect(onDeleted).toHaveBeenCalledTimes(1));
    expect(client.getQueryData(sloKey('a'))).toBeUndefined();
  });

  it('asks nothing else while turning on runs, and keeps it off with the reason when refused', async () => {
    f.api.updateSlo.mockRejectedValueOnce(
      refused(409, {
        code: 'slo_busy',
        message: 'Another change to this SLO is being saved. Try again in a moment.',
      })
    );
    const answer = slowWrite();
    const target = slo('a', 'Ledger availability', 80, { enabled: false });
    renderWith(<Ask target={target} onDeleted={vi.fn()} />);

    fireEvent.click(screen.getByRole('button', { name: 'turn on' }));
    await waitFor(() =>
      expect(toast.error).toHaveBeenCalledWith(
        'Another change to this SLO is being saved. Try again in a moment.'
      )
    );
    expect(toast.success).not.toHaveBeenCalled();

    // Tried again: a slow answer, and nothing else is asked or sent meanwhile.
    fireEvent.click(screen.getByRole('button', { name: 'turn on' }));
    await waitFor(() => expect(f.api.updateSlo).toHaveBeenCalledTimes(2));
    fireEvent.click(screen.getByRole('button', { name: 'turn on' }));
    fireEvent.click(screen.getByRole('button', { name: 'ask delete' }));
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    expect(f.api.updateSlo).toHaveBeenCalledTimes(2);
    answer();
    await waitFor(() =>
      expect(toast.success).toHaveBeenCalledWith('Turned on Ledger availability')
    );
    expect(f.api.deleteSlo).not.toHaveBeenCalled();
  });

  it('keeps the dialog open with the reason when turning off fails', async () => {
    f.api.updateSlo.mockRejectedValue(refused(503, 'The monitor check is unavailable.'));
    renderWith(<Ask target={slo('a', 'Ledger availability', 80)} onDeleted={vi.fn()} />);
    fireEvent.click(screen.getByRole('button', { name: 'ask off' }));
    const dialog = await screen.findByRole('dialog');
    fireEvent.click(within(dialog).getByRole('button', { name: 'Turn off' }));
    expect(
      await within(dialog).findByText('The monitor check is unavailable.')
    ).toBeInTheDocument();
    expect(f.api.updateSlo).toHaveBeenCalledWith('a', { enabled: false }, expect.anything());
  });
});
