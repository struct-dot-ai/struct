import { readFile, mkdir, writeFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { generate } from 'orval';

const root = process.env.STRUCT_CLI_CONTRACTS || '../contracts/cli';
await mkdir('src/generated', { recursive: true });
const operations = {};
for (const kind of ['cloud', 'core']) {
  const path = resolve(root, kind + '.json');
  const target = JSON.parse(await readFile(path, 'utf8'));
  if (target.openapi !== '3.1.0' || target.servers || !Object.keys(target.paths).length) {
    throw Error('Expected a projected CLI contract at ' + path);
  }
  const ids = new Set();
  operations[kind] = Object.entries(target.paths).flatMap(([route, item]) =>
    Object.entries(item).map(([method, op]) => {
      const id = op.operationId;
      const allowed =
        kind === 'cloud'
          ? ['read', 'write', 'admin', 'public'].includes(op['x-struct-access'])
          : op['x-struct-status'] === 'first_release' && op['x-struct-credential'];
      if (!allowed || !id || ids.has(id)) throw Error('Unexpected operation in ' + path);
      ids.add(id);
      return [method.toUpperCase(), route];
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

// Cloud serves the shared methods on its observability origin. Cloud-only
// operations, including usage and archive, stay on the primary origin.
const shared = operations.core.filter(([method, path]) =>
  operations.cloud.some(([verb, route]) => verb === method && path === route)
);
await writeFile(
  'src/generated/routes.ts',
  'export const OBSERVABILITY_ROUTES = ' + JSON.stringify(shared) + ' as const;\n'
);
