import { fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it } from 'vitest';
import { App } from '../App';
import { json, ME, stubServer } from '../test/server';

afterEach(() => window.history.replaceState(null, '', '/'));

it('keeps the initial link but clears group and search state when the key signs out', async () => {
  const sent = stubServer(({ url }) => {
    if (url === '/api/me') return json(200, ME);
    if (url === '/api/notification-groups/') return json(200, { groups: [] });
    return json(404, {});
  });
  window.history.replaceState(null, '', '/monitors?tab=notifications&q=sample&group=ng_one');
  render(<App />);
  fireEvent.change(screen.getByLabelText('Key'), { target: { value: 'synthetic' } });
  fireEvent.click(screen.getByRole('button', { name: 'Sign in' }));
  expect(await screen.findByLabelText('Search groups')).toHaveValue('sample');
  expect(sent.some(({ url }) => url === '/api/notification-groups/')).toBe(true);
  fireEvent.click(screen.getByRole('button', { name: 'Sign out' }));
  expect(window.location.pathname).toBe('/monitors');
  expect(window.location.search).toBe('');
  expect(window.history.state).toBeNull();
});
