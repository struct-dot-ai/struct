import { render, screen } from '@testing-library/react';
import { describe, expect, it } from 'vitest';
import { Sparkline, StateMark } from './parts';

describe('service parts', () => {
  it('marks a state with its word and how long', () => {
    render(<StateMark state="recovering" note="4 min" />);
    expect(screen.getByText('Recovering')).toHaveClass('font-medium');
    expect(screen.getByText('4 min')).toBeInTheDocument();
  });

  it('draws a series across the range, joining over empty steps', () => {
    render(
      <Sparkline
        label="api error rate"
        from={0}
        to={100}
        status
        points={[
          { at: 0, value: 1 },
          { at: 50, value: null },
          { at: 100, value: 3 },
        ]}
      />
    );
    const path = screen.getByRole('img', { name: 'api error rate' }).querySelector('path');
    expect(
      path
        ?.getAttribute('d')
        ?.trim()
        .split(/(?=[ML])/)
    ).toHaveLength(2);
    expect(path).toHaveClass('stroke-status');
  });

  it('draws nothing when no step has a value', () => {
    render(<Sparkline label="quiet" from={0} to={1} points={[{ at: 0, value: null }]} />);
    expect(screen.getByRole('img', { name: 'quiet' }).querySelector('path')).toBeNull();
  });
});
