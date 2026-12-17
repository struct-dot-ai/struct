import { fireEvent, screen, within } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { json, renderSignedIn, stubServer } from '../test/server';
import { ServicesPage } from './ServicesPage';

it('opens the shared CLI setup from an empty list without copying the key or sending a request', async () => {
  const requests = stubServer(({ url }) => {
    if (url === '/api/monitors/') return json(200, { monitors: [] });
    if (url.startsWith('/api/monitors/firings?')) return json(200, { firings: [], hasMore: false });
    if (url === '/api/telemetry/query') return json(200, { ok: true, result: { rows: [] } });
    return json(404, {});
  });
  const write = vi.spyOn(navigator.clipboard, 'writeText').mockResolvedValue();
  renderSignedIn(<ServicesPage />, 'not-for-the-clipboard');
  const setup = await screen.findByRole('button', { name: 'Set up with CLI' });
  const reads = requests.length;
  fireEvent.click(setup);
  const dialog = within(
    await screen.findByRole('dialog', { name: 'Set up telemetry with the Struct CLI' })
  );
  expect(dialog.queryByRole('link')).toBeNull();
  fireEvent.click(dialog.getByRole('button', { name: 'Copy commands' }));
  expect(write).toHaveBeenCalledWith(
    `struct docs list\nstruct login --server ${window.location.origin}\nstruct docs search telemetry\nstruct observations guide`
  );
  fireEvent.click(dialog.getByRole('button', { name: 'Copy prompt' }));
  expect(write).toHaveBeenCalledTimes(2);
  expect(write.mock.calls.flat().join('')).not.toContain('not-for-the-clipboard');
  fireEvent.click(dialog.getByRole('button', { name: 'Done' }));
  expect(screen.queryByRole('dialog')).toBeNull();
  expect(requests).toHaveLength(reads);
  write.mockRestore();
});
