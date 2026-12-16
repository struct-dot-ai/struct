/**
 * Calls for what lets something into Struct: ingest keys, API keys, the GitHub deploy
 * webhook, and member invitations, role changes and removals. The admin permission covers only these; everything else (including
 * Fix agent secrets and other tools' keys) is normal configuration and uses `callSetup`.
 *
 * Struct accepts them only from a workspace admin whose login carries the admin permission
 * approved on the consent screen (`struct login --admin`), and checks both on every request;
 * the CLI never pre-checks roles. A login without the permission is refused with
 * `admin_login_required`, reported here with exit 4 and the way to fix it. Any other rejected
 * login keeps the usual `auth_required` message (for example the one for an invalid
 * STRUCT_TOKEN), and a member gets the server's `admin_required`.
 */

import { selectedCommand } from '../config/target.js';
import type { AxiosRequestConfig, AxiosResponse } from 'axios';
import { ApiError } from './errors.js';
import { callSetup } from './setup.js';
import type { Credential } from '../auth/credentials.js';
import { CliError, ExitCode } from '../cli/runtime.js';

/**
 * Call a workspace admin operation. `action` names what was refused, for example
 * "key management", in the `admin_login_required` message.
 */
export async function callAdmin<T>(
  operation: (options: AxiosRequestConfig) => Promise<AxiosResponse<T>>,
  credential: Credential,
  action: string
): Promise<T> {
  try {
    return await callSetup(operation, credential);
  } catch (error) {
    if (error instanceof ApiError && error.code === 'admin_login_required') {
      // Struct says this credential lacks the admin permission; logging in again fixes it.
      const fix =
        credential.kind === 'env'
          ? ' STRUCT_TOKEN is set and overrides saved logins: set it to a token from a login ' +
            `with the admin permission, or unset it and run \`${selectedCommand()} login --admin\`.`
          : ` Run \`${selectedCommand()} login --admin\` as a workspace admin, approve it, and try again.`;
      throw new CliError(
        'admin_login_required',
        `Struct refused this login for ${action}: it does not have the admin permission.${fix}`,
        ExitCode.AuthRequired
      );
    }
    throw error;
  }
}
