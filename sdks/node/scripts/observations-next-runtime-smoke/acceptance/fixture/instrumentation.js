export async function register() {
  if (process.env.NEXT_RUNTIME === 'nodejs') {
    if (!process.env.STRUCT_NEXT_ACCEPTANCE) return;
    const { struct } = await import('@struct-ai/sdk');
    const { enableRequestFlush } = await import('@struct-ai/sdk/next');
    enableRequestFlush(process.env.STRUCT_NEXT_FLUSH);
    await globalThis[Symbol.for('struct.test.packed-next')].start(struct);
  }
}
