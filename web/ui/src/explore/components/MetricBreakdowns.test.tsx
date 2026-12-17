import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { parseExploreDocument, type ExploreDocument } from '../../telemetry/explore-document';
import { readMetrics } from '../../telemetry/explore-metrics';
import { MetricBreakdowns } from './MetricBreakdowns';
import {
  type ApiAnswer,
  HttpError,
  HttpHeaders,
  pageRead,
  queryTelemetry,
  readMetricLabels,
  type TelemetryQueryAnswer as TelemetryQueryResponse,
  TestPlot,
  WithExplore,
} from '../test/source';

const query = vi.mocked(queryTelemetry);
const labelsRead = vi.mocked(readMetricLabels);
const at = '2026-11-28T10:59:00Z';
const evalTime = '2026-11-28T11:00:00.654321Z';

const read = readMetrics(
  parseExploreDocument(
    JSON.stringify({
      version: 'struct-condition/1',
      kind: 'query',
      range: { last: '1h' },
      result: 'time_series',
      step: '1m',
      queries: [
        {
          name: 'A',
          signal: 'metrics',
          metric: { metric: 'http.server.requests', time: 'rate', space: 'sum' },
        },
      ],
    })
  )
);
if (!read) {
  throw new Error('The test document is a metrics query the builder shows.');
}
const model = read;

function respond<T>(data: T): ApiAnswer<T> {
  return {
    data,
    status: 200,
    statusText: 'OK',
    headers: {},
    config: { headers: new HttpHeaders() },
  };
}

function busy(seconds: number) {
  const config = { headers: new HttpHeaders() };
  return new HttpError('HTTP failure', undefined, config, undefined, {
    status: 503,
    statusText: '',
    headers: { 'retry-after': String(seconds) },
    data: { detail: 'Telemetry is busy' },
    config,
  });
}

/** The label a breakdown read groups by: its query's only group, with Top at 5. */
function breakdownLabel(call: unknown[]) {
  const [read] = (call[0] as { document: ExploreDocument }).document.queries as Array<{
    groupBy?: string[];
  }>;
  return read.groupBy?.[0];
}

function panel(label: string) {
  return within(screen.getByRole('heading', { name: `by ${label}` }).closest('li') as HTMLElement);
}

/** Each breakdown read waits to be answered, or refused, by the test. */
const held: Array<{ label: string; settle: (error?: Error) => void }> = [];
let active = 0;
let peak = 0;

async function settle(label: string, error?: Error) {
  const index = held.findIndex((read) => read.label === label);
  const [read] = held.splice(index, 1);
  await act(async () => {
    read.settle(error);
    await Promise.resolve();
  });
}

beforeEach(() => {
  held.length = 0;
  active = 0;
  peak = 0;
  labelsRead.mockReset();
  labelsRead.mockResolvedValue(
    respond({
      metric: 'http.server.requests',
      labels: ['method', 'status', 'zone', 'region', 'pod', 'host'].map((name, index) => ({
        name,
        distinctValues: index + 2,
      })),
    })
  );
  query.mockReset();
  query.mockImplementation((params) => {
    const label = breakdownLabel([params]) ?? '';
    active += 1;
    peak = Math.max(peak, active);
    return new Promise<ApiAnswer<TelemetryQueryResponse>>((resolve, reject) =>
      held.push({
        label,
        settle: (error) => {
          active -= 1;
          if (error) {
            reject(error);
          } else {
            resolve(
              respond({
                ok: true,
                errors: [],
                result: { points: [{ bucket: at, group: `${label}=a`, values: { A: 2 } }] },
                evalTime,
              } as TelemetryQueryResponse)
            );
          }
        },
      })
    );
  });
});

afterEach(() => {
  vi.restoreAllMocks();
});

describe('a refused breakdown', () => {
  it('holds the queue by itself while the page’s hold has not reached it: nothing starts before its delay ends', async () => {
    // The page's hold stays 0 throughout, as in the render before it lands: only the queue's own
    // hold (`panelRefusal`) keeps the queued panels from starting.
    render(
      <QueryClientProvider client={new QueryClient()}>
        <WithExplore Plot={TestPlot}>
          <MetricBreakdowns
            model={model}
            runId={1}
            evalTime={evalTime}
            catalog={{}}
            readWorkspace={pageRead}
            instanceId="explore"
            onGroup={vi.fn()}
            busy={false}
            active
            holdIn={0}
          />
        </WithExplore>
      </QueryClientProvider>
    );
    await waitFor(() => expect(query).toHaveBeenCalledTimes(3));
    expect(query.mock.calls.map(breakdownLabel)).toEqual(['method', 'status', 'zone']);

    await settle('method', busy(30));
    expect(
      await panel('method').findByRole('button', { name: /^Try again in \d+s$/i })
    ).toBeDisabled();
    // A busy server: a shorter range wouldn't help, so the panel doesn't suggest one.
    expect(panel('method').getByText(/Telemetry is busy/)).toBeVisible();
    expect(panel('method').queryByText(/shorter range/)).toBeNull();
    await settle('status');
    expect(await panel('status').findByRole('img')).toBeVisible();
    // Two of three slots are free, and no queued panel starts in the delay.
    expect(panel('region').getByText(/^Loading in \d+ s…$/)).toBeVisible();
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 50));
    });
    expect(query).toHaveBeenCalledTimes(3);

    const start = Date.now();
    const clock = vi.spyOn(Date, 'now').mockReturnValue(start + 31_000);
    // After the delay the queue starts again, never more than 3 at a time.
    await waitFor(() => expect(query).toHaveBeenCalledTimes(5), { timeout: 3_000 });
    expect(query.mock.calls.slice(3).map(breakdownLabel)).toEqual(['region', 'pod']);
    await settle('zone');
    await waitFor(() => expect(query).toHaveBeenCalledTimes(6));
    expect(breakdownLabel(query.mock.calls[5])).toBe('host');
    while (held.length) {
      await settle(held[0].label);
    }
    expect(peak).toBe(3);
    // The refused panel reads again only on its own Try again.
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 50));
    });
    expect(query).toHaveBeenCalledTimes(6);
    fireEvent.click(panel('method').getByRole('button', { name: /^Try again$/i }));
    await waitFor(() => expect(query).toHaveBeenCalledTimes(7));
    expect(breakdownLabel(query.mock.calls[6])).toBe('method');
    clock.mockRestore();
  });
});
