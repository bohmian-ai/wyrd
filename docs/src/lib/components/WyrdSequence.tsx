// Sequence diagram from a named spec in @/lib/diagrams: participants with
// lifelines, ordered messages, and tabs for alternative flows over the same
// participants. Play reveals one message at a time with a moving packet.
import { Fragment, useEffect, useId, useRef, useState } from 'react';
import { diagram } from '@/lib/diagrams';
import { pathD, plain, pointAt, reducedMotion } from '@/lib/diagrams/geometry';
import type { Pt } from '@/lib/diagrams/types';
import { Frame } from './diagram/Frame';
import { Markers } from './diagram/Markers';
import { NodeShape } from './diagram/NodeShape';

const markerKind = (k: string) => (k === 'best' ? 'data' : k);

export function WyrdSequence({ name }: { name: string }) {
  const spec = diagram(name, 'sequence');
  const uid = useId();

  const [flowIdx, setFlowIdx] = useState(0);
  const [shown, setShown] = useState(-1);
  const [playing, setPlaying] = useState(false);
  const [shot, setShot] = useState<{ pts: Pt[]; kind: string; f: number } | null>(null);

  const flow = spec.flows[flowIdx];
  const xOf = new Map(spec.participants.map((p) => [p.id, p.x]));
  const height = 96 + flow.messages.length * 46 + 20;
  const msgs = flow.messages.map((m, i) => {
    const y = 96 + i * 46;
    const x1 = xOf.get(m.from)!;
    const x2 = xOf.get(m.to)!;
    if (m.from === m.to) {
      const pts: Pt[] = [[x1, y - 8], [x1 + 46, y - 8], [x1 + 46, y + 10], [x1 + 6, y + 10]];
      return { ...m, pts, lx: x1 + 54, ly: y + 4, anchor: 'start' as const, y };
    }
    const dir = Math.sign(x2 - x1);
    const pts: Pt[] = [[x1 + dir * 4, y], [x2 - dir * 6, y]];
    return { ...m, pts, lx: (x1 + x2) / 2, ly: y - 7, anchor: 'middle' as const, y };
  });
  const narration = shown >= 0 ? msgs[shown].say : flow.rest;
  const text = spec.flows.flatMap((f) => [`<b>${f.name}.</b> ${f.rest}`, ...f.messages.map((m) => m.say)]);

  // The play loop outlives the render that started it, so its run counter and
  // timer live in refs.
  const run = useRef(0);
  const timer = useRef<ReturnType<typeof setTimeout>>(undefined);
  const wait = (ms: number) => new Promise<void>((r) => (timer.current = setTimeout(r, ms)));
  function hop(pts: Pt[], kind: string, ms: number): Promise<void> {
    if (reducedMotion()) return Promise.resolve();
    return new Promise((done) => {
      const t0 = performance.now();
      const tick = (now: number) => {
        const f = Math.min(1, (now - t0) / ms);
        setShot({ pts, kind, f });
        if (f < 1) requestAnimationFrame(tick);
        else {
          setShot(null);
          done();
        }
      };
      requestAnimationFrame(tick);
    });
  }
  function stop() {
    run.current++;
    clearTimeout(timer.current);
    setPlaying(false);
    setShown(-1);
    setShot(null);
  }
  function pickFlow(i: number) {
    stop();
    setFlowIdx(i);
  }
  async function play() {
    if (playing) return stop();
    stop();
    setPlaying(true);
    const my = run.current;
    for (let i = 0; i < msgs.length; i++) {
      if (run.current !== my) return;
      setShown(i);
      await hop(msgs[i].pts, msgs[i].kind === 'control' ? 'control' : 'data', 900);
      await wait(1500);
    }
    if (run.current === my) setPlaying(false);
  }
  useEffect(
    () => () => {
      run.current++;
      clearTimeout(timer.current);
    },
    []
  );

  const packet = shot ? pointAt(shot.pts, shot.f) : null;

  return (
    <Frame
      answers={spec.answers}
      narration={narration}
      text={text}
      controls={
        <>
          {spec.flows.map((f, i) => (
            <button key={f.name} type="button" aria-pressed={flowIdx === i} onClick={() => pickFlow(i)}>
              {f.name}
            </button>
          ))}
          <button type="button" className="wd-play" onClick={play}>
            {playing ? '■ Stop' : '▶ Play'}
          </button>
        </>
      }
      canvas={
        <svg
          viewBox={`0 0 ${spec.width} ${height}`}
          role="img"
          aria-label={plain(flow.name + ': ' + spec.answers)}
          className={shown >= 0 ? 'wd-focus' : undefined}
        >
          <Markers id={uid} />
          {spec.participants.map((p) => (
            <Fragment key={p.id}>
              <line x1={p.x} y1="64" x2={p.x} y2={height - 10} className="wd-lifeline" />
              {/* Participants stay readable while messages are focused. */}
              <g className="wd-n on">
                <NodeShape node={{ ...p, x: p.x - 80, y: 10, w: 160, h: 50 }} />
              </g>
            </Fragment>
          ))}
          {msgs.map((m, i) => (
            <g key={i} className={`wd-e wd-k-${m.kind}${i <= shown ? ' on' : ''}`}>
              <path d={pathD(m.pts)} className="wd-line" markerEnd={`url(#${uid}-${markerKind(m.kind)})`} />
              <text x={m.lx} y={m.ly} className="wd-t-label" textAnchor={m.anchor}>
                {m.label}
              </text>
              {m.mark ? (
                <text x={xOf.get(m.mark.at)} y={m.y + 4} className="wd-t-x" textAnchor="middle">
                  {m.mark.text}
                </text>
              ) : null}
            </g>
          ))}
          {shot && packet ? (
            <rect
              x={packet[0] - 4.5}
              y={packet[1] - 4.5}
              width="9"
              height="9"
              rx="1"
              className={shot.kind === 'control' ? 'wd-pk-control' : 'wd-pk-data'}
            />
          ) : null}
        </svg>
      }
    />
  );
}
