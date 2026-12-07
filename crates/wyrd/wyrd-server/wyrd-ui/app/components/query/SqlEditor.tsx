import { useState } from 'react';
import type { Ref } from 'react';

const KEYWORDS =
  /^(SELECT|FROM|WHERE|AND|OR|NOT|IN|IS|NULL|AS|GROUP|BY|ORDER|ASC|DESC|LIMIT|FILTER|CAST|JOIN|ON|CASE|WHEN|THEN|ELSE|END|INTERVAL|TIMESTAMP|WITH|DISTINCT|HAVING|UNION|ALL|LEFT|RIGHT|INNER|OUTER|count|sum|avg|min|max|date_bin|date_trunc|approx_percentile_cont)$/i;

/** One line of SQL as highlighted runs; joined, the runs are exactly the line. */
export function sqlTokens(line: string): { t: string; c: string }[] {
  return line
    .split(/('[^']*'?|\$\d+|\b\d+(?:\.\d+)?(?:e\d+)?\b|\b\w+\b)/)
    .filter(Boolean)
    .map((t) => ({ t, c: t.startsWith("'") ? 'str' : /^\$\d+$/.test(t) ? 'bind' : /^\d/.test(t) ? 'nb' : KEYWORDS.test(t) ? 'kw' : '' }));
}

/** Keywords and binds carry the highlighting; strings and numbers read as plain text. */
const TOKEN: Record<string, string | undefined> = { kw: 'text-[var(--declare)]', bind: 'font-semibold text-[var(--declare)]' };

/** The editor's height bounds and keyboard step, in pixels. */
const EDITOR = { min: 96, max: 640, step: 24 } as const;
const clamp = (height: number) => Math.min(Math.max(height, EDITOR.min), EDITOR.max);

/**
 * The SQL editor: the text the reader types over the same text highlighted,
 * keywords and binds in the declaration colour, line numbers beside it. The
 * handle below resizes it by pointer drag or ArrowUp/ArrowDown when focused.
 * Mod+Enter asks the host to run. `ref` reaches the textarea, so the host can
 * insert at the caret.
 */
export function SqlEditor({ value, onChange, onRun, ref }: { value: string; onChange: (value: string) => void; onRun: () => void; ref?: Ref<HTMLTextAreaElement> }) {
  const lines = value.split('\n');
  const widest = Math.max(...lines.map((line) => line.length));
  const [height, setHeight] = useState(() => clamp(lines.length * 20 + 20));

  const drag = (event: React.PointerEvent) => {
    const offset = event.clientY - height;
    const move = (next: PointerEvent) => setHeight(clamp(next.clientY - offset));
    window.addEventListener('pointermove', move);
    window.addEventListener('pointerup', () => window.removeEventListener('pointermove', move), { once: true });
  };
  const nudge = (event: React.KeyboardEvent) => {
    const step = ({ ArrowUp: -EDITOR.step, ArrowDown: EDITOR.step } as Record<string, number>)[event.key];
    if (!step) return;
    event.preventDefault();
    setHeight((current) => clamp(current + step));
  };

  return (
    <>
      <div
        className="overflow-auto bg-[var(--surface)] font-mono text-[12.5px] leading-[20px] text-[var(--text)] focus-within:outline-2 focus-within:-outline-offset-2 focus-within:outline-[var(--declare)]"
        style={{ height }}
        role="region"
        aria-label="SQL editor"
      >
        <div className="relative py-2.5" style={{ minWidth: `calc(${widest}ch + 60px)` }}>
          <div aria-hidden="true">
            {lines.map((line, n) => (
              <div className="grid grid-cols-[44px_minmax(0,1fr)]" key={n}>
                <span className="pr-3.5 text-right text-[var(--muted)] select-none">{n + 1}</span>
                <span className="whitespace-pre">
                  {sqlTokens(line).map((token, i) => (TOKEN[token.c] ? <span key={i} className={TOKEN[token.c]}>{token.t}</span> : token.t))}{' '}
                </span>
              </div>
            ))}
          </div>
          {/* The textarea lies exactly over the highlighted lines with its own text transparent, so only its caret and selection show. */}
          <textarea
            ref={ref}
            className="absolute top-2.5 right-0 bottom-2.5 left-[44px] m-0 w-[calc(100%-44px)] resize-none overflow-hidden border-0 bg-transparent p-0 whitespace-pre text-transparent caret-[var(--text)] outline-none selection:bg-[var(--declare-soft)] selection:text-transparent"
            aria-label="SQL"
            value={value}
            spellCheck={false}
            autoComplete="off"
            autoCapitalize="off"
            wrap="off"
            rows={lines.length}
            onChange={(event) => onChange(event.target.value)}
            onKeyDown={(event) => {
              if (event.key !== 'Enter' || !(event.metaKey || event.ctrlKey)) return;
              event.preventDefault();
              onRun();
            }}
          />
        </div>
      </div>
      {/* A focusable separator is the ARIA window splitter; it resizes by pointer and arrow keys. */}
      <div
        className="group flex h-2 cursor-row-resize touch-none justify-center border-t border-[var(--border)] pt-0.5 outline-none"
        role="separator"
        aria-orientation="horizontal"
        aria-label="Resize the SQL editor"
        aria-valuemin={EDITOR.min}
        aria-valuemax={EDITOR.max}
        aria-valuenow={height}
        tabIndex={0}
        onPointerDown={drag}
        onKeyDown={nudge}
      >
        <span className="h-0.5 w-8 bg-[var(--border)] group-hover:bg-[var(--declare)] group-focus-visible:bg-[var(--declare)]" />
      </div>
    </>
  );
}
