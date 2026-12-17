import { fireEvent, render, screen, within } from '@testing-library/react';
import { MemoryRouter } from 'react-router-dom';
import { describe, expect, it, vi } from 'vitest';
import type { TableRow } from './documents';
import type { ServiceMonitor } from './health';
import { arrangeRows, attentionNames, serviceRows, trafficLine } from './rows';
import { ServicesOverview } from './ServicesOverview';

const firing: ServiceMonitor = {
  id: 'mon_1',
  name: 'Checkout errors',
  state: 'firing',
  note: '38 min',
};

function table(...rows: Array<[name: string, values: TableRow['values']]>): TableRow[] {
  return rows.map(([name, values]) => ({ group: { 'service.name': name }, values }));
}

function renderOverview({
  inventory = [] as string[],
  traffic = [] as TableRow[],
  monitors = new Map<string, ServiceMonitor[]>(),
  linkFor = (name: string) => `/services/${encodeURIComponent(name)}` as string | undefined,
  sparkError = false,
  onRetrySparks = vi.fn(),
  trafficTruncated = false,
  inventoryTruncated = false,
} = {}) {
  const { attention, healthy } = arrangeRows(serviceRows(inventory, traffic, monitors), '');
  return render(
    <MemoryRouter>
      <ServicesOverview
        attention={attention}
        healthy={healthy}
        linkFor={linkFor ? (name) => linkFor(name) ?? '' : undefined}
        chartFor={(row) => <div data-testid={`chart-${row.name}`} />}
        sparkError={sparkError}
        onRetrySparks={onRetrySparks}
        trafficTruncated={trafficTruncated}
        inventoryTruncated={inventoryTruncated}
      />
    </MemoryRouter>
  );
}

describe('service rows', () => {
  it('lists every service that sent spans, had traffic or that a monitor targets', () => {
    const rows = serviceRows(
      ['orders-api', 'quiet-api'],
      table(['orders-api', { requests: 12.5, error_rate: 0.4, p95: 81 }], ['', { requests: 1 }]),
      new Map([['checkout-api', [firing]]])
    );
    expect(rows.map((row) => [row.name, row.state])).toEqual([
      ['orders-api', 'ok'],
      ['quiet-api', 'ok'],
      ['checkout-api', 'firing'],
    ]);
    expect(attentionNames(rows)).toEqual(['checkout-api']);
    expect(rows[0].traffic).toEqual({ requests: 12.5, errorRate: 0.4, p95: 81 });
    expect(rows[1].traffic).toBeUndefined();
  });

  it('keeps what a search matches: attention worst first, healthy busiest first', () => {
    const rows = serviceRows(
      ['b-api', 'a-api'],
      table(['b-api', { requests: 1 }], ['a-api', { requests: 9 }], ['web', { requests: 99 }]),
      new Map([
        ['x-api', [{ ...firing, state: 'nodata' }]],
        ['y-api', [firing]],
      ])
    );
    const arranged = arrangeRows(rows, ' API ');
    expect(arranged.attention.map((row) => row.name)).toEqual(['y-api', 'x-api']);
    expect(arranged.healthy.map((row) => row.name)).toEqual(['a-api', 'b-api']);
    expect(arranged.shown).toHaveLength(4);
  });

  it('prints a tile’s traffic on one line, a dash for what is missing', () => {
    expect(trafficLine({ requests: 412, errorRate: 0.42, p95: 84 })).toBe('412 /s · 0.42% · 84 ms');
    expect(trafficLine(undefined)).toBe('– · – · –');
  });
});

describe('ServicesOverview', () => {
  it('shows the services that need attention as tiles and the healthy ones in a table', () => {
    renderOverview({
      inventory: ['orders-api', 'quiet-api'],
      traffic: table(
        ['orders-api', { requests: 12.5, error_rate: 0.4, p95: 81 }],
        ['checkout-api', { requests: 3, error_rate: 2.7, p95: 640 }]
      ),
      monitors: new Map([['checkout-api', [firing]]]),
    });

    const attention = screen.getByRole('region', { name: 'Needs attention' });
    const tile = within(attention).getByRole('article', { name: 'checkout-api' });
    expect(within(tile).getByRole('link', { name: 'checkout-api' })).toHaveAttribute(
      'href',
      '/services/checkout-api'
    );
    expect(within(tile).getByText('Firing')).toBeInTheDocument();
    expect(within(tile).getByText('38 min')).toBeInTheDocument();
    expect(within(tile).getByText('Checkout errors')).toBeInTheDocument();
    expect(within(tile).getByText('3.0 /s · 2.7% · 640 ms')).toBeInTheDocument();
    expect(within(tile).getByTestId('chart-checkout-api')).toBeInTheDocument();

    const healthy = screen.getByRole('region', { name: 'Healthy' });
    expect(
      within(healthy)
        .getAllByRole('columnheader')
        .map((cell) => cell.textContent)
    ).toEqual(['Service', 'Requests', 'Errors', 'p95']);
    const rows = within(healthy).getAllByRole('row').slice(1);
    expect(rows.map((row) => within(row).getByRole('link').textContent)).toEqual([
      'orders-api',
      'quiet-api',
    ]);
    expect(within(rows[0]).getByText('0.40')).toBeInTheDocument();
    expect(within(rows[1]).getAllByText('–')).toHaveLength(3);
  });

  it('opens a Healthy row’s service from each of its cells, with no link stretched over the row', () => {
    renderOverview({ inventory: ['orders-api', 'quiet-api'] });
    const rows = within(screen.getByRole('region', { name: 'Healthy' }))
      .getAllByRole('row')
      .slice(1);
    for (const [index, name] of ['orders-api', 'quiet-api'].entries()) {
      for (const cell of within(rows[index]).getAllByRole('cell')) {
        expect(cell).toHaveClass('relative');
        expect(cell.querySelector('a')).toHaveAttribute('href', `/services/${name}`);
      }
      expect(rows[index]).not.toHaveClass('relative');
      expect(within(rows[index]).getAllByRole('link')).toHaveLength(1);
    }
  });

  it('shows names as text when the app has no page for a service', () => {
    render(
      <MemoryRouter>
        <ServicesOverview
          {...arrangeRows(
            serviceRows(['orders-api'], [], new Map([['checkout-api', [firing]]])),
            ''
          )}
          chartFor={() => null}
          sparkError={false}
          onRetrySparks={vi.fn()}
          trafficTruncated={false}
          inventoryTruncated={false}
        />
      </MemoryRouter>
    );
    expect(screen.queryAllByRole('link')).toHaveLength(0);
    expect(screen.getByRole('article', { name: 'checkout-api' })).toHaveTextContent('checkout-api');
    expect(screen.getByRole('cell', { name: 'orders-api' })).toBeInTheDocument();
  });

  it('offers Try again on a failed error-rate tile', () => {
    const onRetrySparks = vi.fn();
    renderOverview({
      monitors: new Map([['checkout-api', [firing]]]),
      sparkError: true,
      onRetrySparks,
    });
    const tile = screen.getByRole('article', { name: 'checkout-api' });
    expect(within(tile).getByText('Could not read the error rate')).toBeInTheDocument();
    expect(within(tile).queryByTestId('chart-checkout-api')).not.toBeInTheDocument();
    fireEvent.click(within(tile).getByRole('button', { name: 'Try again' }));
    expect(onRetrySparks).toHaveBeenCalledTimes(1);
  });

  it('says when a read stopped at its 1,000 rows', () => {
    renderOverview({ inventory: ['orders-api'], trafficTruncated: true, inventoryTruncated: true });
    expect(
      screen.getByText(
        'Requests, errors and p95 are shown for the 1,000 busiest services in this range.'
      )
    ).toBeInTheDocument();
    expect(
      screen.getByText('Showing the 1,000 services with the most spans in the last 7 days.')
    ).toBeInTheDocument();
  });
});
