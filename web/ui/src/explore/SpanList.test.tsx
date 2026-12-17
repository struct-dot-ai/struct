import { fireEvent, render, screen, within } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { listBox, SpanList } from './SpanList';

const rows = [
  {
    id: 'r1',
    fields: {
      timestamp: '2026-12-13T21:41:44.239036Z',
      'service.name': 'checkout',
      'span.name': 'GET /cart',
      kind: 'server',
      status: 'error',
      duration: 205.25,
      trace_id: 't1',
      span_id: 's1',
    },
  },
  {
    id: 'r2',
    fields: {
      timestamp: '2026-12-13T21:40:00.000001Z',
      'service.name': 'checkout',
      'span.name': '',
      kind: 'server',
      status: 'unset',
      duration: 0,
      trace_id: 't2',
      span_id: 's2',
    },
  },
];

describe('SpanList', () => {
  it('only reads without onOpen: no button, pressed state or pointer, and an unnamed span says so to a screen reader', () => {
    render(
      <div className={listBox}>
        <SpanList rows={rows} />
      </div>
    );
    const table = screen.getByRole('table', { name: 'Spans' });
    expect(within(table).queryByRole('button')).toBeNull();
    expect(table.querySelector('[aria-pressed], [data-row], .cursor-pointer')).toBeNull();
    const [, first, second] = within(table).getAllByRole('row');
    expect(within(first).getAllByRole('cell')[0]).toHaveTextContent('Dec 13 21:41:44.239Z');
    expect(within(first).getByText('GET /cart')).toBeInTheDocument();
    expect(within(first).getByText('205.25 ms')).toBeInTheDocument();
    expect(within(first).getByText('error')).toHaveClass('text-status');
    expect(within(second).getByText('Unnamed span')).toHaveClass('sr-only');
    expect(within(second).getByText('0 ms')).toBeInTheDocument();
  });

  it('opens a row from its button or any cell with onOpen, and marks the open one', () => {
    const onOpen = vi.fn();
    render(<SpanList rows={rows} openKey="r2" onOpen={onOpen} />);
    const buttons = screen.getAllByRole('button');
    expect(
      buttons.map((button) => [
        button.dataset.row,
        button.getAttribute('aria-pressed'),
        button.getAttribute('aria-label'),
      ])
    ).toEqual([
      ['r1', 'false', 'GET /cart, checkout'],
      ['r2', 'true', 'Unnamed span, checkout'],
    ]);
    fireEvent.click(screen.getByText('205.25 ms'));
    expect(onOpen).toHaveBeenCalledWith(rows[0]);
    expect(buttons[0]).toHaveFocus();
  });
});
