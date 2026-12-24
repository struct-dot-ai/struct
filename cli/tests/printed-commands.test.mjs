import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { test } from 'node:test';
import ts from 'typescript';

const src = new URL('../src/', import.meta.url);

// A command written by hand. "Another struct process" is prose.
const HANDWRITTEN = /(?<![\w./@-])struct (?!process|command)(?:--help|[a-z<]|$)/;
const HELP_CALLS =
  /(?:^|\.)(?:description|summary|usage|argument|option|requiredOption|addHelpText|Argument|Option)$/;
const PLAIN = new Set([
  // Help and guides, which show a plain `struct` as the docs do.
  'ADMIN_HELP',
  'AUTOMATION_ID',
  'docsExamples',
  'groupsHelp',
  'helpAfter',
  'keysHelp',
  'monitorsHelpAfter',
  'observationGuideCommand',
  'observationsGuideDocs',
  'observationsOfflineDocs',
  // Helm's repository and namespace are named struct.
  'installCommands',
]);

function handwritten(file, text) {
  const source = ts.createSourceFile(file, text, ts.ScriptTarget.Latest, true);
  const found = [];
  const report = (node) =>
    found.push(`${file}:${source.getLineAndCharacterOfPosition(node.getStart()).line + 1}`);
  const visit = (node) => {
    if (PLAIN.has(node.name?.getText())) return;
    if (
      (ts.isCallExpression(node) || ts.isNewExpression(node)) &&
      HELP_CALLS.test(node.expression.getText())
    ) {
      visit(node.expression);
      return;
    }
    if (ts.isArrayLiteralExpression(node)) {
      const [first, ...rest] = node.elements.map((element) => element.text);
      if (first === 'struct' && rest.some((word) => word?.startsWith('--'))) report(node);
    }
    if (
      (ts.isStringLiteralLike(node) ||
        ts.isTemplateHead(node) ||
        ts.isTemplateMiddleOrTemplateTail(node)) &&
      HANDWRITTEN.test(node.text)
    ) {
      report(node);
    }
    ts.forEachChild(node, visit);
  };
  visit(source);
  return found;
}

test('every command printed while the CLI runs takes its start from the selected server', () => {
  const files = readdirSync(src, { recursive: true }).filter(
    // config/target.ts builds that start.
    (file) => file.endsWith('.ts') && !/^(?:generated|config.target\.ts)/.test(file)
  );
  assert.ok(files.length > 50);
  assert.deepEqual(
    files.flatMap((file) => handwritten(file, readFileSync(new URL(file, src), 'utf8'))),
    []
  );
});

test('a command written by hand is found, and help is left alone', () => {
  const sample = [
    "program.command('list').action(() => info('Run `struct monitors list`.')).option('--all', 'as in struct monitors list --all');",
    'throw usageError(`Run struct ${command}`);',
    "const argv = ['struct', 'observations', 'verify', '--json'];",
    "info('Another struct process is running.');",
    'info(`Run ${selectedCommand()} monitors list`);',
  ].join('\n');
  assert.deepEqual(handwritten('sample.ts', sample), ['sample.ts:1', 'sample.ts:2', 'sample.ts:3']);
});
