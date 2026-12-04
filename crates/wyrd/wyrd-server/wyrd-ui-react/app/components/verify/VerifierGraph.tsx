/**
 * React port of `VerifierGraph.svelte`, `VerifierGraphNode.svelte` and
 * `VerifierGraphEdge.svelte` on `@xyflow/react`.
 *
 * A Verifier's declared graph: inputs, steps with their attached requirements
 * and whole-Verifier requirements, under stage headings, with labelled
 * dependency arrows. Read-only: nothing drags, connects or deletes. Laid out
 * once from topology by the shared `layoutDefinition`; selection, focus, zoom
 * and recorded state never move or resize a node.
 */
import { createContext, useContext, useEffect, useMemo, useRef, useState, type KeyboardEvent } from 'react';
import { Handle, Position, ReactFlow, type Edge, type EdgeProps, type Node, type NodeProps, type Viewport } from '@xyflow/react';
import '@xyflow/react/dist/base.css';
import type { NodeState } from 'wyrd-ai-ui/execution';
import type { DefinitionGraph, DefinitionInput, DefinitionRequirement, DefinitionStep } from 'wyrd-ai-ui/verifier';
import { HEAD, STATE_ROOM, layoutDefinition, needsText, type LaidEdge } from 'wyrd-ai-ui/verifier-layout';
import { Panel, StatusMark } from './parts';

/** What the owning graph shares with its nodes and edges. */
interface GraphSelection {
  readonly selected: string;
  /** Recorded state by node key, when the graph shows an execution. */
  readonly states?: Readonly<Record<string, NodeState>>;
  select(key: string): void;
}
const Selection = createContext<GraphSelection>({ selected: '', select: () => {} });

/** The data of one graph node. */
type GraphNodeData =
  | { readonly type: 'stage'; readonly text: string }
  | { readonly type: 'input'; readonly node: DefinitionInput }
  | { readonly type: 'step'; readonly node: DefinitionStep; readonly needs: string }
  | { readonly type: 'req'; readonly node: DefinitionRequirement };

function Recorded({ state }: { state: NodeState | undefined }) {
  if (!state) return null;
  return (
    <span className="state" data-status={state.value}>
      <StatusMark value={state.value} label={state.word} />
    </span>
  );
}

const cx = (...names: (string | false | undefined)[]) => names.filter(Boolean).join(' ');

/** One node: a stage heading, an input slot, a step with its attached requirements, or a whole-Verifier requirement. */
function VerifierGraphNode({ data: raw }: NodeProps) {
  const data = raw as unknown as GraphNodeData;
  const graph = useContext(Selection);
  if (data.type === 'stage') {
    return (
      <div className="stage" data-stage={data.text}>
        {data.text}
      </div>
    );
  }
  const node = data.node;
  const on = graph.selected === node.key;
  const state = graph.states?.[node.key];
  return (
    <div className={cx('gn', on && 'sel', state?.dim && 'dim', state?.wait && 'wait')}>
      {data.type !== 'input' && <Handle type="target" position={Position.Left} isConnectable={false} />}
      <button type="button" className="main" data-node={node.key} aria-pressed={on} title={'statement' in node ? node.statement : node.detail} onClick={() => graph.select(node.key)}>
        <span className="row">
          {data.type === 'req' && (
            <span className="glyph" aria-hidden="true">
              ◇
            </span>
          )}
          <span className="id">{node.id}</span>
          {data.type === 'req' && <Recorded state={state} />}
          <span className="kind">{node.kind}</span>
        </span>
        {data.type === 'step' ? (
          <>
            {state ? (
              <span className="row">
                <Recorded state={state} />
              </span>
            ) : (
              <span className="sub mono needs" title={data.needs}>
                {data.needs}
              </span>
            )}
            <span className="sub mono">{data.node.detail}</span>
            {data.node.chips.length > 0 && (
              <span className="row">
                {data.node.chips.map((chip) => (
                  <span key={chip} className="chip">
                    {chip}
                  </span>
                ))}
              </span>
            )}
          </>
        ) : data.type === 'input' && state?.wait ? (
          <span className="sub warn">not provided yet</span>
        ) : (
          <span className="sub">{data.type === 'req' ? data.node.statement : data.node.detail}</span>
        )}
      </button>
      {data.type === 'step' &&
        data.node.requirements.map((each) => (
          <button
            key={each.key}
            type="button"
            className={cx('attached', graph.selected === each.key && 'sel')}
            data-node={each.key}
            aria-pressed={graph.selected === each.key}
            title={each.statement}
            onClick={() => graph.select(each.key)}
          >
            <span className="glyph" aria-hidden="true">
              ◇
            </span>
            <span className="id small">{each.id}</span>
            <Recorded state={graph.states?.[each.key]} />
            <span className="kind">{each.kind}</span>
          </button>
        ))}
      {data.type !== 'req' && <Handle type="source" position={Position.Right} isConnectable={false} />}
    </div>
  );
}

const R = 5;
const A = 8;
const W = 4;

/** One declared dependency along the orthogonal route the layout computed: rounded corners, the arrowhead's tip on the target's boundary. */
function VerifierGraphEdge({ source, target, data: route }: EdgeProps) {
  const data = route as unknown as LaidEdge;
  const graph = useContext(Selection);
  const drawn = useMemo(() => {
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
      head: `M${x2},${y2} L${x2 - ux * A - uy * W},${y2 - uy * A + ux * W} L${x2 - ux * A + uy * W},${y2 - uy * A - ux * W} Z`,
    };
  }, [data]);
  const hot = graph.selected === source || graph.selected === target;
  /** An edge from an input not provided yet is dashed, as is the node it leaves. */
  const awaited = source.startsWith('input:') && !!graph.states?.[source]?.wait;
  return (
    <g className={cx('dep', hot && 'hot', awaited && 'awaited')} data-edge={data.id}>
      <path className="line" d={drawn.line} />
      <path className="arrow" d={drawn.head} />
      {data.labelAt && (
        <text x={data.labelAt.x} y={data.labelAt.y} textAnchor={data.labelAt.anchor} dominantBaseline="middle">
          {data.label}
        </text>
      )}
    </g>
  );
}

const nodeTypes = { definition: VerifierGraphNode };
const edgeTypes = { dependency: VerifierGraphEdge };
const fixed = { draggable: false, connectable: false, selectable: false, deletable: false, focusable: false };
const PAD = 16;
const MIN = 0.6;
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
}

export function VerifierGraph({ graph, selected = '', states, onSelect }: VerifierGraphProps) {
  // Laid out once: the arrays below are never replaced, so nothing re-flows after mount.
  const [{ laid, nodes, edges }] = useState(() => {
    const laid = layoutDefinition(graph, states ? STATE_ROOM : 0);
    const declared = new Map<string, GraphNodeData>([
      ...graph.inputs.map((node) => [node.key, { type: 'input', node }] as const),
      ...graph.steps.map((node) => [node.key, { type: 'step', node, needs: needsText(node) }] as const),
      ...graph.requirements.map((node) => [node.key, { type: 'req', node }] as const),
    ]);
    // Sizes and handle positions are known from layout, so edges draw before (and without) DOM measurement.
    const handles = (width: number, height: number) => [
      { type: 'target' as const, position: Position.Left, x: 0, y: height / 2, width: 1, height: 1 },
      { type: 'source' as const, position: Position.Right, x: width, y: height / 2, width: 1, height: 1 },
    ];
    const nodes: Node[] = [
      ...laid.stages.map((stage) => ({ id: `stage:${stage.text}`, type: 'definition', className: 'stage', data: { type: 'stage', text: stage.text }, position: { x: stage.x, y: 0 }, width: Math.max(stage.width, 1), height: HEAD - 16, ...fixed })),
      ...laid.nodes.map((node) => ({
        id: node.key,
        type: 'definition',
        data: declared.get(node.key) as unknown as Record<string, unknown>,
        position: { x: node.x, y: node.y },
        width: node.width,
        height: node.height,
        measured: { width: node.width, height: node.height },
        handles: handles(node.width, node.height),
        ...fixed,
      })),
    ];
    const edges: Edge[] = laid.edges.map((edge) => ({ id: edge.id, source: edge.source, target: edge.target, type: 'dependency', data: { ...edge }, selectable: false, deletable: false, focusable: false }));
    return { laid, nodes, edges };
  });

  const [viewport, setViewport] = useState<Viewport>({ x: PAD, y: 12, zoom: 1 });
  const host = useRef<HTMLDivElement>(null);
  const [height, setHeight] = useState(0);

  /** The canvas width, or the graph's own when the host has not been laid out. */
  const width = () => host.current?.clientWidth || laid.width + 2 * PAD;
  /** Fit: the whole graph at up to 100%, never below the minimum; a narrower panel pans instead. */
  const fit = (): Viewport => ({ x: PAD, y: 12, zoom: Math.max(MIN, Math.min(1, (width() - 2 * PAD) / laid.width)) });
  /** Zoom around the centre of the canvas. */
  function zoomTo(zoom: number) {
    const next = Math.min(MAX, Math.max(MIN, zoom));
    const cx = width() / 2;
    const cy = height / 2;
    setViewport((now) => ({ x: cx - ((cx - now.x) / now.zoom) * next, y: cy - ((cy - now.y) / now.zoom) * next, zoom: next }));
  }

  // The panel is sized to the laid-out graph once, so a simple graph gets a compact panel.
  useEffect(() => {
    const first = fit();
    setViewport(first);
    setHeight(Math.round(Math.min(640, Math.max(132, laid.height * first.zoom + 30))));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  /** Pan just far enough to bring a graph point inside the canvas. */
  function reveal(point: { x: number; y: number }) {
    const margin = 48;
    const pan = (at: number, size: number) => (at < margin ? margin - at : at > size - margin ? size - margin - at : 0);
    const dx = pan(point.x * viewport.zoom + viewport.x, width());
    const dy = pan(point.y * viewport.zoom + viewport.y, height);
    if (dx || dy) setViewport({ ...viewport, x: viewport.x + dx, y: viewport.y + dy });
  }

  // Arrow keys move between node buttons by layout position; moving selects, like a listbox.
  function onKeyDown(event: KeyboardEvent<HTMLDivElement>) {
    const step = ARROWS[event.key];
    const from = laid.targets.find((target) => target.key === (event.target as Element).closest?.('[data-node]')?.getAttribute('data-node'));
    if (!step || !from) return;
    event.preventDefault();
    let best: (typeof laid.targets)[number] | undefined;
    let bestScore = Infinity;
    for (const target of laid.targets) {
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
        </span>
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
              nodesDraggable={false}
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
            />
          </Selection.Provider>
        )}
      </div>
    </Panel>
  );
}
