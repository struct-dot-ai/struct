/**
 * `struct collector install|presets`: set up the Struct Collector, the upstream OpenTelemetry
 * Collector with Struct's configuration (https://github.com/struct-dot-ai/struct-otel-collector).
 *
 * `install` creates a telemetry-only API key for the collector and
 * prints the install commands for one platform with the chosen presets filled in. The key is
 * never inside a printed command: the commands read it from STRUCT_INGEST_KEY, from standard
 * input or from a file. Without --json and --key-file the key is the only line on stdout, so
 * `export STRUCT_INGEST_KEY=$(struct collector install …)` keeps it in the shell; the commands go
 * to stderr. With --key-file the key goes to a new file readable only by its owner, and the
 * commands, which read that file, go to stdout. --no-key prints only the commands, for a
 * key you already have.
 */

import { open, unlink } from 'node:fs/promises';
import path from 'node:path';
import { createApiKeyApiKeysPost } from '../generated/cloud.js';
import { callAdmin } from '../api/admin.js';
import { resolveCredential } from '../auth/credentials.js';
import {
  CliError,
  info,
  isJsonOutput,
  plainText,
  result,
  shellArg,
  usageError,
} from '../cli/runtime.js';
import { selectedCommand } from '../config/target.js';
import { KEY_PRESETS } from './keys.js';

/**
 * The Struct Collector release the printed commands install: `<upstream>-<n>`, the version in
 * the collector repository's chart/struct-otel-collector/Chart.yaml. Move it with each release
 * of that repository (its tag `v<version>`), and the presets below with its config/presets/.
 */
export const COLLECTOR_VERSION = '0.165.0-1';

const REPOSITORY = 'https://github.com/struct-dot-ai/struct-otel-collector';
const IMAGE = 'docker.io/structai/struct-otel-collector';
const IMAGE_COPY = 'ghcr.io/struct-dot-ai/struct-otel-collector';
const CHART_REPOSITORY = 'https://struct-dot-ai.github.io/struct-otel-collector';
// The short address redirects to the latest release's installer; the chart and the image stay pinned.
const INSTALLER = 'https://struct.ai/install/collector.sh';

export const PLATFORMS = ['linux', 'kubernetes', 'docker'] as const;
export type Platform = (typeof PLATFORMS)[number];

/** The collector's presets (config/presets/<name>.yaml), and where each one can run. */
export const PRESETS: Record<string, { what: string; platforms: Platform[] }> = {
  hosts: {
    what: 'CPU, memory, disk, filesystem and network of the machine',
    platforms: ['linux', 'docker'],
  },
  docker: {
    what: 'per-container CPU, memory, network and I/O from the Docker Engine',
    platforms: ['linux', 'docker'],
  },
  'kubernetes-node': {
    what: "a node's pods and containers, and pod logs (always on in Kubernetes)",
    platforms: ['kubernetes'],
  },
  'kubernetes-cluster': {
    what: 'cluster-wide workload and node state, and events (always on in Kubernetes)',
    platforms: ['kubernetes'],
  },
  postgres: { what: 'PostgreSQL server metrics', platforms: ['linux', 'kubernetes', 'docker'] },
  mysql: { what: 'MySQL and MariaDB server metrics', platforms: ['linux', 'kubernetes', 'docker'] },
  redis: { what: 'Redis and Valkey server metrics', platforms: ['linux', 'kubernetes', 'docker'] },
  mongodb: { what: 'MongoDB server metrics', platforms: ['linux', 'kubernetes', 'docker'] },
  kafka: {
    what: 'Kafka cluster metrics over the Kafka protocol',
    platforms: ['linux', 'kubernetes', 'docker'],
  },
  redpanda: {
    what: "a Redpanda broker's own metrics",
    platforms: ['linux', 'kubernetes', 'docker'],
  },
  clickhouse: {
    what: "a self-hosted ClickHouse server's metrics",
    platforms: ['linux', 'kubernetes', 'docker'],
  },
  temporal: {
    what: "a self-hosted Temporal server's metrics",
    platforms: ['linux', 'kubernetes', 'docker'],
  },
  nginx: {
    what: 'NGINX connections and requests from its stub_status page',
    platforms: ['linux', 'kubernetes', 'docker'],
  },
  prometheus: {
    what: 'one Prometheus endpoint, scraped',
    platforms: ['linux', 'kubernetes', 'docker'],
  },
  otlp: {
    what: 'OTLP from your own applications, passed on to Struct',
    platforms: ['linux', 'docker'],
  },
};

const DEFAULT_PRESETS: Record<Platform, string[]> = {
  linux: ['hosts'],
  kubernetes: [],
  docker: ['hosts'],
};
const WHY_NOT: Record<string, string> = {
  hosts: 'in Kubernetes the node figures come from the kubelet (kubernetes-node, always on)',
  docker: 'in Kubernetes the node collector reads the containers (kubernetes-node, always on)',
  otlp: 'the chart does not expose the OTLP receiver',
  'kubernetes-node': 'it is for the Helm chart (--platform kubernetes)',
  'kubernetes-cluster': 'it is for the Helm chart (--platform kubernetes)',
};

/** Names stamped on what the collector sends, and written into shell commands. */
const NAME = /^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$/;

export interface CollectorInstallOptions {
  platform?: string;
  presets?: string;
  environment?: string;
  clusterName?: string;
  keyName?: string;
  keyFile?: string;
  key?: boolean;
}

export function parsePresets(platform: Platform, value: string | undefined): string[] {
  const asked =
    value === undefined
      ? DEFAULT_PRESETS[platform]
      : value
          .split(',')
          .map((name) => name.trim())
          .filter(Boolean);
  const unknown = asked.filter((name) => !(name in PRESETS));
  if (unknown.length) {
    throw usageError(
      `Unknown preset ${unknown.map((name) => `"${plainText(name)}"`).join(', ')}. Presets: ${Object.keys(PRESETS).join(', ')}.`
    );
  }
  for (const name of asked) {
    // The chart always loads its own two; naming them again is harmless.
    if (platform === 'kubernetes' && name.startsWith('kubernetes-')) continue;
    if (!PRESETS[name].platforms.includes(platform)) {
      throw usageError(
        `The ${name} preset does not run with --platform ${platform}: ${WHY_NOT[name]}.`
      );
    }
  }
  return [
    ...new Set(
      asked.filter((name) => !(platform === 'kubernetes' && name.startsWith('kubernetes-')))
    ),
  ];
}

function checkedName(flag: string, value: string | undefined): string | undefined {
  if (value === undefined) return undefined;
  if (!NAME.test(value)) {
    throw usageError(
      `${flag} must be letters, digits, ".", "_" or "-", starting with a letter or digit, at most 63 characters.`
    );
  }
  return value;
}

export interface Plan {
  platform: Platform;
  presets: string[];
  environment?: string;
  clusterName?: string;
  keyFile?: string;
}

/** The install commands, one per line, as a person types them. None holds the key. */
export function installCommands(plan: Plan): string[] {
  const { platform, presets, environment, clusterName, keyFile } = plan;
  if (platform === 'linux') {
    const args = ['--presets', presets.join(',')];
    if (environment) args.push('--environment', environment);
    if (keyFile) {
      return [
        `curl -fsSL ${INSTALLER} | sudo bash -s -- ${args.join(' ')} --ingest-key-file ${shellArg(keyFile)}`,
      ];
    }
    return [
      `curl -fsSL ${INSTALLER} | sudo --preserve-env=STRUCT_INGEST_KEY bash -s -- ${args.join(' ')}`,
    ];
  }
  if (platform === 'kubernetes') {
    const sets = [
      ...(environment ? [`--set environment=${environment}`] : []),
      ...(clusterName ? [`--set clusterName=${clusterName}`] : []),
      ...(presets.length
        ? [`--set 'cluster.presets={kubernetes-cluster,${presets.join(',')}}'`]
        : []),
    ];
    const install = [
      'helm install struct-otel-collector struct/struct-otel-collector',
      `--version ${COLLECTOR_VERSION} --namespace struct --create-namespace`,
      keyFile ? `--set-file ingest.key=${shellArg(keyFile)}` : '--set-file ingest.key=/dev/stdin',
      ...sets,
    ].join(' ');
    return [
      `helm repo add struct ${CHART_REPOSITORY}`,
      'helm repo update struct',
      keyFile ? install : `printf '%s' "$STRUCT_INGEST_KEY" | ${install}`,
    ];
  }
  const run = [
    'docker run -d --name struct-otel-collector --restart unless-stopped -e STRUCT_INGEST_KEY',
  ];
  if (environment) {
    run.push(
      `-e OTEL_RESOURCE_ATTRIBUTES=deployment.environment.name=${environment},deployment.environment=${environment}`
    );
  }
  if (presets.includes('hosts')) run.push('-v /:/hostfs:ro -e STRUCT_HOSTS_ROOT_PATH=/hostfs');
  if (presets.includes('docker')) {
    run.push(
      '-v /var/run/docker.sock:/var/run/docker.sock:ro --group-add "$(stat -c %g /var/run/docker.sock)"'
    );
  }
  if (presets.includes('otlp')) {
    // Inside the container the receiver listens on every address; outside, only this machine reaches it.
    run.push(
      '-e STRUCT_OTLP_GRPC_ENDPOINT=0.0.0.0:4317 -e STRUCT_OTLP_HTTP_ENDPOINT=0.0.0.0:4318',
      '-p 127.0.0.1:4317:4317 -p 127.0.0.1:4318:4318'
    );
  }
  run.push(
    `${IMAGE}:${COLLECTOR_VERSION}`,
    '--config=/etc/struct-otel-collector/config.yaml',
    ...presets.map((name) => `--config=/etc/struct-otel-collector/presets/${name}.yaml`)
  );
  const command = run.join(' ');
  return [keyFile ? `STRUCT_INGEST_KEY="$(cat ${shellArg(keyFile)})" ${command}` : command];
}

async function writeKeyFile(file: string, token: string): Promise<void> {
  let handle;
  try {
    // A new file only, readable by its owner alone: never replace one that may hold another key.
    handle = await open(file, 'wx', 0o600);
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code;
    throw new CliError(
      code === 'EEXIST' ? 'key_file_exists' : 'key_file_unwritable',
      code === 'EEXIST'
        ? `${plainText(file)} already exists; give a path for a new file. No key was created.`
        : `Cannot create ${plainText(file)} (${code ?? 'error'}). No key was created.`
    );
  }
  try {
    await handle.writeFile(`${token}\n`);
  } finally {
    await handle.close();
  }
}

/** Refuse a key file that cannot be created before a key exists, so no key is created for nothing. */
async function checkKeyFileFree(file: string): Promise<void> {
  try {
    const probe = await open(file, 'wx', 0o600);
    await probe.close();
    await unlink(file);
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code;
    throw new CliError(
      code === 'EEXIST' ? 'key_file_exists' : 'key_file_unwritable',
      code === 'EEXIST'
        ? `${plainText(file)} already exists; give a path for a new file. No key was created.`
        : `Cannot create ${plainText(file)} (${code ?? 'error'}). No key was created.`
    );
  }
}

export async function collectorInstallCommand(options: CollectorInstallOptions): Promise<void> {
  const platform = options.platform as Platform | undefined;
  if (!platform || !PLATFORMS.includes(platform)) {
    throw usageError(`--platform is required: ${PLATFORMS.join(', ')}.`);
  }
  const presets = parsePresets(platform, options.presets);
  if (platform !== 'kubernetes' && presets.length === 0) {
    throw usageError('--presets needs at least one preset.');
  }
  const environment = checkedName('--environment', options.environment);
  const clusterName = checkedName('--cluster-name', options.clusterName);
  if (clusterName && platform !== 'kubernetes') {
    throw usageError('--cluster-name is for --platform kubernetes.');
  }
  const createKey = options.key !== false;
  if (!createKey && options.keyFile !== undefined) {
    throw usageError('--key-file writes a new key: it cannot go with --no-key.');
  }
  if (options.keyFile !== undefined && !options.keyFile.trim()) {
    throw usageError('--key-file needs a path.');
  }
  const keyFile = options.keyFile ? path.resolve(options.keyFile) : undefined;
  const plan: Plan = { platform, presets, environment, clusterName, keyFile };
  const commands = installCommands(plan);
  const summary = {
    type: 'collector_install',
    platform,
    version: COLLECTOR_VERSION,
    presets,
    environment: environment ?? null,
    clusterName: clusterName ?? null,
    commands,
  };

  if (!createKey) {
    if (isJsonOutput()) {
      result({ ...summary, key: null });
      return;
    }
    info(
      'Set STRUCT_INGEST_KEY to an API key with telemetry:write or an existing ingest key, then run:'
    );
    result(null, commands.join('\n'));
    printNotes(plan);
    return;
  }

  if (keyFile) await checkKeyFileFree(keyFile);
  const name =
    options.keyName?.trim() ||
    `Struct Collector (${platform}${environment ? `, ${environment}` : ''})`;
  if ([...name].length > 255) throw usageError('--key-name must be at most 255 characters.');
  const credential = await resolveCredential();
  const created = await callAdmin(
    (request) =>
      createApiKeyApiKeysPost(
        {
          name,
          description: `Struct Collector ${COLLECTOR_VERSION}, ${platform}`,
          scopes: KEY_PRESETS['telemetry-only'],
        },
        request
      ),
    credential,
    'key management'
  );
  const key = { id: created.id, name: created.name, prefix: created.prefix };

  if (keyFile) {
    await writeKeyFile(keyFile, created.token);
    if (isJsonOutput()) {
      result({ ...summary, key, keyFile });
      return;
    }
    info(
      `Created telemetry-only API key "${plainText(created.name)}" (${created.id}) and wrote it to ${plainText(keyFile)}, readable by you only.`
    );
    info(`Revoke it with \`${selectedCommand()} keys api revoke ${created.id}\`. Then run:`);
    result(null, commands.join('\n'));
    printNotes(plan);
    return;
  }

  if (isJsonOutput()) {
    // The one time Struct returns the secret: the caller must store `token` now.
    result({ ...summary, key, token: created.token });
    return;
  }
  info(
    `Created telemetry-only API key "${plainText(created.name)}" (${created.id}). Struct will not show it again;`
  );
  info(
    `it is the only line on stdout, so \`export STRUCT_INGEST_KEY=$(${selectedCommand()} collector install …)\` keeps it.`
  );
  info(
    `Revoke it with \`${selectedCommand()} keys api revoke ${created.id}\`. With STRUCT_INGEST_KEY set, run:`
  );
  info('');
  for (const command of commands) info(command);
  printNotes(plan);
  result(null, created.token);
}

function printNotes(plan: Plan): void {
  const withSettings = plan.presets.filter((name) => !['hosts', 'docker', 'otlp'].includes(name));
  info('');
  if (withSettings.length) {
    const how = {
      linux: '--set NAME=VALUE, or --settings-file for passwords',
      kubernetes: 'cluster.env in the chart values',
      docker: '-e NAME=VALUE',
    }[plan.platform];
    info(
      `${withSettings.join(', ')} ${withSettings.length === 1 ? 'needs' : 'need'} settings (address, user, password): see the top of config/presets/<name>.yaml in ${REPOSITORY}; pass them with ${how}.`
    );
  }
  if (plan.platform === 'docker')
    info(
      `If Docker Hub limits your pulls, use the same image as ${IMAGE_COPY}:${COLLECTOR_VERSION}.`
    );
  info(`More: ${REPOSITORY}#install`);
}

export function collectorPresetsCommand(): void {
  const rows = Object.entries(PRESETS).map(([name, preset]) => ({
    name,
    description: preset.what,
    platforms: preset.platforms,
  }));
  if (isJsonOutput()) {
    result({ type: 'collector_presets', version: COLLECTOR_VERSION, presets: rows });
    return;
  }
  const width = Math.max(...rows.map((row) => row.name.length));
  result(
    null,
    rows
      .map((row) => `${row.name.padEnd(width)}  ${row.description} (${row.platforms.join(', ')})`)
      .join('\n')
  );
}
