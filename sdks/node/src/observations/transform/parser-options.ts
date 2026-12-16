import type { ParserPlugin } from '@babel/parser';

/**
 * Babel plugins for a file: TypeScript for a `ts` extension or when the caller knows the
 * source is TypeScript (Node's `*-typescript` formats); JSX for JavaScript and `.tsx`.
 */
export function parserPlugins(extension: string, forceTypescript: boolean): ParserPlugin[] {
  const typescript = forceTypescript || extension.includes('ts');
  const plugins: ParserPlugin[] = ['decorators', 'explicitResourceManagement'];
  if (typescript) plugins.push('typescript');
  if (!typescript || extension.endsWith('x')) plugins.push('jsx');
  return plugins;
}
