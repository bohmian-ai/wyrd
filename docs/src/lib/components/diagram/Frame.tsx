// The figure shell every diagram shares: what it answers and where it lives,
// its controls, the drawing, a narration line, an optional detail
// area, and a text version for screen readers and search.
import type { ReactNode } from 'react';

export function Frame({
  answers,
  controls,
  canvas,
  narration,
  narrLabel = 'Now',
  under,
  after,
  text
}: {
  answers: string;
  controls?: ReactNode;
  canvas: ReactNode;
  /** Trusted, authored HTML. */
  narration: string;
  narrLabel?: string;
  /** Rendered between the drawing and the narration, such as a scrubber. */
  under?: ReactNode;
  after?: ReactNode;
  /** Trusted, authored HTML, one line per list item. */
  text: string[];
}) {
  return (
    <figure className="wd">
      <div className="wd-head">
        <span className="wd-meta">
          <b>Answers:</b>
          {` ${answers}`}
        </span>
        {controls ? (
          <div className="wd-ctrl" role="group" aria-label="Diagram controls">
            {controls}
          </div>
        ) : null}
      </div>
      <div className="wd-canvas">{canvas}</div>
      {under}
      <div className="wd-narr">
        <span className="wd-k">{narrLabel}</span>
        <p aria-live="polite" dangerouslySetInnerHTML={{ __html: narration }} />
      </div>
      {after}
      <details className="wd-text">
        <summary>Text version</summary>
        <ol>
          {text.map((line, i) => (
            <li key={i} dangerouslySetInnerHTML={{ __html: line }} />
          ))}
        </ol>
      </details>
    </figure>
  );
}
