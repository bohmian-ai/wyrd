/**
 * Automatic top-to-bottom layout of a Verifier's declared graph, narrow enough
 * for a split pane: inputs, steps by dependency rank, then whole-Verifier
 * requirements. Every input feeds each first step and every requirement reads
 * all steps, so each of those two sets is one framed stack with one edge per
 * step. Boxes are sized from declared text alone, so no later state can resize
 * or move a node.
 */
import dagre from '@dagrejs/dagre';

/** A declared evidence slot. `key` is `input:<slot>`. */
export interface DefinitionInput {
  readonly key: string;
  readonly id: string;
  readonly kind: string;
  readonly detail: string;
}

/** A declared requirement. `key` is `req:<id>`; `step` names the step it is attached to. */
export interface DefinitionRequirement {
  readonly key: string;
  readonly id: string;
  readonly kind: string;
  readonly statement: string;
  readonly step?: string;
}

/** A declared step. `key` is `step:<id>`. */
export interface DefinitionStep {
  readonly key: string;
  readonly id: string;
  readonly kind: string;
  readonly detail: string;
  readonly needs: readonly string[];
  readonly chips: readonly string[];
  readonly requirements: readonly DefinitionRequirement[];
}

/** One declared dependency between node keys. */
export interface DefinitionEdge {
  readonly source: string;
  readonly target: string;
  readonly label?: string;
}

/** The declared graph of one Verifier version: no execution state. */
export interface DefinitionGraph {
  readonly inputs: readonly DefinitionInput[];
  readonly steps: readonly DefinitionStep[];
  readonly requirements: readonly DefinitionRequirement[];
  readonly edges: readonly DefinitionEdge[];
}

interface Rect {
  readonly x: number;
  readonly y: number;
  readonly width: number;
  readonly height: number;
}

/** One positioned node. */
export interface LaidNode extends Rect {
  readonly key: string;
  readonly type: 'input' | 'step' | 'req';
}

/** The titled frame around the stacked inputs or whole-Verifier requirements. */
export interface LaidFrame extends Rect {
  readonly text: string;
}

/** One dependency from its source's boundary to its target's, clear of the nodes between them. */
export interface LaidEdge {
  readonly id: string;
  readonly points: readonly (readonly [number, number])[];
  readonly label?: string;
  /** Where the label is drawn; absent when another edge into the same target already shows it. */
  readonly labelAt?: { readonly x: number; readonly y: number };
}

/** A laid-out definition and its drawing bounds. */
export interface LaidDefinition {
  readonly width: number;
  readonly height: number;
  readonly nodes: readonly LaidNode[];
  readonly frames: readonly LaidFrame[];
  readonly edges: readonly LaidEdge[];
}

const NODE_H = 52; // a title row and one line of detail
const REQ_ROW = 28;
/** Clearance between a step's last embedded requirement and its bottom border. */
export const REQ_PAD = 8;
const MIN_W = 180;
const MAX_W = 280; // a longer ID ellipsizes inside its node
const STATE_W = 112; // a glyph and the longest outcome, "Not applicable"
const ROW_GAP = 8;
const FRAME_PAD = 10;
/** Height of a frame's title band. */
export const FRAME_HEAD = 30;

/** Room for an ID in mono (0.6em advance), its recorded outcome, and padding. */
const widthOf = (ids: readonly string[]) =>
  Math.min(MAX_W, Math.max(MIN_W, ...ids.map((id) => Math.ceil(id.length * 13 * 0.6) + STATE_W + 28)));

/** Lay a declared graph out once. */
export function layoutDefinition({ inputs, steps, requirements, edges }: DefinitionGraph): LaidDefinition {
  const ranked = new dagre.graphlib.Graph();
  ranked.setGraph({ rankdir: 'TB', ranksep: 44, nodesep: 16, marginx: 0, marginy: 0 });
  ranked.setDefaultEdgeLabel(() => ({}));

  const stacks = [
    { type: 'input' as const, text: 'Inputs', items: inputs },
    { type: 'req' as const, text: steps.length > 0 ? 'After all steps' : 'Requirements', items: requirements },
  ].filter(({ items }) => items.length > 0);
  const stackWidth = widthOf([...inputs, ...requirements].map(({ id }) => id));
  for (const { type, items } of stacks) {
    ranked.setNode(type, {
      width: stackWidth + FRAME_PAD * 2,
      height: FRAME_HEAD + items.length * (NODE_H + ROW_GAP) - ROW_GAP + FRAME_PAD,
    });
  }
  for (const step of steps) {
    ranked.setNode(step.key, {
      width: widthOf([step.id, ...step.requirements.map(({ id }) => id)]),
      height: NODE_H + (step.requirements.length > 0 ? REQ_ROW * step.requirements.length + REQ_PAD : 0),
    });
  }

  // Requirements wait for every step, which the last steps already imply.
  const followed = new Set(edges.filter(({ target }) => target.startsWith('step:')).map(({ source }) => source));
  const end = (key: string) => (key.startsWith('input:') ? 'input' : key.startsWith('req:') ? 'req' : key);
  const drawn = new Map<string, DefinitionEdge>();
  for (const { source, target, label } of edges) {
    if (target.startsWith('req:') && source.startsWith('step:') && followed.has(source)) continue;
    const edge = { source: end(source), target: end(target), label };
    drawn.set(`${edge.source}->${edge.target}`, edge);
  }
  for (const { source, target } of drawn.values()) ranked.setEdge(source, target);
  dagre.layout(ranked);

  const rect = (key: string): Rect => {
    const { x, y, width, height } = ranked.node(key);
    return { x: x - width / 2, y: y - height / 2, width, height };
  };
  const frames = stacks.map(({ type, text, items }) => ({ type, text, items, ...rect(type) }));
  const labelled = new Set<string>();
  const { width = 0, height = 0 } = ranked.graph();
  return {
    width,
    height,
    frames: frames.map(({ text, x, y, width: w, height: h }) => ({ text, x, y, width: w, height: h })),
    nodes: [
      ...frames.flatMap(({ type, items, x, y }) =>
        items.map(({ key }, index) => ({
          key,
          type,
          x: x + FRAME_PAD,
          y: y + FRAME_HEAD + index * (NODE_H + ROW_GAP),
          width: stackWidth,
          height: NODE_H,
        })),
      ),
      ...steps.map(({ key }) => ({ key, type: 'step' as const, ...rect(key) })),
    ],
    edges: [...drawn].map(([id, { source, target, label }]) => {
      const { points } = ranked.edge(source, target);
      const { x, y, height: tall } = ranked.node(target);
      const show = label !== undefined && !labelled.has(target);
      if (show) labelled.add(target);
      return {
        id,
        points: points.map((point: { x: number; y: number }): [number, number] => [point.x, point.y]),
        ...(label !== undefined && { label }),
        ...(show && { labelAt: { x: x + 10, y: y - tall / 2 - 8 } }),
      };
    }),
  };
}
