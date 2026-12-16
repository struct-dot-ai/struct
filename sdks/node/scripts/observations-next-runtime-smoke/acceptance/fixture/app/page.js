'use client';

import { clientOnly } from '../lib/client.js';

export default function Page() {
  return <p>{clientOnly()}</p>;
}
