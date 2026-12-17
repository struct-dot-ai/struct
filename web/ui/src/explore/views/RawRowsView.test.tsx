import { fireEvent, render, screen } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { queryTelemetry } from '../test/source';
import { RawRowsView } from './RawRowsView';

it('reports row selection and closing without reading', () => {
  const onRowSelect = vi.fn();
  const row = { id: 'r1', fields: { body: 'hello', 'service.name': 'checkout' } };
  render(<RawRowsView rows={[row]} isLogs projection={null} onRowSelect={onRowSelect} />);
  fireEvent.click(screen.getByRole('button', { name: 'Open log 1' }));
  expect(onRowSelect).toHaveBeenLastCalledWith(row);
  expect(screen.getByRole('complementary', { name: 'Log details' })).toHaveTextContent('checkout');
  fireEvent.click(screen.getByRole('button', { name: 'Close log details' }));
  expect(onRowSelect).toHaveBeenLastCalledWith(null);
  expect(vi.mocked(queryTelemetry)).not.toHaveBeenCalled();
});
