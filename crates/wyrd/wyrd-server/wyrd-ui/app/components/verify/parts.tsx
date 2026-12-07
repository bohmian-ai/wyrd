/**
 * React ports of the small shared Svelte components the verification pages
 * are built from: Panel, StatusMark, Code, EmptyState, ActionButton and
 * ActionNote. Markup and class names follow the Svelte sources; the styles
 * live in `verify.css` under `.wyrd-verify`.
 */
import { useMemo, useState, type ReactNode } from 'react';
import { EXECUTION_MARKS, type Problem } from 'wyrd-ai-ui/loaders';
import type { ActionState } from 'wyrd-ai-ui/contract';
import { tokenize, type GutterLine, type Language } from 'wyrd-ai-ui/highlight';
import './verify.css';

/** One ruled panel: an uppercase title, an optional muted note, optional head controls, then the body. */
export function Panel({ title, note, tools, children }: { title: string; note?: string; tools?: ReactNode; children: ReactNode }) {
  return (
    <section className="panel" aria-label={title}>
      <header>
        <h3>{title}</h3>
        {(note || tools) && (
          <span className="aside">
            {note && <span className="note">{note}</span>}
            {tools && <span className="tools">{tools}</span>}
          </span>
        )}
      </header>
      <div className="body">{children}</div>
    </section>
  );
}

/** One recorded execution value: the glyph, word and tone `EXECUTION_MARKS` gives it; a verdict is boxed. */
export function StatusMark({ value, badge = false, label, title }: { value: string; badge?: boolean; label?: string; title?: string }) {
  const mark = EXECUTION_MARKS[value] ?? (['', value, 'text'] as const);
  return (
    <span className={badge ? 'mark badge' : 'mark'} data-tone={mark[2]} title={title}>
      <span aria-hidden="true">{mark[0]}</span>
      {label ?? mark[1]}
    </span>
  );
}

/** The one code block: text highlighted by its language's grammar, with an optional line gutter. The text is exactly the source. */
export function Code({ text, language, gutter, label }: { text: string; language: Language; gutter?: readonly GutterLine[]; label?: string }) {
  const lines = useMemo(() => tokenize(text, language), [text, language]);
  return (
    <pre className="code" tabIndex={0} data-language={language} aria-label={label}>
      {lines.map((tokens, index) => {
        const line = tokens.map((token, at) => (token.role ? <span key={at} data-role={token.role}>{token.text}</span> : token.text));
        const end = index < lines.length - 1 ? '\n' : '';
        return gutter ? (
          <span key={index} className="ln" data-mark={gutter[index]?.mark}>
            <span className="no" aria-hidden="true">{gutter[index]?.no}</span>
            {line}
            {end}
          </span>
        ) : (
          <span key={index}>
            {line}
            {end}
          </span>
        );
      })}
    </pre>
  );
}

const STATE_WORDS = { loading: 'Loading', empty: 'Empty', denied: 'Not authorized', error: 'Error' } as const;
const STATE_GLYPHS = { loading: '●', empty: '○', denied: '!', error: '✕' } as const;

/** The one place a component says there is nothing to draw and why; `code` is the server's stable error code verbatim. */
export function EmptyState({ state, title, detail, problem }: { state: keyof typeof STATE_WORDS; title?: string; detail?: string; problem?: Problem }) {
  return (
    <div className="state" data-state={state} role={state === 'loading' ? 'status' : 'note'} aria-busy={state === 'loading' ? 'true' : undefined}>
      <span className="word">
        <span aria-hidden="true">{STATE_GLYPHS[state]}</span> {STATE_WORDS[state]}
      </span>
      {(title ?? problem?.title) && <strong>{title ?? problem?.title}</strong>}
      {(detail ?? problem?.detail) && <p>{detail ?? problem?.detail}</p>}
      {problem && <code>{problem.code}</code>}
    </div>
  );
}

/** The visible outcome of one host action beside its control. Pending shows nothing here; the control reports it. */
export function ActionNote({ state }: { state?: ActionState }) {
  const note =
    state?.state === 'denied' || state?.state === 'error'
      ? `${state.problem.title} (${state.problem.code})`
      : state?.state === 'unavailable'
        ? state.reason
        : state?.state === 'success'
          ? state.message
          : undefined;
  if (!note) return null;
  return (
    <span className="note" data-state={state?.state} role={state?.state === 'success' ? 'status' : 'alert'}>
      {note}
    </span>
  );
}

/** One typed action control: `pending` disables it so an intent is never sent twice, and a refusal stays visible beside it. */
export function ActionButton({
  label,
  state,
  variant = 'secondary',
  lead,
  icon,
  disabled = false,
  onClick,
}: {
  label: string;
  state?: ActionState;
  variant?: 'primary' | 'secondary' | 'link';
  lead?: string;
  icon?: string;
  disabled?: boolean;
  onClick: () => void;
}) {
  const blocked = disabled || state?.state === 'pending' || state?.state === 'unavailable';
  return (
    <span className="action">
      <button type="button" className={variant} disabled={blocked} aria-busy={state?.state === 'pending' ? 'true' : undefined} onClick={onClick}>
        {lead && <span className="lead" aria-hidden="true">{lead}</span>}
        {state?.state === 'pending' ? `${label}…` : label}
        {icon && <span className="icon" aria-hidden="true">{icon}</span>}
      </button>
      <ActionNote state={state} />
    </span>
  );
}

/** Copy `text` to the clipboard and say so on the control; a refused clipboard says that instead. A function is read at the click, such as the page's link. */
export function CopyButton({ text, label = 'Copy', className = 'tool copy' }: { text: string | (() => string); label?: string; className?: string }) {
  const [said, setSaid] = useState<string>();
  async function copy() {
    setSaid(await navigator.clipboard.writeText(typeof text === 'string' ? text : text()).then(() => 'Copied', () => 'Copy refused'));
    setTimeout(() => setSaid(undefined), 1500);
  }
  return (
    <button type="button" className={className} onClick={copy} aria-live="polite">
      {said ?? label}
    </button>
  );
}

/** One row of tabs. The owner holds the selected tab and renders its content. */
export function Tabs<T extends string>({ label, tabs, value, onChange, small = false }: { label: string; tabs: readonly { readonly id: T; readonly label: string; readonly count?: number | string }[]; value: T; onChange: (id: T) => void; small?: boolean }) {
  return (
    <div className={small ? 'tabs small' : 'tabs'} role="tablist" aria-label={label}>
      {tabs.map((tab) => (
        <button key={tab.id} type="button" role="tab" data-tab={tab.id} aria-selected={tab.id === value} onClick={() => onChange(tab.id)}>
          {tab.label}
          {tab.count !== undefined && <span className="count">{tab.count}</span>}
        </button>
      ))}
    </div>
  );
}

/** A disclosure that draws its content only once opened, so a large value costs nothing until it is read. */
export function Disclosure({ summary, open: opened = false, children }: { summary: ReactNode; open?: boolean; children: ReactNode }) {
  const [open, setOpen] = useState(opened);
  return (
    <details className="disclosure" open={open} onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary>{summary}</summary>
      {open && children}
    </details>
  );
}
