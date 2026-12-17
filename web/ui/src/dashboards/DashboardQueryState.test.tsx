import { render, screen } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { DashboardQueryEmpty, DashboardQueryError } from './DashboardQueryState';

it.each([
  [422, null, 'The server could not validate this query.'],
  [429, 'telemetry_query_rate_limited', 'Try again in 20 seconds.'],
  [503, 'telemetry_query_busy', 'Try again in 20 seconds.'],
  [504, null, 'The query timed out.'],
  [429, 'unknown_code', 'Could not run this query.'],
  [503, null, 'Could not run this query.'],
  [401, 'telemetry_query_rate_limited', 'Could not run this query.'],
  [403, 'telemetry_query_busy', 'Could not run this query.'],
])('uses one query failure state for HTTP %d (%s)', (status, code, detail) => {
  const error = {
    response: {
      status,
      data: {
        detail: code
          ? {
              code,
              message: code === 'unknown_code' ? 'Private diagnostic' : 'Try again in 20 seconds.',
            }
          : 'Private diagnostic',
      },
    },
  };
  render(<DashboardQueryError error={error} onRetry={vi.fn()} />);
  const alert = screen.getByRole('alert');
  expect(alert).toHaveTextContent('Query failed');
  expect(alert).toHaveTextContent(detail);
  expect(alert).not.toHaveTextContent('Private diagnostic');
  expect(alert.querySelector('svg')).toHaveClass('lucide-triangle-alert');
  expect(screen.getByRole('button', { name: 'Try again' })).toBeEnabled();
});

it.each([undefined, 'No fixture samples.'])('shows the shared empty state (%s)', (text) => {
  const { container } = render(<DashboardQueryEmpty text={text} />);
  expect(screen.getByText('No data in this range')).toBeVisible();
  if (text) {
    expect(screen.getByText(text)).toBeVisible();
  }
  expect(container.querySelector('svg')).toHaveClass('lucide-circle-dashed');
  expect(screen.queryByRole('button')).not.toBeInTheDocument();
});
