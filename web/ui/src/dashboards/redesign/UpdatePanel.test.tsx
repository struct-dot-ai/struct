import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { render, screen } from '@testing-library/react';
import { MemoryRouter } from 'react-router-dom';
import { describe, expect, it, vi } from 'vitest';
import type { ExploreDocument } from '../../telemetry/explore-document';
import { DashboardContext, type DashboardSource } from '../source';
import { TOP_LEFT_OUT } from './editor-explore';
import { UpdatePanel } from './ExploreDashboardActions';

const source: DashboardSource = {
  scope: { orgId: 'workspace', sessionId: 'session' },
  read: vi.fn(),
  userId: 'user-1',
  isWorkspaceAdmin: false,
  sloPages: false,
  Plot: () => null,
};

const ranked = {
  version: 'struct-condition/1',
  kind: 'query',
  result: 'time_series',
  range: { last: '1h' },
  step: '1m',
  queries: [
    {
      name: 'A',
      signal: 'metrics',
      metric: { metric: 'http.server.requests', time: 'rate', space: 'sum' },
      groupBy: ['http.route'],
      top: { limit: 5, by: 'max', other: true },
    },
  ],
} as unknown as ExploreDocument;

function show(ran: ExploreDocument) {
  return render(
    <QueryClientProvider client={new QueryClient()}>
      <MemoryRouter>
        <DashboardContext.Provider value={source}>
          <UpdatePanel
            ran={ran}
            target={{ dashboardId: 'd-1', panel: { id: 'p-1', query: 'requests' } }}
            panel={{ id: 'p-1', query: 'requests' }}
          />
        </DashboardContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  );
}

describe('UpdatePanel', () => {
  it('says beside Update panel that the dashboard leaves Top out, before it is pressed', () => {
    show(ranked);
    const update = screen.getByRole('button', { name: 'Update panel' });
    expect(update).toBeEnabled();
    expect(update).toHaveAccessibleDescription(TOP_LEFT_OUT);
    expect(screen.getByText(TOP_LEFT_OUT)).toBeVisible();
    expect(source.read).not.toHaveBeenCalled();
  });

  it('says nothing about Top for a query without it', () => {
    const plain = {
      ...ranked,
      queries: [{ name: 'A', signal: 'logs', aggregation: 'count()' }],
    } as unknown as ExploreDocument;
    show(plain);
    expect(screen.getByRole('button', { name: 'Update panel' })).not.toHaveAccessibleDescription();
    expect(screen.queryByText(TOP_LEFT_OUT)).toBeNull();
  });
});
