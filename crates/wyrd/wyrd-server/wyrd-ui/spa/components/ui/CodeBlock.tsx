/**
 * The shared code block. It lives outside `core.tsx` because it pulls in the
 * Shiki grammars, which only the lazy routes that show code should load.
 */
import { useMemo } from 'react';
import { CopyButton, LINK, cn } from '@spa/components/ui/core';
import { LANGUAGES, quoteRanges, tokenize, type Language } from '@spa/lib/highlight';

/** Ink per syntax role. A role missing here reads as plain code text. */
const CODE_INK: Record<string, string> = {
  keyword: 'text-[var(--code-keyword)]',
  property: 'text-[var(--code-keyword)]',
  tag: 'text-[var(--code-keyword)]',
  string: 'text-[var(--code-string)]',
  constant: 'text-[var(--code-number)]',
  number: 'text-[var(--code-number)]',
  function: 'text-[var(--code-number)]',
  comment: 'text-[var(--code-muted)]',
  punctuation: 'text-[var(--code-muted)]',
  link: 'text-[var(--declare)] underline',
};

/**
 * Highlighted source or data. Long lines scroll inside the box, and the `pre`
 * holds exactly `code`. `quotes` marks the first occurrence of each cited passage.
 */
export function CodeBlock({
  code,
  language = 'text',
  label,
  maxHeight = 'max-h-[420px]',
  copyable = false,
  quotes = [],
  className,
}: {
  code: string;
  language?: Language;
  label?: string;
  maxHeight?: string;
  copyable?: boolean;
  quotes?: readonly string[];
  className?: string;
}) {
  const lines = useMemo(() => tokenize(code, language), [code, language]);
  const ranges = quoteRanges(code, quotes);
  const edges = ranges.flatMap(({ start, end }) => [start, end]);
  let at = 0;
  return (
    <div
      className={cn(
        'min-w-0 overflow-hidden rounded-md border border-[var(--border)] bg-[var(--code-bg)] font-mono text-[12.5px] leading-[1.6] text-[var(--code-text)]',
        className,
      )}
    >
      {(label || copyable) && (
        <div className="flex items-center justify-between gap-3 border-b border-[var(--border)] bg-[var(--surface-2)] px-3 py-1 font-sans text-[12px] text-[var(--muted)]">
          <span className="min-w-0 truncate">{label ?? LANGUAGES[language]}</span>
          {copyable && <CopyButton text={code} className={cn(LINK, 'shrink-0 text-[12px]')} />}
        </div>
      )}
      <pre className={cn('m-0 overflow-auto p-3 whitespace-pre', maxHeight)}>
        {lines.map((line, row) => {
          const runs = line.flatMap(({ text, role }) => {
            const from = at;
            at += text.length;
            const to = at;
            const cuts = [from, ...edges.filter((edge) => edge > from && edge < to), to];
            return cuts.slice(1).map((end, index) => {
              const start = cuts[index];
              const marked = ranges.some((range) => range.start <= start && start < range.end);
              const Run = marked ? 'mark' : 'span';
              return (
                <Run key={start} className={cn(CODE_INK[role] ?? 'text-[var(--code-text)]', marked && 'bg-[var(--code-hit)]')}>
                  {text.slice(start - from, end - from)}
                </Run>
              );
            });
          });
          at += 1;
          return (
            <span key={row}>
              {runs}
              {row < lines.length - 1 && '\n'}
            </span>
          );
        })}
      </pre>
    </div>
  );
}
