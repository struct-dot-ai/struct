import { withStruct } from '@struct-ai/sdk/next';

export default withStruct(
  { poweredByHeader: false, experimental: { cpus: 2, serverSourceMaps: true } },
  { include: ['lib/*.js'] }
);
