/**
 * The Experiment workspace's reads: a closed set a browser may name, each
 * planned here into one existing executor read. Tracking reads go to the
 * Run owner's own paging; hardware samples, verification judgments, a Run's
 * native table references and a native output's rows are bounded Bifrost
 * queries whose SQL is built here
 * from validated identities, never taken from the browser.
 */
import { z } from 'zod';
import type { CardRef, CardTypes } from 'wyrd-ai';
import { wyrdProblem, type Problem, type QueryResult, type WireRequest } from './contract.js';
import { EXECUTIONS } from './schemas.js';

/** Hardware samples one page reads; the chart says when a later page exists. */
export const HARDWARE_PAGE = 2000;
/** Judgments one page of Lineage evidence reads. */
export const JUDGMENT_PAGE = 50;
/** Native output rows one preview reads; the table is never read whole. */
export const OUTPUT_ROWS = 50;
/** Native table references one Artifacts page lists. */
export const TABLE_PAGE = 50;

/** A hardware page's continuation: the last sample's observed instant, Run sequence and record ordinal. */
const HardwareAfterSchema = z.tuple([z.iso.datetime({ offset: true }), z.union([z.number().int(), z.string().regex(/^\d+$/)]), z.union([z.number().int(), z.string().regex(/^\d+$/)])]);
/** A hardware page's continuation. */
export type HardwareAfter = z.infer<typeof HardwareAfterSchema>;
/** A judgment page's continuation: the last execution's recorded instant and id. */
const JudgmentAfterSchema = z.tuple([z.iso.datetime({ offset: true }), z.string().min(1)]);
const id = z.string().min(1).max(256);
/** A Model version a judgment may be read for: its server-minted UID. */
const uid = z.string().regex(/^[A-Za-z0-9_-]{1,128}$/);
/** A resolved native output table: a dotted lower-case Bifrost name, as the server resolved it. */
const tableName = z.string().regex(/^[a-z][a-z0-9_]*(\.[a-z][a-z0-9_]*){1,3}$/);

/**
 * One workspace read. `query` objects pass to the tracking owner unchanged,
 * which refuses any field outside its closed shape.
 */
export const ExperimentReadSchema = z.discriminatedUnion('read', [
  z.object({ read: z.literal('runs'), query: z.record(z.string(), z.unknown()) }).strict(),
  z.object({ read: z.literal('run'), run_id: id }).strict(),
  z.object({ read: z.literal('metric'), run_id: id, name: z.string().min(1).max(1024), query: z.record(z.string(), z.unknown()) }).strict(),
  z.object({ read: z.literal('files'), run_id: id, query: z.record(z.string(), z.unknown()) }).strict(),
  z.object({ read: z.literal('preview'), card_uid: uid, relative_path: z.string().min(1).max(4096), selection: z.unknown() }).strict(),
  z.object({ read: z.literal('hardware'), experiment_uid: uid, run_id: id, after: HardwareAfterSchema.optional() }).strict(),
  z.object({ read: z.literal('judgments'), models: z.array(uid).min(1).max(20), since: z.iso.datetime({ offset: true }), after: JudgmentAfterSchema.optional() }).strict(),
  z
    .object({ read: z.literal('tables'), experiment_uid: uid, run_id: id, after: z.string().min(1).max(4096).optional(), path: z.string().min(1).max(4096).optional() })
    .strict()
    .refine((read) => read.after === undefined || read.path === undefined, { message: 'a table lookup by path does not page', path: ['after'] }),
  z.object({ read: z.literal('output'), table_name: tableName, run_id: id }).strict()
]);

/** One validated workspace read. */
export type ExperimentRead = z.infer<typeof ExperimentReadSchema>;

/** The most reads one workspace request may carry: a selected Run and two compared ones, each with its own reads. */
export const MAX_EXPERIMENT_READS = 12;

/** The hardware sample columns a chart needs: the recorded series identity, the sample and its continuation. */
const HARDWARE =
  'SELECT name, value, observed_at, run_sequence, record_ordinal FROM bifrost.experiments.hardware ' +
  'WHERE experiment_card_uid = $1 AND run_id = $2';
const HARDWARE_ORDER = ` ORDER BY observed_at, run_sequence, record_ordinal LIMIT ${HARDWARE_PAGE}`;

/**
 * A Run's recorded output references whose paths match `paths` (a predicate
 * on `$3`, or none), each path's current selection (the greatest Run
 * sequence and record ordinal) first; a path whose current selection is a
 * file is not a native table.
 */
const outputs = (paths: string) =>
  'SELECT path, table_uid, table_name, recorded_at FROM (SELECT path, kind, table_uid, table_name, recorded_at, ' +
  'row_number() OVER (PARTITION BY path ORDER BY run_sequence DESC, record_ordinal DESC) AS selection ' +
  `FROM bifrost.experiments.artifacts WHERE experiment_card_uid = $1 AND run_id = $2${paths}) AS outputs ` +
  "WHERE selection = 1 AND kind = 'table'";

/**
 * The executor read `read` names. A hardware page continues strictly after
 * its last sample in the owner's (observed instant, Run sequence, record
 * ordinal) order, so pages never repeat or skip a sample. Judgments are each
 * exact Model version's executions recorded since `since`, with the result
 * each execution's latest checkpoint selected, newest first. Native table
 * references page in path order, continuing strictly after the last path;
 * a lookup by `path` reads that one path's reference, so a link to a table
 * on a later page resolves without paging.
 */
export function planExperimentRead(read: ExperimentRead): WireRequest {
  switch (read.read) {
    case 'runs':
      return { op: 'experiments.search_runs', ...(read.query as CardTypes.RunQuery) };
    case 'run':
      return { op: 'experiments.get_run', run_id: read.run_id };
    case 'metric':
      return { op: 'experiments.metric_history', run_id: read.run_id, name: read.name, ...(read.query as CardTypes.MetricHistoryQuery) };
    case 'files':
      return { op: 'experiments.run_files', run_id: read.run_id, ...(read.query as CardTypes.RunFilesQuery) };
    case 'preview':
      return { op: 'cards.preview_file', card_uid: read.card_uid, relative_path: read.relative_path, selection: read.selection as CardTypes.ArtifactSelection2 };
    case 'hardware': {
      const params = [read.experiment_uid, read.run_id];
      if (!read.after) return { op: 'bifrost.query', sql: HARDWARE + HARDWARE_ORDER, params, max_rows: HARDWARE_PAGE };
      const [at, sequence, ordinal] = read.after;
      const after =
        ' AND (observed_at > $3::timestamptz OR (observed_at = $3::timestamptz AND (run_sequence > $4 OR (run_sequence = $4 AND record_ordinal > $5))))';
      return { op: 'bifrost.query', sql: HARDWARE + after + HARDWARE_ORDER, params: [...params, at, Number(sequence), Number(ordinal)], max_rows: HARDWARE_PAGE };
    }
    case 'judgments': {
      const models = read.models.map((_, index) => `$${index + 2}`).join(', ');
      const next = read.models.length + 2;
      const after = read.after ? ` AND (recorded_at < $${next}::timestamptz OR (recorded_at = $${next}::timestamptz AND execution_id < $${next + 1}))` : '';
      const sql =
        'SELECT subject_name, subject_version, subject_card_uid, execution_id, recorded_at, verifier_card_uid, verdict, status, ended_at ' +
        `FROM ${EXECUTIONS} WHERE recorded_at >= $1::timestamptz AND subject_kind = 'Model' AND subject_card_uid IN (${models})${after} ` +
        `ORDER BY recorded_at DESC, execution_id DESC LIMIT ${JUDGMENT_PAGE}`;
      return { op: 'bifrost.query', sql, params: [read.since, ...read.models, ...(read.after ?? [])], max_rows: JUDGMENT_PAGE };
    }
    case 'tables': {
      const params = [read.experiment_uid, read.run_id];
      if (read.path !== undefined) return { op: 'bifrost.query', sql: `${outputs(' AND path = $3')} LIMIT 1`, params: [...params, read.path], max_rows: 1 };
      if (read.after === undefined) return { op: 'bifrost.query', sql: `${outputs('')} ORDER BY path LIMIT ${TABLE_PAGE}`, params, max_rows: TABLE_PAGE };
      return { op: 'bifrost.query', sql: `${outputs(' AND path > $3')} ORDER BY path LIMIT ${TABLE_PAGE}`, params: [...params, read.after], max_rows: TABLE_PAGE };
    }
    case 'output':
      return { op: 'bifrost.query', sql: `SELECT * FROM ${read.table_name} WHERE run_id = $1 LIMIT ${OUTPUT_ROWS}`, params: [read.run_id], max_rows: OUTPUT_ROWS };
  }
}

/** Validate untrusted workspace reads; a `Problem` names the first refused read and field. */
export function validateExperimentReads(reads: unknown): ExperimentRead[] | Problem {
  if (!Array.isArray(reads) || reads.length === 0 || reads.length > MAX_EXPERIMENT_READS)
    return wyrdProblem('validation', `Experiment reads: between 1 and ${MAX_EXPERIMENT_READS} reads are required`);
  const valid: ExperimentRead[] = [];
  for (const [index, read] of reads.entries()) {
    const parsed = ExperimentReadSchema.safeParse(read);
    if (!parsed.success) {
      const [issue] = parsed.error.issues;
      return wyrdProblem('validation', `Experiment reads.${index}${issue.path.length ? `.${issue.path.join('.')}` : ''}: ${issue.message}`);
    }
    valid.push(parsed.data);
  }
  return valid;
}

/** The last row of a hardware page as its continuation, or `undefined` when the page was not full. */
export function hardwareAfter(page: QueryResult): HardwareAfter | undefined {
  if (page.rows.length < HARDWARE_PAGE) return undefined;
  const last = page.rows[page.rows.length - 1];
  return [String(last[2]), last[3] as number | string, last[4] as number | string];
}

/** The last path of a full native table reference page as its continuation, or `undefined` when the page was not full. */
export function tablesAfter(page: QueryResult): string | undefined {
  if (page.rows.length < TABLE_PAGE) return undefined;
  return String(page.rows[page.rows.length - 1][0]);
}

/** A recorded parameter's type label. */
export function parameterType(value: CardTypes.ParameterValue | undefined): string {
  return value?.type ?? 'not recorded';
}

/** A recorded parameter's value as text; JSON values are compact JSON, and an absent one says so. */
export function parameterText(value: CardTypes.ParameterValue | undefined): string {
  if (value === undefined) return 'not recorded';
  return value.type === 'json' ? JSON.stringify(value.value) : String(value.value);
}

/** An exact Card reference as `name@version`. */
export function cardLabel(ref: Pick<CardRef, 'name' | 'version'>): string {
  return `${ref.name}@${ref.version}`;
}
