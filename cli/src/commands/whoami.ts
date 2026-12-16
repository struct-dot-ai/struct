/**
 * `struct whoami`: the user, workspace and role behind the current credential.
 */

import chalk from 'chalk';
import { activationFields, activationFromMe, activationMessage } from '../api/activation.js';
import { getCurrentTenant, getMe } from '../api/struct-api.js';
import { resolveCredential } from '../auth/credentials.js';
import { info, isJsonOutput, result } from '../cli/runtime.js';
import { currentOrigin, formatWorkspace } from '../config/profiles.js';

export async function whoamiCommand(): Promise<void> {
  const credential = await resolveCredential();
  if (credential.kind === 'env' && credential.token.startsWith('sk-')) {
    const workspace = await getCurrentTenant(credential);
    const server = currentOrigin();
    result(
      { server, source: 'STRUCT_TOKEN', workspace },
      `Connected to ${server} with a workspace API key (STRUCT_TOKEN)\nWorkspace: ${formatWorkspace(workspace)}`
    );
    return;
  }
  const me = await getMe(credential);
  const source = credential.kind === 'env' ? 'STRUCT_TOKEN' : 'saved_login';
  const activation = activationFromMe(me.activation);
  const who = me.user.email ?? me.user.name ?? me.user.id;
  const workspace = me.workspace ? formatWorkspace(me.workspace) : 'none';
  result(
    {
      server: currentOrigin(),
      source,
      user: me.user,
      workspace: me.workspace,
      role: me.role,
      permission: me.permission,
      ...activationFields(activation),
    },
    [
      `Logged in to ${currentOrigin()} as ${who}${source === 'STRUCT_TOKEN' ? ' (STRUCT_TOKEN)' : ''}`,
      `Workspace: ${workspace}`,
      `Role: ${me.role ?? 'none'}`,
    ].join('\n')
  );
  const message = activation && activationMessage(activation);
  if (message && !isJsonOutput()) {
    info(chalk.yellow(`\n${message}`));
  }
}
