/**
 * One ruled panel: an uppercase title, an optional muted note saying where its
 * facts come from, optional head controls, then the body. Tables, code blocks
 * and row buttons inside a panel share these rules.
 */
import type { ReactNode } from 'react';
import './Panel.css';

interface Props {
  title: string;
  note?: string;
  tools?: ReactNode;
  children: ReactNode;
}

export default function Panel({ title, note, tools, children }: Props) {
  return (
    <section className="wyrd-panel" aria-label={title}>
      <header className="wyrd-panel-head">
        <h3 className="wyrd-panel-title">{title}</h3>
        {(note || tools) && (
          <span className="wyrd-panel-aside">
            {note && <span className="wyrd-panel-note">{note}</span>}
            {tools && <span className="wyrd-panel-tools">{tools}</span>}
          </span>
        )}
      </header>
      <div className="wyrd-panel-body">{children}</div>
    </section>
  );
}
