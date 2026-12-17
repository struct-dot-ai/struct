import { lstatSync, readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { isAbsolute, join, relative, sep } from 'node:path';
import { pathToFileURL } from 'node:url';
import { diagnosticLocation, type Candidate, type Finding } from './check-types.js';

interface Site {
  symbol: string;
  params: (string | null)[];
  line?: number;
}
interface Registration {
  sites: Site[];
  unguarded?: unknown[];
}
interface Registry {
  registerModule(id: string, registration: Registration): number;
  check(input: unknown): { state: string; code: string | null; site: number };
}

// Use the CLI's pinned SDK, never a dependency or config file from the checkout.
// The SDK doesn't yet export a checker. Keep the internal imports and ABI here.
async function nodeSdk() {
  const loader = createRequire(import.meta.url).resolve(
    '@struct-ai/sdk/observations/webpack-loader'
  );
  // If optional dependencies were omitted, resolution can find another SDK
  // higher in the installation tree. Check the ABI before executing the loader.
  const sdk = createRequire(loader);
  const manifest = createRequire(import.meta.url)('../../package.json');
  const { name, version } = sdk('../../../../package.json');
  if (name !== '@struct-ai/sdk' || typeof version !== 'string' ||
      version !== manifest.optionalDependencies['@struct-ai/sdk'])
    throw new Error('Missing pinned SDK');
  const { observationsTarget } = sdk(loader) as {
    observationsTarget(input: {
      resourcePath: string;
      rootContext: string;
      options: object;
    }): { moduleId: string } | null;
  };
  const { Core } = sdk('../runtime/core/core.js') as { Core: new (trace: () => null) => Registry };
  type Comments = { value: string }[];
  const { transform } = sdk('./transform.js') as {
    transform(
      source: string,
      options: {
        filename: string;
        packageName: string;
        pathInPackage: string;
        sourceMap?: (comments: Comments) => unknown;
        format?: string;
      }
    ): ({ sites: Site[] } | { unchanged: true; reason: string }) & { skipped?: unknown[] };
  };
  const { bundleReason, nodeFormat } = sdk('../post-build.js') as {
    bundleReason(source: string, map?: unknown): string | null;
    nodeFormat(filename: string, source: string): string;
  };
  const { earlierSourceMap } = sdk('../earlier-source-map.js') as {
    earlierSourceMap(comments: Comments, url: string, guard: (file: string) => void): unknown;
  };
  function sourceMap(root: string, filename: string, comments: Comments) {
    return earlierSourceMap(comments, pathToFileURL(filename).href, (map) => {
      // The SDK calls this before reading an external map. It returns null if
      // this guard throws, or the directive uses a non-file URL.
      const rel = relative(root, map);
      if (isAbsolute(rel) || rel.split(sep).includes('..')) throw new Error('Outside root');
      let directory = root;
      for (const part of rel.split(sep).slice(0, -1)) {
        directory = join(directory, part);
        if (!lstatSync(directory).isDirectory()) throw new Error('Not a directory');
      }
      const stat = lstatSync(map);
      if (!stat.isFile() || stat.size > MAX_FILE) throw new Error('Invalid source map');
    });
  }
  return {
    sourceMap,
    observationsTarget,
    Core,
    transform,
    bundleReason,
    nodeFormat,
    version,
  };
}

const MAX_FILE = 4 * 1024 * 1024;
const MAX_MANIFEST = 1024 * 1024;

function packageInfo(root: string): { name: string; type: unknown } | undefined {
  const file = join(root, 'package.json');
  try {
    const stat = lstatSync(file);
    if (stat.isFile() && stat.size <= MAX_MANIFEST) {
      const { name, type } = JSON.parse(readFileSync(file, 'utf8'));
      if (typeof name === 'string' && name) return { name, type };
    }
  } catch {
    // Missing, unreadable or invalid manifest. Do not guess the module prefix.
  }
}

interface Phase {
  at?: { event: string };
  capture?: Record<string, { read: unknown }>;
  when?: unknown;
  emit?: { metrics?: { when?: unknown }[] };
}
interface Definition extends Phase {
  target: { module: string; symbol: string };
  start?: Phase;
  on?: Phase[];
  end?: { events?: string[] };
}

// Project validated SIL into exactly the inputs consumed by Core.check. This isn't
// compilation. In particular literals in outputs must never be treated as reads.
function binding(definition: Definition) {
  const points = [...(definition.end?.events ?? [])];
  const args = new Set<string>();
  function reads(value: unknown) {
    if (typeof value === 'string') {
      const key = /^args\[(['"])(.*?)\1\]/.exec(value);
      if (key) args.add(key[2]);
      else if (/^(args|locals)\b/.test(value)) throw new Error('Unsupported read');
    } else if (value && typeof value === 'object') {
      const choice = value as { if?: unknown; then?: unknown; else?: unknown };
      condition(choice.if);
      reads(choice.then);
      reads(choice.else);
    }
  }
  // Only present and is_null predicates carry paths. Other operands can
  // include arbitrary strings such as "args['ghost']" as literal values.
  function condition(value: unknown) {
    if (!value || typeof value !== 'object') return;
    const rule = value as {
      present?: { path?: string };
      is_null?: { path?: string };
      and?: unknown[];
      or?: unknown[];
      not?: unknown;
    };
    reads(rule.present?.path);
    reads(rule.is_null?.path);
    rule.and?.forEach(condition);
    rule.or?.forEach(condition);
    condition(rule.not);
  }
  for (const phase of [definition, definition.start, ...(definition.on ?? [])]) {
    if (!phase) continue;
    if (phase.at) points.push(phase.at.event);
    for (const capture of Object.values(phase.capture ?? {})) reads(capture.read);
    condition(phase.when);
    for (const metric of phase.emit?.metrics ?? []) condition(metric.when);
  }
  if (!points.length || points.some((p) => typeof p !== 'string')) throw new Error('Invalid point');
  return {
    artifact: {
      definition: {
        target: definition.target,
        reads: [...args].map((key) => ({ root: 'args', steps: [['key', key]] })),
      },
      requirements: { runtime: 'node', points },
    },
  };
}

type Evidence = { unknown: string } | { file: string; sites: Site[] };

export async function checkNode(root: string, candidates: Candidate[]): Promise<Finding[]> {
  const info = packageInfo(root);
  if (!info)
    return candidates.map(() => ({ status: 'unknown', reason: 'missing_or_invalid_package' }));
  const { name, type } = info;
  const sdk = await nodeSdk().catch(() => null);
  if (!sdk)
    return candidates.map(() => ({ status: 'unknown', reason: 'node_checker_unavailable' }));
  const { sourceMap, observationsTarget, Core, transform, bundleReason, nodeFormat, version } = sdk;
  function inspect(moduleId: string, packageName: string, registry: Registry): Evidence {
    if (!moduleId.startsWith(packageName + '/')) return { unknown: 'different_package' };
    const file = moduleId.slice(packageName.length + 1);
    const parts = file.split('/');
    if (/[\\:\0]/.test(file) || parts.some((p) => !p || p === '.' || p === '..')) {
      return { unknown: 'invalid_path' };
    }
    const filename = join(root, file);
    let packageType = type;
    let directory = root;
    for (const part of parts.slice(0, -1)) {
      directory = join(directory, part);
      if (!lstatSync(directory, { throwIfNoEntry: false })?.isDirectory())
        return { unknown: 'missing_directory_or_link' };
      const manifest = join(directory, 'package.json');
      const stat = lstatSync(manifest, { throwIfNoEntry: false });
      if (stat) {
        if (!stat.isFile() || stat.size > MAX_MANIFEST) return { unknown: 'unsafe_manifest' };
        // Type-only manifests set the module format without changing the package ID.
        const nested = JSON.parse(readFileSync(manifest, 'utf8'));
        if (typeof nested?.name === 'string' && nested.name) return { unknown: 'nested_package' };
        packageType = nested?.type;
      }
    }
    const stat = lstatSync(filename, { throwIfNoEntry: false });
    if (!stat?.isFile()) return { unknown: 'missing_file_or_link' };
    if (stat.size > MAX_FILE) return { unknown: 'file_too_large' };
    const target = observationsTarget({ resourcePath: filename, rootContext: root, options: {} });
    if (target?.moduleId !== moduleId) return { unknown: 'excluded_or_different_module' };
    const source = readFileSync(filename, 'utf8');
    if (bundleReason(source)) return { unknown: 'bundle' };
    let refusal: string | undefined;
    // Native Node strips type-only exports before running CommonJS, unlike a
    // compiler that emits strict mode. For an unspecified .ts format, require
    // a guard even in CommonJS before predicting a successful binding.
    const typed = /\.[cm]?ts$/.test(file);
    const format = typed
      ? file.endsWith('.mts') || (file.endsWith('.ts') && packageType === 'module')
        ? 'module'
        : 'commonjs'
      : /\.[cm]?js$/.test(file)
        ? nodeFormat(filename, source)
        : undefined;
    const result = transform(source, {
      filename,
      packageName,
      pathInPackage: file,
      format,
      // Reuse the transformer's own JS, TS or JSX grammar and comment tokens.
      sourceMap(comments) {
        const map = sourceMap(root, filename, comments);
        if (map === null || map === '') refusal = 'source_map_unavailable';
        else if (map !== undefined && bundleReason(source, map)) refusal = 'bundle';
        return refusal ? undefined : map;
      },
    });
    if (refusal) return { unknown: refusal };
    if (typed && 'unchanged' in result && result.reason === 'sloppy_mode')
      return { unknown: 'typed_format_uncertain' };
    if ('unchanged' in result && !result.skipped?.length) return { unknown: result.reason };
    const sites = 'unchanged' in result ? [] : result.sites;
    if (!registry.registerModule(moduleId, { sites, unguarded: result.skipped }))
      return { unknown: 'registration_failed' };
    return { file, sites };
  }
  // Module evidence includes all sites and parameters twice (transform and SDK).
  // Read each module once, retaining only bounded findings when moving to the next.
  const modules = new Map<string, number[]>();
  candidates.forEach(({ moduleId }, index) => {
    const group = modules.get(moduleId);
    if (group) group.push(index);
    else modules.set(moduleId, [index]);
  });
  const findings: Finding[] = [];
  const failed = 'cannot_inspect_definition_or_source';
  for (const [id, indexes] of modules) {
    const registry = new Core(() => null);
    let evidence: Evidence;
    try {
      evidence = inspect(id, name, registry);
    } catch {
      evidence = { unknown: failed };
    }
    for (const index of indexes) {
      if ('unknown' in evidence) {
        findings[index] = { status: 'unknown', reason: evidence.unknown, sdkVersion: version };
        continue;
      }
      try {
        const definition: Definition = JSON.parse(candidates[index].source);
        const result = registry.check(binding(definition));
        const site = evidence.sites.find((s) => s.symbol === definition.target.symbol);
        findings[index] = {
          status:
            result.state === 'selected'
              ? 'compatible'
              : result.state === 'incompatible'
                ? 'incompatible'
                : 'unknown',
          reason: result.code ?? result.state,
          sdkVersion: version,
          line: site?.line,
          ...diagnosticLocation(evidence.file, site?.params),
        };
      } catch {
        findings[index] = { status: 'unknown', reason: failed, sdkVersion: version };
      }
    }
  }
  return findings;
}
