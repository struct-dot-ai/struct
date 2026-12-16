const { stdout } = process;
const write = stdout.write;

stdout.write = function (chunk, ...args) {
  const accepted = write.call(this, chunk, ...args);
  if (chunk.length > 0) {
    process.send({
      accepted,
      bytes: Buffer.byteLength(chunk),
      queuedBytes: stdout.writableLength,
      errorCode:
        typeof chunk === 'string' && chunk.startsWith('{"error":')
          ? JSON.parse(chunk).error.code
          : null,
    });
  }
  return accepted;
};
