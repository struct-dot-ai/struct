import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  useSyncExternalStore,
  type MouseEvent,
  type ReactNode,
} from 'react';
import { cn } from '../cn';

/** When `live on checkout-api` prints and events start to arrive, in seconds. */
const TLIVE = 4.2;
/** The chart's window, in seconds. */
const WIN = 12;
/** The chart's y-axis maximum, in events per second. */
const YMAX = 30;
/**
 * When the showcase stops, in seconds: the finished terminal, with `live` just left of the chart's
 * middle. It plays once to here and holds this frame; reduced motion shows only this frame.
 */
const SHOWCASE_END_T = 10.5;

const REDUCED_MOTION = '(prefers-reduced-motion: reduce)';

function subscribeToReducedMotion(onChange: () => void): () => void {
  if (typeof window.matchMedia !== 'function') {
    return () => undefined;
  }
  const query = window.matchMedia(REDUCED_MOTION);
  query.addEventListener('change', onChange);
  return () => query.removeEventListener('change', onChange);
}

function usePrefersReducedMotion(): boolean {
  return useSyncExternalStore(
    subscribeToReducedMotion,
    () => typeof window.matchMedia === 'function' && window.matchMedia(REDUCED_MOTION).matches,
    () => false
  );
}

/**
 * Seconds since the showcase mounted, every animation frame until `SHOWCASE_END_T`, where it stops
 * requesting frames; `SHOWCASE_END_T` throughout with reduced motion. Once normal playback has
 * reached `SHOWCASE_END_T`, it holds there for the rest of the mount, whatever the preference does
 * next; allowing motion before then plays from 0.
 */
function useShowcaseTime(reducedMotion: boolean): number {
  const [t, setT] = useState(0);
  // Only normal playback completes the showcase, so a reduced-motion mount still plays when motion
  // is allowed.
  const completed = useRef(false);
  useEffect(() => {
    if (reducedMotion || completed.current) {
      return;
    }
    const start = performance.now();
    let frame = requestAnimationFrame(function tick(now) {
      const next = Math.min(SHOWCASE_END_T, Math.max(0, (now - start) / 1000));
      setT(next);
      if (next < SHOWCASE_END_T) {
        frame = requestAnimationFrame(tick);
      } else {
        completed.current = true;
      }
    });
    return () => cancelAnimationFrame(frame);
  }, [reducedMotion]);
  return reducedMotion ? SHOWCASE_END_T : t;
}

// The waveform is the approved prototype's: a fixed function of time, so every visit draws the
// same illustrative stream.
const fract = (x: number) => x - Math.floor(x);
const hash = (n: number) => fract(Math.sin(n * 127.1 + 311.7) * 43758.5453);

function noise(s: number): number {
  const i = Math.floor(s);
  const f = s - i;
  const u = f * f * (3 - 2 * f);
  return hash(i) * (1 - u) + hash(i + 1) * u;
}

function eventRate(ts: number): number {
  if (ts < TLIVE) {
    return 0;
  }
  const ramp = 1 - (1 - Math.min(1, (ts - TLIVE) / 0.35)) ** 3;
  const wave =
    15 +
    3.2 * Math.sin(ts * 1.7) +
    2.2 * Math.sin(ts * 4.3 + 1) +
    5 * (noise(ts * 3) - 0.5) +
    2.5 * (noise(ts * 9 + 40) - 0.5);
  return Math.max(0, wave * ramp);
}

const pad2 = (n: number) => String(n).padStart(2, '0');

/** `HH:MM:SS` in UTC for a wall-clock time in seconds. */
function formatClock(wallSeconds: number): string {
  const date = new Date(Math.floor(wallSeconds) * 1000);
  return `${pad2(date.getUTCHours())}:${pad2(date.getUTCMinutes())}:${pad2(date.getUTCSeconds())}`;
}

const PROMPT = 'Investigate checkout 500s';

function TerminalLine({
  at,
  t,
  className,
  children,
}: {
  at: number;
  t: number;
  className?: string;
  children: ReactNode;
}) {
  return (
    <div
      data-terminal-line
      className={cn(
        'whitespace-pre transition-opacity duration-[180ms] ease-out motion-reduce:transition-none',
        t >= at ? 'opacity-100' : 'opacity-0',
        className
      )}
    >
      {children}
    </div>
  );
}

function Dot({ running }: { running?: boolean }) {
  return (
    <span
      data-running={running ? 'true' : undefined}
      className={running ? 'text-ink-muted motion-safe:animate-pulse' : 'text-ink'}
    >
      ●
    </span>
  );
}

function Command({ t, at, doneAt, args }: { t: number; at: number; doneAt: number; args: string }) {
  return (
    <TerminalLine at={at} t={t} className="mt-2">
      <Dot running={t >= at && t < doneAt} /> <span className="text-ink">Bash</span>
      <span className="text-ink-mid">({args})</span>
    </TerminalLine>
  );
}

function Result({ t, at, children }: { t: number; at: number; children: ReactNode }) {
  return (
    <TerminalLine at={at} t={t} className="text-ink-mid pl-[2ch]">
      {'⎿  '}
      {children}
    </TerminalLine>
  );
}

function TerminalCard({ t }: { t: number }) {
  const typed = PROMPT.slice(0, Math.round(Math.min(1, t / 0.5) * PROMPT.length));
  return (
    <div className="bg-sheet border-edge rounded-box shadow-sheet overflow-hidden border">
      <div className="border-hair relative flex h-7 items-center border-b px-3">
        <div className="flex gap-1.5">
          <span className="bg-dot h-2 w-2 rounded-full" />
          <span className="bg-dot h-2 w-2 rounded-full" />
          <span className="bg-dot h-2 w-2 rounded-full" />
        </div>
        <span className="text-ink-mid font-code absolute inset-x-0 text-center text-[11px]">
          claude — ~/checkout-api
        </span>
      </div>
      <div className="font-code text-ink overflow-hidden px-3 py-3 text-[10px] leading-[1.6] xl:text-[11px]">
        <TerminalLine at={0} t={t}>
          <span className="text-ink-mid">❯ </span>
          {/* The whole prompt is laid out from the start and the cursor moves by transform, so
              typing never shifts layout. */}
          <span className="relative">
            <span data-testid="terminal-prompt">{typed}</span>
            <span className="opacity-0">{PROMPT.slice(typed.length)}</span>
            {t < 0.75 && (
              <span
                data-testid="terminal-cursor"
                className="bg-ink absolute left-0 top-[0.15em] h-[1.1em] w-[0.6em]"
                style={{ transform: `translateX(${typed.length}ch)` }}
              />
            )}
          </span>
        </TerminalLine>

        <Command
          t={t}
          at={0.8}
          doneAt={1.9}
          args="struct telemetry query --service checkout --last 15m"
        />
        <Result t={t} at={1.9}>
          <span className="text-status">500s in saveOrder</span> · no validation logs
        </Result>

        <TerminalLine at={2.3} t={t} className="mt-2">
          <Dot />{' '}
          <span className="xl:hidden">No validation logs — adding a Struct observation.</span>
          <span className="hidden xl:inline">
            Missing validation logs — adding a Struct observation to capture them.
          </span>
        </TerminalLine>

        <Command
          t={t}
          at={2.8}
          doneAt={TLIVE}
          args="struct observations publish checkout.validate"
        />
        <Result t={t} at={TLIVE}>
          live on checkout-api
        </Result>

        <Command
          t={t}
          at={5.8}
          doneAt={7.2}
          args="struct telemetry query --obs checkout.validate --last 1m"
        />
        <Result t={t} at={7.2}>
          <span className="text-status">4 errors</span> · postal_code=&quot;&quot; · ConstraintError
        </Result>

        <TerminalLine at={7.9} t={t} className="mt-2">
          <Dot /> Root cause: empty postal_code isn&apos;t rejected before save.
        </TerminalLine>
      </div>
    </div>
  );
}

const PLOT_HEIGHT = 112;
const PAD_LEFT = 26;
const PAD_RIGHT = 10;
const PAD_TOP = 8;
const PAD_BOTTOM = 18;
const SAMPLE_STEP = 0.05;
const LABEL_EVERY = 3;
const LABEL_FADE = 28;
/** Until the plot is measured, and where nothing is laid out (tests). */
const FALLBACK_WIDTH = 400;

function usePlotWidth(): [ref: (node: HTMLDivElement | null) => void, width: number] {
  const [width, setWidth] = useState(0);
  const observer = useRef<ResizeObserver | null>(null);
  const ref = useCallback((node: HTMLDivElement | null) => {
    observer.current?.disconnect();
    observer.current = null;
    if (!node) {
      return;
    }
    setWidth(node.getBoundingClientRect().width);
    if (typeof ResizeObserver !== 'undefined') {
      observer.current = new ResizeObserver(([entry]) => setWidth(entry.contentRect.width));
      observer.current.observe(node);
    }
  }, []);
  return [ref, width > 0 ? width : FALLBACK_WIDTH];
}

function EventRateCard({ t, wallStart }: { t: number; wallStart: number }) {
  const [plotRef, width] = usePlotWidth();
  const [pointerX, setPointerX] = useState<number | null>(null);
  const pillRef = useRef<HTMLDivElement>(null);

  const plotLeft = PAD_LEFT;
  const plotRight = width - PAD_RIGHT;
  const plotWidth = Math.max(1, plotRight - plotLeft);
  const plotBottom = PLOT_HEIGHT - PAD_BOTTOM;
  const windowStart = t - WIN;
  const x = (ts: number) => plotLeft + ((ts - windowStart) / WIN) * plotWidth;
  const y = (v: number) => PAD_TOP + (plotBottom - PAD_TOP) * (1 - Math.min(v, YMAX) / YMAX);

  const points: string[] = [];
  for (let ts = Math.ceil(windowStart / SAMPLE_STEP) * SAMPLE_STEP; ts < t; ts += SAMPLE_STEP) {
    points.push(`${x(ts).toFixed(1)},${y(eventRate(ts)).toFixed(1)}`);
  }
  points.push(`${x(t).toFixed(1)},${y(eventRate(t)).toFixed(1)}`);

  const labels: Array<{ ts: number; text: string; opacity: number }> = [];
  const firstLabel = Math.ceil((wallStart + windowStart) / LABEL_EVERY) * LABEL_EVERY;
  for (let wall = firstLabel; wall <= wallStart + t; wall += LABEL_EVERY) {
    const ts = wall - wallStart;
    const lx = x(ts);
    const opacity = Math.max(0, Math.min(1, Math.min(lx - plotLeft, plotRight - lx) / LABEL_FADE));
    labels.push({ ts, text: formatClock(wall), opacity });
  }

  const liveX = x(TLIVE);
  const showLive = t >= TLIVE && liveX >= plotLeft;
  const headRate = Math.round(eventRate(Math.floor(t * 4) / 4));
  const live = t >= TLIVE;
  const pulsing = live && t < SHOWCASE_END_T;

  // Clamped on every render, so a pointer kept still while the plot narrows stays on the plot.
  const hoverX = pointerX === null ? null : Math.max(plotLeft, Math.min(plotRight, pointerX));
  const hoverTs = hoverX === null ? null : windowStart + ((hoverX - plotLeft) / plotWidth) * WIN;
  const hoverRate = hoverTs === null ? 0 : eventRate(hoverTs);

  useLayoutEffect(() => {
    const pill = pillRef.current;
    if (!pill || hoverX === null) {
      return;
    }
    const pillWidth = pill.offsetWidth;
    const left = Math.max(6, Math.min(hoverX - pillWidth / 2, width - pillWidth - 6));
    pill.style.left = `${left}px`;
  });

  const onMouseMove = (event: MouseEvent<HTMLDivElement>) => {
    const rect = event.currentTarget.getBoundingClientRect();
    setPointerX(event.clientX - rect.left);
  };

  return (
    <div className="bg-sheet border-edge rounded-box shadow-sheet overflow-hidden border">
      <div className="border-hair flex h-7 items-center justify-between border-b px-3">
        <span className="text-ink font-code text-[11px]">checkout.validate</span>
        <span className="text-ink-mid font-code flex items-center gap-1.5 text-[11px] tabular-nums">
          <span
            data-testid="events-dot"
            data-live={live ? 'true' : 'false'}
            data-pulsing={pulsing ? 'true' : 'false'}
            className={cn(
              'h-1.5 w-1.5 rounded-full',
              live ? 'bg-ink' : 'bg-ink-muted',
              pulsing && 'motion-safe:animate-pulse'
            )}
          />
          {/* Padded with a figure space so the text never moves as the count gains a digit. */}
          <span data-testid="events-rate">{String(headRate).padStart(2, '\u2007')} events/s</span>
        </span>
      </div>
      <div className="relative h-6">
        {hoverTs !== null && (
          <div
            ref={pillRef}
            data-testid="chart-hover-readout"
            className="border-edge-strong bg-sheet text-ink-sec font-code absolute top-1 whitespace-nowrap rounded-[4px] border px-1.5 text-[10px] tabular-nums leading-4"
            style={{ left: hoverX ?? 0 }}
          >
            {formatClock(wallStart + hoverTs)} · {Math.round(hoverRate)} events/s
          </div>
        )}
      </div>
      <div
        ref={plotRef}
        data-testid="event-rate-plot"
        className="relative"
        onMouseMove={onMouseMove}
        onMouseLeave={() => setPointerX(null)}
      >
        <svg width="100%" height={PLOT_HEIGHT} className="block" role="presentation">
          {[0, 10, 20, 30].map((v) => (
            <g key={v}>
              <line
                x1={plotLeft}
                x2={plotRight}
                y1={y(v)}
                y2={y(v)}
                className="stroke-edge"
                strokeWidth={1}
              />
              <text
                x={plotLeft - 6}
                y={y(v)}
                textAnchor="end"
                dominantBaseline="middle"
                className="fill-ink-mid font-code text-[9px]"
              >
                {v}
              </text>
            </g>
          ))}
          {labels.map(({ ts, text, opacity }) => (
            <g key={ts} opacity={opacity}>
              <line
                x1={x(ts)}
                x2={x(ts)}
                y1={PAD_TOP}
                y2={plotBottom}
                className="stroke-hair"
                strokeWidth={1}
              />
              <text
                x={x(ts)}
                y={PLOT_HEIGHT - 5}
                textAnchor="middle"
                className="fill-ink-mid font-code text-[9px] tabular-nums"
              >
                {text}
              </text>
            </g>
          ))}
          {showLive ? (
            <g
              data-testid="live-marker"
              data-x-fraction={((liveX - plotLeft) / plotWidth).toFixed(3)}
            >
              <line
                x1={liveX}
                x2={liveX}
                y1={PAD_TOP}
                y2={plotBottom}
                className="stroke-ink-muted"
                strokeWidth={1}
                strokeDasharray="3 3"
              />
              <text x={liveX + 4} y={PAD_TOP + 7} className="fill-ink-mid font-code text-[9px]">
                live
              </text>
            </g>
          ) : null}
          <polyline
            points={points.join(' ')}
            fill="none"
            className="stroke-ink"
            strokeWidth="1.6"
            strokeLinejoin="round"
            strokeLinecap="round"
          />
          <circle cx={x(t)} cy={y(eventRate(t))} r="3" className="fill-ink" />
          {hoverX !== null && hoverTs !== null && (
            <g data-testid="chart-hover">
              <line
                x1={hoverX}
                x2={hoverX}
                y1={PAD_TOP}
                y2={plotBottom}
                className="stroke-ink-muted"
                strokeWidth={1}
              />
              <circle
                cx={hoverX}
                cy={y(hoverRate)}
                r="4"
                className="fill-sheet stroke-ink"
                strokeWidth={1.5}
              />
            </g>
          )}
        </svg>
      </div>
    </div>
  );
}

/**
 * The sign-in panel's illustration: an agent adds a live Observation and queries it seconds
 * later, beside the event rate it starts streaming. Decorative, so hidden from assistive tech.
 */
export default function AuthObservabilityShowcase() {
  const reducedMotion = usePrefersReducedMotion();
  const t = useShowcaseTime(reducedMotion);
  const [wallStart] = useState(() => Date.now() / 1000);
  return (
    <div aria-hidden="true" data-testid="auth-showcase" className="flex flex-col gap-3">
      <TerminalCard t={t} />
      <EventRateCard t={t} wallStart={wallStart} />
    </div>
  );
}
