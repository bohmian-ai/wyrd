/**
 * A trace's recorded parent links on `@xyflow/react`, laid out by dagre: one
 * node per loaded span, keyed by its real span ID, and one edge per parent
 * link whose endpoints were both loaded, drawn parent → child whatever the
 * layout. A missing parent leaves its span disconnected; a parent cycle,
 * a span recorded as its own parent included, is drawn as recorded. The graph is read-only; activating a node selects its
 * span through the host's callback, so selection lives outside this view.
 */
import { createContext, useContext, useMemo } from 'react';
import dagre from '@dagrejs/dagre';
import { BaseEdge, Handle, MarkerType, Position, ReactFlow, type Edge, type EdgeProps, type Node, type NodeProps } from '@xyflow/react';
import '@xyflow/react/dist/base.css';
import { fmtDuration } from 'wyrd-ai-ui/format';
import type { WaterfallSpan } from 'wyrd-ai-ui/loaders';
import { cn } from '../ui/primitives';

const W = 184;
const H = 42;
/** Fixed handle geometry, so edges route without waiting for a DOM measure. */
const HANDLES = [
  { id: null, type: 'target' as const, position: Position.Left, x: 0, y: H / 2, width: 1, height: 1 },
  { id: null, type: 'source' as const, position: Position.Right, x: W - 1, y: H / 2, width: 1, height: 1 },
];

interface GraphView {
  readonly selected?: string;
  select(spanId: string): void;
  color(service: string | null): string;
}
const View = createContext<GraphView>({ select: () => {}, color: () => 'var(--muted)' });

function SpanNode({ data }: NodeProps) {
  const span = data.span as WaterfallSpan;
  const view = useContext(View);
  const on = view.selected === span.spanId;
  const color = span.error ? 'var(--danger)' : view.color(span.service);
  return (
    <>
      <Handle type="target" position={Position.Left} isConnectable={false} className="opacity-0" />
      <button
        type="button"
        data-span={span.spanId}
        aria-pressed={on}
        title={span.name}
        onClick={() => view.select(span.spanId)}
        className={cn(
          'pointer-events-auto grid h-full w-full cursor-pointer content-center gap-px rounded-[2px] border px-2.5 text-left',
          on ? 'border-[var(--declare)] bg-[var(--declare-soft)]' : 'border-[var(--border)] bg-[var(--surface)] hover:bg-[var(--surface-hover)]'
        )}
        style={{ boxShadow: `inset 2px 0 0 ${color}` }}
      >
        <span className={cn('truncate text-[12.5px]', span.error ? 'text-[var(--danger-text)]' : 'text-[var(--text)]')}>{span.name}</span>
        <span className="flex min-w-0 items-center gap-1.5 font-mono text-[11px] text-[var(--muted)]">
          <span>{fmtDuration(Math.round(span.durationMs))}</span>
          <i aria-hidden="true" className="inline-block h-2 w-2 flex-none rounded-[1px]" style={{ background: color }} />
          <span className="truncate">{span.service ?? '∅'}</span>
        </span>
      </button>
      <Handle type="source" position={Position.Right} isConnectable={false} className="opacity-0" />
    </>
  );
}
const nodeTypes = { span: SpanNode };

/** A span recorded as its own parent: a loop over its node, from its right handle back to its left. */
function SelfEdge({ id, sourceX, sourceY, targetX, targetY, markerEnd, style }: EdgeProps) {
  const lift = H + 12;
  return <BaseEdge id={id} path={`M ${sourceX} ${sourceY} C ${sourceX + 36} ${sourceY - lift}, ${targetX - 36} ${targetY - lift}, ${targetX} ${targetY}`} markerEnd={markerEnd} style={style} />;
}
const edgeTypes = { self: SelfEdge };

/** Every loaded span's ID once, and each recorded parent link between two loaded spans once, as `parent->child`. */
export function traceTopology(spans: readonly WaterfallSpan[]): { ids: string[]; edges: { id: string; source: string; target: string }[] } {
  const ids = [...new Set(spans.map((s) => s.spanId))];
  const known = new Set(ids);
  const edges = new Map<string, { id: string; source: string; target: string }>();
  for (const span of spans) {
    const parent = span.parentId;
    if (parent === null || !known.has(parent)) continue;
    const id = `${parent}->${span.spanId}`;
    edges.set(id, { id, source: parent, target: span.spanId });
  }
  return { ids, edges: [...edges.values()] };
}

export function TraceGraph({
  spans,
  selected,
  onSelect,
  color,
}: {
  spans: readonly WaterfallSpan[];
  selected?: string;
  onSelect: (spanId: string) => void;
  color: (service: string | null) => string;
}) {
  const { nodes, edges } = useMemo(() => {
    const byId = new Map(spans.map((s) => [s.spanId, s]));
    const { ids, edges } = traceTopology(spans);
    const layout = new dagre.graphlib.Graph();
    layout.setGraph({ rankdir: 'LR', ranksep: 44, nodesep: 14, marginx: 16, marginy: 16 });
    layout.setDefaultEdgeLabel(() => ({}));
    for (const id of ids) layout.setNode(id, { width: W, height: H });
    for (const edge of edges) layout.setEdge(edge.source, edge.target);
    dagre.layout(layout);
    const nodes: Node[] = ids.map((id) => {
      const at = layout.node(id);
      return { id, type: 'span', position: { x: at.x - W / 2, y: at.y - H / 2 }, width: W, height: H, handles: HANDLES, data: { span: byId.get(id) } };
    });
    return {
      nodes,
      edges: edges.map(
        (edge): Edge => ({ ...edge, ...(edge.source === edge.target ? { type: 'self' } : {}), markerEnd: { type: MarkerType.ArrowClosed, width: 14, height: 14, color: 'var(--muted)' }, style: { stroke: 'var(--muted)' } })
      ),
    };
  }, [spans]);
  const view = useMemo(() => ({ selected, select: onSelect, color }), [selected, onSelect, color]);

  return (
    <View.Provider value={view}>
      <div className="h-full min-h-[320px] w-full" role="region" aria-label="Span graph">
        <ReactFlow
          nodes={nodes}
          edges={edges}
          nodeTypes={nodeTypes}
          edgeTypes={edgeTypes}
          fitView
          minZoom={0.2}
          nodesDraggable={false}
          nodesConnectable={false}
          elementsSelectable={false}
          nodesFocusable={false}
          edgesFocusable={false}
          deleteKeyCode={null}
          zoomOnDoubleClick={false}
          zoomOnScroll={false}
          panOnScroll
          preventScrolling={false}
          proOptions={{ hideAttribution: true }}
        />
      </div>
    </View.Provider>
  );
}
