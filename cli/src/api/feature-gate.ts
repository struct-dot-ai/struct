/**
 * Feature-gated setup calls.
 *
 * Routes behind a workspace feature answer 404 "Not found" when the feature is off,
 * the same as a URL that does not exist. A bare 404 becomes the feature's own error
 * code once `GET /api/me` confirms the feature is off, so agents get a clear reason.
 */

import type { AxiosRequestConfig, AxiosResponse } from 'axios';
import { ApiError } from './errors.js';
import { callSetup } from './setup.js';
import { getMe, type MeResponse } from './struct-api.js';
import type { Credential } from '../auth/credentials.js';
import { CliError } from '../cli/runtime.js';

export interface FeatureGate {
  /** Whether `GET /api/me` shows the feature off; false when it cannot tell. */
  isOff: (me: MeResponse) => boolean;
  /** The stable error code when the feature is off. */
  code: string;
  message: string;
}

/** A feature gated by one of the workspace's flags (`GET /api/me` `featureFlags`). */
export function flagGate(flag: string, code: string, message: string): FeatureGate {
  return {
    isOff: (me) => Array.isArray(me.featureFlags) && !(me.featureFlags as string[]).includes(flag),
    code,
    message,
  };
}

async function featureOff(credential: Credential, gate: FeatureGate): Promise<boolean> {
  try {
    return gate.isOff(await getMe(credential));
  } catch {
    return false;
  }
}

/** `callSetup`, plus the 404 refinement: "Not found" while the feature is off becomes `gate.code`. */
export async function callGated<T>(
  operation: (options: AxiosRequestConfig) => Promise<AxiosResponse<T>>,
  credential: Credential,
  gate: FeatureGate
): Promise<T> {
  try {
    return await callSetup(operation, credential);
  } catch (error) {
    if (
      error instanceof ApiError &&
      error.status === 404 &&
      error.detail === 'Not found' &&
      (await featureOff(credential, gate))
    ) {
      throw new CliError(gate.code, gate.message);
    }
    throw error;
  }
}
