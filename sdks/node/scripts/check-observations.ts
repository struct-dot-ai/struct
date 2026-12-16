/**
 * Offline binding check. Use the test compiler and Node capture core with the
 * registration facts the transformer would emit. Never load or evaluate application code.
 */
import { lstatSync, readFileSync, realpathSync } from 'node:fs';
import { join } from 'node:path';
import { parseArgs } from 'node:util';

import { bundleReason, nodeFormat } from '../src/observations/post-build.js';
import { Core } from '../src/observations/runtime/core/core.js';
import { transform, type GuardSite, type SkippedFunction } from '../src/observations/transform/transform.js';
import { observationsTarget } from '../src/observations/transform/webpack-loader.js';
import { cleanupHarness, compile, configPackage, rawJson } from '../test/observations/runtime-harness.js';

interface Observation {
  id: string;
  enabled?: boolean;
  versions: { definition: { target: { module: string; symbol: string } }; retire_at?: string }[];
}

type Evidence = { unknown: string } | { sites: GuardSite[]; skipped: SkippedFunction[] };

function inspect(root: string, name: string, moduleId: string): Evidence {
  if (!moduleId.startsWith(name + '/')) return { unknown: 'different_package' };
  const path = moduleId.slice(name.length + 1);
  const parts = path.split('/');
  if (/[\\:\0]/.test(path) || parts.some(p => !p || p === '.' || p === '..')) {
    return { unknown: 'invalid_path' };
  }
  const filename = join(root, ...parts);
  // Reject symlinks, nested packages and non-files before the loader reads any manifests.
  let directory = root;
  for (const part of parts.slice(0, -1)) {
    directory = join(directory, part);
    if (!lstatSync(directory, { throwIfNoEntry: false })?.isDirectory()) return { unknown: 'missing_directory_or_link' };
    if (lstatSync(join(directory, 'package.json'), { throwIfNoEntry: false })) return { unknown: 'nested_package' };
  }
  if (!lstatSync(filename, { throwIfNoEntry: false })?.isFile()) return { unknown: 'missing_file_or_link' };
  const target = observationsTarget({ resourcePath: filename, rootContext: root, options: {} });
  if (target?.moduleId !== moduleId) return { unknown: 'excluded_or_different_module' };
  const source = readFileSync(filename, 'utf8');
  if (bundleReason(source, undefined)) return { unknown: 'bundle' };
  const format = /\.[cm]?js$/.test(path) ? nodeFormat(filename, source) : undefined;
  const result = transform(source, { filename, packageName: name, pathInPackage: path, format });
  // The load hook registers named skips even for modules whose source stays untouched.
  if ('unchanged' in result) {
    return result.skipped?.length ? { sites: [], skipped: result.skipped } : { unknown: result.reason };
  }
  return { sites: result.sites, skipped: result.skipped };
}

function check(file: string, root: string) {
  const manifest = join(root, 'package.json');
  if (!lstatSync(manifest).isFile()) throw new Error('Expected a regular package.json at --root');
  const { name } = JSON.parse(readFileSync(manifest, 'utf8'));
  if (typeof name !== 'string' || !name) throw new Error('Expected a named package at --root');
  // Preserve authored numeric tokens, including 64-bit literals, through the helper's JSON round trip.
  const document = JSON.parse(readFileSync(file, 'utf8'), (_key, value, context?: { source?: string }) =>
    typeof value === 'number' && typeof context?.source === 'string' && context.source !== String(value)
      ? rawJson(context.source) : value);
  const observations: Observation[] = document.observations;
  if (document.version !== '0.1.0' || document.runtime !== 'node' || !Array.isArray(observations) || !observations.length) {
    throw new Error('Expected a Node SIL 0.1.0 document with observations');
  }
  const modules = new Map<string, Evidence>();
  const ids = new Set<string>();
  const definitions = observations.flatMap(o => {
    if (typeof o.id !== 'string' || !o.id || ids.has(o.id) || !Array.isArray(o.versions) ||
        !o.versions.length || (o.enabled !== undefined && typeof o.enabled !== 'boolean')) {
      throw new Error('Expected distinct Observation IDs with nonempty versions and optional boolean enabled');
    }
    ids.add(o.id);
    return o.versions.map(v => {
      if (v.retire_at !== undefined) throw new Error('Scheduled retirement is outside this experiment');
      return { observation: o.id, definition: v.definition };
    });
  });
  const records = compile(definitions, true);
  const core = new Core(() => null);
  const failure = core.configure({ resource: [] });
  if (failure) throw new Error(failure);
  for (const { definition: { target } } of definitions) {
    if (modules.has(target.module)) continue;
    const evidence = inspect(root, name, target.module);
    modules.set(target.module, evidence);
    if ('sites' in evidence) {
      core.registerModule(target.module, { sites: evidence.sites, unguarded: evidence.skipped });
    }
  }
  const { payload, ...sizes } = configPackage(records, observations.map(({ id, enabled }) => ({
    id, enabled,
    definitions: records.filter(record => record.observation === id).map(record => record.record.artifact.definition_id),
  })));
  const descriptor = Buffer.from(JSON.stringify({
    format: 'struct-config/1', kind: 'full', scope: { incarnation: 'offline' }, ...sizes,
  }));
  const refused = core.init(descriptor, payload);
  if (refused) throw new Error(refused);
  const selections = core.health().selections;
  return observations.map(({ id, versions }) => {
    const selection = selections.find(item => item.observation === id);
    if (!selection) throw new Error('No SDK selection for ' + id);
    const candidates = selection.candidates.map(candidate => {
      const target = versions[candidate.index].definition.target;
      const evidence = modules.get(target.module)!;
      if ('unknown' in evidence) return { ...candidate, target, unknown: evidence.unknown };
      const site = evidence.sites.find(site => site.symbol === target.symbol);
      const skip = evidence.skipped.find(skip => skip.symbol === target.symbol);
      return { ...candidate, target, line: site?.line ?? skip?.line, params: site?.params, skip: skip?.detail };
    });
    const selectedIndex = selection.unbound ? undefined : candidates.find(c => c.state === 'selected')?.index;
    // A missing earlier module could displace a fallback if it is generated or loaded later.
    const uncertain = candidates.some(c => c.state === 'pending' || c.code === 'install_failed');
    let status = 'unknown';
    if (selection.outcome === 'stopped') status = 'stopped';
    else if (!uncertain && selectedIndex !== undefined) status = selectedIndex === 0 ? 'compatible' : 'fallback';
    else if (!uncertain && (selection.unbound || selection.outcome === 'unavailable')) status = 'incompatible';
    return { id, status, selectedIndex, unbound: selection.unbound, candidates };
  });
}

try {
  const { values } = parseArgs({ options: { root: { type: 'string' }, file: { type: 'string' } } });
  if (!values.root || !values.file) throw new Error('Usage: check-observations.ts --root <package> --file <node.json>');
  const observations = check(values.file, realpathSync(values.root));
  console.log(JSON.stringify({ mode: 'static_binding_only', observations }, null, 2));
} catch (error) {
  console.error(error instanceof Error ? error.message : 'Observation check failed');
  process.exitCode = 1;
} finally {
  cleanupHarness();
}
