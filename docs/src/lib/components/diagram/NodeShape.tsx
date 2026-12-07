// Draws one diagram node by kind: the shape, a halo for selection, and its
// labels. The caller wraps it in a <g> that owns classes and events.
import { Fragment } from 'react';
import type { DiagramNode } from '@/lib/diagrams/types';

const FILLS: Partial<Record<DiagramNode['kind'], string>> = {
  component: 'wd-f-surface wd-s-border',
  client: 'wd-f-surface2 wd-s-border wd-s-dash',
  declare: 'wd-f-declare wd-s-declare',
  evidence: 'wd-f-evidence'
};
const RY = 9;

export function NodeShape({ node: n }: { node: DiagramNode }) {
  const cx = n.x + n.w / 2;
  const ink = n.kind === 'evidence' ? ' wd-t-ink' : '';
  const fill = n.kind === 'state' ? `wd-f-surface wd-tone-${n.tone}` : (FILLS[n.kind] ?? 'wd-f-surface wd-s-border');
  const cols = n.cols ?? [];
  const tall = n.h > 60;

  return (
    <>
      {n.kind === 'store' ? (
        <>
          <path
            d={`M${n.x} ${n.y + RY} a${n.w / 2} ${RY} 0 0 1 ${n.w} 0 v${n.h - 2 * RY} a${n.w / 2} ${RY} 0 0 1 ${-n.w} 0 z`}
            className="wd-f-surface2 wd-s-border"
          />
          <path d={`M${n.x} ${n.y + RY} a${n.w / 2} ${RY} 0 0 0 ${n.w} 0`} className="wd-s-border" fill="none" />
          <path
            d={`M${n.x - 3} ${n.y + RY} a${n.w / 2 + 3} ${RY + 3} 0 0 1 ${n.w + 6} 0 v${n.h - 2 * RY} a${n.w / 2 + 3} ${RY + 3} 0 0 1 ${-n.w - 6} 0 z`}
            className="wd-halo"
          />
        </>
      ) : n.kind === 'decision' ? (
        <>
          <polygon
            points={`${cx},${n.y} ${n.x + n.w},${n.y + n.h / 2} ${cx},${n.y + n.h} ${n.x},${n.y + n.h / 2}`}
            className="wd-f-surface2 wd-s-border"
          />
          <polygon
            points={`${cx},${n.y - 5} ${n.x + n.w + 6},${n.y + n.h / 2} ${cx},${n.y + n.h + 5} ${n.x - 6},${n.y + n.h / 2}`}
            className="wd-halo"
          />
        </>
      ) : n.kind === 'table' ? (
        <>
          <rect x={n.x} y={n.y} width={n.w} height={26 + cols.length * 20 + 6} rx="2" className="wd-f-surface wd-s-border" />
          <rect x={n.x} y={n.y} width={n.w} height="26" rx="2" className="wd-f-surface2 wd-s-border" />
          <text x={n.x + 10} y={n.y + 17} className="wd-t-code">
            {n.title}
          </text>
          {cols.map((c, i) => (
            <Fragment key={c.name}>
              <text x={n.x + 10} y={n.y + 41 + 20 * i} className="wd-t-colk">
                {c.key ? '◆' : c.fk ? '→' : '·'}
              </text>
              <text x={n.x + 26} y={n.y + 41 + 20 * i} className="wd-t-col">
                {c.name}
              </text>
            </Fragment>
          ))}
          <rect x={n.x - 3} y={n.y - 3} width={n.w + 6} height={26 + cols.length * 20 + 12} rx="3" className="wd-halo" />
        </>
      ) : n.kind === 'pod' ? (
        <>
          <rect x={n.x} y={n.y} width={n.w} height={n.h} rx="2" className="wd-box" />
          <text x={n.x + (tall ? 12 : 10)} y={n.y + (tall ? 24 : 21)} className="wd-t-target">
            {n.title}
          </text>
          <text x={n.x + (tall ? 12 : 10)} y={n.y + (tall ? 41 : 40)} className="wd-t-sub">
            {n.sub}
          </text>
        </>
      ) : n.kind === 'chip' ? (
        <>
          <rect x={n.x} y={n.y} width={n.w} height={n.h} rx="2" />
          <text x={n.x + 12} y={n.y + 22} className={n.off ? 'wd-t-no' : 'wd-t-yes'}>
            {n.title}
          </text>
        </>
      ) : (
        <>
          <rect x={n.x} y={n.y} width={n.w} height={n.h} rx="2" className={fill} />
          <rect x={n.x - 4} y={n.y - 4} width={n.w + 8} height={n.h + 8} rx="3" className="wd-halo" />
        </>
      )}

      {n.kind === 'state' ? (
        <text x={cx} y={n.y + n.h / 2 + 4} className="wd-t-code" textAnchor="middle">
          {`${n.glyph ?? ''}  ${n.title}`}
        </text>
      ) : n.kind === 'table' || n.kind === 'pod' || n.kind === 'chip' ? null : n.sub ? (
        <>
          <text x={cx} y={n.y + n.h / 2 - 2} className={`wd-t-title${ink}`} textAnchor="middle">
            {n.title}
          </text>
          <text x={cx} y={n.y + n.h / 2 + 14} className={`wd-t-sub${ink}`} textAnchor="middle">
            {n.sub}
          </text>
        </>
      ) : (
        <text x={cx} y={n.y + n.h / 2 + 5} className={`wd-t-title${ink}`} textAnchor="middle">
          {n.title}
        </text>
      )}
    </>
  );
}
