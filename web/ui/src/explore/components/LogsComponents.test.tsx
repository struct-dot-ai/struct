import { useState } from 'react';
import { act, fireEvent, render, screen, waitFor, within, cleanup } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import type { TraceSpan } from '../../telemetry/explore-results';
import { queryTelemetry } from '../test/source';
import { ExploreFailureNotice } from './ExploreFailureNotice';
import { TraceSection, type DetailRead } from './LogDetailPanel';
import { FacetsPanel } from './TraceFacets';

afterEach(() => {
  expect(vi.mocked(queryTelemetry)).not.toHaveBeenCalled();
  vi.useRealTimers();
});

const spans: TraceSpan[] = [
  {
    id: 'span-1',
    parent: '',
    name: 'POST /pay',
    service: 'api',
    start: '2026-11-28T10:05:00.000000Z',
    duration: 1200,
    status: 'ok',
  },
  {
    id: 'span-2',
    parent: 'span-1',
    name: 'charge',
    service: 'checkout',
    start: '2026-11-28T10:05:00.100000Z',
    duration: 5,
    status: 'error',
  },
];
const idle = <T,>(data: T): DetailRead<T> => ({ loading: false, failure: null, failedAt: 0, data });

const traceSection = (data: TraceSpan[], spanId?: string) => (
  <TraceSection trace={idle({ spans: data })} spanId={spanId} onRetry={vi.fn()} />
);

it('draws a trace as a waterfall on a time axis with the log span highlighted and errors marked', () => {
  render(traceSection(spans, 'span-2'));
  const waterfall = screen.getByRole('group', { name: 'Trace waterfall' });
  const [root, child] = within(waterfall).getAllByRole('button');
  expect(root).toHaveAccessibleName(
    'POST /pay, api, starts at +0 µs, duration 1.2 s, status ok, on the critical path'
  );
  expect(root).not.toHaveAttribute('aria-current');
  expect(child).toHaveAccessibleName(
    'charge, checkout, starts at +100 ms, duration 5 ms, status error, on the critical path'
  );
  expect(child).toHaveAttribute('aria-current', 'true');
  expect(child).toHaveTextContent('error');
  expect(screen.getByRole('button', { name: 'Waterfall' })).toHaveAttribute('aria-pressed', 'true');
  expect(screen.getByText('2 spans over 1.2 s')).toBeVisible();
});

it('marks the critical path in the waterfall and flame graph by default, and hides it on request', () => {
  const read = vi.mocked(queryTelemetry);
  read.mockClear();
  render(
    traceSection([
      ...spans,
      {
        id: 'span-3',
        parent: 'span-1',
        name: 'audit',
        service: 'api',
        start: '2026-11-28T10:05:00.101000Z',
        duration: 2,
        status: 'ok',
      },
    ])
  );
  const critical = (group: string) =>
    within(screen.getByRole('group', { name: group }))
      .getAllByRole('button')
      .filter((button) => button.dataset.critical === 'true')
      .map((button) => button.dataset.span);
  // The critical path is switched from its entry in the legend.
  const switchPath = () => screen.getByRole('button', { name: 'Critical path' });
  expect(switchPath()).toHaveAttribute('aria-pressed', 'true');
  expect(critical('Trace waterfall')).toEqual(['span-1', 'span-2']);
  expect(switchPath()).toBeVisible();
  fireEvent.click(screen.getByRole('button', { name: 'Flame graph' }));
  expect(critical('Trace flame graph')).toEqual(['span-1', 'span-2']);
  fireEvent.click(switchPath());
  expect(critical('Trace flame graph')).toEqual([]);
  expect(switchPath()).toHaveAttribute('aria-pressed', 'false');
  fireEvent.click(switchPath());
  expect(critical('Trace flame graph')).toEqual(['span-1', 'span-2']);
  expect(read).not.toHaveBeenCalled();
});

it('shows a selected span’s extra detail on click, not when the arrow keys move', () => {
  render(
    <TraceSection
      trace={idle({ spans })}
      onRetry={vi.fn()}
      selectedDetail={(span) => <p>Detail of {span.id}</p>}
    />
  );
  const [root, child] = within(screen.getByRole('group', { name: 'Trace waterfall' })).getAllByRole(
    'button'
  );
  fireEvent.keyDown(root, { key: 'ArrowDown' });
  expect(child).toHaveFocus();
  expect(screen.queryByText(/Detail of/)).not.toBeInTheDocument();
  fireEvent.click(child);
  expect(screen.getByText('Detail of span-2')).toBeVisible();
});

it('switches between waterfall and flame graph without reading, keeping the span highlighted', () => {
  render(traceSection(spans, 'span-2'));
  fireEvent.click(screen.getByRole('button', { name: /^charge,/ }));
  fireEvent.click(screen.getByRole('button', { name: 'Flame graph' }));
  expect(screen.getByRole('button', { name: 'Flame graph' })).toHaveAttribute(
    'aria-pressed',
    'true'
  );
  expect(screen.queryByRole('group', { name: 'Trace waterfall' })).not.toBeInTheDocument();
  const flame = screen.getByRole('group', { name: 'Trace flame graph' });
  const block = within(flame).getByRole('button', { name: /^charge,/ });
  expect(block).toHaveAttribute('aria-current', 'true');
  expect(block).toHaveAttribute('aria-pressed', 'true');
  expect(screen.getByRole('region', { name: 'Selected span' })).toHaveTextContent('span-2');
  fireEvent.click(screen.getByRole('button', { name: 'Waterfall' }));
  expect(
    within(screen.getByRole('group', { name: 'Trace waterfall' })).getByRole('button', {
      name: /^charge,/,
    })
  ).toHaveAttribute('aria-current', 'true');
});

it('scrolls the highlighted span into view inside the trace', () => {
  const many: TraceSpan[] = Array.from({ length: 100 }, (_, index) => ({
    id: `span-${index}`,
    parent: index ? 'span-0' : '',
    name: `op ${index}`,
    service: 'svc',
    start: '2026-11-28T10:05:00.000000Z',
    duration: 1,
    status: 'ok',
  }));
  const rect = vi
    .spyOn(HTMLElement.prototype, 'getBoundingClientRect')
    .mockImplementation(function (this: HTMLElement) {
      const top = Number(this.dataset.span?.slice('span-'.length) ?? 0) * 17;
      return { top, bottom: top + 17, left: 0, right: 0, width: 0, height: 17 } as DOMRect;
    });
  try {
    render(traceSection(many, 'span-80'));
    expect(screen.getByRole('group', { name: 'Trace waterfall' }).scrollTop).toBe(80 * 17);
  } finally {
    rect.mockRestore();
  }
});

it.each([
  ['no start', { start: '' }],
  ['a missing duration', { duration: Number.NaN }],
  ['a negative duration', { duration: -1 }],
])('explains a trace with %s instead of drawing it, with no retry', (_, change) => {
  render(traceSection([{ ...spans[0], ...change }], 'span-1'));
  expect(screen.getByRole('alert')).toHaveTextContent(
    'This trace can’t be drawn because a span has no valid start time or duration.'
  );
  expect(screen.queryByRole('group', { name: 'Trace waterfall' })).not.toBeInTheDocument();
  expect(screen.queryByRole('button', { name: /Try Again/ })).not.toBeInTheDocument();
});

it('draws a span with a zero duration', () => {
  render(traceSection([{ ...spans[0], duration: 0 }], 'span-1'));
  expect(
    within(screen.getByRole('group', { name: 'Trace waterfall' })).getByRole('button', {
      name: /^POST \/pay, api, starts at \+0 µs, duration 0 µs/,
    })
  ).toHaveAttribute('aria-current', 'true');
});

const chain = (length: number, step: number): TraceSpan[] =>
  Array.from({ length }, (_, index) => ({
    id: `span-${index}`,
    parent: index ? `span-${index - 1}` : '',
    name: `op ${index}`,
    service: 'svc',
    start: new Date(Date.UTC(2026, 10, 28, 10) + index * step).toISOString(),
    duration: (length - index) * step,
    status: 'ok',
  }));

it('pins a highlighted span on the flame graph’s full-width axis and moves into the graph by keyboard', () => {
  render(traceSection(chain(400, 1), 'span-300'));
  fireEvent.click(screen.getByRole('button', { name: 'Flame graph' }));
  const pinned = screen.getByRole('region', { name: 'This log’s span' });
  const block = within(pinned).getByRole('button', { name: /^op 300,/ });
  expect(block).toHaveAttribute('aria-current', 'true');
  expect(block.style.left).toBe('75%');
  expect(block.style.width).toBe('25%');
  block.focus();
  fireEvent.keyDown(block, { key: 'ArrowDown' });
  expect(
    within(screen.getByRole('group', { name: 'Trace flame graph' })).getByRole('button', {
      name: /^op 0,/,
    })
  ).toHaveFocus();
});

it('recenters the highlighted span when switching views changes the row height', () => {
  let factor = 17;
  let box: HTMLElement | null = null;
  const rect = vi
    .spyOn(HTMLElement.prototype, 'getBoundingClientRect')
    .mockImplementation(function (this: HTMLElement) {
      const index = this.dataset.span?.slice('span-'.length);
      const top = index === undefined ? 0 : Number(index) * factor - (box?.scrollTop ?? 0);
      return { top, bottom: top, left: 0, right: 0, width: 0, height: 0 } as DOMRect;
    });
  try {
    render(traceSection(chain(150, 1), 'span-100'));
    box = screen.getByRole('group', { name: 'Trace waterfall' });
    expect(box.scrollTop).toBe(100 * 17);
    factor = 21;
    fireEvent.click(screen.getByRole('button', { name: 'Flame graph' }));
    box = screen.getByRole('group', { name: 'Trace flame graph' });
    expect(box.scrollTop).toBe(100 * 21);
  } finally {
    rect.mockRestore();
  }
});

async function sized(run: () => Promise<void>) {
  const height = vi.spyOn(HTMLElement.prototype, 'offsetHeight', 'get').mockReturnValue(384);
  const width = vi.spyOn(HTMLElement.prototype, 'offsetWidth', 'get').mockReturnValue(400);
  try {
    await run();
  } finally {
    height.mockRestore();
    width.mockRestore();
  }
}

it('keeps zero-duration and subpixel flame spans painted without widening them', async () => {
  await sized(async () => {
    const [root, child] = chain(2, 500);
    render(traceSection([root, { ...child, duration: 1 }, { ...child, id: 'zero', duration: 0 }]));
    fireEvent.click(screen.getByRole('button', { name: 'Flame graph' }));
    const graph = await screen.findByRole('group', { name: 'Trace flame graph' });
    expect(graph.querySelector('[data-span="span-0"]')).toHaveClass('bg-clip-padding');
    for (const [id, width] of [
      ['span-1', '0.1%'],
      ['zero', '0%'],
    ]) {
      const block = graph.querySelector<HTMLElement>(`[data-span="${id}"]`);
      expect(block?.style.width).toBe(width);
      expect(block).toHaveClass('min-w-px');
      expect(block).not.toHaveClass('bg-clip-padding');
    }
  });
});

it('keeps a highlighted span inside a merged flame run rendered after focus and selection move', async () => {
  const serial: TraceSpan[] = [
    { ...chain(1, 1)[0], id: 'root', name: 'root', duration: 5000 },
    ...Array.from({ length: 5000 }, (_, index) => ({
      id: `c${index}`,
      parent: 'root',
      name: `child ${index}`,
      service: 'svc',
      start: new Date(Date.UTC(2026, 10, 28, 10) + index).toISOString(),
      duration: 1,
      status: 'ok',
    })),
  ];
  await sized(async () => {
    render(traceSection(serial, 'c450'));
    fireEvent.click(screen.getByRole('button', { name: 'Show all 5001 spans' }));
    fireEvent.click(screen.getByRole('button', { name: 'Flame graph' }));
    const flame = screen.getByRole('group', { name: 'Trace flame graph' });
    const root = within(flame).getByRole('button', { name: /^root,/ });
    root.focus();
    fireEvent.keyDown(root, { key: 'End' });
    const last = await within(flame).findByRole('button', { name: /^child 4999,/ });
    await waitFor(() => expect(last).toHaveFocus());
    fireEvent.click(last);
    expect(last).toHaveAttribute('aria-pressed', 'true');
    const highlighted = within(flame).getByRole('button', { name: /^child 450,/ });
    expect(highlighted).toHaveAttribute('aria-current', 'true');
    expect(highlighted.style.left).toBe('9%');
    expect(highlighted.style.width).toBe('0.02%');
    expect(within(flame).getAllByRole('button').length).toBeLessThan(100);
  });
});

it('keeps an expanded highlighted span mounted and the selection while focus moves away and views switch', async () => {
  await sized(async () => {
    render(traceSection(chain(1000, 1), 'span-100'));
    fireEvent.click(screen.getByRole('button', { name: 'Show all 1000 spans' }));
    fireEvent.click(screen.getByRole('button', { name: 'Flame graph' }));
    const view = (name: string) => screen.getByRole('group', { name });
    const start = within(view('Trace flame graph')).getByRole('button', { name: /^op 100,/ });
    start.focus();
    fireEvent.keyDown(start, { key: 'End' });
    const last = await within(view('Trace flame graph')).findByRole('button', {
      name: /^op 999,/,
    });
    await waitFor(() => expect(last).toHaveFocus());
    fireEvent.click(last);
    expect(
      within(view('Trace flame graph')).getByRole('button', { name: /^op 100,/ })
    ).toHaveAttribute('aria-current', 'true');
    for (const [mode, name] of [
      ['Waterfall', 'Trace waterfall'],
      ['Flame graph', 'Trace flame graph'],
    ]) {
      fireEvent.click(screen.getByRole('button', { name: mode }));
      expect(within(view(name)).getByRole('button', { name: /^op 100,/ })).toHaveAttribute(
        'aria-current',
        'true'
      );
      expect(within(view(name)).getByRole('button', { name: /^op 999,/ })).toHaveAttribute(
        'aria-pressed',
        'true'
      );
    }
    expect(screen.getByRole('region', { name: 'Selected span' })).toHaveTextContent('span-999');
  });
});

it('respaces an expanded trace when switching between waterfall and flame graph', () => {
  const bounds = vi.spyOn(HTMLElement.prototype, 'offsetHeight', 'get').mockReturnValue(384);
  const width = vi.spyOn(HTMLElement.prototype, 'offsetWidth', 'get').mockReturnValue(400);
  try {
    render(traceSection(chain(1000, 1)));
    fireEvent.click(screen.getByRole('button', { name: 'Show all 1000 spans' }));
    const offset = (name: string, label: RegExp) =>
      within(screen.getByRole('group', { name }))
        .getByRole('button', { name: label })
        .closest<HTMLElement>('[style*="translateY"]')?.style.transform;
    expect(offset('Trace waterfall', /^op 2,/)).toBe('translateY(34px)');
    fireEvent.click(screen.getByRole('button', { name: 'Flame graph' }));
    expect(offset('Trace flame graph', /^op 2,/)).toBe('translateY(42px)');
    fireEvent.click(screen.getByRole('button', { name: 'Waterfall' }));
    expect(offset('Trace waterfall', /^op 2,/)).toBe('translateY(34px)');
  } finally {
    bounds.mockRestore();
    width.mockRestore();
  }
});

it('counts down before a failed read can retry, from the failure rather than the mount', () => {
  vi.useFakeTimers();
  const onRetry = vi.fn();
  const failedAt = Date.now();
  const notice = (
    <ExploreFailureNotice
      failure={{ messages: ['Too many queries.', 'Too many queries.'], retryIn: 2 }}
      failedAt={failedAt}
      onRetry={onRetry}
      subject="Services"
    />
  );
  const { unmount } = render(notice);
  act(() => {
    vi.advanceTimersByTime(1000);
  });
  unmount();
  render(notice);
  expect(screen.getByRole('button', { name: 'Try Again in 1s' })).toBeDisabled();
  cleanup();
  vi.setSystemTime(failedAt);
  render(notice);
  expect(screen.getByRole('alert')).toHaveTextContent('Services Too many queries.');
  expect(screen.getByRole('button', { name: 'Try Again in 2s' })).toBeDisabled();
  act(() => {
    vi.advanceTimersByTime(1000);
  });
  expect(screen.getByRole('button', { name: 'Try Again in 1s' })).toBeDisabled();
  act(() => {
    vi.advanceTimersByTime(1000);
  });
  fireEvent.click(screen.getByRole('button', { name: 'Try Again' }));
  expect(onRetry).toHaveBeenCalledTimes(1);
});

it('draws the first 200 spans of a large trace and pins a highlighted span not drawn yet', () => {
  const many: TraceSpan[] = Array.from({ length: 150_000 }, (_, index) => ({
    id: `span-${index}`,
    parent: index ? 'span-0' : '',
    name: `op ${index}`,
    service: 'svc',
    start: '2026-11-28T10:05:00.000000Z',
    duration: index === 149_999 ? 5000 : 1,
    status: 'ok',
  }));
  render(traceSection(many, 'span-450'));
  const waterfall = screen.getByRole('group', { name: 'Trace waterfall' });
  expect(within(waterfall).getAllByRole('button')).toHaveLength(200);
  const pinned = screen.getByRole('region', { name: 'This log’s span' });
  expect(within(pinned).getByText(/span 451/)).toBeVisible();
  expect(within(pinned).getByRole('button', { name: /^op 450,/ })).toHaveAttribute(
    'aria-current',
    'true'
  );
  const bounds = vi.spyOn(HTMLElement.prototype, 'offsetHeight', 'get').mockReturnValue(384);
  try {
    fireEvent.click(screen.getByRole('button', { name: 'Show all 150000 spans' }));
    expect(screen.queryByRole('region', { name: 'This log’s span' })).not.toBeInTheDocument();
    const expanded = screen.getByRole('group', { name: 'Trace waterfall' });
    expect(within(expanded).getAllByRole('button').length).toBeLessThan(100);
    expect(within(expanded).getByRole('button', { name: /^op 450,/ })).toHaveAttribute(
      'aria-current',
      'true'
    );
  } finally {
    bounds.mockRestore();
  }
});

function CappedFacets() {
  const [added, setAdded] = useState(Array.from({ length: 94 }, (_, i) => `attributes.f${i}`));
  return (
    <FacetsPanel
      read={{ loading: false, failure: null, failedAt: 0, data: null, onRetry: vi.fn() }}
      addedFields={added}
      fieldsPending={false}
      onAddField={(field) => setAdded((prior) => [...prior, field])}
      onRemoveField={(field) => setAdded((prior) => prior.filter((f) => f !== field))}
    />
  );
}

it('stops adding facet fields at the read cap and keeps the typed name', () => {
  render(<CappedFacets />);
  const input = screen.getByRole('textbox', { name: 'Add a field' });
  fireEvent.change(input, { target: { value: 'attributes.extra' } });
  fireEvent.submit(input);
  expect(screen.getByRole('button', { name: 'Add facet' })).toBeDisabled();
  expect(input).toHaveValue('attributes.extra');
  expect(
    screen.getByText('Facets read at most 100 fields. Remove one to add another.')
  ).toBeInTheDocument();
  expect(screen.queryByRole('button', { name: 'Remove facet attributes.extra' })).toBeNull();
  fireEvent.click(screen.getByRole('button', { name: 'Remove facet attributes.f0' }));
  fireEvent.click(screen.getByRole('button', { name: 'Add facet' }));
  expect(screen.getByRole('button', { name: 'Remove facet attributes.extra' })).toBeInTheDocument();
  expect(input).toHaveValue('');
});
