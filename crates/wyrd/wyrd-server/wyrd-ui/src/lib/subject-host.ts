/**
 * The observed evidence of one exact Model or Data version: the telemetry
 * whose records name it, and the drift reports of the Verifiers bound to it.
 * A Model's drift is the results judging it; a Data Card's is the results of
 * the Verifiers whose relationships name it, its baseline readers. Each read
 * is the viewer's own, so one refusal is only its section's state.
 */
import { loadStatStrip, resolveRange, type AbsoluteRange, type CardRef, type Loaded, type RegisteredCard, type StatStripProps } from 'wyrd-ai-ui/loaders';
import { readDrift, type DriftWindow, type ReadContext } from '$lib/overview';

/** How far back a Model's telemetry reads. */
export const TELEMETRY_WINDOW = '6h';
/** How far back drift reads: scheduled drift runs as rarely as daily. */
export const DRIFT_WINDOW = '30d';

/** The observed sections of a Model or Data page. */
export interface SubjectSections {
  readonly drift: Loaded<readonly DriftWindow[]>;
  readonly driftWindow: AbsoluteRange;
  /** Each Verifier a drift report may name, by UID, from the Card's relationships. */
  readonly verifiers: Readonly<Record<string, CardRef>>;
  /** Spans, errors and Gateway use whose `subject_card_uid` is this Model; absent on Data. */
  readonly telemetry: StatStripProps | undefined;
}

/**
 * Read the observed sections of exact Model or Data `card`; undefined for any
 * other kind or a Card without a UID.
 */
export async function loadSubjectSections(context: ReadContext, card: RegisteredCard): Promise<SubjectSections | undefined> {
  const uid = card.metadata.uid;
  if ((card.kind !== 'Model' && card.kind !== 'Data') || !uid) return undefined;
  const driftWindow = resolveRange({ last: DRIFT_WINDOW });
  const edges = [...(card.relationships?.outbound_refs ?? []), ...(card.relationships?.inbound_refs ?? [])];
  const verifiers = Object.fromEntries(edges.flatMap((edge) => (edge.ref.kind === 'Verifier' && edge.ref.uid ? [[edge.ref.uid, edge.ref]] : [])));
  const baselines = card.kind === 'Data' ? (card.relationships?.inbound_refs ?? []).flatMap((edge) => (edge.ref.kind === 'Verifier' && edge.ref.uid ? [edge.ref.uid] : [])) : [];
  const [drift, telemetry] = await Promise.all([
    card.kind === 'Model' ? readDrift(context, driftWindow, { column: 'subject_card_uid', uids: [uid] }) : readDrift(context, driftWindow, { column: 'verifier_card_uid', uids: baselines }),
    card.kind === 'Model'
      ? (loadStatStrip(
          { stats: ['spans', 'errors', 'duration_p95', 'calls', 'tokens'], scope: { column: 'subject_card_uid', uid }, range: { last: TELEMETRY_WINDOW } },
          { ...context }
        ) as Promise<StatStripProps>)
      : undefined
  ]);
  return { drift, driftWindow, verifiers, telemetry };
}
