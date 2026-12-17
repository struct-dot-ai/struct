import { createHash } from 'node:crypto';
import { realpath, stat } from 'node:fs/promises';
import { CliError, plainText, result, usageError } from '../cli/runtime.js';
import { checkNode } from './check-node.js';
import { checkPython } from './check-python.js';
import { diagnosticLocation, type Candidate, type Finding } from './check-types.js';

function invalid(problem: string): never {
  throw usageError(problem, 'invalid_check_input');
}

export async function checkRoot(path: string): Promise<string> {
  const root = path && (await realpath(path).catch(() => null));
  if (!root || !(await stat(root).catch(() => null))?.isDirectory()) {
    throw usageError('Give a readable service source directory with --root.', 'invalid_root');
  }
  return root;
}

function record(value: unknown): Record<string, unknown> {
  if (!value || typeof value !== 'object' || Array.isArray(value))
    invalid('Expected a JSON object.');
  return value as Record<string, unknown>;
}

function list(value: unknown, limit = 10_000): unknown[] {
  if (!Array.isArray(value) || value.length > limit)
    invalid(`Expected a list of at most ${limit} items.`);
  return value;
}

function text(value: unknown): string {
  if (typeof value !== 'string' || !value) invalid('Expected a nonempty string.');
  return value;
}

function identifier(value: unknown, limit = 256): string {
  const id = text(value);
  if (id.length > limit || Buffer.byteLength(JSON.stringify(id)) > limit) {
    invalid('Oversized identifier in Observation input.');
  }
  return id;
}

// Only JSON.parse decides validity. Walk the already valid tokens to retain the original
// versions[].definition bytes (including -0.0 and large integers) and reject ambiguous keys.
function document(input: string) {
  let value;
  try {
    value = JSON.parse(input);
  } catch {
    invalid(
      'Expected JSON from observations status --snapshot --json or a validated SIL document.'
    );
  }
  const sources = new WeakMap<object, string>();
  const token = /"[^"\\]*(?:\\.[^"\\]*)*"|[{}[\]]|[^\s,:{}[\]"]+/g;
  function walk(node: unknown, depth: number, start = token.exec(input)!): void {
    if (depth > 64) invalid('JSON nesting exceeds 64 levels.');
    // A duplicate key's last parsed value can have a different shape than this token.
    if (start[0] === '[') {
      const children = Array.isArray(node) ? node : [];
      for (let i = 0; ; i++) {
        const child = token.exec(input)!;
        if (child[0] === ']') break;
        walk(children[i], depth + 1, child);
      }
    } else if (start[0] === '{') {
      const object =
        node && typeof node === 'object' && !Array.isArray(node) ? record(node) : undefined;
      const seen = new Set<string>();
      for (;;) {
        const key = token.exec(input)![0];
        if (key === '}') break;
        const name: string = JSON.parse(key);
        if (seen.has(name)) invalid('Duplicate JSON key.');
        seen.add(name);
        walk(object?.[name], depth + 1);
      }
      if (object) sources.set(object, input.slice(start.index, token.lastIndex));
    }
  }
  walk(value, 0);
  return { data: record(value), sources };
}

interface Target {
  observationId: string;
  activationExpectation: 'awaiting_code' | 'current_code';
  definitionIds: string[];
}
interface Definition {
  source: string;
  runtime: string;
  languageVersion: string;
}

function readInput(input: unknown) {
  const { data, sources } = typeof input === 'string' ? document(input) : { data: record(input) };
  const definitions = new Map<string, Definition>();
  const observations: Target[] = [];
  const skipped: { observationId: string; reason: string }[] = [];
  const seen = new Set<string>();
  function id(value: unknown) {
    const key = identifier(value, 2048);
    if (seen.has(key)) invalid('Duplicate Observation ID.');
    if (seen.size >= 10_000) invalid('Check at most 10,000 Observations.');
    seen.add(key);
    return key;
  }
  const local = Object.hasOwn(data, 'version');
  const revision = data.revision;
  if (local) {
    if (data.version !== '0.1.0' || !sources || 'scopeId' in data || 'definitions' in data) {
      invalid('Expected a SIL 0.1.0 document.');
    }
    identifier(data.runtime, 64);
  } else {
    if (typeof revision !== 'number' || !Number.isSafeInteger(revision) || revision < 0) {
      invalid('Expected a snapshot with a nonnegative scope revision.');
    }
    for (const item of list(data.skipped)) {
      const { observationId, reason } = record(item);
      if (!['stopped', 'overlay_only', 'no_versions'].includes(text(reason)))
        invalid('Invalid skip reason.');
      skipped.push({ observationId: id(observationId), reason: text(reason) });
    }
    for (const item of list(data.definitions, 40_000)) {
      const { definitionId, source, languageVersion, runtime, contentDigest } = record(item);
      text(contentDigest);
      const key = identifier(definitionId);
      if (definitions.has(key)) invalid('Duplicate definition ID.');
      definitions.set(key, {
        source: text(source),
        languageVersion: text(languageVersion),
        runtime: runtime == null ? 'unspecified' : identifier(runtime, 64),
      });
    }
  }
  for (const item of list(data.observations)) {
    const row = record(item);
    const observationId = id(local ? row.id : row.observationId);
    // Snapshots preserve the server's description, which may be empty.
    const description = local ? text(row.description) : row.description;
    if (typeof description !== 'string') invalid('Expected a snapshot description.');
    let definitionIds;
    if (local) {
      if (row.enabled !== undefined && typeof row.enabled !== 'boolean')
        invalid('Invalid enabled flag.');
      const versions = list(row.versions, 4);
      if (row.enabled === false || !versions.length) {
        skipped.push({ observationId, reason: row.enabled === false ? 'stopped' : 'no_versions' });
        continue;
      }
      definitionIds = versions.map((version) => {
        const offer = record(version);
        if ('retire_at' in offer)
          invalid('Check a snapshot for versions with scheduled retirement.');
        const source = text(sources?.get(record(offer.definition)));
        const key = 'local-' + createHash('sha256').update(source).digest('hex');
        definitions.set(key, {
          source,
          languageVersion: '0.1.0',
          runtime: identifier(data.runtime, 64),
        });
        return key;
      });
    } else {
      definitionIds = list(row.definitionIds, 4).map(text);
      if (!definitionIds.length || definitionIds.some((key) => !definitions.has(key))) {
        invalid('Snapshot is missing a baseline definition.');
      }
    }
    observations.push({
      observationId,
      activationExpectation: /^\[awaiting-code\]\r?\n/.test(description)
        ? 'awaiting_code'
        : 'current_code',
      definitionIds,
    });
  }
  if (local && !seen.size) invalid('Expected a nonempty SIL document.');
  return {
    ...(local ? {} : { scopeId: identifier(data.scopeId), revision }),
    observations,
    definitions,
    skipped,
  };
}

async function inspect(root: string, candidates: Candidate[], adapter: typeof checkNode) {
  if (!candidates.length) return [];
  const findings = await adapter(root, candidates);
  if (findings.length !== candidates.length) {
    throw new CliError('incomplete_check', 'The runtime checker returned incomplete results.');
  }
  return findings;
}

export async function checkTree(root: string, input: unknown): Promise<void> {
  const { observations, definitions, skipped, ...scope } = readInput(input);
  const node: Candidate[] = [];
  const python: Candidate[] = [];
  const findings = new Map<string, Finding>();
  const checked = new Set<string>();
  for (const { observationId, definitionIds } of observations) {
    for (const definitionId of definitionIds) {
      if (checked.has(definitionId)) continue;
      checked.add(definitionId);
      const { languageVersion, runtime, source } = definitions.get(definitionId)!;
      const batch = runtime === 'node' ? node : runtime === 'python' ? python : undefined;
      if (!batch || languageVersion !== '0.1.0') {
        findings.set(definitionId, {
          status: 'unsupported',
          reason: 'Unknown runtime or SIL version.',
        });
        continue;
      }
      const target = record(document(source).data.target);
      const moduleId = text(target.module);
      text(target.symbol);
      batch.push({ observationId, definitionId, moduleId, runtime, source });
    }
  }
  for (const [batch, adapter] of [
    [node, checkNode],
    [python, checkPython],
  ] as const) {
    const results = await inspect(root, batch, adapter);
    batch.forEach(({ definitionId }, index) => {
      const finding = results[index];
      findings.set(definitionId, {
        ...finding,
        ...diagnosticLocation(finding.file, finding.parameters, finding.parametersTruncated),
      });
    });
  }
  const counts = {
    compatible: 0,
    incompatible: 0,
    unknown: 0,
    unsupported: 0,
    skipped: skipped.length,
  };
  const rows = observations.map(({ definitionIds, ...observation }) => {
    const candidates = definitionIds.map((definitionId) => ({
      definitionId,
      runtime: definitions.get(definitionId)!.runtime,
      ...findings.get(definitionId)!,
    }));
    // Only a definite mismatch lets us predict selection of the next offer.
    const first = candidates.find((candidate) => candidate.status !== 'incompatible');
    const status = first?.status ?? 'incompatible';
    counts[status]++;
    return {
      ...observation,
      status,
      selectedDefinitionId: first?.status === 'compatible' ? first.definitionId : undefined,
      candidates,
    };
  });
  const lines = [
    'Advisory source check only. Use observations validate for SIL and observations verify after rollout.',
    ...(scope.scopeId ? [`Scope ${plainText(scope.scopeId)}, revision ${scope.revision}`] : []),
    Object.entries(counts)
      .map(([key, count]) => `${count} ${key}`)
      .join(', '),
  ];
  if (!rows.length) lines.push('No enabled Observations to check.');
  for (const row of rows) {
    const pending = row.activationExpectation === 'awaiting_code' ? ' (awaiting code)' : '';
    lines.push(`${plainText(row.observationId)}: ${row.status}${pending}`);
    for (const [index, candidate] of row.candidates.entries()) {
      const selected = candidate.definitionId === row.selectedDefinitionId ? ' (selected)' : '';
      const omitted = candidate.fileOmitted ? ' (path omitted)' : '';
      const where = candidate.file
        ? ` ${candidate.file}${candidate.line ? ':' + candidate.line : ''}`
        : '';
      lines.push(
        plainText(
          `  #${index + 1} ${candidate.runtime}${where}${omitted}: ${candidate.status}${selected} — ${candidate.reason}`
        )
      );
    }
  }
  for (const item of skipped)
    lines.push(`${plainText(item.observationId)}: skipped (${item.reason})`);
  result({ advisory: true, ...scope, counts, observations: rows, skipped }, lines.join('\n'));
}
