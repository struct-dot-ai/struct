/** Shared en-US compact number formatter with one fractional digit (e.g. "4.8K", "1.5M"). */
export const compactNumber = new Intl.NumberFormat('en-US', {
  notation: 'compact',
  maximumFractionDigits: 1,
});
