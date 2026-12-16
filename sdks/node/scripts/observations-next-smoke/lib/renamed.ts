function oldPlanner(n: number) {
  return n * 2;
}

export function plan2(n: number) {
  return oldPlanner(n);
}

// The app's own loader rewrites this literal; minification keeps it readable.
export const loaderStatus = 'loader-did-not-run';
