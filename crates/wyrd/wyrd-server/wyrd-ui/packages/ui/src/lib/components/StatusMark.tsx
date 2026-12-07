/**
 * One recorded execution value, drawn the same on every page: the glyph, word
 * and tone `EXECUTION_MARKS` gives it, so hue is never the only channel. A
 * verdict is boxed; a value the mapping does not name reads as its own word in
 * body text.
 */
import { EXECUTION_MARKS, type ExecutionMark } from '../observe.js';
import './StatusMark.css';

interface Props {
  /** A recorded status, verdict, outcome or graph word. */
  value: string;
  /** Draws the mark boxed, as a verdict. */
  badge?: boolean;
  /** Words that replace the mapped word, such as a count across items; the glyph and tone stay the value's. */
  label?: string;
  title?: string;
}

export default function StatusMark({ value, badge = false, label, title }: Props) {
  const mark: ExecutionMark = EXECUTION_MARKS[value] ?? ['', value, 'text'];
  return (
    <span className={`wyrd-status-mark${badge ? ' wyrd-status-mark-badge' : ''}`} data-tone={mark[2]} title={title}>
      <span aria-hidden="true">{mark[0]}</span>
      {label ?? mark[1]}
    </span>
  );
}
