/** Something that happened, marked on a time chart: a deploy, or a monitor's firing. */
export type TimeMark = {
  key: string;
  kind: 'deploy' | 'firing';
  /** When it happened, or a firing started, in epoch milliseconds. */
  at: number;
  /** When a firing ended; `null` while it is still firing. A deploy has none. */
  end?: number | null;
  /** What it is: what was deployed, or which monitor fired. */
  name: string;
  /** When, in UTC. */
  when: string;
  /** Where it leads: a firing's monitor. */
  href?: string;
};

/** Where one mark falls on a plot `width` px wide. */
export type PlacedMark = TimeMark & {
  left: number;
  /** A firing's width, to its end or to the plot's end while it still fires. */
  width: number;
  /** A firing that started before the plot's window: its start is not on the plot. */
  before: boolean;
  /** The row its handle sits on, so handles that start together stay apart. */
  row: number;
};

/** Handles closer than this many px share a column and stack. */
const HANDLE_GAP_PX = 9;

export function placeMarks(
  marks: readonly TimeMark[],
  domain: readonly [number, number],
  width: number
): PlacedMark[] {
  const [start, end] = domain;
  const span = end - start;
  if (!(span > 0) || !(width > 0)) {
    return [];
  }
  const x = (at: number) => ((at - start) / span) * width;
  const placed: PlacedMark[] = [];
  const handles: Record<TimeMark['kind'], number[]> = { deploy: [], firing: [] };
  for (const mark of [...marks].sort((a, b) => a.at - b.at || a.key.localeCompare(b.key))) {
    const until = mark.kind === 'firing' ? (mark.end ?? end) : mark.at;
    if (until < start || mark.at > end) {
      continue;
    }
    const left = Math.max(0, x(mark.at));
    const right = Math.min(width, x(until));
    const taken = handles[mark.kind];
    const row = taken.filter((other) => Math.abs(other - left) < HANDLE_GAP_PX).length;
    taken.push(left);
    placed.push({ ...mark, left, width: Math.max(1, right - left), before: mark.at < start, row });
  }
  return placed;
}

/** The stretches of the plot where something fired: overlapping firings make one band, not a darker one. */
export function firingBands(placed: readonly PlacedMark[]) {
  const bands: Array<{ left: number; right: number }> = [];
  const firings = placed.filter(({ kind }) => kind === 'firing').sort((a, b) => a.left - b.left);
  for (const { left, width } of firings) {
    const last = bands[bands.length - 1];
    if (last && left <= last.right) {
      last.right = Math.max(last.right, left + width);
    } else {
      bands.push({ left, right: left + width });
    }
  }
  return bands.map(({ left, right }) => ({ left, width: right - left }));
}

const utc = new Intl.DateTimeFormat('en-US', {
  timeZone: 'UTC',
  month: 'short',
  day: 'numeric',
  hour: '2-digit',
  minute: '2-digit',
  hourCycle: 'h23',
});
const utcClock = new Intl.DateTimeFormat('en-US', {
  timeZone: 'UTC',
  hour: '2-digit',
  minute: '2-digit',
  hourCycle: 'h23',
});
const utcSeconds = new Intl.DateTimeFormat('en-US', {
  timeZone: 'UTC',
  hour: '2-digit',
  minute: '2-digit',
  second: '2-digit',
  hourCycle: 'h23',
});

/** `Dec 8, 14:05 UTC`: every time is UTC for now. */
export function utcLabel(at: number) {
  return `${utc.format(new Date(at))} UTC`;
}

/** The hover line's time, as precise as the window needs: seconds under 10 minutes, the day past one. */
export function instantLabel(at: number, span: number) {
  if (span <= 600_000) {
    return `${utcSeconds.format(new Date(at))} UTC`;
  }
  if (span <= 86_400_000) {
    return `${utcClock.format(new Date(at))} UTC`;
  }
  return utcLabel(at);
}

/** `Dec 8, 14:05 to 14:40 UTC`, the end's day only when it differs. */
export function utcSpanLabel(from: number, to: number) {
  const sameDay =
    new Date(from).toISOString().slice(0, 10) === new Date(to).toISOString().slice(0, 10);
  return `${utc.format(new Date(from))} to ${(sameDay ? utcClock : utc).format(new Date(to))} UTC`;
}
