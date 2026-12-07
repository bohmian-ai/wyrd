/**
 * One declared dependency, drawn along the orthogonal route the layout
 * computed. Corners are rounded; the line stops where the arrowhead begins and
 * the arrowhead's tip sits on the target's boundary.
 */
import { useContext } from 'react';
import type { EdgeProps } from '@xyflow/react';
import type { LaidEdge } from '../verifier-layout.js';
import { SELECTION } from './VerifierGraphNode.js';
import './VerifierGraphEdge.css';

const R = 5;
const A = 8;
const W = 4;

function draw(data: LaidEdge) {
  const points = data.points.map(([x, y]) => [x, y]);
  const [x1, y1] = points.at(-2) as number[];
  const [x2, y2] = points.at(-1) as number[];
  const length = Math.hypot(x2 - x1, y2 - y1) || 1;
  const ux = (x2 - x1) / length;
  const uy = (y2 - y1) / length;
  points[points.length - 1] = [x2 - ux * A, y2 - uy * A];
  let line = `M${points[0][0]},${points[0][1]}`;
  for (let index = 1; index < points.length - 1; index += 1) {
    const [ax, ay] = points[index - 1];
    const [bx, by] = points[index];
    const [cx, cy] = points[index + 1];
    const r = Math.min(R, Math.hypot(bx - ax, by - ay) / 2, Math.hypot(cx - bx, cy - by) / 2);
    line += ` L${bx - Math.sign(bx - ax) * r},${by - Math.sign(by - ay) * r} Q${bx},${by} ${bx + Math.sign(cx - bx) * r},${by + Math.sign(cy - by) * r}`;
  }
  const tip = points.at(-1) as number[];
  return {
    line: `${line} L${tip[0]},${tip[1]}`,
    head: `M${x2},${y2} L${x2 - ux * A - uy * W},${y2 - uy * A + ux * W} L${x2 - ux * A + uy * W},${y2 - uy * A - ux * W} Z`
  };
}

export default function VerifierGraphEdge({ source, target, data: route }: EdgeProps) {
  const data = route as unknown as LaidEdge;
  const graph = useContext(SELECTION);
  const drawn = draw(data);
  const hot = graph.selected === source || graph.selected === target;
  /** An edge from an input not provided yet is dashed, as is the node it leaves. */
  const awaited = source.startsWith('input:') && !!graph.states?.[source]?.wait;
  const className = ['wyrd-verifier-graph-edge', hot && 'wyrd-verifier-graph-edge-hot', awaited && 'wyrd-verifier-graph-edge-awaited'].filter(Boolean).join(' ');

  return (
    <g className={className} data-edge={data.id}>
      <path className="wyrd-verifier-graph-edge-line" d={drawn.line} />
      <path className="wyrd-verifier-graph-edge-arrow" d={drawn.head} />
      {data.labelAt && (
        <text className="wyrd-verifier-graph-edge-label" x={data.labelAt.x} y={data.labelAt.y} textAnchor={data.labelAt.anchor} dominantBaseline="middle">
          {data.label}
        </text>
      )}
    </g>
  );
}
