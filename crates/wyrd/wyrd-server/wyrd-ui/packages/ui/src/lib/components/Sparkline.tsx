/** A neutral trend polyline beside a labeled value; shape carries the trend, never status. */
import './Sparkline.css';

interface Props {
  points: readonly number[];
  label: string;
  width?: number;
  height?: number;
}

export default function Sparkline({ points, label, width = 90, height = 24 }: Props) {
  let path = '';
  if (points.length >= 2) {
    const min = Math.min(...points);
    const span = Math.max(...points) - min || 1;
    path = points
      .map((value, index) => `${(index / (points.length - 1)) * width},${height - 1 - ((value - min) / span) * (height - 2)}`)
      .join(' ');
  }

  return (
    <svg className="wyrd-sparkline spark" viewBox={`0 0 ${width} ${height}`} width={width} height={height} role="img" aria-label={label}>
      {path && <polyline className="wyrd-sparkline-line" points={path} />}
    </svg>
  );
}
