/**
 * A Verifier's declared graph on `@xyflow/react`: inputs, steps with their
 * attached requirements and whole-Verifier requirements, with labelled
 * dependency arrows. The declaration is read-only: nothing
 * connects or deletes. Laid out from topology by dagre, with each arrow drawn
 * square along the channel dagre routed it through; selection, focus, zoom and
 * recorded state never move or resize a node. A reader may drag nodes and resize the
 * canvas for the current view only: neither is saved, and Reset or a new
 * layout puts every node back. A node card carries only its id, kind and
 * state: the Step Inspector below the graph shows the rest.
 */
import { createContext, useContext, useEffect, useMemo, useRef, useState, type KeyboardEvent, type PointerEvent, type ReactNode } from 'react';
import dagre from '@dagrejs/dagre';
import { applyNodeChanges, Background, BackgroundVariant, BaseEdge, EdgeLabelRenderer, getSmoothStepPath, Handle, MarkerType, Position, ReactFlow, type Edge, type EdgeProps, type Node, type NodeProps, type Viewport } from '@xyflow/react';
import '@xyflow/react/dist/base.css';
import type { NodeState } from 'wyrd-ai-ui/execution';
import type { DefinitionGraph, DefinitionInput, DefinitionRequirement, DefinitionStep } from 'wyrd-ai-ui/verifier';
import { Panel, StatusMark } from './parts';

/** What the owning graph shares with its nodes. */
interface GraphSelection {
  readonly selected: string;
  /** Recorded state by node key, when the graph shows an execution. */
  readonly states?: Readonly<Record<string, NodeState>>;
  select(key: string): void;
}
const Selection = createContext<GraphSelection>({ selected: '', select: () => {} });

/** The data of one graph node. `second` says the card has its state-and-badges line; layout sized it so. */
type GraphNodeData =
  | { readonly type: 'input'; readonly node: DefinitionInput; readonly second: boolean }
  | { readonly type: 'step'; readonly node: DefinitionStep; readonly second: boolean }
  | { readonly type: 'req'; readonly node: DefinitionRequirement; readonly second: boolean };

const cx = (...names: (string | false | undefined)[]) => names.filter(Boolean).join(' ');

/** One node: an input slot, a step with its attached requirements, or a whole-Verifier requirement. */
function VerifierGraphNode({ data: raw }: NodeProps) {
  const data = raw as unknown as GraphNodeData;
  const graph = useContext(Selection);
  const node = data.node;
  const on = graph.selected === node.key;
  const state = graph.states?.[node.key];
  const chips = data.type === 'step' ? data.node.chips : [];
  return (
    <div className={cx('gn', on && 'sel', state?.dim && 'dim', state?.wait && 'wait')}>
      {data.type !== 'input' && <Handle type="target" position={Position.Left} isConnectable={false} />}
      <button type="button" className="main" data-node={node.key} aria-pressed={on} title={`${node.id} · ${'statement' in node ? node.statement : node.detail}`} onClick={() => graph.select(node.key)}>
        <span className="row">
          {data.type === 'req' && (
            <span className="glyph" aria-hidden="true">
              ◇
            </span>
          )}
          <span className="id">{node.id}</span>
          <span className="kind">{node.kind}</span>
        </span>
        {data.second && (
          <span className="row" title={chips.join(' · ') || undefined}>
            {state ? (
              <span className="state" data-status={state.value}>
                <StatusMark value={state.value} label={state.word} />
              </span>
            ) : (
              graph.states && <span className="state none">○ not recorded</span>
            )}
            {state?.wait && <span className="chip warn">waiting</span>}
            {chips.map((chip) => (
              <span key={chip} className="chip">
                {chip.replace(/ items?$/, '')}
              </span>
            ))}
          </span>
        )}
      </button>
      {data.type === 'step' &&
        data.node.requirements.map((each) => {
          const judged = graph.states?.[each.key];
          return (
            <button
              key={each.key}
              type="button"
              className={cx('attached', graph.selected === each.key && 'sel')}
              data-node={each.key}
              aria-pressed={graph.selected === each.key}
              title={`${each.id} · ${each.kind}${judged ? ` · ${judged.word ?? judged.value}` : ''} · ${each.statement}`}
              onClick={() => graph.select(each.key)}
            >
              <span className="glyph" aria-hidden="true">
                ◇
              </span>
              <span className="id small">{each.id}</span>
              {/* Glyph only: the word is in the title and the inspector, and the row is too narrow for both. */}
              {judged && (
                <span className="state" data-status={judged.value}>
                  <StatusMark value={judged.value} label="" />
                </span>
              )}
            </button>
          );
        })}
      {data.type !== 'req' && <Handle type="source" position={Position.Right} isConnectable={false} />}
    </div>
  );
}

/** Node widths by type, and the corner radius of a routed edge. */
const WIDTH = { input: 172, step: 184, req: 208 } as const;
const RADIUS = 8;
/** Card geometry, matched by `.gn` in `verify.css`: the main button, and one attached requirement row below it. */
const MAIN = 56;
const ATTACHED = 26;

interface Point {
  readonly x: number;
  readonly y: number;
}

/** One positioned node. */
interface LaidNode {
  readonly key: string;
  readonly data: GraphNodeData;
  readonly x: number;
  readonly y: number;
  readonly width: number;
  readonly height: number;
}

/**
 * Lay a declared graph out once with dagre, left to right. Dagre orders each
 * column, places every node and routes every edge; the column itself is
 * declared, not dagre's to choose: inputs first, a step one right of its
 * furthest dependency, whole-Verifier requirements last. Each edge's `minlen`
 * is its column span, which holds every node to its column. `recorded` gives
 * every card its state line.
 */
function layout(graph: DefinitionGraph, recorded: boolean) {
  const first = graph.inputs.length ? 1 : 0;
  const steps = new Set(graph.steps.map((step) => step.key));
  const columnOf = new Map<string, number>(graph.inputs.map((input) => [input.key, 0]));
  const column = (key: string): number => {
    const known = columnOf.get(key);
    if (known !== undefined) return known;
    // Set before recursing, so a cycle (a declared graph has none) ends instead of looping.
    columnOf.set(key, first);
    const parents = graph.edges.filter((edge) => edge.target === key && steps.has(edge.source)).map((edge) => column(edge.source) + 1);
    const at = Math.max(first, ...parents);
    columnOf.set(key, at);
    return at;
  };
  const last = Math.max(first - 1, ...graph.steps.map((step) => column(step.key))) + 1;
  for (const each of graph.requirements) columnOf.set(each.key, last);

  const entries: GraphNodeData[] = [
    ...graph.inputs.map((node) => ({ type: 'input' as const, node, second: recorded })),
    ...graph.steps.map((node) => ({ type: 'step' as const, node, second: recorded || node.chips.length > 0 })),
    ...graph.requirements.map((node) => ({ type: 'req' as const, node, second: recorded })),
  ];
  const g = new dagre.graphlib.Graph({ multigraph: true });
  g.setGraph({ rankdir: 'LR', ranksep: 56, nodesep: 28, edgesep: 24, marginx: 16, marginy: 16 });
  for (const data of entries) g.setNode(data.node.key, { width: WIDTH[data.type], height: MAIN + (data.type === 'step' ? data.node.requirements.length * ATTACHED : 0) });
  const span = (source: string, target: string) => ({ minlen: Math.max(1, (columnOf.get(target) ?? 0) - (columnOf.get(source) ?? 0)) });
  // Named, so two edges between the same pair both survive.
  const edges = graph.edges.flatMap((edge, index) => {
    if (!g.hasNode(edge.source) || !g.hasNode(edge.target)) return [];
    const id = `${index}:${edge.source}->${edge.target}`;
    g.setEdge(edge.source, edge.target, span(edge.source, edge.target), id);
    return [{ id, edge }];
  });
  // A requirement that reads nothing has no edge to hold it in the last column: an undrawn one from the deepest step does.
  const anchor = (graph.steps.find((step) => column(step.key) === last - 1) ?? graph.inputs[0])?.key;
  for (const each of graph.requirements) if (anchor && !edges.some(({ edge }) => edge.target === each.key)) g.setEdge(anchor, each.key, span(anchor, each.key), 'pin');
  dagre.layout(g);

  const nodes: LaidNode[] = [];
  /** Keyboard targets: each button's centre, and the node card (`owner`) it sits on. */
  const targets: { key: string; owner: string; x: number; y: number }[] = [];
  for (const data of entries) {
    const key = data.node.key;
    const at: Point & { width: number; height: number } = g.node(key);
    // Dagre places centres; React Flow places top-left corners. Whole pixels keep borders and edges crisp.
    const x = Math.round(at.x - at.width / 2);
    const y = Math.round(at.y - at.height / 2);
    nodes.push({ key, data, x, y, width: at.width, height: at.height });
    targets.push({ key, owner: key, x: x + at.width / 2, y: y + MAIN / 2 });
    if (data.type === 'step') data.node.requirements.forEach((each, index) => targets.push({ key: each.key, owner: key, x: x + at.width / 2, y: y + MAIN + (index + 0.5) * ATTACHED }));
  }
  const size = g.graph();
  return {
    width: nodes.length ? size.width : 0,
    height: nodes.length ? size.height : 0,
    nodes,
    targets,
    edges: edges.map(({ id, edge }) => ({ id, edge, points: g.edge(edge.source, edge.target, id).points as readonly Point[] })),
  };
}

/** What a drawn edge carries: dagre's route, whether an end has been dragged off it, and the label to show now. */
type GraphEdgeData = { readonly points: readonly Point[]; readonly dragged: boolean; readonly hot: boolean; readonly label?: string };

const length = (a: Point, b: Point) => Math.abs(b.x - a.x) + Math.abs(b.y - a.y);

/**
 * The corners of an edge routed through dagre's channels. Dagre puts a
 * waypoint in every gap between columns and one in every column the edge
 * skips, alternately, so `inner` starts and ends in a gap: the edge runs level
 * through each skipped column at the height dagre reserved for it there, and
 * steps to the next height in the gap between.
 */
function channel(source: Point, target: Point, inner: readonly Point[]): Point[] {
  const corners = [source];
  let y = source.y;
  for (let i = 0; i < inner.length; i += 2) {
    const x = Math.round(inner[i].x);
    const next = i + 1 < inner.length ? Math.round(inner[i + 1].y) : target.y;
    if (next !== y) corners.push({ x, y }, { x, y: next });
    y = next;
  }
  corners.push(target);
  return corners;
}

/** An SVG path through right-angled `corners`, each rounded by `RADIUS` or half its shorter side. */
function rounded(corners: readonly Point[]): string {
  const toward = (from: Point, to: Point, by: number) => {
    const ratio = by / (length(from, to) || 1);
    return `${from.x + (to.x - from.x) * ratio},${from.y + (to.y - from.y) * ratio}`;
  };
  let path = `M${corners[0].x},${corners[0].y}`;
  for (let i = 1; i < corners.length - 1; i++) {
    const [before, corner, after] = [corners[i - 1], corners[i], corners[i + 1]];
    const radius = Math.min(RADIUS, length(before, corner) / 2, length(corner, after) / 2);
    path += ` L${toward(corner, before, radius)} Q${corner.x},${corner.y} ${toward(corner, after, radius)}`;
  }
  const end = corners[corners.length - 1];
  return `${path} L${end.x},${end.y}`;
}

/** The middle of the longest side of `corners`: where a label is furthest from a node. */
function middle(corners: readonly Point[]): Point {
  let best = 0;
  for (let i = 1; i < corners.length - 1; i++) if (length(corners[i], corners[i + 1]) > length(corners[best], corners[best + 1])) best = i;
  return { x: (corners[best].x + corners[best + 1].x) / 2, y: (corners[best].y + corners[best + 1].y) / 2 };
}

/** One dependency arrow: along dagre's route while both ends sit where layout put them, a plain step path once either is dragged. */
function VerifierGraphEdge({ sourceX, sourceY, sourcePosition, targetX, targetY, targetPosition, markerEnd, style, data }: EdgeProps<Edge<GraphEdgeData>>) {
  const inner = data?.points.slice(1, -1) ?? [];
  let path: string;
  let at: Point;
  if (data && !data.dragged && inner.length % 2 === 1) {
    const corners = channel({ x: sourceX, y: sourceY }, { x: targetX, y: targetY }, inner);
    path = rounded(corners);
    at = middle(corners);
  } else {
    const [step, x, y] = getSmoothStepPath({ sourceX, sourceY, sourcePosition, targetX, targetY, targetPosition, borderRadius: RADIUS });
    path = step;
    at = { x, y };
  }
  return (
    <>
      <BaseEdge path={path} markerEnd={markerEnd} style={style} />
      {data?.label && (
        <EdgeLabelRenderer>
          <div className={cx('edge-label', data.hot && 'hot')} style={{ transform: `translate(-50%, -50%) translate(${at.x}px, ${at.y}px)` }}>
            {data.label}
          </div>
        </EdgeLabelRenderer>
      )}
    </>
  );
}

const nodeTypes = { definition: VerifierGraphNode };
const edgeTypes = { dagre: VerifierGraphEdge };
const fixed = { connectable: false, selectable: false, deletable: false, focusable: false };
const PAD = 24;
/** The canvas height a reader may drag to, and one arrow-key step on the grip. */
const MIN_HEIGHT = 180;
const MAX_HEIGHT = 760;
const HEIGHT_STEP = 24;
const MIN = 0.45;
const MAX = 1.6;
const ARROWS: Record<string, readonly [number, number]> = { ArrowRight: [1, 0], ArrowLeft: [-1, 0], ArrowDown: [0, 1], ArrowUp: [0, -1] };

interface VerifierGraphProps {
  /** The declared graph. Re-key this component to draw another one. */
  graph: DefinitionGraph;
  /** The selected node key (`input:`, `step:` or `req:` plus the id); empty for none. */
  selected?: string;
  /** Recorded state by node key, for an execution; absent, the graph is a definition only. */
  states?: Readonly<Record<string, NodeState>>;
  onSelect: (key: string) => void;
  /** Controls the owner adds to the panel head, before the zoom group. */
  tools?: ReactNode;
}

export function VerifierGraph({ graph, selected = '', states, onSelect, tools }: VerifierGraphProps) {
  const recorded = !!states;
  // Laid out from topology only: selection and recorded values never re-flow it.
  const base = useMemo(() => {
    const laid = layout(graph, recorded);
    // Sizes and handle positions are known from layout, so edges draw before (and without) DOM measurement.
    const handles = (width: number, height: number) => [
      { type: 'target' as const, position: Position.Left, x: 0, y: height / 2, width: 1, height: 1 },
      { type: 'source' as const, position: Position.Right, x: width, y: height / 2, width: 1, height: 1 },
    ];
    const nodes: Node[] = laid.nodes.map((node) => ({
      id: node.key,
      type: 'definition',
      data: node.data as unknown as Record<string, unknown>,
      position: { x: node.x, y: node.y },
      width: node.width,
      height: node.height,
      measured: { width: node.width, height: node.height },
      handles: handles(node.width, node.height),
      ...fixed,
    }));
    return { laid, nodes };
  }, [graph, recorded]);
  const laid = base.laid;

  // Node positions are the reader's to drag; a new layout puts every node back.
  const [nodes, setNodes] = useState(base.nodes);
  const [drawn, setDrawn] = useState(base);
  if (drawn !== base) {
    setDrawn(base);
    setNodes(base.nodes);
  }
  /** How far the reader has dragged each node from its laid-out position. `applyNodeChanges` keeps node order. */
  const offsets = useMemo(() => {
    const moved = new Map<string, { x: number; y: number }>();
    nodes.forEach((node, index) => {
      const home = base.nodes[index]?.position;
      if (home && (node.position.x !== home.x || node.position.y !== home.y)) moved.set(node.id, { x: node.position.x - home.x, y: node.position.y - home.y });
    });
    return moved;
  }, [nodes, base]);
  const [hovered, setHovered] = useState('');

  // Edges follow selection: one touching the selected node, or the step an attached requirement sits on, is drawn hot.
  const edges = useMemo<Edge<GraphEdgeData>[]>(() => {
    const owner = graph.steps.find((step) => step.requirements.some((each) => each.key === selected))?.key ?? selected;
    return laid.edges.map(({ id, edge, points }) => {
      const hot = owner === edge.source || owner === edge.target;
      /** An edge from an input not provided yet is dashed, as is the node it leaves. */
      const awaited = edge.source.startsWith('input:') && !!states?.[edge.source]?.wait;
      return {
        id,
        source: edge.source,
        target: edge.target,
        type: 'dagre',
        // A resting label would crowd its neighbours: only a hot or hovered edge shows its own.
        data: { points, dragged: offsets.has(edge.source) || offsets.has(edge.target), hot, label: hot || hovered === id ? edge.label : undefined },
        markerEnd: { type: MarkerType.ArrowClosed, width: 16, height: 16, color: hot ? 'var(--declare)' : 'var(--xy-edge-stroke)' },
        className: cx(hot && 'hot', awaited && 'awaited'),
        selectable: false,
        deletable: false,
        focusable: false,
      };
    });
  }, [graph, laid, selected, states, hovered, offsets]);

  const [viewport, setViewport] = useState<Viewport>({ x: PAD, y: 12, zoom: 1 });
  const host = useRef<HTMLDivElement>(null);
  /** The canvas width; zero until the host is measured. */
  const [hostWidth, setHostWidth] = useState(0);
  /** The height the reader dragged the canvas to; absent, the height follows the layout. */
  const [resized, setResized] = useState<number>();
  const fitWidth = Math.max(MIN, Math.min(1, (hostWidth - 2 * PAD) / Math.max(laid.width, 1)));
  const height = hostWidth ? (resized ?? Math.round(Math.min(540, Math.max(200, laid.height * fitWidth + 36)))) : 0;

  /** Fit: every node where it now sits, at up to 100%, centred across the canvas and, at a resized height, down it. */
  const fit = (): Viewport => {
    if (!nodes.length) return { x: PAD, y: 16, zoom: 1 };
    const left = Math.min(...nodes.map((node) => node.position.x));
    const top = Math.min(...nodes.map((node) => node.position.y));
    const wide = Math.max(1, Math.max(...nodes.map((node) => node.position.x + (node.width ?? 0))) - left);
    const tall = Math.max(1, Math.max(...nodes.map((node) => node.position.y + (node.height ?? 0))) - top);
    const zoom = Math.max(MIN, Math.min(1, (hostWidth - 2 * PAD) / wide, resized ? (resized - 36) / tall : 1));
    const x = Math.max(PAD, Math.round((hostWidth - wide * zoom) / 2)) - left * zoom;
    const y = (resized ? Math.max(16, Math.round((resized - tall * zoom) / 2)) : 16) - top * zoom;
    return { x, y, zoom };
  };
  /** Zoom around the centre of the canvas. */
  function zoomTo(zoom: number) {
    const next = Math.min(MAX, Math.max(MIN, zoom));
    const cx = hostWidth / 2;
    const cy = height / 2;
    setViewport((now) => ({ x: cx - ((cx - now.x) / now.zoom) * next, y: cy - ((cy - now.y) / now.zoom) * next, zoom: next }));
  }

  // Measure the canvas on mount and whenever its width changes (e.g. window resize or Side-by-side toggle).
  useEffect(() => {
    const el = host.current;
    setHostWidth(el?.clientWidth || laid.width + 2 * PAD);
    if (!el || typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver(() => {
      if (el.clientWidth) setHostWidth(el.clientWidth);
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, [laid]);
  // Fit again for a new width or a new layout, never for a drag, a zoom or a height the reader chose.
  useEffect(() => {
    if (hostWidth) setViewport(fit());
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hostWidth, base]);

  const clampHeight = (value: number) => Math.round(Math.min(MAX_HEIGHT, Math.max(MIN_HEIGHT, value)));
  /** Drag the grip: the canvas's bottom edge follows the pointer. */
  function onGripMove(event: PointerEvent<HTMLDivElement>) {
    const el = host.current;
    if (el && event.currentTarget.hasPointerCapture(event.pointerId)) setResized(clampHeight(event.clientY - el.getBoundingClientRect().top));
  }
  function onGripKeyDown(event: KeyboardEvent<HTMLDivElement>) {
    const step = event.key === 'ArrowDown' ? HEIGHT_STEP : event.key === 'ArrowUp' ? -HEIGHT_STEP : 0;
    if (!step) return;
    event.preventDefault();
    setResized(clampHeight(height + step));
  }

  /** Pan just far enough to bring a graph point inside the canvas. */
  function reveal(point: { x: number; y: number }) {
    const margin = 48;
    const pan = (at: number, size: number) => (at < margin ? margin - at : at > size - margin ? size - margin - at : 0);
    const dx = pan(point.x * viewport.zoom + viewport.x, hostWidth);
    const dy = pan(point.y * viewport.zoom + viewport.y, height);
    if (dx || dy) setViewport({ ...viewport, x: viewport.x + dx, y: viewport.y + dy });
  }

  // Arrow keys move between node buttons by where they now sit; moving selects, like a listbox.
  function onKeyDown(event: KeyboardEvent<HTMLDivElement>) {
    const step = ARROWS[event.key];
    const targets = laid.targets.map((target) => {
      const moved = offsets.get(target.owner);
      return moved ? { ...target, x: target.x + moved.x, y: target.y + moved.y } : target;
    });
    const from = targets.find((target) => target.key === (event.target as Element).closest?.('[data-node]')?.getAttribute('data-node'));
    if (!step || !from) return;
    event.preventDefault();
    let best: (typeof targets)[number] | undefined;
    let bestScore = Infinity;
    for (const target of targets) {
      const along = (target.x - from.x) * step[0] + (target.y - from.y) * step[1];
      const across = Math.abs((target.x - from.x) * step[1] + (target.y - from.y) * step[0]);
      if (along > 4 && along + across * 2 < bestScore) [best, bestScore] = [target, along + across * 2];
    }
    if (!best) return;
    onSelect(best.key);
    reveal(best);
    host.current?.querySelector<HTMLElement>(`[data-node="${CSS.escape(best.key)}"]`)?.focus({ preventScroll: true });
  }

  const selection = useMemo<GraphSelection>(() => ({ selected, states, select: onSelect }), [selected, states, onSelect]);

  return (
    <Panel
      title="Graph"
      note={states ? 'Declared dependencies, marked with recorded state.' : 'Declared dependencies. No execution state is shown.'}
      tools={
        <>
          {tools}
          <span className="zoom" role="group" aria-label="Zoom">
          <span className="value" data-zoom>
            {Math.round(viewport.zoom * 100)}%
          </span>
          <button type="button" aria-label="Zoom out" disabled={viewport.zoom <= MIN} onClick={() => zoomTo(viewport.zoom / 1.2)}>
            −
          </button>
          <button type="button" aria-label="Zoom in" disabled={viewport.zoom >= MAX} onClick={() => zoomTo(viewport.zoom * 1.2)}>
            +
          </button>
          <button type="button" onClick={() => setViewport(fit())}>
            Fit
          </button>
          <button type="button" onClick={() => zoomTo(1)}>
            100%
          </button>
          {offsets.size > 0 && (
            <button type="button" className="reset" title="Put every node back where the layout placed it" onClick={() => setNodes(base.nodes)}>
              Reset
            </button>
          )}
          </span>
        </>
      }
    >
      <div className="graph flush" style={{ height }} ref={host} data-graph-width={Math.round(laid.width)} onKeyDown={onKeyDown}>
        {height > 0 && (
          <Selection.Provider value={selection}>
            <ReactFlow
              nodes={nodes}
              edges={edges}
              viewport={viewport}
              onViewportChange={setViewport}
              nodeTypes={nodeTypes}
              edgeTypes={edgeTypes}
              minZoom={MIN}
              maxZoom={MAX}
              onNodesChange={(changes) => setNodes((now) => applyNodeChanges(changes, now))}
              onEdgeMouseEnter={(_, edge) => setHovered(edge.id)}
              onEdgeMouseLeave={() => setHovered('')}
              nodesDraggable={true}
              nodeDragThreshold={4}
              nodesConnectable={false}
              elementsSelectable={false}
              nodesFocusable={false}
              edgesFocusable={false}
              deleteKeyCode={null}
              selectionKeyCode={null}
              multiSelectionKeyCode={null}
              selectionOnDrag={false}
              zoomOnDoubleClick={false}
              zoomOnScroll={false}
              panOnScroll={false}
              preventScrolling={false}
              onPaneClick={() => onSelect('')}
              proOptions={{ hideAttribution: true }}
            >
              <Background variant={BackgroundVariant.Dots} gap={18} size={1} color="var(--border)" />
            </ReactFlow>
          </Selection.Provider>
        )}
        <div
          className="grip"
          role="separator"
          aria-orientation="horizontal"
          aria-label="Resize graph height"
          aria-valuemin={MIN_HEIGHT}
          aria-valuemax={MAX_HEIGHT}
          aria-valuenow={height}
          tabIndex={0}
          title="Drag to resize · double-click for automatic height"
          onPointerDown={(event) => event.currentTarget.setPointerCapture(event.pointerId)}
          onPointerMove={onGripMove}
          onDoubleClick={() => setResized(undefined)}
          onKeyDown={onGripKeyDown}
        />
      </div>
    </Panel>
  );
}
