import { edgeOnly } from '../../lib/edge.js';

export const config = { runtime: 'edge' };
export default function handler() {
  return Response.json({ marker: edgeOnly() });
}
