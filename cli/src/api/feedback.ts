import { prepare, selectedCommand } from '../config/target.js';
import axios from 'axios';
import {
  type FeedbackReceipt,
  type FeedbackSubmission,
  submitProductFeedbackProductFeedbackPost,
} from '../generated/cloud.js';
import { retryAfterSeconds } from './retry-after.js';
import { callApi } from './struct-api.js';
import { CliError, ExitCode, usageError } from '../cli/runtime.js';
import { serverBaseUrl } from '../config/server.js';

export const MAX_BODY_BYTES = 128 * 1024;
const NO_AUTH =
  'No report was filed. Use a valid STRUCT_TOKEN or a saved Struct login. See https://struct.ai/help.';

export function invalid(): CliError {
  return usageError(
    `Invalid feedback. See ${selectedCommand()} feedback --help for the report format.`,
    'feedback_invalid'
  );
}

export function tooLarge(): CliError {
  return usageError('The feedback report exceeds 128 KiB.', 'feedback_too_large');
}

function submissionError(error: unknown): CliError {
  if (error instanceof CliError && error.code === 'feedback_invalid_receipt') return error;
  if (error instanceof CliError && error.exitCode === ExitCode.AuthRequired) {
    return new CliError(error.code, NO_AUTH, ExitCode.AuthRequired);
  }
  if (!axios.isAxiosError(error)) {
    return new CliError('feedback_unavailable', 'Could not submit feedback to Struct.');
  }
  const status = error.response?.status;
  const detail = error.response?.data?.detail;
  if (status === 401 || status === 403) {
    return new CliError(
      status === 401 ? 'auth_required' : 'feedback_not_permitted',
      NO_AUTH,
      ExitCode.AuthRequired
    );
  }
  if (status === 413) return tooLarge();
  if (status === 400 || status === 422) {
    if (detail?.code === 'feedback_credentials_in_payload') {
      return usageError('Remove credentials from the report and try again.', detail.code);
    }
    return invalid();
  }
  const seconds = retryAfterSeconds(error.response?.headers['retry-after'], {
    fallback: detail?.retryAfterSeconds,
  });
  const details = seconds === undefined ? {} : { retryAfterSeconds: seconds };
  if (status === 429) {
    return new CliError(
      'feedback_rate_limited',
      'Struct is rate limiting feedback.',
      ExitCode.Error,
      details
    );
  }
  if (status === undefined) {
    return new CliError('network_error', 'Could not reach Struct to submit feedback.');
  }
  return new CliError(
    'feedback_unavailable',
    'Struct could not confirm receipt of the report.',
    ExitCode.Error,
    details
  );
}

function validateReceipt(data: FeedbackReceipt, status: number): void {
  if (
    typeof data !== 'object' ||
    data === null ||
    Array.isArray(data) ||
    Object.keys(data).length !== 3 ||
    ((status !== 201 || data.status !== 'accepted') &&
      (status !== 200 || data.status !== 'duplicate')) ||
    typeof data.reportId !== 'string' ||
    !/^fdb_[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(data.reportId) ||
    data.nextStep !== 'Struct received the report for internal triage.'
  ) {
    throw new CliError('feedback_invalid_receipt', 'Struct returned no valid feedback receipt.');
  }
}

export async function submitFeedback(report: FeedbackSubmission): Promise<FeedbackReceipt> {
  prepare('feedback');
  const server = serverBaseUrl();
  if (
    server.protocol !== 'https:' &&
    !['localhost', '127.0.0.1', '[::1]'].includes(server.hostname)
  ) {
    throw usageError('Feedback requires an HTTPS server (HTTP is allowed only on loopback).');
  }
  try {
    return await callApi(async (options) => {
      const response = await submitProductFeedbackProductFeedbackPost(report, {
        ...options,
        headers: {
          ...options.headers,
          'Content-Type': 'application/json',
          'Struct-Feedback-Source': 'cli',
        },
        maxContentLength: MAX_BODY_BYTES,
      });
      validateReceipt(response.data, response.status);
      return response;
    });
  } catch (error) {
    throw submissionError(error);
  }
}
