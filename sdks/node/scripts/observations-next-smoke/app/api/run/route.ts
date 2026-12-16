import { sharedScore } from '@smoke/shared';

import { plan } from '../../../lib/planner';
import { pureHelper } from '../../../lib/pure';
import { loaderStatus, plan2 } from '../../../lib/renamed';

export const dynamic = 'force-dynamic';

export async function GET() {
  return Response.json({
    value: await plan(1),
    renamed: plan2(3),
    loaderStatus,
    shared: sharedScore(1),
    pure: pureHelper(),
  });
}
