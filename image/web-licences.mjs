// The licences of the packages the web app's build bundles, as one text file for the image:
// node web-licences.mjs <pnpm licenses list --prod --json output>
// Each package's name, versions and licence, then its licence and notice files as published.
import { readFileSync, readdirSync } from 'node:fs';
import { join } from 'node:path';

const listed = JSON.parse(readFileSync(process.argv[2], 'utf8'));
const notice = /^(licen[cs]e|copying|notice)(\.|-|$)/i;
const out = [];
const packages = Object.entries(listed)
  .flatMap(([license, entries]) => entries.map((entry) => ({ ...entry, license })))
  .sort((a, b) => a.name.localeCompare(b.name));
for (const pkg of packages) {
  out.push('='.repeat(78), `${pkg.name} ${pkg.versions.join(', ')}: ${pkg.license}`, '');
  const texts = new Set();
  for (const dir of pkg.paths) {
    for (const file of readdirSync(dir).filter((name) => notice.test(name)).sort()) {
      texts.add(readFileSync(join(dir, file), 'utf8').trim());
    }
  }
  if (texts.size === 0) out.push(`(no licence file published; licence: ${pkg.license})`);
  for (const text of texts) out.push(text, '');
}
process.stdout.write(`${out.join('\n')}\n`);
