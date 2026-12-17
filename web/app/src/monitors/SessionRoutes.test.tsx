import { render, screen } from '@testing-library/react';
import { afterEach, expect, it } from 'vitest';
import { App } from '../App';
import { accountServer, json, signInAs, signOutFromMenu, stubServer } from '../test/server';

afterEach(() => window.history.replaceState(null, '', '/'));

it('keeps the initial link but clears group and search state when the person signs out', async () => {
  const sent = stubServer(
    accountServer(({ url }) =>
      url === '/api/notification-groups/' ? json(200, { groups: [] }) : json(404, {})
    ).handler
  );
  window.history.replaceState(null, '', '/monitors?tab=notifications&q=sample&group=ng_one');
  render(<App />);
  await signInAs();
  expect(await screen.findByLabelText('Search groups')).toHaveValue('sample');
  expect(sent.some(({ url }) => url === '/api/notification-groups/')).toBe(true);
  await signOutFromMenu();
  expect(window.location.pathname).toBe('/monitors');
  expect(window.location.search).toBe('');
  expect(window.history.state).toBeNull();
});
