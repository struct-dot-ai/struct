/**
 * The claim token `struct init` keeps for a workspace nobody has claimed yet: one 0600 file per
 * server in the profile’s `pending-claims/`. `struct init` writes and removes it; the API error
 * mapping reads it to tell whether `struct init` would resume a refused workspace.
 */

import crypto from 'crypto';
import path from 'path';
import { configDir, readJsonFile } from './files.js';
import { checkBinding, currentOrigin } from './profiles.js';
import { LOCAL_CONFIG } from '../constants.js';

export interface PendingClaim {
  version: 1;
  serverOrigin: string;
  workspace: { id: string; name: string };
  claimToken: string;
  /** The temporary key, kept so a resume can save it again if its login was never saved. */
  accessToken: string;
  accessTokenExpires: string;
  activeUntil: string;
  deleteAfter: string;
  createdAt: number;
}

export function pendingPath(origin = currentOrigin()): string {
  const key = crypto.createHash('sha256').update(origin).digest('hex').slice(0, 32);
  return path.join(configDir(), LOCAL_CONFIG.PENDING_CLAIMS_DIR, `${key}.json`);
}

export async function readPending(): Promise<PendingClaim | null> {
  let pending: PendingClaim | null;
  try {
    pending = await readJsonFile<PendingClaim>(pendingPath());
  } catch {
    return null;
  }
  if (pending) checkBinding(pending);
  // Like profiles: a file for another server is never used.
  return pending?.version === 1 &&
    pending.serverOrigin === currentOrigin() &&
    typeof pending.claimToken === 'string' &&
    typeof pending.accessToken === 'string' &&
    typeof pending.workspace?.id === 'string'
    ? pending
    : null;
}
