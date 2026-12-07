// Nodes-and-edges diagram from a named spec in @/lib/diagrams: component maps,
// state machines, table joins, and pod topologies. It server-renders the full
// static drawing; steps, scenarios, facets, and click-for-detail add focus and
// moving packets in the browser, and motion stops under reduced motion.
import { Fragment, useEffect, useId, useRef, useState } from 'react';
import { diagram } from '@/lib/diagrams';
import { pathD, plain, pointAt, reducedMotion } from '@/lib/diagrams/geometry';
import type { DiagramEdge, DiagramNode, Row } from '@/lib/diagrams/types';
import { Frame } from './diagram/Frame';
import { Markers } from './diagram/Markers';
import { NodeShape } from './diagram/NodeShape';

const kw = (sql: string) =>
  sql
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/\b(SELECT|FROM|JOIN|ON|WHERE|AND|AS|UNION ALL)\b/g, '<span class="kw">$1</span>');
const markerKind = (k: string) => (k === 'best' ? 'data' : k);
const classes = (...names: (string | false | null | undefined)[]) => names.filter(Boolean).join(' ') || undefined;

export function WyrdDiagram({ name }: { name: string }) {
  const spec = diagram(name, 'diagram');
  const uid = useId();

  const [viewIdx, setViewIdx] = useState(0);
  const [step, setStep] = useState<number | null>(null);
  const [facet, setFacet] = useState<string | null>(null);
  const [sel, setSel] = useState<string | null>(null);
  const [scenarioName, setScenarioName] = useState<string | null>(null);
  const [say, setSay] = useState<string | null>(null);
  const [trail, setTrail] = useState<{ nodes: string[]; edges: string[] } | null>(null);
  const [playing, setPlaying] = useState(false);
  const [loop, setLoop] = useState<DiagramEdge[]>([]);
  const [shot, setShot] = useState<{ e: DiagramEdge; f: number } | null>(null);
  const [clock, setClock] = useState(0);

  const view = spec.views[viewIdx];
  const byId = new Map(view.nodes.map((n) => [n.id, n]));
  const edgeById = new Map(view.edges.map((e) => [e.id, e]));
  const hasDetail = !!spec.facets || view.nodes.some((n) => n.detail) || !!spec.steps?.some((s) => s.sql || s.note);
  const stepDetail = step !== null && spec.steps ? spec.steps[step] : null;
  const focus = trail ?? (stepDetail ? { nodes: stepDetail.nodes, edges: stepDetail.edges } : null);
  const activeFacet = facet ? spec.facets?.find((f) => f.id === facet) : undefined;

  const narration = say ?? stepDetail?.caption ?? activeFacet?.caption ?? view.rest;
  const selRows: Row[] | null = sel ? (byId.get(sel)?.detail ?? null) : null;
  const facetRows = activeFacet?.rows ?? null;
  const rows = facetRows ?? selRows;

  const text = [
    ...spec.views.map((v) => v.rest),
    ...(spec.steps ?? []).map((s) => `<b>${s.label}.</b> ${s.caption}`),
    ...(spec.facets ?? []).map((f) => f.caption),
    ...spec.views.flatMap((v) =>
      v.nodes.flatMap((n) => (n.detail ? [`<b>${n.title}.</b> ${n.detail[n.detail.length - 1][1]}`] : []))
    )
  ];

  // Packets: one per looping edge, staggered, plus the one-shot scenario hop.
  const packets: { x: number; y: number; kind: string; big?: boolean }[] = loop.map((e, i) => {
    const [x, y] = pointAt(e.pts, (clock / 1700 + i * 0.13) % 1);
    return { x, y, kind: e.kind };
  });
  if (shot) {
    const [x, y] = pointAt(shot.e.pts, shot.f);
    packets.push({ x, y, kind: shot.e.kind, big: true });
  }

  useEffect(() => {
    if (loop.length === 0) return;
    const t0 = performance.now();
    let raf = requestAnimationFrame(function tick(now: number) {
      setClock(now - t0);
      raf = requestAnimationFrame(tick);
    });
    return () => cancelAnimationFrame(raf);
  }, [loop]);

  // The play loops outlive the render that started them, so their run counter
  // and timer live in refs.
  const run = useRef(0);
  const timer = useRef<ReturnType<typeof setTimeout>>(undefined);
  const wait = (ms: number) => new Promise<void>((r) => (timer.current = setTimeout(r, ms)));
  function hop(e: DiagramEdge, ms: number): Promise<void> {
    if (reducedMotion()) return Promise.resolve();
    return new Promise((done) => {
      const t0 = performance.now();
      const tick = (now: number) => {
        const f = Math.min(1, (now - t0) / ms);
        setShot({ e, f });
        if (f < 1) requestAnimationFrame(tick);
        else {
          setShot(null);
          done();
        }
      };
      requestAnimationFrame(tick);
    });
  }

  function reset() {
    run.current++;
    clearTimeout(timer.current);
    setPlaying(false);
    setStep(null);
    setFacet(null);
    setSel(null);
    setScenarioName(null);
    setSay(null);
    setTrail(null);
    setLoop([]);
    setShot(null);
  }
  function showStep(i: number) {
    const s = spec.steps![i];
    setStep(i);
    setSay(null);
    setTrail(null);
    setLoop(reducedMotion() ? [] : s.edges.flatMap((id) => edgeById.get(id) ?? []));
  }
  function pickStep(i: number) {
    reset();
    showStep(i);
  }
  async function playSteps() {
    if (playing) return reset();
    reset();
    setPlaying(true);
    const my = run.current;
    for (let i = 0; run.current === my; i = (i + 1) % spec.steps!.length) {
      showStep(i);
      await wait(3600);
    }
  }
  function pickFacet(id: string) {
    const next = facet === id ? null : id;
    reset();
    setFacet(next);
  }
  async function playFacets() {
    if (playing) return reset();
    reset();
    setPlaying(true);
    const my = run.current;
    for (let i = 0; run.current === my; i = (i + 1) % spec.facets!.length) {
      setFacet(spec.facets![i].id);
      await wait(3800);
    }
  }
  async function playScenario(scenario: string) {
    reset();
    const sc = spec.scenarios!.find((s) => s.name === scenario)!;
    setScenarioName(scenario);
    const my = run.current;
    const nodes: string[] = [];
    const edges: string[] = [];
    for (let i = 0; i < sc.path.length; i++) {
      if (run.current !== my) return;
      nodes.push(sc.path[i]);
      setTrail({ nodes: [...nodes], edges: [...edges] });
      setSel(sc.path[i]);
      setSay(sc.say[i]);
      await wait(reducedMotion() ? 900 : 1100);
      if (run.current !== my) return;
      if (i < sc.path.length - 1) {
        const e = view.edges.find((x) => x.from === sc.path[i] && x.to === sc.path[i + 1]);
        if (e) {
          edges.push(e.id);
          setTrail({ nodes: [...nodes], edges: [...edges] });
          await hop(e, 650);
        }
      }
    }
  }
  function selectNode(n: DiagramNode) {
    if (!n.detail) return;
    run.current++;
    setScenarioName(null);
    setSay(null);
    setTrail(null);
    setSel(n.id);
  }
  function setView(i: number) {
    reset();
    setViewIdx(i);
  }
  useEffect(
    () => () => {
      run.current++;
      clearTimeout(timer.current);
    },
    []
  );

  // Facet focus: a tagged node lights up when it carries the facet, dims when it
  // does not; a chip shares its pod's dimming.
  function facetClass(n: DiagramNode): string {
    if (!facet || !n.tags) return '';
    if (n.kind === 'chip') {
      const parentDim = n.parent && !byId.get(n.parent)?.tags?.includes(facet);
      return (n.tags.includes(facet) ? ' hl' : '') + (parentDim ? ' dim' : '');
    }
    return n.tags.includes(facet) ? ' hl' : ' dim';
  }

  const playLabel = playing ? '■ Stop' : '▶ Play';

  return (
    <Frame
      answers={spec.answers}
      narration={narration}
      narrLabel={spec.narrLabel}
      text={text}
      controls={
        <>
          {spec.views.length > 1
            ? spec.views.map((v, i) => (
                <button key={v.label} type="button" aria-pressed={viewIdx === i} onClick={() => setView(i)}>
                  {v.label}
                </button>
              ))
            : null}
          {spec.steps ? (
            <>
              <button type="button" aria-pressed={step === null && !playing} onClick={reset}>
                All
              </button>
              {spec.steps.map((s, i) => (
                <button key={s.label} type="button" aria-pressed={step === i} onClick={() => pickStep(i)}>
                  {s.label}
                </button>
              ))}
              <button type="button" className="wd-play" onClick={playSteps}>
                {playLabel}
              </button>
            </>
          ) : null}
          {spec.facets ? (
            <>
              {spec.facets.map((f) => (
                <button key={f.id} type="button" aria-pressed={facet === f.id} onClick={() => pickFacet(f.id)}>
                  {f.label}
                </button>
              ))}
              <button type="button" className="wd-play" onClick={playFacets}>
                {playLabel}
              </button>
            </>
          ) : null}
          {spec.scenarios ? (
            <>
              {spec.scenarios.map((sc) => (
                <button key={sc.name} type="button" aria-pressed={scenarioName === sc.name} onClick={() => playScenario(sc.name)}>
                  {`▶ ${sc.name}`}
                </button>
              ))}
              <button type="button" onClick={reset}>
                Reset
              </button>
            </>
          ) : null}
        </>
      }
      canvas={
        <svg
          viewBox={`0 0 ${view.size[0]} ${view.size[1]}`}
          role="img"
          aria-label={plain(spec.answers)}
          className={classes(focus && 'wd-focus', facet && 'wd-facet')}
        >
          <Markers id={uid} />
          {(view.groups ?? []).map((g) => (
            <Fragment key={g.label}>
              <rect x={g.x} y={g.y} width={g.w} height={g.h} rx="2" className="wd-group" />
              <text x={g.x + 10} y={g.y + 16} className="wd-t-group">
                {g.label}
              </text>
            </Fragment>
          ))}
          {(view.links ?? []).map((l) => (
            <Fragment key={l.d}>
              <path d={l.d} className="wd-peer" />
              {l.labels.map((t) => (
                <text key={t.text} x={t.x} y={t.y} className="wd-t-label" textAnchor={t.anchor ?? 'middle'}>
                  {t.text}
                </text>
              ))}
            </Fragment>
          ))}
          {view.edges.map((e) => {
            const stepFor = spec.steps?.findIndex((s) => s.edgeFor === e.id) ?? -1;
            return (
              <g key={e.id} className={classes('wd-e', `wd-k-${e.kind}`, focus?.edges.includes(e.id) && 'on')}>
                <path d={pathD(e.pts)} className="wd-line" markerEnd={`url(#${uid}-${markerKind(e.kind)})`} />
                {e.label ? (
                  <text x={e.lx} y={e.ly} className="wd-t-label" textAnchor={e.anchor ?? 'middle'}>
                    {e.label}
                  </text>
                ) : null}
                {stepFor >= 0 ? <path d={pathD(e.pts)} className="wd-hit" onClick={() => pickStep(stepFor)} /> : null}
              </g>
            );
          })}
          {view.nodes.map((n) =>
            n.kind === 'pod' || n.kind === 'chip' ? (
              <g key={n.id} className={`wd-${n.kind}${n.off ? ' off' : ''}${facetClass(n)}`}>
                <NodeShape node={n} />
              </g>
            ) : n.detail ? (
              <g
                key={n.id}
                className={classes('wd-n clickable', focus?.nodes.includes(n.id) && 'on', sel === n.id && 'sel')}
                role="button"
                tabIndex={0}
                aria-label={n.title}
                onClick={() => selectNode(n)}
                onKeyDown={(ev) => {
                  if (ev.key === 'Enter' || ev.key === ' ') {
                    ev.preventDefault();
                    selectNode(n);
                  }
                }}
              >
                <NodeShape node={n} />
              </g>
            ) : (
              <g key={n.id} className={classes('wd-n', focus?.nodes.includes(n.id) && 'on')}>
                <NodeShape node={n} />
              </g>
            )
          )}
          {(view.texts ?? []).map((t, i) => (
            <text key={i} x={t.x} y={t.y} className={`wd-t-${t.cls ?? 'label'}`} textAnchor={t.anchor ?? 'middle'}>
              {t.text}
            </text>
          ))}
          {packets.map((p, i) => (
            <rect
              key={i}
              x={p.x - (p.big ? 4.5 : 4)}
              y={p.y - (p.big ? 4.5 : 4)}
              width={p.big ? 9 : 8}
              height={p.big ? 9 : 8}
              rx="1"
              className={p.kind === 'control' ? 'wd-pk-control' : 'wd-pk-data'}
            />
          ))}
        </svg>
      }
      after={
        hasDetail ? (
          <div className="wd-detail">
            {rows ? (
              rows.map(([k, v]) => (
                <div key={k} className="wd-row">
                  <span>{k}</span>
                  <span dangerouslySetInnerHTML={{ __html: v }} />
                </div>
              ))
            ) : stepDetail?.sql ? (
              <pre className="wd-sql" dangerouslySetInnerHTML={{ __html: kw(stepDetail.sql) }} />
            ) : stepDetail?.note ? (
              <p className="wd-note" dangerouslySetInnerHTML={{ __html: stepDetail.note }} />
            ) : (
              <div className="wd-row">
                <span>Select</span>
                <span>{spec.detailHint}</span>
              </div>
            )}
          </div>
        ) : null
      }
    />
  );
}
