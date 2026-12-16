/**
 * API access for Auto Monitors and deploy commands.
 *
 * Auto Monitors routes answer 404 "Not found" when the workspace does not have
 * the feature. That 404 becomes `feature_not_enabled` once `GET /api/me`
 * confirms the flag is off, so agents get a clear reason instead of a bare 404.
 *
 * A command resolves its credential once (`setupCredential`) and passes it to
 * every call, so a workspace switch in another terminal mid-command (for
 * example while `disable` waits for confirmation) can never send a later
 * write to a different workspace. Refresh stays per workspace and takes the
 * profile lock only while renewing, never across a prompt.
 */

import type { AxiosRequestConfig, AxiosResponse } from 'axios';
import { callGated, flagGate } from './feature-gate.js';
import { type Credential, resolveCredential } from '../auth/credentials.js';

const AUTO_MONITORS_GATE = flagGate(
  'managed_monitors',
  'feature_not_enabled',
  'Auto Monitors is not enabled for this workspace. Contact Struct to turn it on.'
);

/** The one credential a setup command uses for all of its calls. */
export function setupCredential(): Promise<Credential> {
  return resolveCredential();
}

/**
 * The shared setup call (`callSetup`), plus the Auto Monitors 404 refinement:
 * a bare "Not found" while the feature flag is off becomes `feature_not_enabled`.
 */
export function callSetupApi<T>(
  operation: (options: AxiosRequestConfig) => Promise<AxiosResponse<T>>,
  credential: Credential
): Promise<T> {
  return callGated(operation, credential, AUTO_MONITORS_GATE);
}
