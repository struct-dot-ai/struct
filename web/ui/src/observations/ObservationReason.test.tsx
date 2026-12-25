import { render, screen } from '@testing-library/react';
import { expect, it } from 'vitest';
import { ObservationReason } from './ObservationReason';

it('shows the full SDK explanation and codes alongside reports without details', () => {
  const detail = 'This is a built-in C function. Watch the calling Python function instead.';
  const report = { streamId: 'one', conditionKey: 'target', reason: 'Cannot watch this function.' };
  render(
    <ObservationReason
      text={{ reason: 'Unhealthy.', todo: '' }}
      reports={[
        { ...report, code: 'unsupported', detailCode: 'builtin', detail },
        { ...report, streamId: 'two', reason: 'No match.' },
      ]}
    />
  );

  expect(screen.getByText(detail)).toBeInTheDocument();
  expect(screen.getByText('unsupported')).toBeInTheDocument();
  expect(screen.getByText('builtin')).toBeInTheDocument();
  expect(screen.getByText('No match.')).toBeInTheDocument();
});
