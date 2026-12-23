// Timeline with lanes, stages, and a scrubber from a named spec in
// @/lib/diagrams. Dragging the handle or pressing Play moves a row token
// between lanes; the readouts under the drawing say what is true at that
// moment. Under reduced motion, Play steps between fixed stops instead.
import { Fragment, useEffect, useId, useRef, useState } from 'react';
import { diagram } from '@/lib/diagrams';
import { plain, reducedMotion } from '@/lib/diagrams/geometry';
import { Frame } from './diagram/Frame';

const X0 = 170;
const X1 = 820;
const laneY = (i: number) => 46 + 66 * i;
const xOf = (v: number) => X0 + ((X1 - X0) * v) / 100;

export function WyrdTimeline({ name }: { name: string }) {
  const spec = diagram(name, 'timeline');
  const uid = useId();

  // Null until the reader moves the scrubber; the spec's start frame until then.
  const [scrub, setScrub] = useState<number | null>(null);
  const v = scrub ?? spec.start;
  const [playing, setPlaying] = useState(false);

  const phaseIdx = spec.phases.findLastIndex((p) => v >= p.from);
  const phase = spec.phases[phaseIdx];
  // The token glides between lanes across a short window around each phase start.
  const tokenY = (() => {
    for (let i = 1; i < spec.phases.length; i++) {
      const p = spec.phases[i];
      const prev = spec.phases[i - 1];
      const a = p.from - (spec.move * 2) / 3;
      const b = p.from + spec.move / 3;
      if (p.lane !== prev.lane && v >= a && v < b) {
        return laneY(prev.lane) + ((laneY(p.lane) - laneY(prev.lane)) * (v - a)) / (b - a);
      }
      if (v < a) return laneY(prev.lane);
    }
    return laneY(spec.phases[spec.phases.length - 1].lane);
  })();
  const tokenX = Math.max(X0 + 24, Math.min(X1 - 24, xOf(v)));
  const text = spec.phases.map((p, i) => `<b>${spec.stages[i]?.name ?? ''}.</b> ${p.caption}`);

  // The animation outlives the render that started it, so its handles and the
  // live playing flag are refs.
  const live = useRef(false);
  const raf = useRef(0);
  const timer = useRef<ReturnType<typeof setTimeout>>(undefined);
  function stop() {
    live.current = false;
    setPlaying(false);
    cancelAnimationFrame(raf.current);
    clearTimeout(timer.current);
  }
  function play() {
    if (live.current) return stop();
    live.current = true;
    setPlaying(true);
    if (reducedMotion()) {
      let i = 0;
      const next = () => {
        if (!live.current) return;
        setScrub(spec.stops[i++]);
        if (i < spec.stops.length) timer.current = setTimeout(next, 2200);
        else stop();
      };
      return next();
    }
    const t0 = performance.now();
    const tick = (now: number) => {
      const at = Math.min(100, (now - t0) / 120);
      setScrub(at);
      if (at < 100 && live.current) raf.current = requestAnimationFrame(tick);
      else stop();
    };
    raf.current = requestAnimationFrame(tick);
  }
  // Effects never run during SSR, so the animation cleanup stays browser-only.
  useEffect(
    () => () => {
      live.current = false;
      cancelAnimationFrame(raf.current);
      clearTimeout(timer.current);
    },
    []
  );

  return (
    <Frame
      answers={spec.answers}
      narration={phase.caption}
      text={text}
      controls={
        <button type="button" className="wd-play" onClick={play}>
          {playing ? '■ Stop' : '▶ Play'}
        </button>
      }
      canvas={
        <svg viewBox="0 0 860 250" role="img" aria-label={plain(spec.answers)}>
          {spec.lanes.map((label, i) => (
            <Fragment key={label}>
              <rect x="150" y={laneY(i) - 22} width="690" height="44" rx="2" className="wd-lane" />
              <text x="140" y={laneY(i) + 4} className="wd-t-lane" textAnchor="end">
                {label}
              </text>
            </Fragment>
          ))}
          <line x1={X0} y1="214" x2={X1} y2="214" className="wd-axis" />
          {spec.stages.map((s) => (
            <Fragment key={s.name}>
              <line x1={xOf(s.at)} y1="22" x2={xOf(s.at)} y2="218" className="wd-tick" strokeDasharray="2 4" />
              <text x={xOf(s.at) + 6} y="234" className="wd-t-stage">
                {s.name}
              </text>
              <text x={xOf(s.at) + 6} y="247" className="wd-t-stagesub">
                {s.sub}
              </text>
            </Fragment>
          ))}
          <line x1={xOf(v)} y1="18" x2={xOf(v)} y2="218" className="wd-cursor" />
          {phase.ghostLane !== undefined ? (
            <g transform={`translate(${tokenX} ${laneY(phase.ghostLane)})`}>
              <rect x="-20" y="-11" width="40" height="22" rx="2" className="wd-f-surface wd-s-text wd-s-dash" />
              <text y="4" className="wd-t-col" textAnchor="middle">
                row
              </text>
            </g>
          ) : null}
          <g transform={`translate(${tokenX} ${tokenY})`}>
            <rect x="-20" y="-11" width="40" height="22" rx="2" className="wd-f-evidence" />
            <text y="4" className="wd-t-col wd-t-ink" textAnchor="middle">
              row
            </text>
          </g>
        </svg>
      }
      under={
        <>
          <div className="wd-tl">
            <label htmlFor={`${uid}-scrub`}>Time</label>
            <input
              id={`${uid}-scrub`}
              type="range"
              min="0"
              max="100"
              step="1"
              value={v}
              onChange={(e) => {
                stop();
                setScrub(Number(e.currentTarget.value));
              }}
              aria-valuetext={plain(phase.readouts[0].v)}
            />
          </div>
          <div className="wd-facts">
            {spec.readouts.map((k, i) => (
              <div key={k} className="wd-fact">
                <span className="wd-k">{k}</span>
                <span className="v" dangerouslySetInnerHTML={{ __html: phase.readouts[i].v }} />
                <span className="s">{phase.readouts[i].s}</span>
              </div>
            ))}
          </div>
        </>
      }
    />
  );
}
