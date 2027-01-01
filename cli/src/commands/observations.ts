/** SIL validation, authority and publication policy stay on the server. */
import {
  createObservationDraft,
  getObservation,
  getObservationDraftDiff,
  getObservationDraftDiffDetail,
  getObservationPreview,
  getObservationPublication,
  getObservationScope,
  listObservationHistory,
  listObservationPreviews,
  listObservationScopes,
  listObservations,
  publishObservationDraft,
  startObservationPreview,
  stopObservationPreview,
  validateObservationDocument,
  verifyObservationScope,
} from '../observability/client.js';
import type {
  CreateObservationDraftRequest,
  Observation,
  ObservationDetail,
  ObservationErrorResponse,
  ObservationOverlay,
  ObservationPreviewStatus,
} from '../generated/cloud.js';
import { ApiError } from '../api/errors.js';
import {
  type Credential,
  edition,
  type Operation,
  resolveCredential,
} from '../observability/edition.js';
import { readTextInput } from '../cli/input.js';
import {
  CliError,
  ExitCode,
  isJsonOutput,
  plainText,
  result,
  resultJson,
  shellArg,
  usageError,
} from '../cli/runtime.js';
import { table } from '../cli/table.js';
import { integerOption } from '../cli/validation.js';
import { selectedCommand, selectedWords } from '../config/target.js';
import { TIMEOUTS } from '../observability/timeouts.js';
import { checkRoot, checkTree } from '../observations/check.js';
import { sinceSeconds } from './telemetry.js';

import type * as Cloud from '../generated/cloud.js';
import type * as Core from '../generated/core.js';

// Actor kinds and channels differ, including inside drafts and receipts.
type ObservationActor = Cloud.ObservationActor | Core.ObservationActor;
type ObservationDraft = Cloud.ObservationDraft | Core.ObservationDraft;
type ObservationHistoryEntry = Cloud.ObservationHistoryEntry | Core.ObservationHistoryEntry;
type ObservationPreviewSummary = Cloud.ObservationPreviewSummary | Core.ObservationPreviewSummary;
type ObservationPublication = Cloud.ObservationPublication | Core.ObservationPublication;
type ObservationPublicationStatus =
  | Cloud.ObservationPublicationStatus
  | Core.ObservationPublicationStatus;
type ObservationHistoryPage = Cloud.ObservationHistoryPage | Core.ObservationHistoryPage;
type ObservationPreview = Cloud.ObservationPreview | Core.ObservationPreview;
type StoppedObservationPreview = Cloud.StoppedObservationPreview | Core.StoppedObservationPreview;
type ObservationPreviewList = Cloud.ObservationPreviewList | Core.ObservationPreviewList;

const COMMAND = `${selectedCommand()} observations`;
type PageOptions = { cursor?: string; limit?: string };
type DiffOptions = PageOptions & { observation?: string[] };
type StatusOptions = PageOptions & {
  revision?: string;
  observations?: boolean;
  snapshot?: boolean;
};
type HistoryOptions = PageOptions & { drafts?: boolean };
type VerifyOptions = { since?: string; observation?: string; revision?: string };
type DraftOptions = { file: string; document?: string };
type StopOptions = { scope: string; expectedRevision: string };
type PreviewOptions = { for?: string };
type PreviewListOptions = { scope?: string; ended?: boolean; limit?: string };
type ShowOptions = { scope: string; expectation?: boolean };

export function checkId(id: string): void {
  // Generated operations interpolate path IDs. Refuse separators before sending credentials.
  if (!/^[A-Za-z0-9_-]{1,64}$/.test(id)) {
    throw usageError('Give a draft, scope or preview ID returned by Struct.', 'invalid_id');
  }
}

/** Observation IDs are any text up to 255 characters, so they are sent percent-encoded. */
function observationPathId(observationId: string): string {
  // URL parsers resolve `.` and `..` segments, even percent-encoded, so they would read another path.
  if (
    observationId.length === 0 ||
    Array.from(observationId).length > 255 ||
    /^(\.|\.\.)$/.test(observationId)
  ) {
    throw usageError(
      'Give an observation ID from the scope: 1–255 characters, and not . or .. alone.',
      'invalid_id'
    );
  }
  return encodeURIComponent(observationId);
}

function page(options: PageOptions) {
  if (options.cursor !== undefined && options.cursor.length > 2048) {
    throw usageError('--cursor must be a nextCursor returned by Struct (at most 2048 characters).');
  }
  return { cursor: options.cursor, limit: integerOption('--limit', options.limit, 1, 500) ?? 100 };
}

/** Exact JSON text for a terminal: control characters and line/paragraph separators show as \uXXXX escapes. */
function jsonText(text: string): string {
  return text.replace(
    /[\p{Cc}\u2028\u2029]/gu,
    (char) => `\\u${char.charCodeAt(0).toString(16).padStart(4, '0')}`
  );
}

function findingsText(items: { code: string; message: string }[]): string {
  return items
    .slice(0, 100)
    .map((item) => `${plainText(item.code)}: ${plainText(item.message).slice(0, 2000)}`)
    .join('\n');
}

/** Convert an Observation API error while preserving rate-limit/retry metadata and bounded diagnostics. */
function observationCliError(error: ApiError): CliError {
  const detail = error.detail as Partial<ObservationErrorResponse> | undefined;
  const diagnostics = Array.isArray(detail?.diagnostics) ? detail.diagnostics.slice(0, 100) : [];
  const problems = Array.isArray(detail?.problems) ? detail.problems.slice(0, 100) : [];
  const findings = findingsText([...diagnostics, ...problems]);
  return new CliError(
    error.code,
    plainText(error.message) + (findings ? `\n${findings}` : ''),
    error.exitCode,
    {
      ...error.details,
      diagnostics,
      problems,
      diagnosticsOmitted: Math.max(0, (detail?.diagnostics?.length ?? 0) - 100),
      problemsOmitted: Math.max(0, (detail?.problems?.length ?? 0) - 100),
    }
  );
}

async function call<T>(operation: Operation<T>, credential: Credential): Promise<T> {
  try {
    return await edition().call(operation, credential);
  } catch (error) {
    // Keep compiler diagnostics and state findings without printing the SIL input or axios config.
    if (error instanceof ApiError) {
      throw observationCliError(error);
    }
    throw error;
  }
}

function draftSummary(draft: ObservationDraft) {
  const { operations, definitions = [], validation, ...rest } = draft;
  return {
    ...rest,
    operationCount: operations.length,
    definitionCount: definitions.length,
    validation: {
      ...validation,
      findings: (validation.findings ?? []).slice(0, 100),
      findingsOmitted: Math.max(0, (validation.findings?.length ?? 0) - 100),
    },
  };
}

export async function validateObservations(file: string): Promise<void> {
  // Do not JSON.parse this: duplicate keys and 1 versus 1.0 must reach sil-core unchanged (R04).
  const document = await readTextInput(file, { strictUtf8: true });
  const credential = await resolveCredential();
  const validated = await call(
    (options) => validateObservationDocument({ document }, options),
    credential
  );
  if (!validated.valid) {
    throw new CliError(
      'sil_refused',
      `The SIL document is not valid.\n${findingsText(validated.diagnostics ?? [])}`,
      ExitCode.Error,
      { ...validated }
    );
  }
  result(
    validated,
    [
      `Valid SIL: ${validated.observationCount} observation(s). Nothing published.`,
      findingsText(validated.diagnostics ?? []),
    ].filter(Boolean).join('\n')
  );
}

export async function draftObservations(options: DraftOptions): Promise<void> {
  if (options.file === '-' && options.document === '-') {
    throw usageError('Use stdin for either --file or --document, not both.');
  }
  let body: CreateObservationDraftRequest;
  try {
    body = JSON.parse(
      await readTextInput(options.file, { strictUtf8: true })
    ) as CreateObservationDraftRequest;
  } catch (error) {
    if (error instanceof CliError) throw error;
    throw usageError(
      'The draft request must be JSON; pass SIL separately with --document.',
      'invalid_json'
    );
  }
  if (!body || typeof body !== 'object' || Array.isArray(body)) {
    throw usageError('The draft request must be a JSON object.', 'invalid_json');
  }
  if (
    typeof body.expectedTargetRevision === 'number' &&
    !Number.isSafeInteger(body.expectedTargetRevision)
  ) {
    throw usageError('expectedTargetRevision must be a JavaScript safe integer.');
  }
  if (options.document !== undefined) {
    if (body.document != null)
      throw usageError('Supply document in the request or --document, not both.');
    body.document = await readTextInput(options.document, { strictUtf8: true });
  }
  const credential = await resolveCredential();
  const draft = await call<ObservationDraft>(
    (request) => createObservationDraft(body, request),
    credential
  );
  const summary = draftSummary(draft);
  result(
    summary,
    [
      `Draft ${draft.id} for ${plainText(draft.serviceName)} / ${plainText(draft.environment)} (scope ${draft.scopeId}).`,
      `${summary.operationCount} operation(s); ${summary.definitionCount} definition(s). Nothing published.`,
      findingsText(summary.validation.findings),
      `${summary.validation.findingsOmitted} additional finding(s) omitted. Review: ${COMMAND} diff ${shellArg(draft.id)}`,
    ]
      .filter(Boolean)
      .join('\n')
  );
}

export async function diffObservations(id: string, options: DiffOptions): Promise<void> {
  checkId(id);
  if (options.observation !== undefined) {
    if (options.cursor !== undefined || options.limit !== undefined) {
      throw usageError('--observation reads field changes; --cursor and --limit page the list.');
    }
    return diffDetail(id, options.observation);
  }
  const params = page(options);
  const credential = await resolveCredential();
  const diff = await call((request) => getObservationDraftDiff(id, params, request), credential);
  const { added, changed, removed } = diff.summary;
  const overlay = diff.overlayAfter ?? diff.overlayBefore;
  const expects = overlay
    ? `overlay ${plainText(overlay.overlayId)} revision ${diff.expectedTargetRevision}`
    : `baseline ${diff.expectedTargetRevision}`;
  result(
    diff,
    [
      `Draft ${id}: comparing head ${diff.comparedToRevision}, baseline ${diff.baselineRevision}; expects ${expects}.`,
      overlay ? overlayChangeText(diff.overlayBefore ?? null, diff.overlayAfter ?? null) : '',
      `Whole draft: ${added} added, ${changed} changed, ${removed} removed.`,
      findingsText(diff.findings ?? []),
      ...diff.changes.map(
        (change) =>
          `${plainText(change.observationId)}: ${plainText(change.operation)}\n` +
          `  before: ${JSON.stringify(change.before)}\n  after: ${JSON.stringify(change.after)}` +
          (change.findings?.length ? `\n${findingsText(change.findings)}` : '')
      ),
      diff.nextCursor
        ? `More: ${COMMAND} diff ${shellArg(id)} --cursor ${shellArg(diff.nextCursor)} --limit ${params.limit}`
        : 'End of diff.',
      diff.changes.length
        ? `Field changes (at most 50 observations a call): ${COMMAND} diff ${shellArg(id)} --observation <observation-id>`
        : '',
    ]
      .filter(Boolean)
      .join('\n')
  );
}

async function diffDetail(id: string, observationIds: string[]): Promise<void> {
  const credential = await resolveCredential();
  // Repeated keys (observationId=a&observationId=b), not axios's default observationId[]=a.
  const detail = await call(
    (request) =>
      getObservationDraftDiffDetail(
        id,
        { observationId: observationIds },
        { ...request, paramsSerializer: { indexes: null } }
      ),
    credential
  );
  const lines = [`Draft ${id}: comparing head ${detail.comparedToRevision}.`];
  for (const change of detail.changes) {
    lines.push(`${plainText(change.observationId)}: ${plainText(change.operation)}`);
    if (change.findings?.length) lines.push(findingsText(change.findings));
    for (const version of change.contentChanges) {
      lines.push(
        `  ${version.beforeDefinitionId ?? '(added)'} -> ${version.afterDefinitionId ?? '(removed)'}`
      );
      for (const field of version.fields) {
        lines.push(
          `    ${field.path.map((part) => plainText(String(part))).join('.')}: ${field.before == null ? 'unset' : jsonText(field.before)} -> ${field.after == null ? 'unset' : jsonText(field.after)}`
        );
      }
    }
    if (change.contentChanges.length === 0) lines.push('  No version content changes.');
  }
  if (detail.missing.length) {
    lines.push(`Not in this draft: ${detail.missing.map(plainText).join(', ')}`);
  }
  result(detail, lines.join('\n'));
}

async function publish(id: string, credential: Credential): Promise<ObservationPublication> {
  try {
    return await call<ObservationPublication>(
      (request) => publishObservationDraft(id, request),
      credential
    );
  } catch (error) {
    if (error instanceof CliError) {
      const retry = `${COMMAND} publish ${shellArg(id)}`;
      throw new CliError(
        error.code,
        `${error.message}\nDraft ${id} is retained. After a timeout or transient failure, retry the same draft: ${retry}. For stale/conflicting drafts, review the diff and create a new draft.`,
        error.exitCode,
        { ...error.details, draftId: id }
      );
    }
    throw error;
  }
}

function overlayState(overlay: ObservationOverlay | null): string {
  if (!overlay) return 'none';
  return overlay.endedAt
    ? `revision ${overlay.revision}, ended ${plainText(overlay.endedAt)}`
    : `revision ${overlay.revision}, expires ${plainText(overlay.expiresAt)}`;
}

function overlayChangeText(
  before: ObservationOverlay | null,
  after: ObservationOverlay | null
): string {
  const id = plainText((after ?? before)?.overlayId ?? '');
  return `Overlay ${id}: ${overlayState(before)} -> ${overlayState(after)}.`;
}

// The immutable receipt knows the scope and revision, but not which IDs changed.
// Keep the read explicit. A transient read failure must never obscure a successful write.
function verificationArgs(receipt: ObservationPublication) {
  return [
    ...selectedWords(),
    'observations',
    'verify',
    receipt.scopeId,
    '--revision',
    String(receipt.publicationRevision),
    '--since',
    '5m',
    '--json',
  ];
}

function publicationResult(receipt: ObservationPublication) {
  const argv = verificationArgs(receipt);
  // Only the default Cloud login gets arguments that name no server.
  const access = argv[1].startsWith('--')
    ? 'Run argv as given: it already names the server. If this run used STRUCT_TOKEN, set it and its STRUCT_TOKEN_* variables again.'
    : 'Use the same server and login.';
  return {
    ...receipt,
    verification: {
      argv,
      scope: 'current',
      guidance: `${access} Allow SDK polling, exercise the target and check each expected output after publishedAt. Narrow to a changed ID with --observation. A stopped configuration does not prove fleet withdrawal.`,
    },
  };
}

function publicationText(receipt: ObservationPublication): string {
  // The receipt names no target kind; an overlay publication always has a deadline, a baseline
  // none. It keeps the deadline after endOverlay too, so the text doesn't repeat it.
  const target = receipt.expiresAt
    ? `overlay revision ${receipt.targetRevision}`
    : `baseline ${receipt.targetRevision}`;
  return (
    `Published draft ${receipt.draftId}: scope ${receipt.scopeId}, publication ${receipt.publicationRevision}, ${target}.\n` +
    `SDK installation is not confirmed. Check artifact availability: ${COMMAND} status ${shellArg(receipt.scopeId)} --revision ${receipt.publicationRevision}\n` +
    `After polling and fresh traffic, compare live evidence: ${verificationArgs(receipt).map(shellArg).join(' ')}`
  );
}

export async function publishObservations(id: string): Promise<void> {
  checkId(id);
  const credential = await resolveCredential();
  const receipt = await publish(id, credential);
  result(publicationResult(receipt), publicationText(receipt));
}

export async function observationsScopes(
  options: { includeArchived?: boolean } = {}
): Promise<void> {
  const params = options.includeArchived ? { includeArchived: true } : undefined;
  const response = await call(
    (request) => listObservationScopes(params, request),
    await resolveCredential()
  );
  result(
    response,
    response.scopes
      .map(
        (scope) =>
          `${plainText(scope.serviceName)}  ${plainText(scope.environment)}  ${scope.id}${scope.archivedAt ? '  (archived)' : ''}`
      )
      .join('\n') ||
      'No Observation scopes. Create a draft for the service and environment to get started.'
  );
}

// Collect only after all pages agree. A baseline and a temporary overlay can share an
// Observation ID. Membership ownership determines which candidates persist after expiry.
function incompleteSnapshot(): never {
  throw new CliError(
    'incomplete_snapshot',
    'Could not read complete baseline definitions at one scope revision. Retry the snapshot.'
  );
}

function baselineVersions(item: Observation) {
  const { memberships = [], versions } = item;
  if (
    !Array.isArray(memberships) ||
    !Array.isArray(versions) ||
    memberships.length !== versions.length
  ) {
    incompleteSnapshot();
  }
  const baseline = [];
  // Both lists are in offer order. The same definition can have different owners.
  for (const [index, membership] of memberships.entries()) {
    if (!membership) incompleteSnapshot();
    const { definitionId, owner } = membership;
    const version = versions[index];
    if (
      typeof definitionId !== 'string' ||
      !definitionId ||
      version?.definitionId !== definitionId ||
      !owner ||
      typeof owner !== 'object'
    ) {
      incompleteSnapshot();
    }
    // The overlay discriminator can be omitted when the overlay ID is present.
    if ('overlayId' in owner) {
      if (
        (owner.kind !== undefined && owner.kind !== 'overlay') ||
        typeof owner.overlayId !== 'string' ||
        !owner.overlayId
      ) {
        incompleteSnapshot();
      }
      continue;
    }
    const { content } = version;
    if (
      owner.kind !== 'baseline' ||
      item.baselineRevision === 0 ||
      typeof content?.source !== 'string' ||
      !content.source ||
      typeof content.contentDigest !== 'string' ||
      !content.contentDigest ||
      typeof content.languageVersion !== 'string' ||
      !content.languageVersion ||
      (content.runtime !== null && typeof content.runtime !== 'string')
    ) {
      incompleteSnapshot();
    }
    // Keep the exact text. Re-encoding parsed SIL can change decimal spellings or large integers.
    const { contentDigest, languageVersion, runtime, source } = content;
    baseline.push({ definitionId, contentDigest, languageVersion, runtime, source });
  }
  return baseline;
}

// Bound the unique definition payload before serializing any result. Reused candidates
// are common across large scopes and should consume space only once.
const MAX_SNAPSHOT_DEFINITION_BYTES = 32 * 1024 * 1024;
const MAX_SNAPSHOT_OBSERVATIONS = 10_000;

async function baselineSnapshot(scopeId: string, credential: Credential) {
  const definitions = new Map<string, ReturnType<typeof baselineVersions>[number]>();
  let bytes = 0;
  const observations = [];
  const skipped = [];
  const seen = new Set<string>();
  const cursors = new Set<string>();
  let cursor: string | undefined;
  let revision: number | undefined;
  for (;;) {
    const params = { cursor, limit: 50, includeDefinitions: true };
    const response = await call(
      (request) => listObservations(scopeId, params, request),
      credential
    );
    if (!response) incompleteSnapshot();
    revision ??= response.revision;
    if (
      response.scopeId !== scopeId ||
      !Number.isSafeInteger(revision) ||
      revision < 0 ||
      response.revision !== revision ||
      !Array.isArray(response.observations) ||
      (response.observations.length === 0 && (cursor || response.nextCursor))
    ) {
      incompleteSnapshot();
    }
    for (const item of response.observations) {
      if (!item) incompleteSnapshot();
      const { observationId, baselineRevision, enabled, description } = item;
      if (
        typeof observationId !== 'string' ||
        !observationId ||
        seen.has(observationId) ||
        typeof enabled !== 'boolean' ||
        !Number.isSafeInteger(baselineRevision) ||
        baselineRevision < 0
      ) {
        incompleteSnapshot();
      }
      if (seen.size >= MAX_SNAPSHOT_OBSERVATIONS) {
        throw new CliError(
          'snapshot_too_large',
          'A snapshot supports at most 10,000 Observations.'
        );
      }
      seen.add(observationId);
      if (!enabled) {
        skipped.push({ observationId, reason: 'stopped' });
        continue;
      }
      const versions = baselineVersions(item);
      if (!versions.length) {
        if (!baselineRevision && (typeof item.overlayId !== 'string' || !item.overlayId)) {
          incompleteSnapshot();
        }
        skipped.push({ observationId, reason: baselineRevision ? 'no_versions' : 'overlay_only' });
        continue;
      }
      if (typeof description !== 'string') incompleteSnapshot();
      for (const version of versions) {
        const previous = definitions.get(version.definitionId);
        if (previous) {
          if (
            previous.contentDigest !== version.contentDigest ||
            previous.source !== version.source ||
            previous.runtime !== version.runtime ||
            previous.languageVersion !== version.languageVersion
          ) {
            incompleteSnapshot();
          }
          continue;
        }
        bytes += Buffer.byteLength(JSON.stringify(version));
        if (bytes > MAX_SNAPSHOT_DEFINITION_BYTES) {
          throw new CliError(
            'snapshot_too_large',
            'The snapshot exceeds 32 MiB of unique definitions.'
          );
        }
        definitions.set(version.definitionId, version);
      }
      const definitionIds = versions.map((version) => version.definitionId);
      observations.push({ observationId, baselineRevision, description, definitionIds });
    }
    const next = response.nextCursor;
    if (next == null) {
      return { scopeId, revision, observations, definitions: [...definitions.values()], skipped };
    }
    if (typeof next !== 'string' || !next || next.length > 2048 || cursors.has(next)) {
      incompleteSnapshot();
    }
    cursors.add(next);
    cursor = next;
  }
}

export async function checkObservations(options: {
  root: string;
  scope?: string;
  file?: string;
}): Promise<void> {
  const { scope, file } = options;
  if ((scope === undefined) === (file === undefined)) {
    throw usageError('Choose exactly one of --scope or --file.');
  }
  const root = await checkRoot(options.root);
  if (scope !== undefined) {
    checkId(scope);
    return checkTree(root, await baselineSnapshot(scope, await resolveCredential()));
  }
  return checkTree(
    root,
    await readTextInput(file!, { strictUtf8: true, maxBytes: 64 * 1024 * 1024 })
  );
}

export async function observationsStatus(id: string, options: StatusOptions): Promise<void> {
  checkId(id);
  if (options.snapshot) {
    if (
      options.revision !== undefined ||
      options.observations ||
      options.cursor !== undefined ||
      options.limit !== undefined
    ) {
      throw usageError('Use --snapshot on its own. It reads all pages of the current scope.');
    }
    const snapshot = await baselineSnapshot(id, await resolveCredential());
    result(
      snapshot,
      `Scope ${id}, head ${snapshot.revision}: ${snapshot.observations.length} enabled baselines, ${snapshot.skipped.length} skipped. Use --json for definitions and skipped IDs.`
    );
    return;
  }
  if (
    (options.revision !== undefined && options.observations) ||
    (!options.observations && (options.cursor !== undefined || options.limit !== undefined))
  ) {
    throw usageError(
      'Use --revision or --observations; --cursor and --limit require --observations.'
    );
  }
  const params = page(options);
  const revision = integerOption('--revision', options.revision, 1, Number.MAX_SAFE_INTEGER);
  const credential = await resolveCredential();
  if (revision !== undefined) {
    const status = await call<ObservationPublicationStatus>(
      (request) => getObservationPublication(id, revision, request),
      credential
    );
    result(
      status,
      `${publicationText(status.publication)}\nArtifact: ${status.deliveryStatus}${status.artifactId ? ` (${status.artifactId})` : ''}. Ready does not confirm installation.`
    );
  } else if (options.observations) {
    const observations = await call((request) => listObservations(id, params, request), credential);
    result(
      observations,
      [
        `Scope ${id}, head ${observations.revision}:`,
        ...observations.observations.map(
          (item) =>
            `${plainText(item.observationId)}: ${item.enabled ? 'enabled' : 'stopped'}, stop serial ${item.stopSerial}; ${item.versions.map((version) => version.definitionId).join(', ')}`
        ),
        observations.nextCursor
          ? `More: ${COMMAND} status ${shellArg(id)} --observations --cursor ${shellArg(observations.nextCursor)} --limit ${params.limit}`
          : 'End of observations.',
      ].join('\n')
    );
  } else {
    const scope = await call((request) => getObservationScope(id, request), credential);
    result(
      scope,
      `${plainText(scope.serviceName)} / ${plainText(scope.environment)} (${scope.id})\nHead ${scope.headRevision}; baseline ${scope.baselineRevision}; ready ${scope.readyRevision ?? 'none'}. SDK installation is not confirmed.`
    );
  }
}

// Author intent only. Never change publication, verification or the reported SDK health.
function activationExpectation({
  observation,
}: ObservationDetail): 'awaiting_code' | 'current_code' {
  return observation.baselineRevision > 0 && /^\[awaiting-code\]\r?\n/.test(observation.description)
    ? 'awaiting_code'
    : 'current_code';
}

function showText(detail: ObservationDetail): string {
  const { scope, observation } = detail;
  const content = new Map(
    observation.versions.map((version) => [version.definitionId, version.content])
  );
  const memberships = observation.memberships ?? [];
  const lines = [
    `${plainText(observation.observationId)} in ${plainText(scope.serviceName)} / ${plainText(scope.environment)} (scope ${scope.id}): ${observation.enabled ? 'enabled' : 'stopped'}.`,
    `Head ${scope.headRevision}; baseline ${scope.baselineRevision}; observation baseline revision ${observation.baselineRevision}.`,
    ...(activationExpectation(detail) === 'awaiting_code'
      ? ['Author expects future code. Check delivery after rollout. Health remains independent.']
      : []),
    `Description: ${plainText(observation.description)}`,
  ];
  for (const overlay of detail.overlays ?? []) {
    lines.push(
      `Overlay ${plainText(overlay.overlayId)}${typeof overlay.previewId === 'string' ? ' (preview)' : ''}: revision ${overlay.revision}, expires ${plainText(overlay.expiresAt)}.`
    );
  }
  // One owner can offer the same definition as another with its own description, so each row is a membership.
  memberships.forEach((membership, index) => {
    const owner =
      'overlayId' in membership.owner
        ? `overlay ${plainText(membership.owner.overlayId)}`
        : 'baseline';
    const version = content.get(membership.definitionId);
    lines.push(
      '',
      `Version ${index + 1} of ${memberships.length}: ${membership.definitionId} (${owner})${membership.description ? ` — ${plainText(membership.description)}` : ''}`
    );
    if (version) {
      lines.push(
        `  ${plainText(version.languageVersion)}, runtime ${plainText(version.runtime ?? 'none')}`,
        `  ${jsonText(version.source)}`
      );
    }
  });
  lines.push(
    '',
    'Versions list every owner, overlays first. To edit, take one owner’s memberships in order, put each',
    'one’s exact source text (--json: .observation.versions[].content.source, matched by definitionId)',
    'unchanged into a document with that membership’s description, edit that text, and draft setVersions',
    `for that owner. Recipe: ${edition().text.observationsShowRecipe}`
  );
  return lines.join('\n');
}

export async function showObservation(observationId: string, options: ShowOptions): Promise<void> {
  checkId(options.scope);
  const pathId = observationPathId(observationId);
  const credential = await resolveCredential();
  let body = '';
  const detail = await call(
    (request) =>
      getObservation(options.scope, pathId, {
        ...request,
        // Parsing would turn 9007199254740993, 1.0 and -0.0 in each `definition` into other numbers.
        transformResponse: [
          (data: unknown) => {
            if (typeof data !== 'string') return data;
            body = data;
            try {
              return JSON.parse(data) as unknown;
            } catch {
              return data;
            }
          },
        ],
      }),
    credential
  );
  if (options.expectation) {
    const expectation = activationExpectation(detail);
    result(
      {
        scopeId: detail.scope.id,
        observationId: detail.observation.observationId,
        enabled: detail.observation.enabled,
        activationExpectation: expectation,
      },
      `Author expectation: ${expectation}. This does not establish deployment or delivery.`
    );
    return;
  }
  resultJson(body || JSON.stringify(detail), showText(detail));
}

export async function stopObservation(observationId: string, options: StopOptions): Promise<void> {
  checkId(options.scope);
  const expectedTargetRevision = integerOption(
    '--expected-revision',
    options.expectedRevision,
    0,
    Number.MAX_SAFE_INTEGER
  );
  if (expectedTargetRevision === undefined) throw usageError('--expected-revision is required.');
  const credential = await resolveCredential();
  const scope = await call((request) => getObservationScope(options.scope, request), credential);
  const body: CreateObservationDraftRequest = {
    serviceName: scope.serviceName,
    environment: scope.environment,
    target: { kind: 'baseline' },
    expectedTargetRevision,
    operations: [{ kind: 'stopObservation', observationId }],
  };
  const draft = await call<ObservationDraft>(
    (request) => createObservationDraft(body, request),
    credential
  );
  const receipt = await publish(draft.id, credential);
  result(
    publicationResult(receipt),
    `Baseline stop requested for ${plainText(observationId)}. Fleet completion is not confirmed.\n${publicationText(receipt)}`
  );
}

export function observationGuideCommand(topic?: string): void {
  const guide = edition().docs.observationGuide;
  const summaries = Object.fromEntries(
    Object.entries(guide.examples).map(([name, entry]) => [name, entry.summary])
  );
  if (topic !== undefined && topic.trim() !== '') {
    const key = topic.trim();
    const chosen = Object.hasOwn(guide.examples, key) ? guide.examples[key] : undefined;
    if (!chosen) {
      // Fixed error text: never repeat the unknown operand, which could be a pasted credential.
      throw new CliError(
        'unknown_topic',
        `Unknown observation guide topic. Choose one of: ${Object.keys(summaries).join(', ')}`,
        ExitCode.Error,
        { examples: summaries }
      );
    }
    result({ version: guide.version, topic: key, text: chosen.text }, `# ${key}\n\n${chosen.text}`);
    return;
  }
  const exampleLines = Object.entries(summaries)
    .map(([name, summary]) => `  ${name}: ${summary}`)
    .join('\n');
  const cliFooter = [
    'CLI workflow: validate -> draft -> diff -> publish -> verify',
    'Verification only reads. Stop temporary capture separately when done.',
    '  struct observations validate --file obs.sil.json --json',
    '  struct observations draft --file draft.json --document obs.sil.json --json',
    '  struct observations diff <draft-id> --json',
    '  struct observations diff <draft-id> --observation <observation-id> --json',
    '  struct observations publish <draft-id> --json',
    '  struct observations verify <scope-id> --revision <publication-revision> --since 5m --json',
    'Edit a published observation: show -> edit source text -> draft setVersions -> diff -> publish',
    '  struct observations show <observation-id> --scope <scope-id> --json',
    'Short-lived triage overlays (auto-expire automatically; end early with `endOverlay`):',
    '  "target": {"kind": "overlay", "id": "triage-<issue>"}, "completion": {"expiresAfterSeconds": 1800}',
    'Check the diff yourself within the assigned scope. Follow host approval rules.',
    'Keep useful baselines.',
    'A monitor evaluates recorded telemetry. Reuse existing signals before adding Observations.',
    'Estimate volume only on request or when uncertain about a hot path.',
    'Test the condition with struct monitors preview --file monitor.json --json.',
    edition().text.observationsGuideDocs,
  ].join('\n');
  result(
    {
      version: guide.version,
      guide: guide.guide,
      workflow: cliFooter,
      examples: summaries,
    },
    `${guide.guide}\n\n${cliFooter}\n\nWorked examples (\`struct observations guide <topic>\`):\n${exampleLines}`
  );
}

// The API returns ISO timestamps with fractional seconds. Date.parse normalizes zone
// offsets but truncates to milliseconds. Compare any remaining digits on ties.
function afterPublication(time: string, publishedAt: string): boolean {
  const left = Date.parse(time);
  const right = Date.parse(publishedAt);
  if (left !== right) return left > right;
  const fraction = (value: string) => value.match(/\.(\d+)/)?.[1] ?? '';
  const a = fraction(time);
  const b = fraction(publishedAt);
  const width = Math.max(a.length, b.length);
  return a.padEnd(width, '0') > b.padEnd(width, '0');
}

function healthDetail(issue: { reason: string; detailCode?: string; detail?: string }): string {
  return issue.detailCode && issue.detail
    ? ` — ${plainText(issue.detailCode)}: ${plainText(issue.detail)}`
    : '';
}

function expectationText(item: { observationId: string; activationExpectation?: string }): string {
  return item.activationExpectation ? plainText(item.activationExpectation) : '-';
}

export async function verifyObservationsCommand(id: string, options: VerifyOptions): Promise<void> {
  checkId(id);
  const windowSeconds = options.since !== undefined ? sinceSeconds(options.since) : 3600;
  const observationId = options.observation?.trim() || undefined;
  const revision = integerOption('--revision', options.revision, 1, Number.MAX_SAFE_INTEGER);
  const credential = await resolveCredential();
  const status =
    revision === undefined
      ? undefined
      : await call<ObservationPublicationStatus>(
          (request) => getObservationPublication(id, revision, request),
          credential
        );
  let verified;
  try {
    verified = await edition().call(
      (request) =>
        verifyObservationScope(
          id,
          {
            since_seconds: windowSeconds,
            ...(observationId ? { observation_id: observationId } : {}),
          },
          { ...request, timeout: TIMEOUTS.OBSERVATION_VERIFY_MS }
        ),
      credential,
      'observability'
    );
  } catch (error) {
    if (error instanceof ApiError) {
      throw observationCliError(error);
    }
    throw error;
  }
  // Scope verification reads the current head, even if a later publication overtook this one.
  // The timestamp covers events and spans only. Metrics lack per-sample timestamps here.
  const comparison = status && {
    publicationRevision: status.publication.publicationRevision,
    publishedAt: status.publication.publishedAt,
    deliveryStatus: status.deliveryStatus,
    matchesHead: verified.scope.headRevision === revision,
    windowStartsAfterPublication: afterPublication(verified.since, status.publication.publishedAt),
    evidenceTruncated: Boolean(
      verified.truncated ||
      verified.healthTruncated ||
      verified.observations?.some((item) => item.metricsTruncated)
    ),
    observations: (verified.observations ?? []).map((item) => ({
      observationId: item.observationId,
      lastTraceOrLogAfterPublication: item.lastSeenAt
        ? afterPublication(item.lastSeenAt, status.publication.publishedAt)
        : null,
    })),
    guidance:
      'Live results describe the current scope. Counts can include older traffic. Check updated fields on fresh events or spans and query each metric by name and dimensions. Neither counts nor timestamps identify the installed version or prove withdrawal.',
  };
  if (isJsonOutput()) {
    result(comparison ? { ...verified, publicationComparison: comparison } : verified);
    return;
  }
  const lines: string[] = [
    `${plainText(verified.scope.serviceName)} / ${plainText(verified.scope.environment)} (${verified.scope.id})`,
    `Artifact: ${verified.artifactReady ? 'ready' : 'pending'} (head ${verified.scope.headRevision}, ready ${verified.scope.readyRevision ?? 'none'})`,
    `Summary: ${verified.summary.delivering} delivering, ${verified.summary.unhealthy} unhealthy, ${verified.summary.noDataYet} no_data_yet, ${verified.summary.artifactPending} artifact_pending, ${verified.summary.stopped} stopped`,
  ];
  if (comparison) {
    lines.push(
      `Publication ${revision} at ${plainText(comparison.publishedAt)} (${comparison.deliveryStatus}): ${comparison.matchesHead ? 'current head' : 'head changed'}.`,
      comparison.guidance
    );
    for (const row of comparison.observations) {
      if (row.lastTraceOrLogAfterPublication !== true) {
        lines.push(`${plainText(row.observationId)}: no newer trace or log confirmed.`);
      }
    }
  }
  if (verified.healthTruncated) {
    lines.push(
      'Note: SDK health reports exceeded the bounded page limit; narrow --since for complete health coverage.'
    );
  }
  const processIssues = verified.processHealthIssues ?? [];
  if (processIssues.length > 0) {
    lines.push(
      'Process health issues:',
      ...processIssues.map(
        (issue) =>
          `  ${plainText(issue.conditionKey)}: ${plainText(issue.reason)}${issue.code ? ` (${plainText(issue.code)})` : ''} [stream ${plainText(issue.streamId)}]${healthDetail(issue)}`
      )
    );
  }
  const observations = verified.observations ?? [];
  if (observations.length > 0) {
    lines.push(
      '',
      table([
        ['OBSERVATION', 'STATUS', 'EXPECTATION', 'TRACES', 'LOGS', 'METRICS', 'LAST SEEN', 'HEALTH'],
        ...observations.map((item) => {
          const seen = (item.metricsSeen ?? []).map(plainText).join(', ');
          const metricsCol = `${seen || '-'}${item.metricsTruncated ? ' (+ unchecked)' : ''}`;
          return [
            plainText(item.observationId),
            item.status,
            expectationText(item),
            String(item.traceCount ?? 0),
            String(item.logCount ?? 0),
            metricsCol,
            item.lastSeenAt ? plainText(item.lastSeenAt) : '-',
            (item.healthIssues ?? [])
              .map(
                (issue) =>
                  `${plainText(issue.reason)}${issue.code ? `/${plainText(issue.code)}` : ''}${healthDetail(issue)}`
              )
              .join(', ') || 'ok',
          ];
        }),
      ])
    );
    if (observations.some((item) => expectationText(item) === 'awaiting_code')) {
      lines.push(
        'awaiting_code: published for code that may not be deployed yet, so target_pending is expected until it is. STATUS and HEALTH still show what SDKs report now. After rollout, verify fresh values, then clear the [awaiting-code] line.'
      );
    }
  } else {
    lines.push('No observations in this scope.');
  }
  if (verified.truncated) {
    lines.push('Results truncated; pass --observation <id> to inspect a specific observation.');
  }
  result(null, lines.join('\n'));
}

function actorText(actor: ObservationActor | null | undefined): string {
  if (!actor) return 'unknown';
  const agent = actor.agentType ? `${actor.agentType}:${actor.agentId ?? ''}` : undefined;
  const who = actor.userId ?? actor.credentialId ?? agent;
  const client = actor.clientName ? ` (${plainText(actor.clientName)}, self-declared)` : '';
  return `${actor.kind}/${actor.channel}${who ? ` ${plainText(who)}` : ''}${client}`;
}

function historyLine(entry: ObservationHistoryEntry): string {
  const by = `by ${actorText(entry.actor)}`;
  const target =
    entry.target?.kind === 'overlay' ? `overlay ${plainText(entry.target.id)}` : 'baseline';
  const counts = Object.entries(entry.operations?.counts ?? {})
    .map(([kind, count]) => `${kind} ${count}`)
    .join(', ');
  const what =
    entry.kind === 'publication'
      ? `revision ${entry.revision}`
      : `draft ${entry.draftId}, unpublished`;
  return `${entry.at} ${what} ${plainText(entry.serviceName ?? '')} / ${plainText(entry.environment ?? '')} ${target} ${by}${counts ? `; ${counts}` : ''}`;
}

export async function observationsHistory(
  id: string | undefined,
  options: HistoryOptions
): Promise<void> {
  if (id !== undefined) checkId(id);
  const params = page(options);
  const history = await call<ObservationHistoryPage>(
    (request) =>
      listObservationHistory(
        { scopeId: id, includeDrafts: options.drafts ? true : undefined, ...params },
        request
      ),
    await resolveCredential()
  );
  const more = history.nextCursor
    ? `More: ${COMMAND} history${id ? ` ${shellArg(id)}` : ''}${options.drafts ? ' --drafts' : ''} --cursor ${shellArg(history.nextCursor)} --limit ${params.limit}`
    : 'End of history.';
  result(history, [...history.entries.map(historyLine), more].join('\n'));
}

function previewSeconds(value: string): number {
  const match = /^(\d+)(s|m)?$/.exec(value);
  const seconds = match ? Number(match[1]) * (match[2] === 'm' ? 60 : 1) : NaN;
  if (!Number.isSafeInteger(seconds) || seconds < 60 || seconds > 900) {
    throw usageError('--for takes 1m to 15m, such as 5m or 300s.', 'invalid_duration');
  }
  return seconds;
}

export async function previewObservations(id: string, options: PreviewOptions): Promise<void> {
  checkId(id);
  const durationSeconds = previewSeconds(options.for ?? '5m');
  const preview = await call<ObservationPreview>(
    (request) => startObservationPreview(id, { durationSeconds }, request),
    await resolveCredential()
  );
  const lines = preview.observations.map(
    (item) =>
      `${plainText(item.sourceObservationId)}: counts ${item.outputs.map(plainText).join(', ')}`
  );
  result(
    preview,
    [
      `Preview ${preview.previewId} counts until ${preview.expiresAt}; no values are sent.`,
      ...lines,
      `Counts appear after the first 60-second collection: ${COMMAND} preview-status ${shellArg(preview.previewId)}`,
    ].join('\n')
  );
}

function previewStatusText(status: ObservationPreviewStatus): string {
  const finality = !status.complete
    ? 'incomplete: a read reached its row limit, so counts or health may be partial'
    : status.final
      ? 'final'
      : `not final until ${status.finalizesAt}`;
  const state =
    status.status === 'no_data_yet'
      ? `No counts received${!status.final && status.complete ? ' yet (SDKs report every 60 seconds)' : ''}; ${finality}.`
      : `${status.status === 'counting' ? 'Counting' : 'Ended'}: ${status.processesReporting} process(es) reporting; ${finality}.`;
  const processes = status.processes.map(
    (item) =>
      `Process ${plainText(item.serviceName)} ${plainText(item.instanceId)}: ${item.matchesPerSecond.toFixed(2)}/s, ${item.matches} matches over ${Math.round(item.windowSeconds)}s, last collection ${item.lastCollectionAt}`
  );
  const outputs = status.outputs.map(
    (item) =>
      `${plainText(item.observationId)} ${plainText(item.output)} (${item.record}): ${item.matchesPerSecond.toFixed(2)}/s, ${item.matches} matches from ${item.processes} process(es)`
  );
  const unavailable = status.unavailable.map(
    (item) =>
      `Unavailable: ${item.observationId ? plainText(item.observationId) : 'an install that named other Observations (this preview may be among them)'} on ${plainText(item.streamId)}: ${plainText(item.reason)}${item.code ? ` (${plainText(item.code)})` : ''}${healthDetail(item)}`
  );
  return [
    state,
    ...outputs,
    ...processes,
    ...unavailable,
    'Counts are an upper bound on what the draft would emit.',
  ].join('\n');
}

export async function observationPreviewStatus(id: string): Promise<void> {
  checkId(id);
  const status = await call(
    (request) =>
      getObservationPreview(id, { ...request, timeout: TIMEOUTS.OBSERVATION_PREVIEW_STATUS_MS }),
    await resolveCredential()
  );
  result(status, previewStatusText(status));
}

function previewLine(item: ObservationPreviewSummary): string {
  const end =
    item.state === 'active'
      ? `until ${item.expiresAt}`
      : `${item.state} ${item.state === 'ended' ? item.endedAt : item.expiresAt}, can be final from ${item.finalizesAt}`;
  return `${item.previewId} ${item.state}: ${plainText(item.serviceName)} / ${plainText(item.environment)}, draft ${item.draftId}, ${end}, started by ${actorText(item.startedBy)}`;
}

export async function stopObservationPreviewCommand(id: string): Promise<void> {
  checkId(id);
  const stopped = await call<StoppedObservationPreview>(
    (request) => stopObservationPreview(id, request),
    await resolveCredential()
  );
  const what = stopped.publication
    ? `Stopped preview ${stopped.previewId}; SDKs remove it on a poll after the configuration is ready.`
    : `Preview ${stopped.previewId} had already ${stopped.state}; nothing was published.`;
  result(
    stopped,
    `${what}\nCheck whether its counts are final after ${stopped.finalizesAt}: ${COMMAND} preview-status ${shellArg(stopped.previewId)}`
  );
}

export async function listObservationPreviewsCommand(options: PreviewListOptions): Promise<void> {
  if (options.scope !== undefined) checkId(options.scope);
  const { limit } = page({ limit: options.limit });
  const list = await call<ObservationPreviewList>(
    (request) =>
      listObservationPreviews(
        { scopeId: options.scope, includeEnded: options.ended ? true : undefined, limit },
        request
      ),
    await resolveCredential()
  );
  const lines = list.previews.length
    ? list.previews.map(previewLine)
    : [
        options.ended
          ? 'No previews are running or ended in the last 5 minutes.'
          : 'No previews are running.',
      ];
  if (list.truncated)
    lines.push(`More previews matched; narrow with --scope or raise --limit (at most 500).`);
  result(list, lines.join('\n'));
}
