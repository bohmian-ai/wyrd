import { useRef, useState } from 'react';

export type CopyState = 'Copy' | 'Copied' | 'Copy failed';

/**
 * Write `text` to the clipboard and name the outcome for the live region.
 * Never throws: a refused or missing clipboard reports `Copy failed`.
 */
export async function copyText(text: string, clipboard: Pick<Clipboard, 'writeText'> = navigator.clipboard): Promise<CopyState> {
  try {
    await clipboard.writeText(text);
    return 'Copied';
  } catch {
    return 'Copy failed';
  }
}

/**
 * Landing code sample: a label/copy header over a Shiki `<pre>` inside a
 * focusable horizontal scroll region. `html` is build-time highlighter output
 * of repository source, rendered verbatim. Copy text is read from the DOM at
 * click time, so token spans are stripped.
 */
export function CodeSample({ html, lang = 'text', title }: { html: string; lang?: string; title?: string }) {
  const [state, setState] = useState<CopyState>('Copy');
  const scroller = useRef<HTMLDivElement>(null);

  async function copy(): Promise<void> {
    setState(await copyText(scroller.current?.querySelector('pre')?.textContent ?? ''));
    setTimeout(() => setState('Copy'), 1600);
  }

  return (
    <div className="code">
      <div className="code-head">
        {title && <span className="code-file">{title}</span>}
        <span className="code-lang">{lang}</span>
        <button className="copy" type="button" data-state={state} onClick={copy}>
          <svg viewBox="0 0 16 16" aria-hidden="true">
            {state === 'Copied' ? (
              <path d="m3 8 3 3 7-7" fill="none" stroke="currentColor" strokeWidth="1.6" />
            ) : (
              <>
                <rect x="5" y="5" width="8" height="8" fill="none" stroke="currentColor" />
                <path d="M3 11H2V2h9v1" fill="none" stroke="currentColor" />
              </>
            )}
          </svg>
          <span aria-live="polite">{state}</span>
        </button>
      </div>
      <div
        className="code-scroll"
        tabIndex={0}
        role="region"
        aria-label={`${title ?? lang} code`}
        ref={scroller}
        dangerouslySetInnerHTML={{ __html: html }}
      />
    </div>
  );
}
