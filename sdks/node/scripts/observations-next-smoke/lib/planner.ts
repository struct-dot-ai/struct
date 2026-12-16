export async function plan(n: number): Promise<number> {
  const scored = helpers.score(n);
  return scored * 21;
}

export const helpers = {
  score: (x: number) => x + 1,
};
