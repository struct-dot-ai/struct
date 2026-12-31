import type { ChangeActor } from './source';

/** Who changed an Observation, as the API's History answers. */
export type ObservationActor = {
  kind: string;
  channel: string;
  userId?: string | null;
  clientName?: string | null;
};

const actorKinds = new Map([
  ['person', 'Workspace member'],
  ['mcp_client', 'Workspace member'],
  ['workspace_key', 'Workspace key'],
  ['struct_agent', 'Struct agent'],
  ['struct_staff', 'Struct staff'],
  ['legacy_credential', 'Credential'],
]);

const channels = new Map([
  ['web', 'web'],
  ['cli', 'CLI'],
  ['api', 'API'],
  ['mcp', 'MCP'],
  ['agent', 'agent'],
  ['admin', 'admin'],
]);

/**
 * An actor as History and Added by show it: what kind it is, the person to name in its place, and
 * how and with which client the change was made. An API key has no channel to tell apart. A kind
 * these pages don't know shows as no actor.
 */
export function changeActor(actor: ObservationActor | null | undefined): ChangeActor | null {
  if (actor?.kind === 'api_key') return { label: 'API key' };
  const label = actor && actorKinds.get(actor.kind);
  if (!label) return null;
  const channel = channels.get(actor.channel);
  const client = actor.clientName?.trim();
  return {
    label,
    nameId: actor.userId,
    suffix: `${channel ? ` via ${channel}` : ''}${client ? ` (${client})` : ''}`,
    agent: actor.kind === 'struct_agent',
  };
}
