import { act, fireEvent, render, screen, within } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { DurationHistogram } from './TraceFacets';

const buckets = [
  { lower: 1, upper: 2, count: 3 },
  { lower: 2, upper: 4, count: 5 },
  { lower: 4, upper: 8, count: 2 },
  { lower: 8, upper: 16, count: 1 },
];

/** Draws four bars 100 px wide each, and returns the brush and the bars' plot. */
function draw() {
  const onBrush = vi.fn<(low: number, high: number, inclusive: boolean) => void>();
  render(
    <DurationHistogram
      read={{ loading: false, failure: null, failedAt: 0, data: buckets, onRetry: vi.fn() }}
      onBrush={onBrush}
    />
  );
  const plot = screen.getByTestId('duration-bars');
  plot.getBoundingClientRect = () =>
    ({ left: 0, width: 400, top: 0, height: 80, right: 400, bottom: 80 }) as DOMRect;
  return { onBrush, plot };
}

/** Which bars the drag's preview lights. */
function lit(plot: HTMLElement): boolean[] {
  return within(plot)
    .getAllByRole('button')
    .map((bar) => bar.firstElementChild?.classList.contains('bg-series-0') ?? false);
}

const none = [false, false, false, false];

it('lets only the pointer that pressed move or end the drag, and commits once', () => {
  const { onBrush, plot } = draw();
  fireEvent.pointerDown(plot, { button: 0, clientX: 50, pointerId: 1 });
  fireEvent.pointerMove(plot, { clientX: 250, pointerId: 1 });
  expect(lit(plot)).toEqual([true, true, true, false]);

  // A second finger: its press, move, release and cancel leave the first one's drag alone.
  fireEvent.pointerDown(plot, { button: 0, clientX: 350, pointerId: 2 });
  fireEvent.pointerMove(plot, { clientX: 350, pointerId: 2 });
  expect(lit(plot)).toEqual([true, true, true, false]);
  fireEvent.pointerUp(plot, { clientX: 350, pointerId: 2 });
  fireEvent.pointerCancel(plot, { pointerId: 2 });
  fireEvent.lostPointerCapture(plot, { pointerId: 2 });
  expect(onBrush).not.toHaveBeenCalled();
  expect(lit(plot)).toEqual([true, true, true, false]);

  fireEvent.pointerUp(plot, { clientX: 150, pointerId: 1 });
  expect(onBrush).toHaveBeenCalledTimes(1);
  expect(onBrush).toHaveBeenCalledWith(1, 4, false);
  expect(lit(plot)).toEqual(none);
  fireEvent.pointerUp(plot, { clientX: 150, pointerId: 1 });
  expect(onBrush).toHaveBeenCalledTimes(1);
});

it.each([
  ['the pointer’s cancel', (plot: HTMLElement) => fireEvent.pointerCancel(plot, { pointerId: 1 })],
  ['a lost capture', (plot: HTMLElement) => fireEvent.lostPointerCapture(plot, { pointerId: 1 })],
  ['Escape', () => fireEvent.keyDown(document.body, { key: 'Escape' })],
  ['the window losing focus', () => fireEvent.blur(window)],
])('cancels a drag on %s without filtering, and a new drag still works', (_, cancel) => {
  const { onBrush, plot } = draw();
  fireEvent.pointerDown(plot, { button: 0, clientX: 50, pointerId: 1 });
  fireEvent.pointerMove(plot, { clientX: 350, pointerId: 1 });
  expect(lit(plot)).toEqual([true, true, true, true]);
  cancel(plot);
  expect(lit(plot)).toEqual(none);
  fireEvent.pointerMove(plot, { clientX: 250, pointerId: 1 });
  fireEvent.pointerUp(plot, { clientX: 250, pointerId: 1 });
  expect(lit(plot)).toEqual(none);
  expect(onBrush).not.toHaveBeenCalled();

  // As in a browser, the cancel and the same pointer moving on and lifting in one task, before
  // React draws again: still no filter.
  fireEvent.pointerDown(plot, { button: 0, clientX: 50, pointerId: 1 });
  fireEvent.pointerMove(plot, { clientX: 350, pointerId: 1 });
  act(() => {
    cancel(plot);
    fireEvent.pointerMove(plot, { clientX: 250, pointerId: 1 });
    fireEvent.pointerUp(plot, { clientX: 250, pointerId: 1 });
  });
  expect(lit(plot)).toEqual(none);
  expect(onBrush).not.toHaveBeenCalled();

  fireEvent.pointerDown(plot, { button: 0, clientX: 150, pointerId: 3 });
  fireEvent.pointerUp(plot, { clientX: 250, pointerId: 3 });
  expect(onBrush).toHaveBeenCalledTimes(1);
  expect(onBrush).toHaveBeenCalledWith(2, 8, false);
});

it('takes Escape only while a drag is on, so the page’s own Escape works otherwise', () => {
  const { plot } = draw();
  const page = vi.fn<(event: KeyboardEvent) => void>();
  document.addEventListener('keydown', page);
  try {
    fireEvent.pointerDown(plot, { button: 0, clientX: 50, pointerId: 1 });
    fireEvent.keyDown(document.body, { key: 'Escape' });
    expect(page).not.toHaveBeenCalled();

    const pressed = fireEvent.keyDown(document.body, { key: 'Escape' });
    expect(pressed).toBe(true);
    expect(page).toHaveBeenCalledTimes(1);
    expect(page.mock.calls[0][0].defaultPrevented).toBe(false);
  } finally {
    document.removeEventListener('keydown', page);
  }
});
