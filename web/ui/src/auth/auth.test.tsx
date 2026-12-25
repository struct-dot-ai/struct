import { act, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { AuthLayout, AuthObservabilityShowcase, StructWordmark } from '.';

afterEach(() => {
  vi.restoreAllMocks();
});

describe('struct-web-ui/auth', () => {
  it('draws the wordmark in the text colour, so it follows the light and dark themes', () => {
    render(<StructWordmark className="text-ink h-7" />);
    const mark = screen.getByRole('img', { name: 'Struct' });
    expect(mark).toHaveAttribute('fill', 'currentColor');
    expect(mark).toHaveClass('text-ink', 'h-7');
  });

  it('exports the showcase that the sign-in frame shows beside the form', () => {
    const { container } = render(<AuthObservabilityShowcase />);
    expect(container).toHaveTextContent('Investigate checkout 500s');
    expect(container).toHaveTextContent('checkout.validate');
  });

  it('frames a form with the wordmark, the headline and the showcase', () => {
    render(
      <AuthLayout>
        <form aria-label="Sign in" />
      </AuthLayout>
    );
    expect(screen.getByRole('img', { name: 'Struct' })).toBeInTheDocument();
    expect(screen.getByRole('heading', { name: /Stop waiting on deploys/ })).toBeInTheDocument();
    expect(screen.getByRole('form', { name: 'Sign in' })).toBeInTheDocument();
    expect(document.body).toHaveTextContent('checkout.validate');
  });

  it('plays the showcase once and holds the 10.5 s frame, still hoverable', () => {
    let pending: FrameRequestCallback | null = null;
    vi.spyOn(performance, 'now').mockReturnValue(0);
    const raf = vi.spyOn(window, 'requestAnimationFrame').mockImplementation((callback) => {
      pending = callback;
      return 1;
    });
    vi.spyOn(window, 'cancelAnimationFrame').mockImplementation(() => undefined);
    const advanceTo = (seconds: number) => {
      const callback = pending;
      pending = null;
      act(() => callback?.(seconds * 1000));
    };
    render(<AuthObservabilityShowcase />);

    advanceTo(9);
    const requested = raf.mock.calls.length;
    advanceTo(11.3);
    expect(raf.mock.calls.length).toBe(requested);
    expect(Number(screen.getByTestId('live-marker').dataset.xFraction)).toBeCloseTo(0.475, 3);
    expect(screen.getByTestId('events-dot')).toHaveAttribute('data-pulsing', 'false');

    fireEvent.mouseMove(screen.getByTestId('event-rate-plot'), { clientX: 340 });
    expect(screen.getByTestId('chart-hover-readout').textContent).toMatch(
      /^\d{2}:\d{2}:\d{2} · \d+ events\/s$/
    );
    fireEvent.mouseLeave(screen.getByTestId('event-rate-plot'));
    expect(screen.queryByTestId('chart-hover')).not.toBeInTheDocument();
  });

  it('holds the completed frame when reduced motion is turned on and off again', () => {
    const media = mockMatchMedia({ '(prefers-reduced-motion: reduce)': false });
    const frames = mockAnimationFrames();
    render(<AuthObservabilityShowcase />);
    frames.advanceTo(11);
    const points = screen.getByTestId('event-rate-plot').querySelector('polyline')?.outerHTML;
    const rate = screen.getByTestId('events-rate').textContent;
    const requested = frames.raf.mock.calls.length;

    media.set('(prefers-reduced-motion: reduce)', true);
    media.set('(prefers-reduced-motion: reduce)', false);

    expect(frames.raf.mock.calls.length).toBe(requested);
    expect(Number(screen.getByTestId('live-marker').dataset.xFraction)).toBeCloseTo(0.475, 3);
    expect(screen.getByTestId('events-dot')).toHaveAttribute('data-pulsing', 'false');
    expect(screen.getByTestId('event-rate-plot').querySelector('polyline')?.outerHTML).toBe(points);
    expect(screen.getByTestId('events-rate').textContent).toBe(rate);
  });

  it('shows the 10.5 s frame without animating when mounted with reduced motion', () => {
    const media = mockMatchMedia({ '(prefers-reduced-motion: reduce)': true });
    const frames = mockAnimationFrames();
    render(<AuthObservabilityShowcase />);

    expect(frames.raf).not.toHaveBeenCalled();
    expect(Number(screen.getByTestId('live-marker').dataset.xFraction)).toBeCloseTo(0.475, 3);
    const dot = screen.getByTestId('events-dot');
    expect(dot).toHaveAttribute('data-pulsing', 'false');
    expect(dot).not.toHaveClass('motion-safe:animate-pulse');

    media.set('(prefers-reduced-motion: reduce)', false);
    expect(frames.raf).toHaveBeenCalledTimes(1);
    frames.advanceTo(5);
    expect(screen.getByTestId('events-dot')).toHaveAttribute('data-pulsing', 'true');
    expect(Number(screen.getByTestId('live-marker').dataset.xFraction)).toBeGreaterThan(0.475);
  });

  it('cancels the pending frame when the showcase unmounts', () => {
    mockMatchMedia({ '(prefers-reduced-motion: reduce)': false });
    const frames = mockAnimationFrames();
    const { unmount } = render(<AuthObservabilityShowcase />);
    frames.advanceTo(5);
    const pendingId = frames.raf.mock.results.at(-1)?.value as number;
    unmount();
    expect(frames.caf).toHaveBeenLastCalledWith(pendingId);
  });

  it('cancels the pending frame when the window narrows below 1024 px', () => {
    const media = mockMatchMedia({
      '(prefers-reduced-motion: reduce)': false,
      '(min-width: 1024px)': true,
    });
    const frames = mockAnimationFrames();
    render(
      <AuthLayout>
        <form aria-label="Sign in" />
      </AuthLayout>
    );
    frames.advanceTo(5);
    const pendingId = frames.raf.mock.results.at(-1)?.value as number;

    media.set('(min-width: 1024px)', false);

    expect(screen.queryByTestId('auth-showcase')).not.toBeInTheDocument();
    expect(frames.caf).toHaveBeenLastCalledWith(pendingId);
  });
});

/** A `matchMedia` whose queries' answers the test can change, notifying their listeners. */
function mockMatchMedia(initial: Record<string, boolean>) {
  const matches = new Map(Object.entries(initial));
  const listeners = new Map<string, Set<() => void>>();
  vi.spyOn(window, 'matchMedia').mockImplementation(
    (query) =>
      ({
        media: query,
        get matches() {
          return matches.get(query) ?? false;
        },
        addEventListener: (_type: string, listener: () => void) => {
          if (!listeners.has(query)) {
            listeners.set(query, new Set());
          }
          listeners.get(query)?.add(listener);
        },
        removeEventListener: (_type: string, listener: () => void) => {
          listeners.get(query)?.delete(listener);
        },
      }) as unknown as MediaQueryList
  );
  return {
    set(query: string, value: boolean) {
      matches.set(query, value);
      act(() => listeners.get(query)?.forEach((listener) => listener()));
    },
  };
}

/** Animation frames that run only when the test advances them, from `performance.now()` at 0. */
function mockAnimationFrames() {
  let pending: FrameRequestCallback | null = null;
  let nextId = 0;
  vi.spyOn(performance, 'now').mockReturnValue(0);
  const raf = vi.spyOn(window, 'requestAnimationFrame').mockImplementation((callback) => {
    pending = callback;
    nextId += 1;
    return nextId;
  });
  const caf = vi.spyOn(window, 'cancelAnimationFrame').mockImplementation(() => undefined);
  return {
    raf,
    caf,
    advanceTo(seconds: number) {
      const callback = pending;
      pending = null;
      act(() => callback?.(seconds * 1000));
    },
  };
}
