import { readFile, mkdir, writeFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { generate } from 'orval';

const root = process.env.STRUCT_CLI_CONTRACTS || '../contracts/cli';
await mkdir('src/generated', { recursive: true });
for (const kind of ['cloud', 'core']) {
  const path = resolve(root, kind + '.json');
  const target = JSON.parse(await readFile(path, 'utf8'));
  if (target.openapi !== '3.1.0' || target.servers || !Object.keys(target.paths).length) {
    throw Error('Expected a projected CLI contract at ' + path);
  }
  const ids = new Set();
  Object.values(target.paths).forEach((item) =>
    Object.values(item).forEach((op) => {
      const id = op.operationId;
      const allowed =
        kind === 'cloud'
          ? ['read', 'write', 'admin', 'public'].includes(op['x-struct-access'])
          : op['x-struct-status'] === 'first_release' && op['x-struct-credential'];
      if (!allowed || !id || ids.has(id)) throw Error('Unexpected operation in ' + path);
      ids.add(id);
    })
  );
  JSON.stringify(target, (key, value) => {
    if (
      key === '$ref' &&
      (!/^#\/components\/schemas\/[\w.-]+$/.test(value) ||
        !Object.hasOwn(target.components.schemas, value.split('/').at(-1)))
    ) {
      throw Error('Only local schema references are supported');
    }
    if (['$dynamicRef', '$id', '$schema'].includes(key)) throw Error('Unexpected reference scope');
    return value;
  });
  await generate({
    input: { target },
    output: {
      mode: 'single',
      target: './src/generated/' + kind + '.ts',
      client: 'axios-functions',
      override: { header: false },
    },
  });
}

// The two clients expose different subsets. Cloud routing follows the public
// endpoint inventory, including operations used only by the Cloud client.
const inventory = new URL('../../crates/struct-api/contract/endpoints.json', import.meta.url);
const { format, base_path, endpoints } = JSON.parse(await readFile(inventory, 'utf8'));
if (format !== 'struct-api-contract/1' || base_path !== '/api') {
  throw Error('Unexpected API endpoint inventory');
}

// New groups stay on the main API until Cloud serves them on the observability origin.
const hostedGroups = new Set([
  'api-keys',
  'dashboards',
  'explore',
  'ingest-keys',
  'monitors',
  'notification-groups',
  'observations',
  'slos',
  'telemetry',
]);
const routes = endpoints
  .filter(({ group, status }) => hostedGroups.has(group) && status === 'first_release')
  .map(({ method, path }) => [method, path]);
await writeFile(
  'src/generated/routes.ts',
  'export const OBSERVABILITY_ROUTES = ' + JSON.stringify(routes) + ' as const;\n'
);
