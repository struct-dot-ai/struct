import { expect, it } from 'vitest';
import { changeActor } from './changeActor';

it.each([
  [{ kind: 'person', channel: 'web', userId: 'u1' }, 'Workspace member via web', 'u1'],
  [{ kind: 'person', channel: 'cli', userId: 'u1' }, 'Workspace member via CLI', 'u1'],
  [{ kind: 'person', channel: 'unknown', userId: 'u1' }, 'Workspace member', 'u1'],
  [
    { kind: 'mcp_client', channel: 'mcp', userId: 'u1', clientName: ' Editor ' },
    'Workspace member via MCP (Editor)',
    'u1',
  ],
  [{ kind: 'workspace_key', channel: 'api' }, 'Workspace key via API', undefined],
  [{ kind: 'api_key', channel: 'api' }, 'API key', undefined],
  [{ kind: 'legacy_credential', channel: 'unknown' }, 'Credential', undefined],
  [{ kind: 'struct_staff', channel: 'admin' }, 'Struct staff via admin', undefined],
])('shows %o as %s', (actor, text, nameId) => {
  const shown = changeActor(actor);
  expect(`${shown?.label}${shown?.suffix ?? ''}`).toBe(text);
  expect(shown?.nameId ?? undefined).toBe(nameId);
  expect(Boolean(shown?.agent)).toBe(false);
});

it('marks Struct agent, and shows no actor for none or a kind it does not know', () => {
  expect(changeActor({ kind: 'struct_agent', channel: 'agent' })).toMatchObject({
    label: 'Struct agent',
    suffix: ' via agent',
    agent: true,
  });
  expect(changeActor(null)).toBeNull();
  expect(changeActor(undefined)).toBeNull();
  expect(changeActor({ kind: 'constructor', channel: 'web' })).toBeNull();
});
