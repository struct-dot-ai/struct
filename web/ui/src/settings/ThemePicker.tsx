import { useRef, type KeyboardEvent } from 'react';
import { useTheme } from 'next-themes';
import { cn } from '../cn';

/**
 * The colours each picture is drawn in. They are fixed, not the page's roles, so Light is drawn
 * light while the app is dark and the other way round. The values are the skin's own: `shell`,
 * `sheet`, `ink`, `bar`, `edge` and, for the wash, `fill-selected`.
 */
const PALETTES = {
  light: {
    shell: '#f3f3f0',
    sheet: '#ffffff',
    ink: '#16161a',
    bar: '#b9b9b3',
    edge: 'rgba(22, 22, 26, 0.08)',
    wash: 'rgba(22, 22, 26, 0.06)',
  },
  dark: {
    shell: '#16161a',
    sheet: '#1e1e23',
    ink: '#f3f3f0',
    bar: '#6e6f74',
    edge: 'rgba(243, 243, 240, 0.11)',
    wash: 'rgba(243, 243, 240, 0.085)',
  },
} as const;

type Palette = (typeof PALETTES)[keyof typeof PALETTES];

const CHOICES = [
  { value: 'light', label: 'Light', halves: [PALETTES.light] },
  { value: 'dark', label: 'Dark', halves: [PALETTES.dark] },
  // System is the two halves: Light at the left, Dark at the right.
  { value: 'system', label: 'System', halves: [PALETTES.light, PALETTES.dark] },
] as const;

/** A small picture of the app: a sidebar of three bars, and a sheet with a title and lines. */
function AppPicture({ palette, width, shift }: { palette: Palette; width: number; shift: number }) {
  return (
    <span className="block h-[60px] shrink-0 overflow-hidden" style={{ width }}>
      <span
        className="flex h-[60px] w-24 gap-1 p-1"
        style={{ marginLeft: shift, background: palette.shell }}
      >
        <span className="flex w-[18px] shrink-0 flex-col gap-[3px] pt-1">
          <span className="h-[3px] w-[14px] rounded-sm" style={{ background: palette.bar }} />
          <span className="h-[3px] w-[18px] rounded-sm" style={{ background: palette.bar }} />
          <span className="h-[3px] w-[11px] rounded-sm" style={{ background: palette.bar }} />
        </span>
        <span
          className="flex min-w-0 flex-1 flex-col gap-1 rounded-[3px] border p-1.5"
          style={{ background: palette.sheet, borderColor: palette.edge }}
        >
          <span className="h-1 w-2/5 rounded-sm" style={{ background: palette.ink }} />
          <span className="h-[3px] w-4/5 rounded-sm" style={{ background: palette.bar }} />
          <span className="h-[3px] w-[62%] rounded-sm" style={{ background: palette.bar }} />
          <span className="mt-auto h-3 rounded-sm" style={{ background: palette.wash }} />
        </span>
      </span>
    </span>
  );
}

/**
 * The theme as a pictured choice of Light, Dark and System. It sets the value `next-themes`
 * stores. Like any radio group it is one tab stop, and the arrow keys move between the choices and
 * pick them.
 */
export function ThemePicker() {
  const { theme, setTheme } = useTheme();
  const current = theme ?? 'system';
  const buttons = useRef<Array<HTMLButtonElement | null>>([]);
  const focusIndex = Math.max(
    0,
    CHOICES.findIndex((choice) => choice.value === current)
  );

  function onKeyDown(event: KeyboardEvent<HTMLButtonElement>, index: number) {
    const step = { ArrowRight: 1, ArrowDown: 1, ArrowLeft: -1, ArrowUp: -1 }[event.key];
    if (!step) {
      return;
    }
    event.preventDefault();
    const next = (index + step + CHOICES.length) % CHOICES.length;
    setTheme(CHOICES[next].value);
    buttons.current[next]?.focus();
  }

  return (
    <div role="radiogroup" aria-label="Theme" className="flex flex-wrap gap-2.5">
      {CHOICES.map((choice, index) => {
        const checked = current === choice.value;
        return (
          <button
            key={choice.value}
            type="button"
            ref={(button) => {
              buttons.current[index] = button;
            }}
            role="radio"
            aria-checked={checked}
            tabIndex={index === focusIndex ? 0 : -1}
            onClick={() => setTheme(choice.value)}
            onKeyDown={(event) => onKeyDown(event, index)}
            className={cn(
              'rounded-control flex flex-col items-center gap-1.5 border px-[5px] pb-1 pt-[5px] text-xs transition-colors',
              'focus-visible:ring-ring outline-none focus-visible:ring-2',
              checked
                ? 'border-foreground text-foreground font-medium'
                : 'border-border text-muted-foreground hover:text-foreground'
            )}
          >
            <span aria-hidden className="flex h-[60px] w-24 overflow-hidden rounded-[3px]">
              {choice.halves.map((palette, half) => (
                <AppPicture
                  key={palette.shell}
                  palette={palette}
                  width={96 / choice.halves.length}
                  shift={half === 0 ? 0 : -96 / choice.halves.length}
                />
              ))}
            </span>
            {choice.label}
          </button>
        );
      })}
    </div>
  );
}
