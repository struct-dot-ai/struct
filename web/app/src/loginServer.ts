export function loginServer() {
  const { origin } = window.location;
  return /^https?:\/\//.test(origin) ? origin : '<url>';
}
