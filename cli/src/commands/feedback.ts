import { constants } from 'node:fs';
import { open } from 'node:fs/promises';
import { arch, platform, release } from 'node:os';
import { type Command, Option } from 'commander';
import {
  type FeedbackContext,
  type FeedbackEvidence,
  FeedbackEvidenceKind,
  type FeedbackSubmission,
  FeedbackSubmissionCategory,
} from '../generated/cloud.js';
import { invalid, MAX_BODY_BYTES, submitFeedback, tooLarge } from '../api/feedback.js';
import { readTextInput } from '../cli/input.js';
import { result, usageError } from '../cli/runtime.js';
import { collectValues } from '../cli/validation.js';

const CATEGORIES = Object.values(FeedbackSubmissionCategory);
const EVIDENCE_KINDS = Object.values(FeedbackEvidenceKind);
const CONTEXT_LIMITS = {
  cliVersion: 128,
  sdkName: 128,
  sdkVersion: 128,
  os: 128,
  runtimeVersion: 128,
  failedCommand: 2000,
  errorCode: 128,
  errorMessage: 2000,
  docsUrl: 2000,
} satisfies Record<Exclude<keyof FeedbackContext, 'exitCode'>, number>;
const SDK_NAME = '@struct-ai/sdk';
// Reject recognizable credentials, without altering the selected text. This is not a
// substitute for the reporter removing secrets that do not have a recognizable format.
const CREDENTIAL_PATTERNS = [
  /\b(?:sk-|pk-|at_|rt_|pat_)[A-Za-z0-9_-]{20,}/,
  /(?:sk-v1|pk-v2)\.(?:[\w-]+\.){3}[\w-]+/,
  /\beyJ[\w-]{4,}\.[\w-]+\.[\w-]+/,
  /\b(?:github_pat_|gh[pousr]_|sk_live_|rk_live_|lin_api_)[\w-]{16,}/,
  /\b(?:xox[baprs]-[\w-]{12,}|(?:AKIA|ASIA)[A-Z0-9]{16})\b/,
  /https:\/\/hooks\.slack\.com\/services\/[\w/-]+/i,
  /\bauthorization["']?\s*[:=]\s*["']?(?:Bearer|Basic)[ \t]+[A-Za-z0-9_.~+/=-]{8,}/i,
  /\b(?:Bearer|Basic)[ \t]+[\w.~+/=-]{20,}/i,
  /\bBearer[ \t]+(?=[\w.~+/=-]*[\d_.~+/=-])[\w.~+/=-]{16,}/i,
  /-----BEGIN (?:[A-Z]+ )*PRIVATE KEY-----/,
  /\b[a-z][\w+.-]*:\/\/[^/\s:@]+:[^/\s@]+@/i,
  /\b(?:password|passwd|(?:[\w-]*[_-])?(?:api[_-]?key|access[_-]?token|refresh[_-]?token|client[_-]?secret|token))["']?\s*[:=]\s*(?:"[^"$\r\n]{4,}"|'[^'$\r\n]{4,}'|[A-Za-z0-9_+./=-]{12,})/i,
];

type Fields = Record<string, unknown>;

function containsCredential(value: unknown): boolean {
  if (typeof value === 'string') return CREDENTIAL_PATTERNS.some((pattern) => pattern.test(value));
  return (
    typeof value === 'object' && value !== null && Object.values(value).some(containsCredential)
  );
}

function isObject(value: unknown): value is Fields {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function closedObject(value: unknown, keys: readonly string[]): Fields {
  if (!isObject(value) || Object.keys(value).some((key) => !keys.includes(key))) throw invalid();
  return value;
}

function textWithin(value: unknown, limit: number): value is string {
  if (
    typeof value !== 'string' ||
    value.length > limit * 2 ||
    !value.trim() ||
    value.includes('\0')
  )
    return false;
  let length = 0;
  for (const character of value) {
    if (++length > limit || /^[\uD800-\uDFFF]$/.test(character)) return false;
  }
  return true;
}

function validateReport(value: unknown): asserts value is FeedbackSubmission {
  const body = closedObject(value, [
    'category',
    'summary',
    'details',
    'reproductionSteps',
    'context',
    'evidence',
  ] satisfies (keyof FeedbackSubmission)[]);
  if (
    typeof body.category !== 'string' ||
    !CATEGORIES.some((category) => category === body.category) ||
    !textWithin(body.summary, 160) ||
    !textWithin(body.details, 8000)
  )
    throw invalid();
  const steps = body.reproductionSteps;
  if (
    steps !== undefined &&
    (!Array.isArray(steps) || steps.length > 8 || steps.some((step) => !textWithin(step, 300)))
  )
    throw invalid();
  if (body.context !== undefined) {
    const context = closedObject(body.context, [...Object.keys(CONTEXT_LIMITS), 'exitCode']);
    for (const [key, limit] of Object.entries(CONTEXT_LIMITS)) {
      if (key in context && !textWithin(context[key], limit)) throw invalid();
    }
    if ('exitCode' in context && !Number.isSafeInteger(context.exitCode)) throw invalid();
  }
  if (body.evidence !== undefined) {
    if (!Array.isArray(body.evidence) || body.evidence.length > 8) throw invalid();
    for (const item of body.evidence) {
      const entry = closedObject(item, [
        'kind',
        'text',
        'label',
      ] satisfies (keyof FeedbackEvidence)[]);
      if (
        typeof entry.kind !== 'string' ||
        !EVIDENCE_KINDS.some((kind) => kind === entry.kind) ||
        !textWithin(entry.text, 16000) ||
        ('label' in entry && !textWithin(entry.label, 200))
      )
        throw invalid();
    }
  }
}

async function installedSdkVersion(): Promise<string | undefined> {
  // Inspect only this project's known SDK manifest, never ancestor projects or other files.
  const limit = 64 * 1024;
  try {
    const file = await open(
      'node_modules/@struct-ai/sdk/package.json',
      constants.O_RDONLY | (constants.O_NONBLOCK ?? 0)
    );
    try {
      const stat = await file.stat();
      if (!stat.isFile() || stat.size > limit) return;
      const buffer = Buffer.alloc(stat.size + 1);
      const { bytesRead } = await file.read(buffer, 0, buffer.length, 0);
      if (bytesRead !== stat.size) return;
      const pkg: unknown = JSON.parse(buffer.subarray(0, bytesRead).toString('utf8'));
      if (
        isObject(pkg) &&
        pkg.name === SDK_NAME &&
        textWithin(pkg.version, 128) &&
        !containsCredential(pkg.version) &&
        /^\d+\.\d+\.\d+(?:[-+][\w.+-]+)?$/.test(pkg.version)
      )
        return pkg.version;
    } finally {
      await file.close();
    }
  } catch {
    // An absent or unreadable SDK does not prevent filing.
  }
}

interface FeedbackOptions {
  category?: string;
  summary?: string;
  details?: string;
  reproStep?: string[];
  stdin?: boolean;
  dryRun?: boolean;
}

async function reportBody(
  options: FeedbackOptions,
  cliVersion: string
): Promise<FeedbackSubmission> {
  let value: unknown;
  if (options.stdin) {
    if (process.stdin.isTTY) throw invalid();
    const text = await readTextInput('-', { strictUtf8: true, maxBytes: MAX_BODY_BYTES, tooLarge });
    try {
      value = JSON.parse(text);
    } catch {
      throw invalid();
    }
  } else {
    value = {
      category: options.category,
      summary: options.summary,
      details: options.details,
      ...(options.reproStep && { reproductionSteps: options.reproStep }),
    };
  }
  validateReport(value);
  const supplied = value.context ?? {};
  const sdkVersion =
    supplied.sdkName === undefined ||
    (supplied.sdkName === SDK_NAME && supplied.sdkVersion === undefined)
      ? await installedSdkVersion()
      : undefined;
  const os = [platform(), release(), arch()].join(' ');
  const context = {
    cliVersion,
    ...(textWithin(os, 128) && !containsCredential(os) && { os }),
    runtimeVersion: process.version,
    ...(sdkVersion && { sdkName: SDK_NAME, sdkVersion }),
    ...supplied,
  };
  const report = { ...value, context };
  if (containsCredential(report)) {
    throw usageError(
      'Remove credentials from the report and try again.',
      'feedback_credentials_in_payload'
    );
  }
  return report;
}

function flagText(value: string): string {
  // Commander consumes the next option as a missing value, even --dry-run.
  if (value === '-h' || /^--[\w-]+$/.test(value)) throw invalid();
  return value;
}

export function registerFeedbackCommand(program: Command, cliVersion: string): void {
  program
    .command('feedback')
    .allowExcessArguments(false)
    .description('Report a Struct product issue to Struct staff (never prompts)')
    .addOption(new Option('--category <category>', 'type of feedback').choices(CATEGORIES))
    .option('--summary <text>', 'one-line summary', flagText)
    .option('--details <text>', 'what happened', flagText)
    .option('--repro-step <text>', 'one reproduction step (repeatable)', (value, previous) =>
      collectValues(flagText(value), previous)
    )
    .addOption(
      new Option('--stdin', 'read one JSON report from piped stdin').conflicts([
        'category',
        'summary',
        'details',
        'reproStep',
      ])
    )
    .option('--dry-run', 'preview the exact body without signing in or sending')
    .addHelpText(
      'after',
      [
        '',
        'Use --category, --summary and --details, or pipe a JSON report with those fields to --stdin.',
        'JSON also accepts reproductionSteps (an array of strings), context and evidence.',
        'Each evidence item has kind (source, log, error, stack_trace or other), text and an optional label.',
        'CLI, Node.js and OS versions and available JavaScript SDK metadata are added automatically.',
        'Only include evidence you are authorized to share. Paths are not read as attachments.',
        'Keep credentials out of the report; use STRUCT_TOKEN or a saved login to authenticate.',
        'Struct staff may use your verified sign-in email to contact you.',
        'This command returns a receipt, not an automated reply or fix. Help: https://struct.ai/help',
      ].join('\n')
    )
    .action(async (options: FeedbackOptions) => {
      const report = await reportBody(options, cliVersion);
      const body = JSON.stringify(report);
      if (Buffer.byteLength(body) > MAX_BODY_BYTES) throw tooLarge();
      if (options.dryRun) result(report, JSON.stringify(report, null, 2));
      else {
        const data = await submitFeedback(report);
        result(data, 'Report ' + data.reportId + ' (' + data.status + '). ' + data.nextStep);
      }
    });
}
