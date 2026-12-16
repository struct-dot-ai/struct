import { readFileSync } from 'node:fs';
import path from 'node:path';

export const dynamic = 'force-dynamic';

/* struct-observations:ignore */
function customDataDir(): string {
  return 'data';
}

function dataDir(): string {
  return path.join(process.cwd(), customDataDir());
}

function readSample(name: string): string {
  return readFileSync(path.join(dataDir(), name), 'utf8');
}

export async function GET(request: Request) {
  const url = new URL(request.url);
  const name = url.searchParams.get('name') ?? 'sample.txt';
  return Response.json({ text: readSample(name).trim() });
}
