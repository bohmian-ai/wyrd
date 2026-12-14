import { useEffect, useRef, useState } from 'react';
import { cn } from './ui/primitives';

/** A committed range: a relative preset or absolute ISO bounds. */
export type PickedRange = { readonly last: string } | { readonly from: string; readonly to: string };
/** The zone instants are shown and typed in. */
export type Zone = 'utc' | 'local';

const UNITS = { s: 1_000, m: 60_000, h: 3_600_000, d: 86_400_000, w: 604_800_000 } as const;
const NAMES = { m: 'minute', h: 'hour', d: 'day' } as const;
const RECENT_KEY = 'wyrd.observe.recent-ranges';
const RECENT_MAX = 5;

/** A preset such as `6h` as "Last 6 hours". */
export function presetLabel(last: string): string {
  const amount = Number(last.slice(0, -1));
  const name = NAMES[last.slice(-1) as keyof typeof NAMES] ?? last.slice(-1);
  return `Last ${amount} ${name}${amount === 1 ? '' : 's'}`;
}

function midnight(ms: number, zone: Zone): number {
  const date = new Date(ms);
  return zone === 'utc'
    ? Date.UTC(date.getUTCFullYear(), date.getUTCMonth(), date.getUTCDate())
    : new Date(date.getFullYear(), date.getMonth(), date.getDate()).getTime();
}

/** Read `now`, `now-<n><s|m|h|d|w>`, `yesterday`, or an ISO date/time (in `zone` when it has no offset) as epoch ms. */
export function readInstant(text: string, zone: Zone, now: number): number | undefined {
  const value = text.trim().toLowerCase();
  if (value === 'now') return now;
  // The midnight of the instant just before today's: a fixed 24 hours back is wrong on a daylight-saving day.
  if (value === 'yesterday') return midnight(midnight(now, zone) - 1, zone);
  const relative = /^now\s*-\s*(\d{1,5})\s*([smhdw])$/.exec(value);
  if (relative) return now - Number(relative[1]) * UNITS[relative[2] as keyof typeof UNITS];
  const iso = /^(\d{4}-\d\d-\d\d)(?:[t ](\d\d:\d\d(?::\d\d(?:\.\d{1,9})?)?))?(z|[+-]\d\d:?\d\d)?$/.exec(value);
  if (!iso) return undefined;
  const [, date, time = '00:00', offset] = iso;
  // Date.parse rolls a day a month lacks (February 30) into the next month; such a date is not a date.
  const day = new Date(`${date}T00:00Z`);
  if (Number.isNaN(day.getTime()) || day.toISOString().slice(0, 10) !== date) return undefined;
  const ms = Date.parse(`${date}T${time}${offset ?? (zone === 'utc' ? 'Z' : '')}`);
  return Number.isNaN(ms) ? undefined : ms;
}

/** An instant as `YYYY-MM-DD HH:MM:SS` in `zone`. */
export function zonedText(ms: number, zone: Zone): string {
  if (Number.isNaN(ms)) return 'invalid time';
  const date = new Date(zone === 'utc' ? ms : ms - new Date(ms).getTimezoneOffset() * 60_000);
  return date.toISOString().slice(0, 19).replace('T', ' ');
}

/** How a committed range reads on the trigger and in Recent. */
export function rangeLabel(range: PickedRange, zone: Zone): string {
  if ('last' in range) return presetLabel(range.last);
  const [from, to] = [zonedText(Date.parse(range.from), zone), zonedText(Date.parse(range.to), zone)];
  return from.slice(0, 10) === to.slice(0, 10)
    ? `${from.slice(11)} → ${to.slice(11)}`
    : `${from.slice(0, 16)} → ${to.slice(0, 16)}`;
}

function readRecent(): PickedRange[] {
  try {
    const stored = JSON.parse(localStorage.getItem(RECENT_KEY) ?? '[]');
    return Array.isArray(stored) ? stored.slice(0, RECENT_MAX) : [];
  } catch {
    return [];
  }
}

/** React port of the Svelte host's `$lib/TimePicker.svelte`: relative presets, custom From/To, UTC/Local, Recent. */
export function TimePicker({
  range,
  zone,
  presets,
  onApply,
}: {
  range: PickedRange;
  zone: Zone;
  presets: readonly string[];
  onApply: (range: PickedRange, zone: Zone) => void;
}) {
  const [open, setOpen] = useState(false);
  const [from, setFrom] = useState('');
  const [to, setTo] = useState('');
  const [draftZone, setDraftZone] = useState<Zone>('utc');
  const [problem, setProblem] = useState('');
  const [recent, setRecent] = useState<readonly PickedRange[]>([]);
  const [offset, setOffset] = useState(0);
  const root = useRef<HTMLDivElement>(null);
  const trigger = useRef<HTMLButtonElement>(null);

  // Every committed range, however it was applied, joins Recent.
  const committed = JSON.stringify(range);
  useEffect(() => {
    const next = [range, ...readRecent().filter((each) => JSON.stringify(each) !== committed)].slice(0, RECENT_MAX);
    setRecent(next.slice(1));
    try {
      localStorage.setItem(RECENT_KEY, JSON.stringify(next));
    } catch {
      // Recent is a convenience; the applied range lives in the URL.
    }
  }, [committed]);

  useEffect(() => {
    if (!open) return;
    const outside = (event: PointerEvent) => {
      if (root.current && !root.current.contains(event.target as Node)) setOpen(false);
    };
    window.addEventListener('pointerdown', outside);
    return () => window.removeEventListener('pointerdown', outside);
  }, [open]);

  const show = () => {
    setDraftZone(zone);
    setProblem('');
    if ('last' in range) {
      setFrom(`now-${range.last}`);
      setTo('now');
    } else {
      setFrom(zonedText(Date.parse(range.from), zone));
      setTo(zonedText(Date.parse(range.to), zone));
    }
    if (trigger.current) {
      // Keep the panel 16px inside the viewport wherever the toolbar wrapped the trigger.
      const { right } = trigger.current.getBoundingClientRect();
      const width = Math.min(472, innerWidth - 32);
      setOffset(right - Math.min(Math.max(16, right - width), innerWidth - 16 - width) - width);
    }
    setOpen(true);
  };
  const hide = () => {
    setOpen(false);
    trigger.current?.focus();
  };
  const commit = (next: PickedRange, nextZone: Zone = zone) => {
    setOpen(false);
    onApply(next, nextZone);
  };
  const custom = (event: React.FormEvent) => {
    event.preventDefault();
    const now = Date.now();
    const start = readInstant(from, draftZone, now);
    const end = readInstant(to, draftZone, now);
    if (start === undefined) setProblem('From is not now, now-2h, yesterday or an ISO time.');
    else if (end === undefined) setProblem('To is not now, now-2h, yesterday or an ISO time.');
    else if (start >= end) setProblem('From must precede To.');
    else commit({ from: new Date(start).toISOString(), to: new Date(end).toISOString() }, draftZone);
  };

  const label = rangeLabel(range, zone);
  const heading = 'm-0 font-mono text-[11px] uppercase tracking-[0.06em] text-[var(--muted)]';
  const preset =
    'block rounded-[2px] border-0 bg-transparent px-2.5 py-[7px] text-left font-mono text-[12px] text-[var(--text)] cursor-pointer hover:bg-[var(--declare-soft)] focus-visible:bg-[var(--declare-soft)]';
  const field =
    'h-8 w-full border border-[var(--border)] bg-[var(--bg)] px-2 font-mono text-[12px] text-[var(--text)] aria-[invalid=true]:border-[var(--danger)]';
  const zoneButton = (pressed: boolean) =>
    cn(
      'h-7 border px-3 font-mono text-[12px] cursor-pointer not-first:-ml-px',
      pressed
        ? 'z-10 border-[var(--declare)] bg-[var(--declare-soft)] text-[var(--text)]'
        : 'border-[var(--border)] bg-[var(--surface)] text-[var(--muted)]'
    );

  return (
    <div className="relative" ref={root}>
      <button
        ref={trigger}
        type="button"
        aria-haspopup="dialog"
        aria-expanded={open}
        aria-label={`Time range: ${label}${zone === 'utc' ? ' UTC' : ' local'}`}
        onClick={() => (open ? hide() : show())}
        className={cn(
          'flex h-[34px] min-w-[176px] items-center justify-between gap-2 rounded-[2px] border px-2.5 text-[13px] text-[var(--text)] cursor-pointer',
          open ? 'border-[var(--declare)] bg-[var(--declare-soft)]' : 'border-[var(--border)] bg-[var(--surface)]'
        )}
      >
        <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" aria-hidden="true">
          <rect x="3" y="5" width="18" height="16" />
          <path d="M3 10h18M8 3v4M16 3v4" />
        </svg>
        <span>{label}</span>
        <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" aria-hidden="true">
          <path d={open ? 'M18 15l-6-6-6 6' : 'M6 9l6 6 6-6'} />
        </svg>
      </button>
      {open && (
        <div
          role="dialog"
          aria-label="Time range"
          tabIndex={-1}
          onKeyDown={(event) => {
            if (event.key !== 'Escape') return;
            event.stopPropagation();
            hide();
          }}
          style={{ right: offset }}
          className="absolute top-[calc(100%+6px)] z-30 grid w-[min(472px,calc(100vw-32px))] grid-cols-1 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] min-[560px]:grid-cols-[180px_minmax(0,1fr)]"
        >
          <div className="flex flex-col border-b border-[var(--border)] p-2.5 min-[560px]:border-r min-[560px]:border-b-0">
            <p className={cn(heading, 'px-2.5 pt-1 pb-2')}>Relative</p>
            {presets.map((each) => {
              const current = 'last' in range && range.last === each;
              return (
                <button
                  key={each}
                  type="button"
                  aria-current={current ? 'true' : undefined}
                  onClick={() => commit({ last: each })}
                  className={cn(preset, current && 'bg-[var(--declare-soft)]')}
                >
                  {presetLabel(each)}
                  {current ? ' ✓' : ''}
                </button>
              );
            })}
          </div>
          <form className="flex min-w-0 flex-col gap-2.5 p-3.5" onSubmit={custom} noValidate>
            <p className={heading}>Custom range</p>
            <label className="flex flex-col gap-1 font-mono text-[11px] text-[var(--muted)]">
              From
              <input
                className={field}
                value={from}
                onChange={(e) => setFrom(e.target.value)}
                aria-invalid={problem.startsWith('From') || undefined}
                autoComplete="off"
                spellCheck={false}
              />
            </label>
            <label className="flex flex-col gap-1 font-mono text-[11px] text-[var(--muted)]">
              To
              <input
                className={field}
                value={to}
                onChange={(e) => setTo(e.target.value)}
                aria-invalid={problem.startsWith('To') || undefined}
                autoComplete="off"
                spellCheck={false}
              />
            </label>
            <p className="m-0 font-mono text-[11px] text-[var(--muted)]">Also accepts now-2h, yesterday, an ISO time.</p>
            <div className="inline-flex" role="group" aria-label="Time zone">
              <button type="button" aria-pressed={draftZone === 'utc'} onClick={() => setDraftZone('utc')} className={zoneButton(draftZone === 'utc')}>
                UTC
              </button>
              <button type="button" aria-pressed={draftZone === 'local'} onClick={() => setDraftZone('local')} className={zoneButton(draftZone === 'local')}>
                Local
              </button>
            </div>
            {problem && (
              <p className="m-0 font-mono text-[11px] text-[var(--danger-text)]" role="alert">
                {problem}
              </p>
            )}
            <button
              type="submit"
              className="h-[34px] border-0 bg-[var(--declare-fill)] text-[13px] font-semibold text-[var(--declare-ink)] cursor-pointer"
            >
              Apply range
            </button>
            {recent.length > 0 && (
              <>
                <p className={cn(heading, 'mt-1.5')}>Recent</p>
                {recent.map((each) => (
                  <button key={JSON.stringify(each)} type="button" onClick={() => commit(each)} className={cn(preset, 'pl-0')}>
                    {rangeLabel(each, zone)}
                  </button>
                ))}
              </>
            )}
          </form>
        </div>
      )}
    </div>
  );
}
