// Build searchable offline guides from the public documentation.
import { createHash } from 'node:crypto';
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, posix, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = dirname(fileURLToPath(import.meta.url));
const cliRoot = resolve(__dirname, '..');
const docsRoot = resolve(
  process.env.STRUCT_CLI_DOCS ||
    (existsSync(resolve(cliRoot, '../docs/docs.json'))
      ? resolve(cliRoot, '../docs')
      : resolve(cliRoot, '../external-docs'))
);
// Older public trees lack profile instructions. Prefer the site's versioned examples
// as soon as its automation reference includes the server and token bindings.
const hasProfileDocs = readFileSync(
  resolve(docsRoot, 'reference/cli-automation.mdx'),
  'utf8'
).includes('STRUCT_TOKEN_OBSERVABILITY_ORIGIN');
const outputPath = resolve(cliRoot, 'src/generated/bundled-docs.ts');
const coreOutputPath = resolve(cliRoot, 'src/generated/core-docs.ts');

/** Curated offline topics bundled into the CLI. */
const TOPICS = [
  { topic: 'quickstart', file: 'quickstart.mdx', aliases: ['start', 'onboarding'] },
  { topic: 'overview', file: 'index.mdx', aliases: ['intro', 'about'] },
  { topic: 'observability', file: 'observability/overview.mdx', aliases: ['obs'] },
  {
    topic: 'instrumentation',
    file: 'observability/instrumentation.mdx',
    aliases: ['send-your-data', 'instrument'],
  },
  {
    topic: 'instrumentation/python',
    file: 'observability/instrumentation/python.mdx',
    aliases: ['python', 'python-sdk'],
  },
  {
    topic: 'instrumentation/typescript',
    file: 'observability/instrumentation/typescript.mdx',
    aliases: ['typescript', 'node', 'ts-sdk'],
  },
  {
    topic: 'instrumentation/opentelemetry',
    file: 'observability/instrumentation/opentelemetry.mdx',
    aliases: ['otel', 'opentelemetry'],
  },
  {
    topic: 'observations',
    file: 'observability/observations/overview.mdx',
    aliases: ['dynamic-instrumentation'],
  },
  {
    topic: 'sil',
    file: 'observability/observations/sil-reference.mdx',
    aliases: ['observations/sil', 'sil-reference'],
  },
  { topic: 'query', file: 'observability/query.mdx', aliases: ['telemetry'] },
  {
    topic: 'query-language',
    file: 'observability/query-language.mdx',
    aliases: ['ql', 'struct-ql'],
  },
  { topic: 'monitors', file: 'observability/monitors/overview.mdx', aliases: ['alerts'] },
  {
    topic: 'monitors/create',
    file: 'observability/monitors/create.mdx',
    aliases: ['create-monitor'],
  },
  {
    topic: 'monitors/delivery',
    file: 'observability/monitors/results-and-delivery.mdx',
    aliases: ['delivery', 'notification-groups'],
  },
  { topic: 'cli', file: 'reference/cli.mdx', aliases: ['cli-overview'] },
  { topic: 'cli/auth', file: 'reference/cli-auth.mdx', aliases: ['auth', 'login', 'init'] },
  { topic: 'cli/connections', file: 'reference/cli-connections.mdx', aliases: ['connections'] },
  { topic: 'cli/monitoring', file: 'reference/cli-monitoring.mdx', aliases: ['monitoring'] },
  { topic: 'cli/customize', file: 'reference/cli-customize.mdx', aliases: ['customize'] },
  { topic: 'cli/automation', file: 'reference/cli-automation.mdx', aliases: ['automation'] },
  { topic: 'plugin', file: 'mcp/plugin.mdx', aliases: ['mcp/plugin'] },
  { topic: 'mcp', file: 'mcp/connect.mdx', aliases: ['mcp-connect'] },
  { topic: 'slack', file: 'integrations/slack.mdx', aliases: [] },
  { topic: 'github', file: 'integrations/github.mdx', aliases: [] },
];

/** Map from docs.struct.ai page paths to bundled CLI topic slugs for readable internal links. */
function topicsByPath(topics) {
  return new Map(topics.map(({ topic, file }) => [`/${file.replace(/\.mdx?$/, '')}`, topic]));
}

function parseFrontmatter(raw) {
  const match = /^---\n([\s\S]*?)\n---\n?/.exec(raw);
  if (!match) return { title: '', description: '', body: raw };
  const header = match[1];
  const field = (name) => {
    const line = new RegExp(`^${name}:\\s*(.+)$`, 'm').exec(header);
    if (!line) return '';
    return line[1].trim().replace(/^['"]|['"]$/g, '');
  };
  return {
    title: field('title'),
    description: field('description'),
    body: raw.slice(match[0].length),
  };
}

/**
 * Strip top-level MDX `import ...` statements and JSX metadata comments (`{/* ... *\/}`)
 * ONLY outside fenced code blocks, capturing default snippet imports
 * (`import Foo from '/snippets/...'`) so their tags (`<Foo />`) can be expanded in-place.
 */
function stripOutsideFenceImports(body) {
  const snippets = new Map();
  const kept = [];
  let inFence = false;
  for (const line of body.split('\n')) {
    if (/^\s*```/.test(line)) {
      inFence = !inFence;
      kept.push(line);
      continue;
    }
    if (!inFence && /^\s*import\s+/.test(line)) {
      const defaultSnippet =
        /^\s*import\s+([A-Z][A-Za-z0-9_]*)\s+from\s+['"](\/snippets\/[^'"]+)['"]\s*;?\s*$/.exec(
          line
        );
      if (defaultSnippet) {
        snippets.set(defaultSnippet[1], defaultSnippet[2]);
      }
      continue;
    }
    if (!inFence && /^\s*\{\/\*[\s\S]*\*\/\}\s*$/.test(line)) {
      continue;
    }
    kept.push(line);
  }
  return { text: kept.join('\n'), snippets };
}

function mdxToAgentMarkdown(raw, pathToTopic, docsCommand, depth = 0) {
  if (depth > 4) {
    throw new Error('Snippet expansion exceeded maximum recursion depth.');
  }
  const { title, description, body } = parseFrontmatter(raw);
  const { text: withoutImports, snippets } = stripOutsideFenceImports(body);

  let text = withoutImports
    // Strip human-only blocks (exact Mintlify .md export semantics).
    .replace(/<Visibility\s+for="humans">[\s\S]*?<\/Visibility>/g, '')
    // Unwrap agent content containers and callout tags cleanly.
    .replace(/<div\s+className="struct-agent-content">/g, '')
    .replace(/<div>/g, '')
    .replace(/<\/div>/g, '')
    .replace(/<Note>/g, '> **Note:**')
    .replace(/<\/Note>/g, '')
    .replace(/<Warning>/g, '> **Warning:**')
    .replace(/<\/Warning>/g, '')
    .replace(/<Tip>/g, '> **Tip:**')
    .replace(/<\/Tip>/g, '');

  // Expand imported MDX snippet components (e.g. <VerifyAppConnection />, <Permissions />).
  for (const [componentName, snippetRel] of snippets.entries()) {
    const snippetPath = resolve(docsRoot, snippetRel.replace(/^\/+/, ''));
    if (!existsSync(snippetPath)) {
      throw new Error(`Referenced MDX snippet not found: ${snippetRel}`);
    }
    const expanded = mdxToAgentMarkdown(
      readFileSync(snippetPath, 'utf8'),
      pathToTopic,
      docsCommand,
      depth + 1
    ).markdown;
    const tagPattern = new RegExp(`<${componentName}\\s*\\/>`, 'g');
    text = text.replace(tagPattern, `\n${expanded}\n`);
  }

  // Rewrite internal /path links keeping the canonical anchored URL alongside `struct docs <topic>`.
  text = text.replace(/\[([^\]]+)\]\((\/[^)#]+)(#[^)]*)?\)/g, (_whole, label, path, hash = '') => {
    const cliTopic = pathToTopic.get(path);
    if (cliTopic) {
      return `[${label}](https://docs.struct.ai${path}${hash}) (\`${docsCommand} ${cliTopic}\`)`;
    }
    return `[${label}](https://docs.struct.ai${path}${hash})`;
  });

  // Collapse excess blank lines.
  text = text.replace(/\n{3,}/g, '\n\n').trim();
  return { title, description, markdown: text };
}

function parseObservationGuide(silDocMarkdown) {
  const rest = silDocMarkdown.slice(silDocMarkdown.indexOf('## Worked examples'));
  const examples = {};
  const headings = [...rest.matchAll(/^### .*?\(`(\w+)`\)\n/gm)];
  if (!headings.length) throw Error('Missing SIL examples');
  for (let i = 0; i < headings.length; i += 1) {
    const name = headings[i][1];
    const start = headings[i].index + headings[i][0].length;
    const end = i + 1 < headings.length ? headings[i + 1].index : rest.length;
    const body = rest.slice(start, end).trim();
    const firstLine =
      body
        .split('\n')
        .find((line) => line.trim())
        ?.trim() ?? '';
    examples[name] = { summary: firstLine, text: body };
  }
  const examplesHeading = silDocMarkdown.indexOf('\n## Worked examples');
  const guideText = (
    examplesHeading >= 0 ? silDocMarkdown.slice(0, examplesHeading) : silDocMarkdown
  ).trim();
  const hash = createHash('sha256').update(`${guideText}\n`).digest('hex').slice(0, 10);
  return {
    version: `observation-guide-${hash}`,
    guide: guideText,
    examples,
  };
}

// The website also covers older installations. Ship only examples for this CLI.
function forVersionSeven(markdown) {
  return markdown
    .replace(
      /^These guides are written for CLI \*\*(?:6\.1\.0|7)\*\*[\s\S]*?(?=^## )/m,
      'These guides describe Struct CLI 7.0.1. Use `struct agent --help` for Agent commands.\n\n'
    )
    .replace(/^## (?:Agent command paths|Choose the command path).*\n[\s\S]*?(?=^## )/m, '')
    .replace(
      /^Run `struct --help`. If it lists `agent`, use the (?:upcoming|CLI 7\.0\.0) Agent paths[\s\S]*?(?=^Monitoring controls)/m,
      ''
    )
    .replace(
      / Check `struct --help` before scheduling .*?The person can also/m,
      ' Use `struct agent automations create` to schedule them. The person can also'
    )
    .replace(/ \((?:upcoming CLI|CLI 7\.0\.0)\) or `[^\n`]+` \(CLI 6\.1\.0\)/g, '')
    .replace(/ \((?:upcoming CLI|CLI 7\.0\.0), `[^\n`]+` on 6\.1\.0\)/g, '')
    .replace(/ once the upcoming CLI release ships;.*$/gm, '.')
    .replace(' (upcoming CLI release; until then, verify with a controlled disposable monitor)', '')
    .replace('`paired_events`, ', '`node_functions`, ')
    .replace(/\s*# upcoming CLI release/g, '')
    .replace(/ \*?\((?:an )?upcoming CLI release\)\*?/gi, '')
    .replace(/\*\*Upcoming CLI release:\*\* /g, '')
    .replace(/ in the upcoming CLI release|, upcoming CLI release/g, '')
    .replace('in the upcoming CLI release, ', '')
    .replace('An upcoming CLI and server release adds', 'Servers supporting this feature accept')
    .replace('`pagerduty` is added;', '')
    .replace('text-mode summary prints)', 'also shown in text mode)')
    .replace(/^\| `struct settings observability .*\n/gm, '')
    .replace('; there is no `struct deploys send` command.', '.')
    .replaceAll('@struct-ai/cli@latest', '@struct-ai/cli@7.0.1');
}

// Self-hosting guides also work in a repository browser. Resolve their
// relative links before adding the offline topic shortcuts below.
function resolveGuideLinks(source, file) {
  return source.replace(
    /\]\(((?!\/)[\w./-]+\.mdx?)(#[^)]*)?\)/g,
    (_, href, hash = '') => {
      const path = posix.join(posix.dirname(file), href);
      if (path.startsWith('../')) {
        return `](https://github.com/struct-dot-ai/struct/blob/main/${path.slice(3)}${hash})`;
      }
      const page = path
        .replace(/\.mdx?$/, '')
        .replace(/^self-hosting\/README$/, 'self-hosting/overview');
      return `](/${page}${hash})`;
    }
  );
}

function bundle(topics, selfHosted) {
  const pathToTopic = topicsByPath(topics);
  const docs = topics.map(({ topic, file, aliases }) => {
    const root =
      file.startsWith('self-hosting/') && !existsSync(resolve(docsRoot, file))
        ? resolve(cliRoot, '../docs')
        : docsRoot;
    const source = readFileSync(resolve(root, file), 'utf8');
    const parsed = mdxToAgentMarkdown(
      file.startsWith('self-hosting/') ? resolveGuideLinks(source, file) : source,
      new Map([...pathToTopic].filter(([, other]) => other !== topic)),
      selfHosted ? 'struct --mode self-hosted docs' : 'struct docs'
    );
    let markdown = forVersionSeven(parsed.markdown);
    if (selfHosted) {
      markdown = markdown.replace(' and the MCP tool `get_observation` return', ' returns');
    }
    if (!hasProfileDocs && topic.startsWith('cli')) {
      markdown =
        'This guide covers Struct Cloud. Custom origins require --mode cloud. ' +
        'Use `struct profile show` to verify the target. For a named profile, logins and pending claims ' +
        'are under `~/.struct/servers/<name>/`. Bind any custom observability origin when creating ' +
        'the profile. Outside the default Cloud target set STRUCT_TOKEN_MODE and STRUCT_TOKEN_ORIGIN ' +
        'alongside STRUCT_TOKEN, plus STRUCT_TOKEN_OBSERVABILITY_ORIGIN for a separate override.\n\n' +
        markdown;
    }
    return {
      topic,
      title: parsed.title || /^# (.+)$/m.exec(markdown)?.[1] || topic,
      description:
        topic === 'cli'
          ? 'Install Struct CLI 7.0.1 and choose a Cloud or self-hosted server profile.'
          : parsed.description,
      aliases,
      sourceUrl: `https://docs.struct.ai/${file.replace(/\.mdx?$/, '')}`,
      markdown,
    };
  });
  const silDoc = docs.find((entry) => entry.topic === 'sil');
  const observationGuide = parseObservationGuide(silDoc.markdown);
  return { docs, observationGuide };
}

const coreTopics = [
  ...TOPICS.filter(({ topic }) => topic === 'sil'),
  ...['quick-start', 'keys', 'monitors-and-alerts', 'first-alert', 'sending-data', 'limits'].map(
    (topic) => ({
      topic,
      file: 'self-hosting/' + topic + '.md',
      aliases:
        topic === 'sending-data'
          ? ['python', 'typescript', 'instrumentation/python', 'instrumentation/typescript']
          : [],
    })
  ),
];

mkdirSync(dirname(outputPath), { recursive: true });
for (const [path, topics] of [
  [outputPath, TOPICS],
  [coreOutputPath, coreTopics],
]) {
  writeFileSync(
    path,
    'export default ' + JSON.stringify(bundle(topics, topics === coreTopics)) + ';\n'
  );
}
