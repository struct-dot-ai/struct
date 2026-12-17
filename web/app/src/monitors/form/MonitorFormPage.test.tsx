import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { MemoryRouter, Route, Routes, useLocation } from 'react-router-dom';
import { describe, expect, it, vi } from 'vitest';
import { SessionContext } from '../../session';
import { json, ME, stubServer, type SentRequest } from '../../test/server';
import { MonitorFormPage } from './index';

vi.mock('../../services/RangeChart', () => ({ Plot: () => null }));

const template = {
  id: 'llm_error_rate',
  recommendedThreshold: { comparator: 'gt', value: 0.05 },
  recommendedNoDataBehavior: 'ignore',
  recommendedCadenceSeconds: 60,
  recommendedEvaluationWindowSeconds: 300,
  naturalGroupBy: 'gen_ai.provider.name',
  recommendedScopeMode: 'fan_out',
};
const condition = {
  version: 'struct-condition/1',
  kind: 'monitor',
  window: '5m',
  cadence: '1m',
  queries: [{ name: 'A', signal: 'traces', aggregation: 'count()' }],
  detect: { kind: 'threshold', on: 'A', op: '>', value: 2 },
  presentation: { headline: 'Requests reached {value}' },
};
const expansion = {
  condition: {
    ...condition,
    detect: { ...condition.detect, value: 0.05 },
    queries: [{ ...condition.queries[0], groupBy: ['gen_ai.provider.name'] }],
  },
  preset: { id: template.id, version: 2 },
};
const group = {
  id: 'g1',
  name: 'Operations',
  destinations: [],
  monitorCount: 1,
  createdAt: '2026-01-01T00:00:00Z',
  updatedAt: '2026-01-01T00:00:00Z',
};
const direct = { type: 'webhook', config: {}, repeatIntervalSeconds: 5400 };
const monitor = {
  id: 'm1',
  name: 'Requests',
  enabled: true,
  currentState: 'inactive',
  severity: 'critical',
  cadenceSeconds: 60,
  evaluationWindowSeconds: 300,
  sourceType: 'condition',
  sourceConfig: { condition, preset: null },
  notificationGroupIds: [group.id],
  deliveryConfigs: [direct],
  labels: { service: 'catalog' },
  recoveryForSeconds: 300,
};

function answer({ url, init }: SentRequest) {
  const { pathname } = new URL(url, 'https://example.test');
  switch (pathname) {
    case '/api/monitors/':
      return init.method === 'POST'
        ? json(201, { ...monitor, id: 'created' })
        : json(200, { monitors: [monitor, { ...monitor, id: 'm2', name: 'Latency' }] });
    case '/api/monitors/m1':
      return json(200, monitor);
    case '/api/monitors/firings':
      return json(200, { firings: [], hasMore: false });
    case '/api/monitors/templates':
      return json(200, { templates: [template] });
    case '/api/monitors/presets':
      return json(200, {
        presets: [
          { ...expansion.preset, form: null },
          {
            id: 'observation_health',
            version: 2,
            form: {
              ...template,
              id: 'observation_health',
              naturalGroupBy: null,
              recommendedScopeMode: 'across_all',
            },
          },
        ],
      });
    case '/api/notification-groups/':
      return json(200, { groups: [group] });
    case '/api/monitors/presets/expand':
      return json(200, expansion);
    case '/api/monitors/preview':
      return json(200, {
        buckets: [],
        groups: [],
        query: { error: null },
        windowSeconds: 3600,
        summary: { wouldHaveFiredCount: 3, longestFiringSeconds: 60 },
      });
    case '/api/telemetry/sessions/filter-options':
      return json(200, { values: ['example-provider'] });
    default:
      return json(404, {});
  }
}

function Location() {
  return <output>{useLocation().pathname}</output>;
}

function visit(
  path: string,
  respond: (request: SentRequest) => Response | Promise<Response> = answer,
  permission: 'member' | 'configure' | 'admin' = 'admin'
) {
  const sent = stubServer(respond);
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const controller = new AbortController();
  render(
    <SessionContext
      value={{
        csrf: 'sample',
        me: { ...ME, permission },
        signal: controller.signal,
        signOut: vi.fn(),
      }}
    >
      <QueryClientProvider client={client}>
        <MemoryRouter initialEntries={[path]}>
          <Routes>
            <Route path="/monitors/new" element={<MonitorFormPage />} />
            <Route path="/monitors/:monitorId/edit" element={<MonitorFormPage />} />
            <Route path="*" element={<Location />} />
          </Routes>
        </MemoryRouter>
      </QueryClientProvider>
    </SessionContext>
  );
  const writes = () =>
    sent.filter(
      ({ init, url }) =>
        init.method === 'PUT' || (init.method === 'POST' && url === '/api/monitors/')
    );
  return { sent, writes, controller };
}

const button = (name: string | RegExp) => screen.getByRole('button', { name });
function change(field: string, value: string) {
  fireEvent.change(screen.getByLabelText(field), { target: { value } });
}
async function addGroup() {
  fireEvent.keyDown(await screen.findByRole('button', { name: 'Add group' }), { key: 'Enter' });
  fireEvent.click(screen.getByRole('menuitem', { name: group.name }));
}

describe('Monitor form', () => {
  it.each(['member', 'configure'] as const)(
    'shows a monitor read only with %s permission, without the admin-only reads',
    async (permission) => {
      const { sent, writes } = visit('/monitors/m1/edit', answer, permission);
      const why = await screen.findByRole('button', { name: 'Why this cannot be changed here' });
      fireEvent.focus(why);
      expect(
        (await screen.findAllByText('You can see monitors but not change them.')).length
      ).toBeGreaterThan(0);
      expect(screen.queryByRole('button', { name: /^Save/ })).not.toBeInTheDocument();
      expect(screen.getByRole('textbox', { name: 'Name' })).toBeDisabled();
      expect(screen.queryByText('Loading groups')).not.toBeInTheDocument();
      const paths = sent.map(({ url }) => new URL(url, 'https://example.test').pathname);
      expect(paths).toContain('/api/monitors/m1');
      expect(paths).not.toContain('/api/monitors/presets');
      expect(paths).not.toContain('/api/monitors/presets/expand');
      expect(paths).not.toContain('/api/notification-groups/');
      expect(writes()).toHaveLength(0);
    }
  );

  it.each([
    ['member', '/monitors/new'],
    ['configure', '/monitors/new'],
    ['member', '/monitors/new?from=m1'],
  ] as const)('does not start setup reads with %s permission at %s', (permission, path) => {
    const { sent } = visit(path, answer, permission);
    expect(screen.getByText(/Only an admin can set up monitors/)).toBeInTheDocument();
    expect(sent).toHaveLength(0);
  });

  it('expands the preset, previews its condition and saves only after a named group is chosen', async () => {
    const { sent, writes } = visit('/monitors/new');
    expect(await screen.findByRole('button', { name: 'Blank' })).toHaveAttribute(
      'aria-pressed',
      'true'
    );
    expect(button('Observation health')).toBeEnabled();
    expect(screen.getByRole('link', { name: 'SLO' })).toHaveAttribute('href', '/monitors/slos/new');
    fireEvent.click(button('LLM error rate'));
    fireEvent.click(button('Create monitor'));
    expect(
      screen.getByText('Add at least one notification group before creating the monitor')
    ).toBeInTheDocument();
    expect(writes()).toHaveLength(0);
    await addGroup();
    expect(
      await screen.findByText('Would fire 3 times', {}, { timeout: 3000 })
    ).toBeInTheDocument();
    expect(sent.find((r) => r.url === '/api/monitors/presets/expand')?.body).toEqual({
      presetId: template.id,
      params: {},
      groupByKeys: [template.naturalGroupBy],
      threshold: template.recommendedThreshold,
      cadenceSeconds: 60,
      evaluationWindowSeconds: 300,
    });
    expect(sent.find((r) => r.url === '/api/monitors/preview')?.body).toEqual({
      sourceType: 'condition',
      sourceConfig: expansion,
      groupByKeys: [template.naturalGroupBy],
      threshold: template.recommendedThreshold,
      forSeconds: 0,
      backtestWindowDays: 7,
    });
    fireEvent.click(button('Create monitor'));
    expect(await screen.findByText('/monitors/created')).toBeInTheDocument();
    expect(writes()).toHaveLength(1);
    expect(writes()[0].body).toEqual({
      name: 'LLM error rate per provider > 0.05',
      description:
        'Checks LLM error rate per provider over the last 5m, every 1m. Alerts independently per provider when the value is greater than 0.05.',
      severity: 'warning',
      sourceType: 'condition',
      sourceConfig: expansion,
      forSeconds: 0,
      enabled: true,
      labels: {},
      deliveryConfigs: [],
      notificationGroupIds: [group.id],
      noDataBehavior: 'ignore',
      noDataThresholdSeconds: 600,
    });
  });

  it('changes a condition, keeps the draft on refusal and saves without rebuilding its channels', async () => {
    let attempts = 0;
    const { writes } = visit('/monitors/m1/edit', (request) => {
      if (request.init.method === 'PUT' && ++attempts === 1) {
        return json(409, { detail: { code: 'busy', message: 'Try this change again' } });
      }
      return answer(request);
    });
    expect(await screen.findByText(group.name)).toBeInTheDocument();
    expect(await screen.findByText('Would fire 3 times')).toBeInTheDocument();
    change('Name', 'Latency');
    expect(button('Save changes')).toBeDisabled();
    change('Name', 'Request count');
    change('Limit', '');
    fireEvent.click(button('Save changes'));
    expect(screen.getByText('Fill in the limit first')).toBeInTheDocument();
    expect(writes()).toHaveLength(0);
    change('Limit', '8');
    fireEvent.click(button('Save changes'));
    expect(await screen.findByText('Try this change again')).toBeInTheDocument();
    expect(screen.getByLabelText('Limit')).toHaveValue('8');
    fireEvent.click(button('Save changes'));
    expect(await screen.findByText('/monitors/m1')).toBeInTheDocument();
    expect(writes()).toHaveLength(2);
    expect(writes()[1].body).toEqual({
      name: 'Request count',
      description: '',
      severity: 'critical',
      sourceType: 'condition',
      sourceConfig: {
        condition: { ...condition, detect: { ...condition.detect, value: 8 } },
        preset: null,
      },
      noDataBehavior: 'ignore',
      noDataThresholdSeconds: 600,
    });
  });

  it('asks before leaving an edit, and discards to the selected monitor without saving', async () => {
    const { writes } = visit('/monitors/m1/edit');
    await screen.findByLabelText('Name');
    change('Name', 'Renamed');
    fireEvent.click(button('Cancel'));
    const dialog = await screen.findByRole('dialog');
    expect(within(dialog).getByText('Requests to Renamed')).toBeInTheDocument();
    fireEvent.click(button('Keep editing'));
    expect(screen.getByLabelText('Name')).toHaveValue('Renamed');
    fireEvent.click(button('Cancel'));
    fireEvent.click(button('Discard changes'));
    expect(await screen.findByText('/monitors/m1')).toBeInTheDocument();
    expect(writes()).toHaveLength(0);
  });

  it('duplicates the rule and its groups, not its own channels or labels', async () => {
    const { writes } = visit('/monitors/new?from=m1');
    expect(await screen.findByLabelText('Name')).toHaveValue('Requests copy');
    fireEvent.click(button('Create monitor'));
    expect(await screen.findByText('/monitors/created')).toBeInTheDocument();
    expect(writes()[0].body).toMatchObject({
      name: 'Requests copy',
      sourceConfig: monitor.sourceConfig,
      enabled: true,
      recoveryForSeconds: 300,
      notificationGroupIds: [group.id],
      labels: {},
      deliveryConfigs: [],
    });
  });

  it('keeps a template on edit and reads provider suggestions on demand', async () => {
    const { sent, writes } = visit('/monitors/m1/edit', (request) => {
      if (request.url === '/api/monitors/m1' && request.init.method === 'GET') {
        return json(200, {
          ...monitor,
          sourceType: 'template',
          sourceConfig: { template_id: template.id, params: {} },
          threshold: template.recommendedThreshold,
          groupByKeys: [],
        });
      }
      return answer(request);
    });
    fireEvent.click(await screen.findByRole('button', { name: 'all providers' }));
    fireEvent.click(await screen.findByText('example-provider'));
    expect(
      sent.some((r) => r.url === '/api/telemetry/sessions/filter-options?kind=provider&limit=10')
    ).toBe(true);
    change('Limit', '0.2');
    fireEvent.click(button('Save changes'));
    expect(await screen.findByText('/monitors/m1')).toBeInTheDocument();
    expect(writes()[0].body).toMatchObject({
      sourceType: 'template',
      sourceConfig: { template_id: template.id, params: { provider: 'example-provider' } },
      threshold: { comparator: 'gt', value: 0.2 },
      cadenceSeconds: 60,
      evaluationWindowSeconds: 300,
    });
    expect(writes()[0].body).not.toHaveProperty('deliveryConfigs');
    expect(writes()[0].body).not.toHaveProperty('labels');
    expect(sent.some((r) => r.url.startsWith('/api/monitors/presets'))).toBe(false);
  });

  it('asks before closing an open firing and sends unchanged channels exactly as read', async () => {
    const { writes } = visit('/monitors/m1/edit', (request) => {
      if (request.url.startsWith('/api/monitors/firings?')) {
        return json(200, {
          firings: [
            {
              id: 'f1',
              monitorId: monitor.id,
              monitorName: monitor.name,
              state: 'firing',
              startedAt: '2026-01-02T00:00:00Z',
              fingerprint: 'one',
              groupDimensions: { region: 'east' },
            },
          ],
          hasMore: false,
        });
      }
      if (request.url === '/api/monitors/m1' && request.init.method === 'GET') {
        return json(200, { ...monitor, deliveryConfigs: [direct, { type: 'slack', config: {} }] });
      }
      return answer(request);
    });
    expect(await screen.findByText('Open now')).toBeInTheDocument();
    fireEvent.click(button('Remove own slack channel'));
    change('Limit', '4');
    fireEvent.click(button('Save changes'));
    const dialog = await screen.findByRole('dialog');
    expect(within(dialog).getByText(/1 open firing, in east/)).toBeInTheDocument();
    expect(writes()).toHaveLength(0);
    fireEvent.click(button('Save and close 1 firing'));
    expect(await screen.findByText('/monitors/m1')).toBeInTheDocument();
    expect(writes()[0].body).toMatchObject({ deliveryConfigs: [direct] });
  });

  it('blocks a superseded preset expansion on a template copy', async () => {
    const { writes } = visit('/monitors/new?from=m1', (request) => {
      if (request.url === '/api/monitors/m1') {
        return json(200, {
          ...monitor,
          sourceType: 'template',
          sourceConfig: { template_id: template.id, params: {} },
          threshold: template.recommendedThreshold,
          groupByKeys: [template.naturalGroupBy],
        });
      }
      if (
        request.url === '/api/monitors/presets/expand' &&
        (request.body as { threshold: { value: number } }).threshold.value !== 0.05
      ) {
        return json(400, { detail: { code: 'invalid_preset', message: 'Invalid limit' } });
      }
      return answer(request);
    });
    expect(
      await screen.findByText('Would fire 3 times', {}, { timeout: 3000 })
    ).toBeInTheDocument();
    change('Limit', '3');
    fireEvent.click(button('Create monitor'));
    expect(screen.getByText(/Wait for the preset/)).toBeInTheDocument();
    await screen.findByText(/couldn’t be built/);
    fireEvent.click(button('Create monitor'));
    expect(screen.getByText(/Invalid limit/)).toBeInTheDocument();
    expect(writes()).toHaveLength(0);
    change('Limit', '0.05');
    await screen.findByText('Would fire 3 times', {}, { timeout: 3000 });
    fireEvent.click(button('Create monitor'));
    expect(await screen.findByText('/monitors/created')).toBeInTheDocument();
    expect(writes()[0].body).toMatchObject({
      name: 'Requests copy',
      sourceType: 'condition',
      sourceConfig: expansion,
    });
  });

  it('does not show a blank form for a missing monitor', async () => {
    const { writes } = visit('/monitors/absent/edit');
    expect(await screen.findByText('This monitor is not there any more')).toBeInTheDocument();
    expect(screen.queryByLabelText('Name')).not.toBeInTheDocument();
    expect(writes()).toHaveLength(0);
  });

  it('rejects a chart link without a condition document', async () => {
    const { writes } = visit('/monitors/new?condition=bad');
    expect(await screen.findByText('Could not read the chart’s condition')).toBeInTheDocument();
    expect(screen.queryByLabelText('Name')).not.toBeInTheDocument();
    expect(writes()).toHaveLength(0);
  });

  it('saves the chart condition once and ignores a late reply after sign out', async () => {
    let done!: (response: Response) => void;
    const pending = new Promise<Response>((resolve) => {
      done = resolve;
    });
    const params = new URLSearchParams({
      name: 'Chart alert',
      condition: JSON.stringify(condition),
    });
    const { controller, writes } = visit('/monitors/new?' + params, (request) =>
      request.url === '/api/monitors/' && request.init.method === 'POST' ? pending : answer(request)
    );
    expect(await screen.findByLabelText('Name')).toHaveValue('Chart alert');
    await addGroup();
    fireEvent.click(button('Create monitor'));
    await waitFor(() => expect(writes()).toHaveLength(1));
    expect(writes()[0].body).toMatchObject({
      sourceType: 'condition',
      sourceConfig: { condition, preset: null },
    });
    expect(screen.getByLabelText('Name')).toBeDisabled();
    controller.abort();
    await act(async () => done(json(201, { ...monitor, id: 'created' })));
    expect(writes()[0].init.signal?.aborted).toBe(true);
    expect(screen.queryByText('/monitors/created')).not.toBeInTheDocument();
  });
});
