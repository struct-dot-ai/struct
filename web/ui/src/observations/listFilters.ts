import { compareCodePoints, hookRank, splitModule } from './codePoint';
import {
  OBSERVATION_STATES,
  isObservationState,
  needsAttention,
  observationState,
} from './observationState';
import { codePointKey } from './useObservationDefinitions';
import type { CodePoint } from './codePoint';
import type { ObservationState } from './observationState';
import type { ObservationListRow } from './source';

/** A line picked in the code point tree: a package, or deeper. Unpicked levels are ''. */
export type CodePick = { pkg: string; module: string; symbol: string; hook: string };

/** What narrows the list, all kept in the link. */
export type ListFilters = {
  q: string;
  services: string[];
  code: CodePick | null;
  state: ObservationState | null;
  /** 1-based. */
  page: number;
};

/** One listed observation with what the page derives for it. `code` is undefined until read. */
export type ListItem = {
  key: string;
  row: ObservationListRow;
  state: ObservationState;
  code: CodePoint | null | undefined;
};

export const PAGE_SIZE = 50;
/** The Services pane shows this many services, most observations first, until asked for more. */
export const SERVICES_SHOWN = 6;

const LINK_KEYS = ['q', 'service', 'package', 'module', 'function', 'hook', 'state', 'page'];

export function readFilters(params: URLSearchParams): ListFilters {
  const module = params.get('module') ?? '';
  const pkg = module ? splitModule(module).pkg : (params.get('package') ?? '');
  const symbol = module ? (params.get('function') ?? '') : '';
  const hook = symbol ? (params.get('hook') ?? '') : '';
  const state = params.get('state');
  const page = Number.parseInt(params.get('page') ?? '', 10);
  return {
    q: params.get('q') ?? '',
    services: [...new Set(params.getAll('service').filter(Boolean))],
    code: pkg ? { pkg, module, symbol, hook } : null,
    state: isObservationState(state) ? state : null,
    page: Number.isFinite(page) && page > 1 ? page : 1,
  };
}

/** The link's parameters for these filters, keeping any parameter the list does not own. */
export function writeFilters(params: URLSearchParams, filters: ListFilters) {
  const next = new URLSearchParams(params);
  LINK_KEYS.forEach((key) => next.delete(key));
  if (filters.q) {
    next.set('q', filters.q);
  }
  filters.services.forEach((service) => next.append('service', service));
  if (filters.code?.module) {
    next.set('module', filters.code.module);
    if (filters.code.symbol) {
      next.set('function', filters.code.symbol);
      if (filters.code.hook) {
        next.set('hook', filters.code.hook);
      }
    }
  } else if (filters.code) {
    next.set('package', filters.code.pkg);
  }
  if (filters.state) {
    next.set('state', filters.state);
  }
  if (filters.page > 1) {
    next.set('page', String(filters.page));
  }
  return next;
}

export function isFiltered(filters: ListFilters) {
  return Boolean(filters.q.trim() || filters.services.length || filters.code || filters.state);
}

/** The listed rows as items, ordered by code point (A to Z), those not yet known last. */
export function toItems(
  rows: readonly ObservationListRow[],
  codePoints: ReadonlyMap<string, CodePoint | null>
): ListItem[] {
  return rows
    .map((row) => {
      const key = codePointKey(row.scopeId, row.observationId);
      return { key, row, state: observationState(row), code: codePoints.get(key) };
    })
    .sort(
      (a, b) =>
        (a.code && b.code
          ? compareCodePoints(a.code, b.code)
          : Number(!a.code) - Number(!b.code)) ||
        a.row.observationId.localeCompare(b.row.observationId) ||
        a.row.serviceName.localeCompare(b.row.serviceName) ||
        a.row.environment.localeCompare(b.row.environment)
    );
}

function matchesCode(code: CodePoint | null | undefined, pick: CodePick | null) {
  if (!pick) {
    return true;
  }
  return Boolean(
    code?.pkg === pick.pkg &&
    (!pick.module || code.module === pick.module) &&
    (!pick.symbol || code.symbol === pick.symbol) &&
    (!pick.hook || code.hook === pick.hook)
  );
}

function searchText({ row, code }: ListItem) {
  return [
    row.observationId,
    row.serviceName,
    row.environment,
    row.description,
    code?.module,
    code?.symbol,
    code?.hook,
  ]
    .join(' ')
    .toLowerCase();
}

/**
 * The search narrows everything. Each of the three filters then counts what the search and the
 * other two leave, and ignores its own pick, so each line shows what picking it would give.
 */
export function narrow(items: readonly ListItem[], filters: ListFilters) {
  const needle = filters.q.trim().toLowerCase();
  const searched = needle ? items.filter((item) => searchText(item).includes(needle)) : items;
  const inServices = (item: ListItem) =>
    !filters.services.length || filters.services.includes(item.row.serviceName);
  const inCode = (item: ListItem) => matchesCode(item.code, filters.code);
  const inState = (item: ListItem) => !filters.state || item.state === filters.state;
  return {
    forServices: searched.filter((item) => inCode(item) && inState(item)),
    forTree: searched.filter((item) => inServices(item) && inState(item)),
    forStates: searched.filter((item) => inServices(item) && inCode(item)),
    shown: searched.filter((item) => inServices(item) && inCode(item) && inState(item)),
  };
}

export type ServiceOption = { name: string; count: number; attention: boolean; picked: boolean };

/** The Services pane's lines: most observations first, six until asked for more; a pick always shows. */
export function serviceOptions(
  all: readonly ListItem[],
  forServices: readonly ListItem[],
  picked: readonly string[],
  showAll: boolean
) {
  const totals = new Map<string, number>();
  all.forEach(({ row }) => totals.set(row.serviceName, (totals.get(row.serviceName) ?? 0) + 1));
  const names = [...totals.keys()].sort(
    (a, b) => (totals.get(b) ?? 0) - (totals.get(a) ?? 0) || a.localeCompare(b)
  );
  const visible = names.filter(
    (name, at) => showAll || at < SERVICES_SHOWN || picked.includes(name)
  );
  const options: ServiceOption[] = visible.map((name) => {
    const inService = forServices.filter((item) => item.row.serviceName === name);
    return {
      name,
      count: inService.length,
      attention: inService.some((item) => needsAttention(item.state)),
      picked: picked.includes(name),
    };
  });
  return { options, total: names.length, hidden: names.length - visible.length };
}

export type TreeLine = {
  key: string;
  depth: 0 | 1 | 2 | 3;
  label: string;
  count: number;
  attention: boolean;
  /** Whether it has lines under it to open. */
  opens: boolean;
  open: boolean;
  pick: CodePick;
  picked: boolean;
};

function samePick(a: CodePick | null, b: CodePick) {
  return (
    !!a && a.pkg === b.pkg && a.module === b.module && a.symbol === b.symbol && a.hook === b.hook
  );
}

const unique = (values: string[]) => [...new Set(values)];

/** The keys of the lines above a pick, so a pick from a link opens the tree down to it. */
export function treeKeysAbove(pick: CodePick | null): string[] {
  if (!pick) {
    return [];
  }
  const keys = [`p:${pick.pkg}`];
  if (pick.module) {
    keys.push(`m:${pick.module}`);
  }
  if (pick.module && pick.symbol) {
    keys.push(`f:${pick.module}|${pick.symbol}`);
  }
  return keys;
}

/**
 * The code point tree: package, module, function, hook point, built from the code points of the
 * observations the other filters leave. A line shows its lines only while it is open. Two modules
 * of the same name in different services are one line, with their counts summed.
 */
export function codeTree(
  forTree: readonly ListItem[],
  open: ReadonlySet<string>,
  pick: CodePick | null
): TreeLine[] {
  const known = forTree.filter((item): item is ListItem & { code: CodePoint } => !!item.code);
  const lines: TreeLine[] = [];
  const line = (
    depth: TreeLine['depth'],
    label: string,
    items: readonly ListItem[],
    key: string,
    node: CodePick,
    opens: boolean
  ) => {
    const isOpen = opens && open.has(key);
    lines.push({
      key,
      depth,
      label,
      count: items.length,
      attention: items.some((item) => needsAttention(item.state)),
      opens,
      open: isOpen,
      pick: node,
      picked: samePick(pick, node),
    });
    return isOpen;
  };
  for (const pkg of unique(known.map(({ code }) => code.pkg)).sort()) {
    const inPackage = known.filter(({ code }) => code.pkg === pkg);
    if (!line(0, pkg, inPackage, `p:${pkg}`, { pkg, module: '', symbol: '', hook: '' }, true)) {
      continue;
    }
    for (const module of unique(inPackage.map(({ code }) => code.module)).sort()) {
      const inModule = inPackage.filter(({ code }) => code.module === module);
      const moduleNode = { pkg, module, symbol: '', hook: '' };
      if (!line(1, inModule[0].code.inPackage, inModule, `m:${module}`, moduleNode, true)) {
        continue;
      }
      for (const symbol of unique(inModule.map(({ code }) => code.symbol)).sort()) {
        const inFunction = inModule.filter(({ code }) => code.symbol === symbol);
        const functionKey = `f:${module}|${symbol}`;
        const functionNode = { pkg, module, symbol, hook: '' };
        if (!line(2, symbol, inFunction, functionKey, functionNode, true)) {
          continue;
        }
        for (const hook of unique(inFunction.map(({ code }) => code.hook)).sort(
          (a, b) => hookRank(a) - hookRank(b) || a.localeCompare(b)
        )) {
          const atHook = inFunction.filter(({ code }) => code.hook === hook);
          line(3, hook, atHook, `h:${module}|${symbol}|${hook}`, { ...functionNode, hook }, false);
        }
      }
    }
  }
  return lines;
}

export type StateOption = { state: ObservationState; count: number; picked: boolean };

/** The state dots above the table: each state the other filters leave, with its count. */
export function stateOptions(forStates: readonly ListItem[], picked: ObservationState | null) {
  return OBSERVATION_STATES.filter(
    (state) => state === picked || forStates.some((item) => item.state === state)
  ).map<StateOption>((state) => ({
    state,
    count: forStates.filter((item) => item.state === state).length,
    picked: state === picked,
  }));
}

/** One page of 50; a page past the end shows the last one. */
export function pageOf<T>(shown: readonly T[], page: number) {
  const pages = Math.max(1, Math.ceil(shown.length / PAGE_SIZE));
  const at = Math.min(Math.max(1, page), pages);
  const start = (at - 1) * PAGE_SIZE;
  return {
    rows: shown.slice(start, start + PAGE_SIZE),
    at,
    pages,
    from: shown.length ? start + 1 : 0,
    to: Math.min(shown.length, start + PAGE_SIZE),
  };
}

/** The text a picked code point shows in the pane's heading line. */
export function pickText(pick: CodePick) {
  return [pick.module || pick.pkg, pick.symbol, pick.hook].filter(Boolean).join(' ');
}

/** The sentence to paste into a coding agent, filled in with the one service and function picked. */
export function agentPrompt(services: readonly string[], code: CodePick | null) {
  const service = services.length === 1 ? ` to ${services[0]}` : '';
  const target = code?.symbol ? ` on ${code.module} ${code.symbol}` : '';
  return `Add a Struct observation${service}${target}. I want to see`;
}
