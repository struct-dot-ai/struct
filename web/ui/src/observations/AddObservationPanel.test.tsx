import { fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { AddObservationPanel } from './AddObservationPanel';
import { ObservationsContext, type ObservationSource } from './source';

afterEach(() => {
  vi.restoreAllMocks();
});

function openPanel(setup: ReturnType<ObservationSource['useAddSetup']>) {
  const write = vi.spyOn(navigator.clipboard, 'writeText').mockResolvedValue();
  render(
    <ObservationsContext value={{ useAddSetup: () => setup } as ObservationSource}>
      <AddObservationPanel services={['checkout']} code={null} />
    </ObservationsContext>
  );
  fireEvent.click(screen.getByRole('button', { name: 'Add observation' }));
  const panel = screen.getByRole('dialog', { name: 'Add an observation' });
  fireEvent.click(within(panel).getByRole('button', { name: 'Copy the prompt' }));
  fireEvent.click(within(panel).getByRole('button', { name: 'Copy the commands' }));
  return { panel, copied: write.mock.calls.flat() };
}

it('names no server or profile when the host app reports the CLI as connected', () => {
  const { panel, copied } = openPanel('connected');
  expect(copied).toEqual([
    'Add a Struct observation to checkout. I want to see',
    [
      'struct observations guide',
      'struct observations draft --file draft.json --document observations.json',
      'struct observations preview <draft-id> --for 5m',
      'struct observations publish <draft-id>',
    ].join('\n'),
  ]);
  expect(panel).not.toHaveTextContent(/profile|sign in|server/);
});

it('gives an agent and a person this server, a check, and another name when local is taken', () => {
  const server = 'https://struct.example.com';
  const { panel, copied } = openPanel({ server });
  expect(copied).toEqual([
    `Target our Struct server \`${server}\` with CLI 7 and pass \`--profile local\` to every command, including help and guides: without it, the CLI uses Struct Cloud. Verify \`struct --profile local profile show\` reports that server before making changes. If it does not, sign in under another profile name with \`struct login --profile <name> --mode self-hosted --server ${server} --device\` and pass that name instead. Add a Struct observation to checkout. I want to see`,
    [
      'struct --profile local profile show',
      'struct --profile local observations guide',
      'struct --profile local observations draft --file draft.json --document observations.json',
      'struct --profile local observations preview <draft-id> --for 5m',
      'struct --profile local observations publish <draft-id>',
    ].join('\n'),
  ]);
  expect(panel).toHaveTextContent(
    `struct login --profile local --mode self-hosted --server ${server}`
  );
  expect(panel).toHaveTextContent(
    `If profile show does not report ${server}, replace local with another name in every command here, sign-in included.`
  );
});
