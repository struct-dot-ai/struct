import { fireEvent, screen, within } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { json, renderSignedIn, stubServer } from '../test/server';
import { ServicesPage } from './ServicesPage';

it('opens the shared CLI setup from an empty list without copying the key or sending a request', async () => {
  const requests = stubServer(({ url }) => {
    if (url === '/api/monitors/') return json(200, { monitors: [] });
    if (url.startsWith('/api/monitors/firings?')) return json(200, { firings: [], hasMore: false });
    if (url.startsWith('/api/telemetry/services')) {
      return json(200, { since: '2026-12-22T09:00:00Z', services: [], truncated: false });
    }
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
  expect(screen.getByRole('dialog')).toHaveTextContent(
    'If the CLI reports a conflict, local is taken. Use another name in every command, sign-in included.'
  );
  const cli = `struct --profile local --mode self-hosted --server ${window.location.origin}`;
  fireEvent.click(dialog.getByRole('button', { name: 'Copy commands' }));
  expect(write).toHaveBeenCalledWith(
    [
      'npm install -g @struct-ai/cli@7',
      `${cli} login --device`,
      `${cli} docs list`,
      `${cli} observations guide`,
    ].join('\n')
  );
  fireEvent.click(dialog.getByRole('button', { name: 'Copy prompt' }));
  expect(write).toHaveBeenCalledTimes(2);
  const prompt = String(write.mock.lastCall?.[0]);
  expect(prompt).toContain(
    `with CLI 7 (\`npm install -g @struct-ai/cli@7\`). Start every Struct command, including sign-in (\`login --device\`), help and guides, with \`${cli}\`: without it, the CLI uses Struct Cloud. If the CLI reports a conflict, \`local\` is taken: use another name in every command.`
  );
  expect(prompt.replaceAll(cli, '')).not.toContain('struct ');
  expect(write.mock.calls.flat().join('')).not.toContain('not-for-the-clipboard');
  fireEvent.click(dialog.getByRole('button', { name: 'Done' }));
  expect(screen.queryByRole('dialog')).toBeNull();
  expect(requests).toHaveLength(reads);
  write.mockRestore();
});
