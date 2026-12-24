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
  expect(dialog.getByRole('link', { name: 'Quickstart docs' })).toHaveAttribute(
    'href',
    'https://docs.struct.ai/self-hosting/quick-start'
  );
  fireEvent.click(dialog.getByRole('button', { name: 'Copy commands' }));
  expect(write).toHaveBeenCalledWith(
    [
      'npm install -g @struct-ai/cli@7',
      `struct login --profile local --mode self-hosted --server ${window.location.origin} --device`,
      'struct --profile local profile show',
      'struct --profile local docs list',
      'struct --profile local observations guide',
    ].join('\n')
  );
  fireEvent.click(dialog.getByRole('button', { name: 'Copy prompt' }));
  expect(write).toHaveBeenCalledTimes(2);
  expect(write).toHaveBeenLastCalledWith(
    expect.stringContaining('with CLI 7 (`npm install -g @struct-ai/cli@7`)')
  );
  expect(write.mock.calls.flat().join('')).not.toContain('not-for-the-clipboard');
  fireEvent.click(dialog.getByRole('button', { name: 'Done' }));
  expect(screen.queryByRole('dialog')).toBeNull();
  expect(requests).toHaveLength(reads);
  write.mockRestore();
});
