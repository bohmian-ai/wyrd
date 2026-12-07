/**
 * Presentation of one query execution profile: where each executed operator
 * sits in the graph, which operators reported the most compute, the scan,
 * pruning, spill and memory statistics they reported, and the observations
 * those measurements support. Every figure is a value the profile carries;
 * a metric no operator reported is unknown, never zero.
 */
import type { QueryExecutionProfile } from 'wyrd-ai-ui/contract';
import { fmtBytes, fmtNumber } from 'wyrd-ai-ui/format';

type QueryProfileNode = QueryExecutionProfile['nodes'][number];
type QueryProfileMetric = QueryProfileNode['metrics'][number];

/** Node box size and spacing in graph units. */
export const NODE = { width: 208, height: 58, gapX: 28, gapY: 64 } as const;

/** One placed node: its top-left corner in graph units and its depth below the root. */
export interface PlacedNode {
  readonly node: QueryProfileNode;
  readonly x: number;
  readonly y: number;
  readonly depth: number;
}

/** One placed row-flow edge, from the child's top to the parent's bottom. */
export interface PlacedEdge {
  readonly from: number;
  readonly to: number;
  readonly rows?: number | null;
  /** Rows crossed a stage boundary on this edge. */
  readonly exchange: boolean;
  readonly path: string;
  readonly label: { readonly x: number; readonly y: number };
}

/** The laid-out graph and its extent. */
export interface ProfileLayout {
  readonly nodes: readonly PlacedNode[];
  readonly edges: readonly PlacedEdge[];
  readonly width: number;
  readonly height: number;
}

/**
 * Lay the operator tree out root on top, inputs below: each leaf takes the
 * next column, and a parent centres over its inputs. A node whose parent is
 * not in the document starts its own tree beside the others.
 */
export function layout(profile: QueryExecutionProfile): ProfileLayout {
  const ids = new Set(profile.nodes.map((node) => node.id));
  const children = new Map<number, QueryProfileNode[]>();
  const roots: QueryProfileNode[] = [];
  for (const node of profile.nodes) {
    if (node.parent == null || !ids.has(node.parent)) roots.push(node);
    else children.set(node.parent, [...(children.get(node.parent) ?? []), node]);
  }
  const placed = new Map<number, PlacedNode>();
  let column = 0;
  const place = (node: QueryProfileNode, depth: number): number => {
    const inputs = children.get(node.id) ?? [];
    const centres = inputs.map((child) => place(child, depth + 1));
    const centre = centres.length ? (centres[0] + centres[centres.length - 1]) / 2 : column++;
    placed.set(node.id, { node, depth, x: centre * (NODE.width + NODE.gapX), y: depth * (NODE.height + NODE.gapY) });
    return centre;
  };
  for (const root of roots) place(root, 0);
  const nodes = profile.nodes.map((node) => placed.get(node.id)!);
  const edges = profile.edges.flatMap((edge): PlacedEdge[] => {
    const child = placed.get(edge.from);
    const parent = placed.get(edge.to);
    if (!child || !parent) return [];
    const [x1, y1] = [child.x + NODE.width / 2, child.y];
    const [x2, y2] = [parent.x + NODE.width / 2, parent.y + NODE.height];
    const middle = (y1 + y2) / 2;
    return [
      {
        from: edge.from,
        to: edge.to,
        rows: edge.rows,
        exchange: (child.node.stage ?? null) !== (parent.node.stage ?? null),
        path: `M${x1},${y1} C${x1},${middle} ${x2},${middle} ${x2},${y2}`,
        label: { x: (x1 + x2) / 2, y: middle }
      }
    ];
  });
  const width = Math.max(NODE.width, ...nodes.map((each) => each.x + NODE.width));
  const height = Math.max(NODE.height, ...nodes.map((each) => each.y + NODE.height));
  return { nodes, edges, width, height };
}

/** One metric's value in its unit: rows and counts grouped, bytes in binary units, nanoseconds as a duration. */
export function metricText(value: number, unit: QueryProfileMetric['unit']): string {
  if (unit === 'bytes') return fmtBytes(value);
  if (unit === 'nanoseconds') return nanos(value);
  return `${fmtNumber(value)}${unit === 'rows' ? ' rows' : unit === 'batches' ? ' batches' : ''}`;
}

/** Nanoseconds as "412 µs", "38.2 ms" or "4.21 s". */
export function nanos(value: number): string {
  if (value < 1_000) return `${value} ns`;
  if (value < 1_000_000) return `${fmtNumber(Math.round(value / 100) / 10)} µs`;
  if (value < 1_000_000_000) return `${fmtNumber(Math.round(value / 100_000) / 10)} ms`;
  return `${(value / 1e9).toFixed(2)} s`;
}

/** The node's measured value of `name`, or undefined when it did not report one. */
export function measured(node: QueryProfileNode, name: string): number | undefined {
  return node.metrics.find((metric) => metric.name === name && metric.basis === 'actual')?.value;
}

/** A node as a reader names it: its operator and id. */
export const nodeName = (node: QueryProfileNode) => `${node.operator} #${node.id}`;

/** One operator ranked by the compute it reported, with its share of every operator's reported compute. */
export interface RankedNode {
  readonly node: QueryProfileNode;
  readonly compute: number;
  readonly share: number;
}

/** Summed reported operator compute, and the reporting operators ranked by it; unreported operators are not ranked. */
export function computeRanking(profile: QueryExecutionProfile): { readonly summed?: number; readonly ranked: readonly RankedNode[]; readonly unreported: number } {
  const reported = profile.nodes.flatMap((node) => {
    const compute = measured(node, 'elapsed_compute');
    return compute === undefined ? [] : [{ node, compute }];
  });
  const summed = reported.reduce((total, each) => total + each.compute, 0);
  return {
    summed: reported.length ? summed : undefined,
    ranked: reported.map((each) => ({ ...each, share: summed > 0 ? each.compute / summed : 0 })).sort((a, b) => b.compute - a.compute || a.node.id - b.node.id),
    unreported: profile.nodes.length - reported.length
  };
}

/** The statistic families Profile reports, by the measured metric names that belong to each. */
export const FAMILIES = [
  { id: 'scan', label: 'Scan', test: (name: string) => /scanned|^files_|row_groups|page_index|bloom|^num_|time_elapsed_(opening|scanning|processing)/.test(name) && !/_pruned$|_matched$/.test(name) },
  { id: 'pruning', label: 'Pruning', test: (name: string) => /_pruned$|_matched$/.test(name) },
  { id: 'spill', label: 'Spill', test: (name: string) => /spill/.test(name) },
  { id: 'memory', label: 'Memory', test: (name: string) => /mem/.test(name) }
] as const;

/** One statistic: a metric name, its unit, its total across reporting operators (largest for memory) and how many reported it. */
export interface Statistic {
  readonly name: string;
  readonly unit: QueryProfileMetric['unit'];
  readonly value: number;
  readonly reporting: number;
  readonly aggregate: 'total' | 'largest';
}

/** Each family's measured statistics, empty when no operator reported one. */
export function statistics(profile: QueryExecutionProfile): Record<(typeof FAMILIES)[number]['id'], Statistic[]> {
  const out = { scan: [], pruning: [], spill: [], memory: [] } as Record<(typeof FAMILIES)[number]['id'], Statistic[]>;
  for (const family of FAMILIES) {
    const byName = new Map<string, Statistic>();
    for (const node of profile.nodes)
      for (const metric of node.metrics) {
        if (metric.basis !== 'actual' || !family.test(metric.name)) continue;
        const largest = family.id === 'memory';
        const seen = byName.get(metric.name);
        byName.set(metric.name, {
          name: metric.name,
          unit: metric.unit,
          aggregate: largest ? 'largest' : 'total',
          reporting: (seen?.reporting ?? 0) + 1,
          value: seen ? (largest ? Math.max(seen.value, metric.value) : seen.value + metric.value) : metric.value
        });
      }
    out[family.id] = [...byName.values()].sort((a, b) => a.name.localeCompare(b.name));
  }
  return out;
}

/** One observation and the measured values it rests on. */
export interface Insight {
  readonly text: string;
  readonly evidence: string;
  /** The node it is about, which the reader can select. */
  readonly node?: number;
}

const GAPS = {
  not_completed: 'the query did not complete, so operators report what they measured before it stopped',
  distributed_metrics_unavailable: 'remote stage workers returned no metrics',
  node_limit: 'the plan had more operators than a profile keeps'
} as const;

/**
 * Observations the measured evidence supports: the operator with the largest
 * share of reported compute, how much each pruning step skipped, any spill,
 * the operator that removed the most rows, a planner estimate far from the
 * rows produced, and gaps in the evidence. No observation judges performance.
 */
export function insights(profile: QueryExecutionProfile): Insight[] {
  const out: Insight[] = [];
  const { ranked } = computeRanking(profile);
  if (ranked.length > 1 && ranked[0].compute > 0)
    out.push({
      node: ranked[0].node.id,
      text: `${nodeName(ranked[0].node)} reported ${Math.round(ranked[0].share * 100)}% of summed operator compute.`,
      evidence: `elapsed_compute ${nanos(ranked[0].compute)} of ${nanos(ranked.reduce((total, each) => total + each.compute, 0))}`
    });
  const pruning = statistics(profile).pruning;
  for (const pruned of pruning.filter((each) => each.name.endsWith('_pruned'))) {
    const step = pruned.name.slice(0, -'_pruned'.length);
    const matched = pruning.find((each) => each.name === `${step}_matched`);
    if (!matched || pruned.value + matched.value === 0) continue;
    out.push({
      text: `${step.replaceAll('_', ' ')} skipped ${fmtNumber(pruned.value)} of ${fmtNumber(pruned.value + matched.value)}.`,
      evidence: `${pruned.name} ${fmtNumber(pruned.value)}, ${matched.name} ${fmtNumber(matched.value)}`
    });
  }
  const spilled = profile.nodes.filter((node) => (measured(node, 'spill_count') ?? 0) > 0 || (measured(node, 'spilled_bytes') ?? 0) > 0);
  if (spilled.length)
    out.push({
      node: spilled[0].id,
      text: `${spilled.length === 1 ? nodeName(spilled[0]) : `${spilled.length} operators`} spilled to disk.`,
      evidence: `spilled_bytes ${fmtBytes(spilled.reduce((total, node) => total + (measured(node, 'spilled_bytes') ?? 0), 0))}`
    });
  const reduction = profile.nodes
    .flatMap((node) => {
      const output = measured(node, 'output_rows');
      const inputs = profile.edges.filter((edge) => edge.to === node.id);
      if (output === undefined || inputs.length !== 1 || inputs[0].rows == null || inputs[0].rows <= output) return [];
      return [{ node, input: inputs[0].rows, output }];
    })
    .sort((a, b) => b.input - b.output - (a.input - a.output))[0];
  if (reduction)
    out.push({
      node: reduction.node.id,
      text: `${nodeName(reduction.node)} kept ${fmtNumber(reduction.output)} of ${fmtNumber(reduction.input)} input rows.`,
      evidence: `input edge rows ${fmtNumber(reduction.input)}, output_rows ${fmtNumber(reduction.output)}`
    });
  for (const node of profile.nodes) {
    const estimate = node.metrics.find((metric) => metric.name === 'estimated_rows' && metric.basis === 'estimated')?.value;
    const output = measured(node, 'output_rows');
    if (estimate === undefined || output === undefined || Math.max(estimate, output) < 10 * Math.max(1, Math.min(estimate, output))) continue;
    out.push({
      node: node.id,
      text: `The planner estimated ${fmtNumber(estimate)} rows for ${nodeName(node)}; it produced ${fmtNumber(output)}.`,
      evidence: `estimated_rows ${fmtNumber(estimate)} (estimated), output_rows ${fmtNumber(output)} (actual)`
    });
    break;
  }
  for (const gap of profile.coverage.gaps) out.push({ text: `Metrics are ${profile.coverage.metrics}: ${GAPS[gap]}.`, evidence: `coverage.gaps ${gap}` });
  if (profile.coverage.truncated_nodes > 0)
    out.push({ text: `${fmtNumber(profile.coverage.truncated_nodes)} operators are not in this profile.`, evidence: `coverage.truncated_nodes ${profile.coverage.truncated_nodes}` });
  return out;
}
