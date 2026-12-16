/**
 * Workspace settings (Settings → Workspace in the web app).
 *
 * `struct settings connections-access get|set`: the "Restrict connections to admins" policy.
 * `get` reads the policy and what it means for this login from `GET /api/me`
 * (`connectionsAccess`), so the CLI never works out a permission itself. `set` changes it
 * with `PUT /api/settings/connections/access-policy`; the server allows only workspace admins
 * and records the change.
 */

import { setConnectionAccessPolicySettingsConnectionsAccessPolicyPut } from '../generated/cloud.js';
import { callSetup } from '../api/setup.js';
import { getMe } from '../api/struct-api.js';
import { toCliError } from '../api/errors.js';
import { resolveCredential } from '../auth/credentials.js';
import { CliError, info, result } from '../cli/runtime.js';

export const ADMINS_ONLY_VALUES = ['true', 'false'] as const;

export interface ConnectionsAccessSetOptions {
  adminsOnly: (typeof ADMINS_ONLY_VALUES)[number];
}

const describe = (restricted: boolean) =>
  restricted
    ? 'Only workspace admins can add, change or remove connections.'
    : 'Every member can add, change or remove connections.';

export async function connectionsAccessGetCommand(): Promise<void> {
  const credential = await resolveCredential();
  let me;
  try {
    me = await getMe(credential);
  } catch (error) {
    throw toCliError(error);
  }
  const access = me.connectionsAccess;
  if (!access) {
    throw new CliError('no_workspace', 'This login is not acting in a workspace.');
  }
  result(
    {
      restrictedToAdmins: access.restrictedToAdmins,
      canManage: access.canManage,
      role: me.role ?? null,
      permission: me.permission,
    },
    [
      `Restrict connections to admins: ${access.restrictedToAdmins ? 'on' : 'off'}`,
      describe(access.restrictedToAdmins),
      `Workspace policy: connection management ${access.canManage ? 'allowed' : 'denied'} (role: ${me.role ?? 'none'}).`,
    ].join('\n')
  );
}

export async function connectionsAccessSetCommand(
  options: ConnectionsAccessSetOptions
): Promise<void> {
  const credential = await resolveCredential();
  const restrict = options.adminsOnly === 'true';
  const policy = await callSetup(
    (request) =>
      setConnectionAccessPolicySettingsConnectionsAccessPolicyPut(
        { restrictConnectionsToAdmins: restrict },
        request
      ),
    credential
  );
  const restricted = policy.restrictConnectionsToAdmins === true;
  result(
    { restrictedToAdmins: restricted },
    `Restrict connections to admins: ${restricted ? 'on' : 'off'}`
  );
  info(describe(restricted));
}
