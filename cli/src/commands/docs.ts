/**
 * `struct quickstart` and `struct docs [topic]` / `list` / `search <query>`:
 * Offline guides compiled from the public documentation
 * at build time so coding and on-call agents can read guides even without network access
 * or before signing in. Each mode bundles its own topics (`edition().docs`).
 */

import { CliError, ExitCode, isJsonOutput, result, usageError } from '../cli/runtime.js';
import { table } from '../cli/table.js';
import { selectedCommand, terminalCommand } from '../config/target.js';
import { edition } from '../observability/edition.js';

export interface BundledDoc {
  topic: string;
  title: string;
  description: string;
  aliases: string[];
  sourceUrl: string;
  markdown: string;
}

export interface BundledObservationGuide {
  version: string;
  guide: string;
  examples: Record<string, { summary: string; text: string }>;
}

function bundled(): BundledDoc[] {
  return edition().docs.docs;
}

function normalizeTopic(input: string): string {
  return input
    .trim()
    .toLowerCase()
    .replace(/^\/+/, '')
    .replace(/\.mdx?$/, '');
}

export function findDoc(topic: string): BundledDoc | undefined {
  const needle = normalizeTopic(topic);
  return bundled().find(
    (doc) =>
      doc.topic.toLowerCase() === needle ||
      doc.aliases.some((alias) => alias.toLowerCase() === needle)
  );
}

function renderDoc(doc: BundledDoc): string {
  const header = [
    `# ${doc.title}`,
    doc.description ? `\n${doc.description}` : '',
    `\nSource: ${doc.sourceUrl}`,
  ]
    .filter(Boolean)
    .join('');
  return `${header}\n\n${doc.markdown}`;
}

export function quickstartCommand(): void {
  const doc = findDoc('quickstart');
  if (!doc) {
    throw new CliError('doc_not_found', 'Bundled quickstart guide is unavailable.', ExitCode.Error);
  }
  result(doc, renderDoc(doc));
}

export function docsListCommand(): void {
  const topics = bundled().map(({ topic, title, description, aliases, sourceUrl }) => ({
    topic,
    title,
    description,
    aliases,
    sourceUrl,
  }));
  if (isJsonOutput()) {
    result({ topics });
    return;
  }
  const rows = [
    ['TOPIC', 'TITLE', 'DESCRIPTION'],
    ...topics.map((item) => [item.topic, item.title, item.description]),
  ];
  result(
    null,
    `${table(rows)}\n\nRead a guide: ${selectedCommand()} docs <topic>  (for example: ${edition().text.docsListExamples})\nSearch guides: ${selectedCommand()} docs search <query>`
  );
}

export function docsShowCommand(topic: string): void {
  const cleaned = topic.trim();
  if (!cleaned) {
    docsListCommand();
    return;
  }
  const doc = findDoc(cleaned);
  if (!doc) {
    const available = bundled().map((item) => item.topic);
    // Fixed error text: never repeat the unknown operand, which could be a pasted credential.
    throw new CliError(
      'unknown_topic',
      `Unknown documentation topic. Available topics:\n  ${available.join(', ')}\nRun \`${terminalCommand()} docs search <query>\` to search all guides.`,
      ExitCode.Error,
      { topics: available }
    );
  }
  result(doc, renderDoc(doc));
}

function extractSnippet(markdown: string, terms: string[]): string {
  const lines = markdown
    .split('\n')
    .map((line) => line.trim())
    .filter((line) => line && !line.startsWith('```'));
  for (const line of lines) {
    const lower = line.toLowerCase();
    if (terms.some((term) => lower.includes(term))) {
      return line.length > 140 ? `${line.slice(0, 137)}...` : line;
    }
  }
  return '';
}

export function docsSearchCommand(query: string): void {
  const trimmed = query.trim();
  if (!trimmed) {
    throw usageError(
      `Give search words, for example: ${terminalCommand()} docs search observations.`
    );
  }
  const terms = trimmed.toLowerCase().split(/\s+/).filter(Boolean);
  const DOCS = bundled();
  const scored = DOCS.map((doc) => {
    const slugText = [doc.topic, ...doc.aliases].join(' ').toLowerCase();
    const titleText = doc.title.toLowerCase();
    const descText = doc.description.toLowerCase();
    const bodyText = doc.markdown.toLowerCase();
    let score = 0;
    for (const term of terms) {
      if (slugText.includes(term)) score += 10;
      if (titleText.includes(term)) score += 8;
      if (descText.includes(term)) score += 4;
      if (bodyText.includes(term)) score += 1;
    }
    return { doc, score };
  })
    .filter((entry) => entry.score > 0)
    .sort((a, b) => b.score - a.score || a.doc.topic.localeCompare(b.doc.topic));

  const matches = scored.map(({ doc }) => ({
    topic: doc.topic,
    title: doc.title,
    description: doc.description,
    sourceUrl: doc.sourceUrl,
    snippet: extractSnippet(doc.markdown, terms),
  }));

  if (isJsonOutput()) {
    result({ query: trimmed, matches });
    return;
  }
  if (matches.length === 0) {
    result(
      null,
      `No bundled documentation matched "${trimmed}". Run \`${selectedCommand()} docs list\` to browse topics.`
    );
    return;
  }
  const text = matches
    .map(
      (match) =>
        `${match.topic} — ${match.title}\n  ${match.description}` +
        (match.snippet ? `\n  ${match.snippet}` : '')
    )
    .join('\n\n');
  result(null, `${text}\n\nRead a guide: ${selectedCommand()} docs <topic>`);
}
