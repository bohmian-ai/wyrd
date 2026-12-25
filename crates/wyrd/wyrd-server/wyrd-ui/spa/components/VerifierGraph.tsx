/**
 * A Verifier's declared graph: the Card page draws it alone and the Execution
 * page draws recorded outcomes on it.
 */
import { useCallback, useId, useState } from 'react';
import { Outcome } from '@spa/components/Outcome';
import { FOCUS, cn } from '@spa/components/ui/core';
import type { DependsOn, Step, VerifierSpec } from '@spa/generated/contracts';
import {
  FRAME_HEAD,
  REQ_PAD,
  layoutDefinition,
  type DefinitionEdge,
  type DefinitionGraph,
  type DefinitionInput,
  type DefinitionRequirement,
  type DefinitionStep,
  type LaidDefinition,
} from '@spa/lib/verifier-layout';

/** A declared graph and where each of its nodes is drawn. */
export interface LaidVerifierGraph {
  readonly graph: DefinitionGraph;
  readonly laid: LaidDefinition;
}

/** Lay out what `spec` declares; null when it declares no input, step or requirement. */
export function layVerifierGraph(spec: VerifierSpec): LaidVerifierGraph | null {
  const graph = buildVerifierGraph(spec);
  if (graph.inputs.length === 0 && graph.steps.length === 0 && graph.requirements.length === 0) return null;
  return { graph, laid: layoutDefinition(graph) };
}

/** The steps one step waits for, and whether any one success is enough. */
export function extractDependsOn(dependsOn: DependsOn | undefined): {
  readonly steps: readonly string[];
  readonly anySucceeded: boolean;
} {
  if (!dependsOn) return { steps: [], anySucceeded: false };
  if ('any_succeeded' in dependsOn) {
    return { steps: dependsOn.any_succeeded, anySucceeded: true };
  }
  return { steps: dependsOn, anySucceeded: false };
}

/** What kind of action a step runs, and its short detail. */
export function actionLabel(step: Step): { readonly kind: string; readonly detail: string } {
  const act = step.action;
  if ('extract' in act) return { kind: 'extract', detail: 'extract' };
  if ('agent' in act) return { kind: 'agent', detail: 'agent' };
  if ('code' in act) return { kind: 'code', detail: 'code' };
  if ('approval' in act) {
    const msg =
      act.approval && typeof act.approval === 'object' && 'message' in act.approval
        ? String((act.approval as { message?: unknown }).message ?? '')
        : '';
    return { kind: 'approval', detail: msg || 'approval' };
  }
  return { kind: 'action', detail: 'action' };
}

function buildVerifierGraph(spec: VerifierSpec): DefinitionGraph {
  const inputs: DefinitionInput[] = Object.entries(spec.inputs ?? {}).map(([id, decl]) => ({
    key: `input:${id}`,
    id,
    kind: typeof decl === 'object' && decl !== null && 'type' in decl ? String(decl.type) : 'source',
    detail:
      typeof decl === 'object' && decl !== null && 'description' in decl && decl.description
        ? String(decl.description)
        : typeof decl === 'string'
          ? decl
          : 'Declared input slot',
  }));

  const declaredSteps: readonly Step[] = spec.steps ?? [];
  const edges: DefinitionEdge[] = [];
  const steps: DefinitionStep[] = declaredSteps.map((step) => {
    const dep = extractDependsOn(step.depends_on);
    for (const pred of dep.steps) {
      edges.push({
        source: `step:${pred}`,
        target: `step:${step.id}`,
        ...(dep.anySucceeded ? { label: 'any succeeded' } : {}),
      });
    }
    if (dep.steps.length === 0) {
      for (const inp of inputs) {
        edges.push({ source: inp.key, target: `step:${step.id}` });
      }
    }
    const { kind, detail } = actionLabel(step);
    const chips: string[] = [];
    if (step.foreach) chips.push('foreach');
    if (step.repeat) chips.push('repeat');
    if (step.speculative) chips.push('speculative');
    if (dep.anySucceeded) chips.push('any_succeeded');
    const stepRequirements: DefinitionRequirement[] = (step.requirements ?? []).map((r) => ({
      key: `req:${r.id}`,
      id: r.id,
      kind: r.check.kind,
      statement: r.statement,
      step: step.id,
    }));
    return {
      key: `step:${step.id}`,
      id: step.id,
      kind,
      detail,
      needs: dep.steps,
      chips,
      requirements: stepRequirements,
    };
  });

  const requirements: DefinitionRequirement[] = (spec.requirements ?? []).map((r) => {
    const key = `req:${r.id}`;
    if (steps.length > 0) {
      for (const st of steps) {
        edges.push({ source: st.key, target: key });
      }
    } else {
      for (const inp of inputs) {
        edges.push({ source: inp.key, target: key });
      }
    }
    return {
      key,
      id: r.id,
      kind: r.check.kind,
      statement: r.statement,
    };
  });

  return { inputs, steps, requirements, edges };
}

/** Keeps borders and arrowheads inside the drawing. */
const GRAPH_INSET = 4;
/** The smallest legible scale; a wider graph scrolls sideways instead of shrinking further. */
const GRAPH_MIN_ZOOM = 0.55;
/** Pane width left free beside a shrunk graph, so its last node clears the divider. */
const GRAPH_GUTTER = 24;

/** One node's declared part and the ID it was declared with. */
type NodeKind = 'input' | 'step' | 'req';

/**
 * The declared Verifier graph, with whatever was recorded so far drawn on its
 * nodes. It shrinks to fit its pane, so no node is cut at the divider.
 */
export function VerifierGraph({
  laidGraph,
  selected,
  outcomeOf,
  onSelect,
}: {
  readonly laidGraph: LaidVerifierGraph;
  /** The chosen node's key, such as `step:extract`. */
  readonly selected: string | null;
  /** What was recorded for a step or requirement; absent for a declaration alone. */
  readonly outcomeOf?: (kind: 'step' | 'req', id: string) => string | undefined;
  readonly onSelect: (kind: NodeKind, id: string) => void;
}) {
  const arrow = useId();
  const [room, setRoom] = useState<number>();
  const measure = useCallback((pane: HTMLDivElement | null) => {
    if (!pane) return undefined;
    const observer = new ResizeObserver(() => setRoom(pane.clientWidth));
    observer.observe(pane);
    return () => observer.disconnect();
  }, []);
  const { graph, laid } = laidGraph;
  const width = laid.width + GRAPH_INSET * 2;
  const height = laid.height + GRAPH_INSET * 2;
  const zoom = room === undefined ? 1 : Math.max(GRAPH_MIN_ZOOM, Math.min(1, (room - GRAPH_GUTTER) / width));

  return (
    <div ref={measure} data-fit-graph="" className="wyrd-graph-canvas overflow-x-auto">
      <div className="relative mx-auto" style={{ width, height, zoom }}>
        <svg
          role="img"
          aria-label="Authored Verifier definition graph"
          width={width}
          height={height}
          className="pointer-events-none absolute inset-0"
        >
          <defs>
            <marker
              id={arrow}
              viewBox="0 0 8 8"
              refX="8"
              refY="4"
              markerWidth="8"
              markerHeight="8"
              markerUnits="userSpaceOnUse"
              orient="auto"
            >
              <path d="M0 0 L8 4 L0 8 Z" className="fill-[var(--muted)]" />
            </marker>
          </defs>
          {laid.frames.map((frame) => (
            <g key={frame.text}>
              <rect
                x={frame.x + GRAPH_INSET}
                y={frame.y + GRAPH_INSET}
                width={frame.width}
                height={frame.height}
                rx="8"
                className="fill-none stroke-[var(--border)]"
              />
              <text
                x={frame.x + GRAPH_INSET + 12}
                y={frame.y + GRAPH_INSET + FRAME_HEAD / 2 + 4}
                className="fill-[var(--muted)] font-sans text-[12px] font-medium"
              >
                {frame.text}
              </text>
            </g>
          ))}
          {laid.edges.map((edge) => (
            <g key={edge.id} data-edge-id={edge.id} data-edge-label={edge.label ?? ''}>
              <polyline
                points={edge.points.map(([x, y]) => `${x + GRAPH_INSET},${y + GRAPH_INSET}`).join(' ')}
                markerEnd={`url(#${arrow})`}
                fill="none"
                strokeWidth="1"
                className="stroke-[var(--muted)]"
              />
              {edge.label && edge.labelAt && (
                <text
                  x={edge.labelAt.x + GRAPH_INSET}
                  y={edge.labelAt.y + GRAPH_INSET}
                  className="fill-[var(--muted)] font-sans text-[12px]"
                >
                  {edge.label}
                </text>
              )}
            </g>
          ))}
        </svg>
        {laid.nodes.map((node) => {
          const id = node.key.slice(node.key.indexOf(':') + 1);
          const step = node.type === 'step' ? graph.steps.find((each) => each.key === node.key) : undefined;
          const active = selected === node.key;
          const outcome = node.type === 'input' ? undefined : outcomeOf?.(node.type, id);
          return (
            <div
              key={node.key}
              data-graph-node={node.key}
              style={{
                left: node.x + GRAPH_INSET,
                top: node.y + GRAPH_INSET,
                width: node.width,
                height: node.height,
                paddingBottom: step?.requirements.length ? REQ_PAD : undefined,
              }}
              className={cn(
                'absolute flex flex-col overflow-hidden rounded-md border text-left text-[var(--text)]',
                active
                  ? 'border-[var(--declare)] bg-[var(--declare-soft)] shadow-[0_0_0_1px_var(--declare)]'
                  : 'border-[var(--border)] bg-[var(--surface-2)]',
              )}
            >
              <button
                type="button"
                title={id}
                aria-current={active ? 'true' : undefined}
                onClick={() => onSelect(node.type, id)}
                className={cn(
                  'flex min-h-0 w-full flex-1 cursor-pointer flex-col justify-center px-2.5 text-left',
                  !active && 'hover:bg-[var(--surface-hover)]',
                  FOCUS,
                  'focus-visible:-outline-offset-2',
                )}
              >
                <span className="flex w-full items-center justify-between gap-2">
                  <span className="truncate font-mono text-[13px] font-medium">{id}</span>
                  {outcome && <Outcome value={outcome} className="text-[12px]" />}
                </span>
                <span className="w-full truncate text-[12px] text-[var(--muted)]">
                  {step ? [step.kind, ...step.chips].join(' · ') : node.type === 'req' ? 'requirement' : 'input'}
                </span>
              </button>
              {step?.requirements.map((each) => {
                const judged = outcomeOf?.('req', each.id);
                const current = selected === each.key;
                return (
                  <button
                    key={each.id}
                    type="button"
                    data-step-requirement={each.id}
                    title={each.id}
                    aria-current={current ? 'true' : undefined}
                    onClick={() => onSelect('req', each.id)}
                    className={cn(
                      'flex h-7 w-full shrink-0 cursor-pointer items-center justify-between gap-2 border-t border-[var(--border)] px-2.5 text-left font-mono text-[12px] hover:bg-[var(--surface-hover)]',
                      FOCUS,
                      'focus-visible:-outline-offset-2',
                      current &&
                        'bg-[var(--declare-soft)] font-semibold text-[var(--declare)] shadow-[inset_3px_0_0_var(--declare)] hover:bg-[var(--declare-soft)]',
                    )}
                  >
                    <span className="truncate">{each.id}</span>
                    {judged && <Outcome value={judged} className="font-sans text-[12px]" />}
                  </button>
                );
              })}
            </div>
          );
        })}
      </div>
    </div>
  );
}
