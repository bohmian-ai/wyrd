/**
 * A Verifier's declared graph: inputs, steps with their attached requirements
 * and whole-Verifier requirements, under stage headings, with labelled
 * dependency arrows. Read-only: nothing drags, connects or deletes. Given an
 * execution's recorded states it marks each node with its state; without them
 * no execution state is drawn. Laid out once from topology; selection, focus,
 * zoom and recorded state never move or resize a node.
 */
import { useCallback, useEffect, useMemo, useRef, useState, type KeyboardEvent } from 'react';
import { Position, ReactFlow, type Edge, type Node, type Viewport } from '@xyflow/react';
import '@xyflow/react/dist/base.css';
import type { NodeState } from '../execution.js';
import type { DefinitionGraph } from '../verifier.js';
import { HEAD, STATE_ROOM, layoutDefinition, needsText } from '../verifier-layout.js';
import Panel from './Panel.js';
import VerifierGraphEdge from './VerifierGraphEdge.js';
import VerifierGraphNode, { SELECTION, type GraphNodeData, type GraphSelection } from './VerifierGraphNode.js';
import './VerifierGraph.css';

interface Props {
  /** The declared graph. Re-key this component to draw another one. */
  graph: DefinitionGraph;
  /** The selected node key (`input:`, `step:` or `req:` plus the id); empty for none. */
  selected?: string;
  /** Receives each selection; absent, the graph keeps its own selection. */
  onselected?: (id: string) => void;
  /** Recorded state by node key, for an execution; absent, the graph is a definition only. */
  states?: Readonly<Record<string, NodeState>>;
}

const nodeTypes = { definition: VerifierGraphNode };
const edgeTypes = { dependency: VerifierGraphEdge };
const fixed = { draggable: false, connectable: false, selectable: false, deletable: false, focusable: false };
const PAD = 16;
const MIN = 0.6;
const MAX = 1.6;
const ARROWS: Record<string, readonly [number, number] | undefined> = { ArrowRight: [1, 0], ArrowLeft: [-1, 0], ArrowDown: [0, 1], ArrowUp: [0, -1] };

// Sizes and handle positions are known from layout, so edges draw before (and without) DOM measurement.
const handles = (width: number, height: number) => [
  { type: 'target' as const, position: Position.Left, x: 0, y: height / 2, width: 1, height: 1 },
  { type: 'source' as const, position: Position.Right, x: width, y: height / 2, width: 1, height: 1 }
];

/** The layout and the React Flow nodes and edges of one declared graph. */
function lay(graph: DefinitionGraph, room: number) {
  const laid = layoutDefinition(graph, room);
  const declared = new Map<string, GraphNodeData>([
    ...graph.inputs.map((node) => [node.key, { type: 'input', node }] as const),
    ...graph.steps.map((node) => [node.key, { type: 'step', node, needs: needsText(node) }] as const),
    ...graph.requirements.map((node) => [node.key, { type: 'req', node }] as const)
  ]);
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
      ...fixed
    }))
  ];
  const edges: Edge[] = laid.edges.map((edge) => ({ id: edge.id, source: edge.source, target: edge.target, type: 'dependency', data: { ...edge }, selectable: false, deletable: false, focusable: false }));
  return { laid, nodes, edges };
}

export default function VerifierGraph({ graph, selected = '', onselected, states }: Props) {
  // Laid out once: the arrays below are never replaced, so nothing re-flows after mount.
  const [{ laid, nodes, edges }] = useState(() => lay(graph, states ? STATE_ROOM : 0));

  const [viewport, setViewport] = useState<Viewport>({ x: PAD, y: 12, zoom: 1 });
  const host = useRef<HTMLDivElement>(null);
  const [height, setHeight] = useState(0);

  // Without `onselected` the graph owns its selection.
  const [own, setOwn] = useState(selected);
  const shown = onselected ? selected : own;
  const select = useCallback((key: string) => (onselected ? onselected(key) : setOwn(key)), [onselected]);
  const selection = useMemo<GraphSelection>(() => ({ selected: shown, states, select }), [shown, states, select]);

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
    const fitted = fit();
    setViewport(fitted);
    setHeight(Math.round(Math.min(640, Math.max(132, laid.height * fitted.zoom + 30))));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  /** Pan just far enough to bring a graph point inside the canvas. */
  function reveal(point: { x: number; y: number }) {
    const margin = 48;
    const wide = width();
    const pan = (at: number, size: number) => (at < margin ? margin - at : at > size - margin ? size - margin - at : 0);
    setViewport((now) => {
      const dx = pan(point.x * now.zoom + now.x, wide);
      const dy = pan(point.y * now.zoom + now.y, height);
      return dx || dy ? { ...now, x: now.x + dx, y: now.y + dy } : now;
    });
  }

  // Arrow keys move between node buttons by layout position; moving selects, like a listbox.
  function onkeydown(event: KeyboardEvent<HTMLDivElement>) {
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
    select(best.key);
    reveal(best);
    host.current?.querySelector<HTMLElement>(`[data-node="${CSS.escape(best.key)}"]`)?.focus({ preventScroll: true });
  }

  return (
    <Panel
      title="Graph"
      note={states ? 'Declared dependencies, marked with recorded state.' : 'Declared dependencies. No execution state is shown.'}
      tools={
        <span className="wyrd-verifier-graph-zoom" role="group" aria-label="Zoom">
          <span className="wyrd-verifier-graph-value" data-zoom="">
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
      <div className="wyrd-verifier-graph flush" style={{ height: `${height}px` }} ref={host} data-graph-width={Math.round(laid.width)} onKeyDown={onkeydown}>
        {height > 0 && (
          <SELECTION.Provider value={selection}>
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
              onPaneClick={() => select('')}
              proOptions={{ hideAttribution: true }}
            />
          </SELECTION.Provider>
        )}
      </div>
    </Panel>
  );
}
