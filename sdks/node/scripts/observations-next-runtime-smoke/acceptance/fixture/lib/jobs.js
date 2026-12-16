const receipts = ['a'.repeat(1024), 'é'.repeat(2049)];

export async function calculate(input, hold, failure) {
  if (hold) await hold();
  if (failure) throw failure;
  return { doubled: input * 2, receipt: receipts[Number(input === 27)] };
}
