import { fireEvent, render, screen } from '@testing-library/react';
import { MemoryRouter } from 'react-router-dom';
import { describe, expect, it, vi } from 'vitest';
import { createInstantStore } from './hover-instant';
import { firingBands, placeMarks, type TimeMark } from './time-marks';
import { TimeOverlay, type TimeOverlayProps } from './TimeOverlay';
import { MIN_ZOOM_MS, selectionSpan } from './useTimeBrush';

const start = Date.parse('2026-12-08T10:00:00Z');
const end = Date.parse('2026-12-08T11:00:00Z');
const bounds = { left: 40, top: 10, width: 400, height: 100 };

function Chart({ name, ...props }: Omit<TimeOverlayProps, 'bounds' | 'domain'> & { name: string }) {
  return (
    <div data-testid={name} className="relative">
      <button type="button" data-testid={`${name}:point`}>
        point
      </button>
      <TimeOverlay bounds={bounds} domain={[start, end]} {...props} />
    </div>
  );
}

/** The overlay's box on screen, as the plot's. */
function plot(name: string) {
  const overlay = screen.getByTestId(name).querySelector<HTMLElement>('[data-time-overlay]');
  if (!overlay) {
    throw new Error(`no overlay on ${name}`);
  }
  vi.spyOn(overlay, 'getBoundingClientRect').mockReturnValue(new DOMRect(40, 10, 400, 100));
  return overlay;
}
const pointer = (share: number) => ({
  pointerId: 1,
  isPrimary: true,
  button: 0,
  clientX: 40 + 400 * share,
  clientY: 50,
});
const readout = (name: string) =>
  screen.getByTestId(name).querySelector('[data-hover-readout]')?.textContent ?? null;

describe('a time chart overlay', () => {
  it('draws one hover instant on every chart, each with its own values, and clears it on leave', () => {
    const hover = createInstantStore();
    render(
      <MemoryRouter>
        <Chart
          name="a"
          hover={hover}
          source="a"
          readout={(at) => [
            { key: 'a', title: 'requests', value: String((at - start) / 60_000), color: '#111' },
          ]}
        />
        <Chart
          name="b"
          hover={hover}
          source="b"
          readout={() => [{ key: 'b', title: 'errors', value: '2', color: '#222' }]}
        />
      </MemoryRouter>
    );
    fireEvent.pointerMove(plot('a'), pointer(0.5));
    expect(readout('a')).toBe('10:30 UTCrequests30');
    expect(readout('b')).toBe('10:30 UTCerrors2');
    fireEvent.pointerLeave(screen.getByTestId('a'));
    expect(readout('a')).toBeNull();
    expect(readout('b')).toBeNull();
  });

  it('turns a drag across the plot into one window, and leaves a click a click', () => {
    const onZoom = vi.fn();
    const clicked = vi.fn();
    render(
      <MemoryRouter>
        <Chart name="a" hover={createInstantStore()} source="a" onZoom={onZoom} />
      </MemoryRouter>
    );
    const surface = plot('a');
    const point = screen.getByTestId('a:point');
    point.addEventListener('click', clicked);
    // A press that does not move is a click on the chart.
    fireEvent.pointerDown(surface, pointer(0.25));
    fireEvent.pointerUp(surface, pointer(0.25));
    fireEvent.click(point);
    expect(onZoom).not.toHaveBeenCalled();
    expect(clicked).toHaveBeenCalledTimes(1);
    // A drag shows its band, and on release zooms once; the click it ends with is swallowed.
    fireEvent.pointerDown(surface, pointer(0.25));
    fireEvent.pointerMove(surface, pointer(0.75));
    expect(screen.getByTestId('a').querySelector('[data-zoom-band]')).not.toBeNull();
    fireEvent.pointerUp(surface, pointer(0.75));
    fireEvent.click(point);
    expect(onZoom).toHaveBeenCalledTimes(1);
    expect(onZoom).toHaveBeenCalledWith({
      from: Date.parse('2026-12-08T10:15:00Z'),
      to: Date.parse('2026-12-08T10:45:00Z'),
    });
    expect(clicked).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId('a').querySelector('[data-zoom-band]')).toBeNull();
    // Escape drops a drag.
    fireEvent.pointerDown(surface, pointer(0.1));
    fireEvent.pointerMove(surface, pointer(0.4));
    fireEvent.keyDown(window, { key: 'Escape' });
    fireEvent.pointerUp(surface, pointer(0.4));
    expect(onZoom).toHaveBeenCalledTimes(1);
  });

  it('marks deploys and firings in the window, links a firing to its page, and a press on a mark starts no drag', () => {
    const marks: TimeMark[] = [
      {
        key: 'd',
        kind: 'deploy',
        at: start + 20 * 60_000,
        name: 'acme/api 1a2b3c4 to production',
        when: 'Deployed Dec 8, 10:20 UTC',
      },
      {
        key: 'f',
        kind: 'firing',
        at: start + 40 * 60_000,
        end: null,
        name: 'Error rate',
        when: 'Firing since Dec 8, 10:40 UTC',
        href: '/monitors/m1',
      },
      { key: 'old', kind: 'deploy', at: start - 60_000, name: 'before', when: 'earlier' },
    ];
    const onZoom = vi.fn();
    render(
      <MemoryRouter>
        <Chart name="a" hover={createInstantStore()} source="a" marks={marks} onZoom={onZoom} />
      </MemoryRouter>
    );
    const deploy = screen.getByRole('button', {
      name: 'acme/api 1a2b3c4 to production, Deployed Dec 8, 10:20 UTC',
    });
    expect(
      screen.getByRole('link', { name: 'Error rate, Firing since Dec 8, 10:40 UTC' })
    ).toHaveAttribute('href', '/monitors/m1');
    expect(screen.queryByRole('button', { name: /before/ })).toBeNull();
    plot('a');
    fireEvent.pointerDown(deploy, pointer(1 / 3));
    fireEvent.pointerMove(deploy, pointer(0.8));
    fireEvent.pointerUp(deploy, pointer(0.8));
    expect(onZoom).not.toHaveBeenCalled();
  });
});

describe('the zoom window and where marks fall', () => {
  it('zooms to at least a minute, on whole seconds', () => {
    expect(selectionSpan([start, end], { from: 0.5, to: 0.5 })).toEqual({
      from: start + 30 * 60_000 - MIN_ZOOM_MS / 2,
      to: start + 30 * 60_000 + MIN_ZOOM_MS / 2,
    });
    expect(selectionSpan([start, end], { from: 0.75, to: 0.25 })).toEqual({
      from: start + 15 * 60_000,
      to: start + 45 * 60_000,
    });
  });

  it('places marks on the plot, a firing to its end or the edge, and stacks handles that meet', () => {
    const at = (minutes: number) => start + minutes * 60_000;
    const placed = placeMarks(
      [
        { key: 'f1', kind: 'firing', at: at(30), end: at(45), name: '', when: '' },
        { key: 'f2', kind: 'firing', at: at(30), end: null, name: '', when: '' },
        { key: 'early', kind: 'firing', at: at(-10), end: at(6), name: '', when: '' },
        { key: 'gone', kind: 'firing', at: at(-20), end: at(-5), name: '', when: '' },
      ],
      [start, end],
      600
    );
    expect(
      placed.map(({ key, left, width, row, before }) => [key, left, width, row, before])
    ).toEqual([
      ['early', 0, 60, 0, true],
      ['f1', 300, 150, 0, false],
      ['f2', 300, 300, 1, false],
    ]);
    // Overlapping firings make one band.
    expect(firingBands(placed)).toEqual([
      { left: 0, width: 60 },
      { left: 300, width: 300 },
    ]);
  });
});
