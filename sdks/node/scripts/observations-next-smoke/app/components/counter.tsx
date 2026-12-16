'use client';

import { clientLabel } from '../../lib/client-only';

export function Counter() {
  return <button type="button">{clientLabel()}</button>;
}
