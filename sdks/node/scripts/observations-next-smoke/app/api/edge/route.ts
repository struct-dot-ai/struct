import { edgeValue } from '../../../lib/edge-only';

export const runtime = 'edge';
export const dynamic = 'force-dynamic';

export function GET() {
  return Response.json({ edge: edgeValue() });
}
