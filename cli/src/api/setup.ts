/**
 * Calls made by setup commands (Slack triage, Fix agent, memories).
 *
 * A command resolves its credential once and passes it to every call, so a
 * workspace switch in another terminal mid-command can never send a later write
 * to a different workspace. Every refusal becomes a CliError with a stable
 * `code` through `toCliError` (a typed `{"detail":{"code","message"}}` keeps the
 * server's code). Permission checks stay on the server.
 */

import type { AxiosRequestConfig, AxiosResponse } from 'axios';
import { toCliError } from './errors.js';
import { callApi } from './struct-api.js';
import type { Credential } from '../auth/credentials.js';

export async function callSetup<T>(
  operation: (options: AxiosRequestConfig) => Promise<AxiosResponse<T>>,
  credential: Credential
): Promise<T> {
  try {
    return await callApi(operation, credential);
  } catch (error) {
    throw toCliError(error);
  }
}
