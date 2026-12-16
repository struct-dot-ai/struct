import { calculate } from '../../../lib/jobs.js';

export const runtime = 'nodejs';
export const dynamic = 'force-dynamic';

export async function GET(request) {
  const host = globalThis[Symbol.for('struct.test.packed-next')];
  const input = Number(new URL(request.url).searchParams.get('input'));
  const span = host.active();
  await new Promise(setImmediate);
  host.verifyAmbient(input, span);
  const failure = input === 29 ? new TypeError('test business exception') : undefined;
  const hold = input === 23 || input === 31 ? () => host.hold(input) : undefined;
  let result;
  try {
    const { doubled } = await calculate(input, hold, failure);
    result = { doubled };
  } catch (error) {
    if (error !== failure) throw error;
    result = { original: true };
  }
  if (host.active() !== span) throw Error('ambient span changed after business call');
  return Response.json(result, { headers: { Date: new Date().toUTCString() } });
}
