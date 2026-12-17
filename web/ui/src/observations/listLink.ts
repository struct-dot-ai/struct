export const observationsPath = '/observations';
type ListReturn = { observationsList: string };

export function observationLink({
  scopeId,
  observationId,
}: {
  scopeId: string;
  observationId: string;
}) {
  const segment =
    observationId === '.' || observationId === '..'
      ? `:${observationId}`
      : encodeURIComponent(observationId);
  return `${observationsPath}/${encodeURIComponent(scopeId)}/${segment}`;
}

export function listReturnState(location: { pathname: string; search: string }): ListReturn {
  return { observationsList: `${location.pathname}${location.search}` };
}

/** Where one observation's back link goes: the list as the person left it, or the plain list. */
export function readListReturn(state: unknown): string {
  const list = observationsPath;
  const value =
    state && typeof state === 'object' ? (state as Partial<ListReturn>).observationsList : null;
  return typeof value === 'string' && (value === list || value.startsWith(`${list}?`))
    ? value
    : list;
}
