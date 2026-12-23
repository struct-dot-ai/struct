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
});
