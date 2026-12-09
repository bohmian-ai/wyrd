/** One duration against the longest in its set: the bar is positional, the text carries the value. */
import { fmtDuration } from '../format.js';
import './DurationBar.css';

interface Props {
  ms: number;
  max: number;
  label?: string;
}

export default function DurationBar({ ms, max, label }: Props) {
  return (
    <span className={`wyrd-duration-bar${label ? '' : ' wyrd-duration-bar-unlabeled'}`}>
      {label && <span className="wyrd-duration-bar-label">{label}</span>}
      <span className="wyrd-duration-bar-track" aria-hidden="true">
        <span className="wyrd-duration-bar-bar" style={{ width: `${max > 0 ? Math.min(100, (ms / max) * 100) : 0}%` }}></span>
      </span>
      <span className="wyrd-duration-bar-value">{fmtDuration(ms)}</span>
    </span>
  );
}
