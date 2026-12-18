import type { QueryClient } from '@tanstack/react-query';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { BrowserRouter, Link, MemoryRouter, Route, Routes, useLocation } from 'react-router-dom';
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import { installLeaveGuard, mayLeave } from '../redesign/useLeaveGuard';
import { SloFormPage } from './SloFormPage';
import type { SloDetail } from '../dashboards/models';
import {
  fakes,
  groupList,
  refused,
  seed,
  sloKey,
  SloTestProvider,
  testClient,
  type Fakes,
} from './test/source';

const state = {
  slo: null as SloDetail | null,
  groups: [] as Array<{ id: string; name: string }>,
  groupsFailed: false,
};
const refetchGroups = vi.fn();
let f: Fakes = fakes();
let client: QueryClient = testClient();

vi.mock('sonner', () => ({ toast: { success: vi.fn(), error: vi.fn() } }));

function detail(overrides: Partial<SloDetail> = {}): SloDetail {
  return {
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
    alerts: [],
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
    firings: [],
    ...overrides,
  };
}

function Where() {
  return <p data-testid="where">{useLocation().pathname}</p>;
}

const where = () => screen.getByTestId('where').textContent;

function tree(path: string) {
  if (state.slo) seed(client, sloKey('s1'), state.slo);
  return (
    <SloTestProvider client={client} f={f}>
      <MemoryRouter initialEntries={[path]}>
        <Where />
        <Routes>
          <Route path="/monitors/slos/new" element={<SloFormPage />} />
          <Route path="/monitors/slos/:sloId/edit" element={<SloFormPage />} />
          <Route path="*" element={null} />
        </Routes>
      </MemoryRouter>
    </SloTestProvider>
  );
}

const BUSY = 'Another change to this SLO is being saved. Try again in a moment.';

beforeEach(() => {
  vi.clearAllMocks();
  state.slo = detail();
  state.groups = [
    { id: 'g1', name: 'Payments on-call' },
    { id: 'g2', name: 'Platform' },
  ];
  state.groupsFailed = false;
  client = testClient();
  f = fakes({
    groups: () => groupList(state.groups, state.groupsFailed ? 'failed' : 'read', refetchGroups),
  });
  f.api.getSlo.mockImplementation(() => Promise.resolve({ data: state.slo as SloDetail }));
  f.api.listTelemetryServices.mockResolvedValue({
    data: { services: [{ serviceName: 'ledger-api', traces: true }] },
  });
});

describe('SloFormPage, saving a change', () => {
  it('sends only what was changed in the form when another save changed other fields meanwhile', async () => {
    render(tree('/monitors/slos/s1/edit'));
    fireEvent.change(screen.getByLabelText('Target'), { target: { value: '99.9' } });
    // A background read brings a filter and a group another save wrote meanwhile.
    state.slo = detail({
      filter: "http.route = '/v2/entries'",
      notificationGroupIds: ['g1', 'g2'],
    });
    act(() => client.setQueryData(sloKey('s1'), state.slo));
    f.api.updateSlo.mockResolvedValue({ data: state.slo as SloDetail });

    fireEvent.click(screen.getByRole('button', { name: 'Save changes' }));

    await waitFor(() => expect(where()).toBe('/monitors/slos/s1'));
    expect(f.api.updateSlo).toHaveBeenCalledTimes(1);
    expect(f.api.updateSlo).toHaveBeenCalledWith('s1', { targetPercent: 99.9 }, expect.anything());
  });

  it('saves nothing over a field changed elsewhere too, says so, and sends the edit on the next press', async () => {
    render(tree('/monitors/slos/s1/edit'));
    fireEvent.change(screen.getByLabelText('Target'), { target: { value: '99.9' } });
    fireEvent.change(screen.getByLabelText('Filter'), { target: { value: '' } });
    // Another save changed the target too, and the name, which this person left alone.
    state.slo = detail({ targetPercent: 99, name: 'Ledger' });
    f.api.updateSlo.mockResolvedValue({ data: state.slo as SloDetail });

    fireEvent.click(screen.getByRole('button', { name: 'Save changes' }));

    expect(
      await screen.findByText(
        'Changed elsewhere while you were editing: Target is now 99% over 30 days. Nothing was saved. Save changes again to replace it with yours.'
      )
    ).toBeInTheDocument();
    expect(f.api.updateSlo).not.toHaveBeenCalled();
    // The person's own changes stay; what they did not touch takes the other save's values.
    expect(screen.getByLabelText('Target')).toHaveValue('99.9');
    expect(screen.getByLabelText('Filter')).toHaveValue('');
    expect(screen.getByLabelText('Name')).toHaveValue('Ledger');

    fireEvent.click(screen.getByRole('button', { name: 'Save changes' }));

    await waitFor(() => expect(where()).toBe('/monitors/slos/s1'));
    expect(f.api.updateSlo).toHaveBeenCalledTimes(1);
    expect(f.api.updateSlo).toHaveBeenCalledWith(
      's1',
      { targetPercent: 99.9, filter: null },
      expect.anything()
    );
  });

  it('keeps the edits when a save is refused, says why where it belongs, and sends them again', async () => {
    render(tree('/monitors/slos/s1/edit'));
    fireEvent.change(screen.getByLabelText('Target'), { target: { value: '99.9' } });
    fireEvent.change(screen.getByLabelText('Filter'), { target: { value: "user.id = 'u-1'" } });
    f.api.updateSlo
      .mockRejectedValueOnce(refused(409, { code: 'slo_busy', message: BUSY }))
      .mockRejectedValueOnce(refused(503, 'The monitor check is unavailable.'))
      .mockRejectedValueOnce(
        refused(400, {
          code: 'invalid_slo',
          message: "The filter field 'user.id' is not kept by the span rollups.",
        })
      )
      .mockResolvedValueOnce({ data: state.slo as SloDetail });
    const save = () => fireEvent.click(screen.getByRole('button', { name: 'Save changes' }));

    // Pressed twice: one request.
    save();
    save();
    expect(await screen.findByText(BUSY)).toBeInTheDocument();
    expect(f.api.updateSlo).toHaveBeenCalledTimes(1);
    expect(screen.getByLabelText('Target')).toHaveValue('99.9');
    expect(screen.getByLabelText('Filter')).toHaveValue("user.id = 'u-1'");

    save();
    expect(await screen.findByText('The monitor check is unavailable.')).toBeInTheDocument();
    expect(screen.queryByText(BUSY)).not.toBeInTheDocument();
    expect(f.api.updateSlo).toHaveBeenCalledTimes(2);

    save();
    const filterRefusal = await screen.findByText(
      "The filter field 'user.id' is not kept by the span rollups."
    );
    expect(filterRefusal).not.toHaveAttribute('role', 'alert');
    expect(screen.getByLabelText('Filter')).toHaveAttribute('aria-invalid', 'true');
    expect(f.api.updateSlo).toHaveBeenCalledTimes(3);

    fireEvent.change(screen.getByLabelText('Filter'), {
      target: { value: "http.route = '/v1/pay'" },
    });
    save();
    await waitFor(() => expect(where()).toBe('/monitors/slos/s1'));
    expect(f.api.updateSlo).toHaveBeenCalledTimes(4);
    const sent = { targetPercent: 99.9, filter: "user.id = 'u-1'" };
    expect(f.api.updateSlo.mock.calls.slice(0, 3).map((call) => call[1])).toEqual([
      sent,
      sent,
      sent,
    ]);
    expect(f.api.updateSlo.mock.calls[3][1]).toEqual({
      targetPercent: 99.9,
      filter: "http.route = '/v1/pay'",
    });
  });

  it('keeps a threshold typed here when the SLO became an availability one elsewhere: nothing is sent, then both', async () => {
    state.slo = detail({
      name: 'Ledger under 500 ms',
      indicator: 'latency',
      latencyThresholdMs: 500,
    });
    render(tree('/monitors/slos/s1/edit'));
    fireEvent.change(screen.getByLabelText('Milliseconds'), { target: { value: '700' } });
    // Saved elsewhere meanwhile: what is good is now "it succeeds".
    state.slo = detail({ name: 'Ledger under 500 ms' });
    f.api.updateSlo.mockResolvedValue({ data: state.slo as SloDetail });

    fireEvent.click(screen.getByRole('button', { name: 'Save changes' }));

    expect(
      await screen.findByText(
        'Changed elsewhere while you were editing: Good when is now it succeeds. Nothing was saved. Save changes again to replace it with yours.'
      )
    ).toBeInTheDocument();
    expect(f.api.updateSlo).not.toHaveBeenCalled();
    expect(where()).toBe('/monitors/slos/s1/edit');
    expect(screen.getByRole('radio', { name: 'It is fast enough' })).toBeChecked();
    expect(screen.getByLabelText('Milliseconds')).toHaveValue('700');

    fireEvent.click(screen.getByRole('button', { name: 'Save changes' }));

    await waitFor(() => expect(where()).toBe('/monitors/slos/s1'));
    expect(f.api.updateSlo).toHaveBeenCalledTimes(1);
    expect(f.api.updateSlo).toHaveBeenCalledWith(
      's1',
      {
        indicator: 'latency',
        latencyThresholdMs: 700,
      },
      expect.anything()
    );
  });

  it('saves other groups whose names read as the saved one, and asks before leaving them', async () => {
    state.groups = [
      { id: 'g-ab', name: 'A, B' },
      { id: 'g-a', name: 'A' },
      { id: 'g-b', name: 'B' },
    ];
    state.slo = detail({ notificationGroupIds: ['g-ab'] });
    render(tree('/monitors/slos/s1/edit'));
    fireEvent.click(screen.getByRole('button', { name: 'Remove A, B' }));
    addGroup('A');
    addGroup('B');
    expect(screen.getByText('was A, B (1 group)')).toBeInTheDocument();

    // Leaving asks: the words read the same, the groups are others.
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    const asked = await screen.findByRole('dialog', { name: 'Leave without saving?' });
    fireEvent.click(within(asked).getByRole('button', { name: 'Keep editing' }));
    expect(where()).toBe('/monitors/slos/s1/edit');

    f.api.updateSlo.mockResolvedValue({ data: state.slo as SloDetail });
    fireEvent.click(screen.getByRole('button', { name: 'Save changes' }));
    await waitFor(() => expect(where()).toBe('/monitors/slos/s1'));
    expect(f.api.updateSlo).toHaveBeenCalledWith(
      's1',
      { notificationGroupIds: ['g-a', 'g-b'] },
      expect.anything()
    );
  });

  it('chooses what is good with one Tab stop and the arrow keys, and a latency SLO drops 90 days', async () => {
    state.slo = detail({ windowDays: 90 });
    render(tree('/monitors/slos/s1/edit'));
    const succeeds = screen.getByRole('radio', { name: 'It succeeds' });
    const fast = screen.getByRole('radio', { name: 'It is fast enough' });
    const tabStops = () =>
      screen.getAllByRole('radio').filter((radio) => radio.getAttribute('tabindex') === '0');
    expect(succeeds).toBeChecked();
    act(() => succeeds.focus());
    expect(tabStops()).toEqual([succeeds]);
    fireEvent.keyDown(succeeds, { key: 'ArrowRight' });
    // The arrow key moves to the other choice and chooses it; it is now the one Tab stop.
    await waitFor(() => expect(fast).toHaveFocus());
    await waitFor(() => expect(fast).toBeChecked());
    expect(tabStops()).toEqual([fast]);
    expect(screen.getByLabelText('Milliseconds')).toHaveValue('300');
    expect(screen.getByRole('combobox', { name: 'Window' })).toHaveTextContent('30 days');
  });

  it('refuses a filter over 1,000 characters before sending it', () => {
    render(tree('/monitors/slos/s1/edit'));
    fireEvent.change(screen.getByLabelText('Filter'), { target: { value: 'x'.repeat(1001) } });
    expect(screen.getByText('A filter can be 1,000 characters at most.')).toBeInTheDocument();
    expect(screen.getByLabelText('Filter')).toHaveAttribute('aria-invalid', 'true');
    fireEvent.click(screen.getByRole('button', { name: 'Save changes' }));
    expect(f.api.updateSlo).not.toHaveBeenCalled();
  });

  it('says the groups could not be read, with Try again, and calls a saved group Group until then', () => {
    state.groupsFailed = true;
    render(tree('/monitors/slos/s1/edit'));
    expect(screen.getByRole('button', { name: 'Remove Group' })).toBeInTheDocument();
    expect(screen.queryByText('A group that no longer exists')).not.toBeInTheDocument();
    expect(screen.getByText('Could not load groups')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Try again' }));
    expect(refetchGroups).toHaveBeenCalled();
  });

  it('offers a saved no-data wait it has no choice for, and sends nothing for it unchanged', async () => {
    state.slo = detail({ noDataThresholdSeconds: 300 });
    render(tree('/monitors/slos/s1/edit'));
    expect(screen.getByRole('combobox', { name: 'If data stops' })).toHaveTextContent(
      'Alert after 5 min'
    );
    fireEvent.change(screen.getByLabelText('Target'), { target: { value: '99.9' } });
    f.api.updateSlo.mockResolvedValue({ data: state.slo as SloDetail });
    fireEvent.click(screen.getByRole('button', { name: 'Save changes' }));
    await waitFor(() =>
      expect(f.api.updateSlo).toHaveBeenCalledWith('s1', { targetPercent: 99.9 }, expect.anything())
    );
  });
});

function addGroup(name: string) {
  fireEvent.keyDown(screen.getByRole('button', { name: 'Add group' }), { key: 'Enter' });
  fireEvent.click(screen.getByRole('menuitem', { name }));
}

/** The form in the app, reached from `from` by a link, with a sidebar link beside it. */
function renderInApp(from: string, form: string) {
  window.history.replaceState(null, '', from);
  if (state.slo) seed(client, sloKey('s1'), state.slo);
  render(
    <SloTestProvider client={client} f={f}>
      <BrowserRouter>
        <nav>
          <Link to="/dashboards">Dashboards</Link>
        </nav>
        <Where />
        <Routes>
          <Route path="/monitors/slos/:sloId/edit" element={<SloFormPage />} />
          <Route path="*" element={<Link to={form}>Open the form</Link>} />
        </Routes>
      </BrowserRouter>
    </SloTestProvider>
  );
  fireEvent.click(screen.getByRole('link', { name: 'Open the form' }));
}

describe('SloFormPage, leaving with changes', () => {
  // As main.tsx does, before any router listens for Back.
  let remove: () => void;
  beforeAll(() => {
    remove = installLeaveGuard();
  });
  afterAll(() => remove());
  afterEach(() => {
    vi.restoreAllMocks();
    window.history.replaceState(null, '', '/');
  });

  it('asks before the browser’s Back leaves an edit with changes, and goes back when told to', async () => {
    renderInApp('/monitors/slos/s1', '/monitors/slos/s1/edit');
    fireEvent.change(screen.getByLabelText('Target'), { target: { value: '99.9' } });

    const go = vi.spyOn(window.history, 'go');
    act(() => window.history.back());
    await waitFor(() => expect(go).toHaveBeenCalledWith(1));
    const asked = await screen.findByRole('dialog', { name: 'Leave without saving?' });
    await waitFor(() => expect(window.location.pathname).toBe('/monitors/slos/s1/edit'));
    expect(where()).toBe('/monitors/slos/s1/edit');
    expect(within(asked).getByText('99.5% over 30 days to 99.9% over 30 days')).toBeInTheDocument();

    fireEvent.click(within(asked).getByRole('button', { name: 'Discard changes' }));
    await waitFor(() => expect(where()).toBe('/monitors/slos/s1'));
    expect(f.api.updateSlo).not.toHaveBeenCalled();
  });

  it('asks before a sidebar link leaves an edit with changes, and stays when told to', async () => {
    renderInApp('/monitors/slos/s1', '/monitors/slos/s1/edit');
    fireEvent.change(screen.getByLabelText('Target'), { target: { value: '99.9' } });
    fireEvent.click(screen.getByRole('link', { name: 'Dashboards' }));
    const asked = await screen.findByRole('dialog', { name: 'Leave without saving?' });
    fireEvent.click(within(asked).getByRole('button', { name: 'Keep editing' }));
    expect(where()).toBe('/monitors/slos/s1/edit');
    expect(screen.getByLabelText('Target')).toHaveValue('99.9');
  });

  it('asks before Search, the workspace switcher or Sign out leaves an edit with changes, and goes only on Discard', async () => {
    renderInApp('/monitors/slos/s1', '/monitors/slos/s1/edit');
    fireEvent.change(screen.getByLabelText('Target'), { target: { value: '99.9' } });

    // A Search result opened in this tab (`useGuardedNavigate`): stays when told to.
    let went = true;
    act(() => {
      went = mayLeave({ to: '/dashboards' });
    });
    expect(went).toBe(false);
    let asked = await screen.findByRole('dialog', { name: 'Leave without saving?' });
    fireEvent.click(within(asked).getByRole('button', { name: 'Keep editing' }));
    expect(where()).toBe('/monitors/slos/s1/edit');
    expect(screen.getByLabelText('Target')).toHaveValue('99.9');

    // Sign out or another workspace (`mayLeave({ run })`): goes on only once the edits are discarded.
    const signOut = vi.fn();
    act(() => {
      went = mayLeave({ run: signOut });
    });
    expect(went).toBe(false);
    asked = await screen.findByRole('dialog', { name: 'Leave without saving?' });
    expect(signOut).not.toHaveBeenCalled();
    fireEvent.click(within(asked).getByRole('button', { name: 'Discard changes' }));
    expect(signOut).toHaveBeenCalledTimes(1);
    expect(f.api.updateSlo).not.toHaveBeenCalled();
  });
});
