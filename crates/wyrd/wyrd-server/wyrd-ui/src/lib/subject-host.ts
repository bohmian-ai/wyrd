/**
 * The observed evidence of one exact Model or Data version: the telemetry
 * whose records name it, and the drift reports of the Verifiers bound to it.
 * A Model's drift is the results judging it; a Data Card's is the results of
 * the Verifiers whose relationships name it, its baseline readers. Each read
 * is the viewer's own, so one refusal is only its section's state.
 */
import { failed, resolveRange, wyrdProblem, type AbsoluteRange, type CardRef, type Loaded, type RegisteredCard } from 'wyrd-ai-ui/loaders';
import { nameVerifiers, readDrift, readSubjectTelemetry, type DriftWindow, type ReadContext, type Sourced, type SubjectTelemetry } from '$lib/overview';
import { serviceBindings, serviceSelection } from '$lib/service-host';

/** How far back a Model's telemetry reads. */
export const TELEMETRY_WINDOW = '6h';
/** How far back drift reads: scheduled drift runs as rarely as daily. */
export const DRIFT_WINDOW = '30d';
/** The most owner Services one Model's drift reads for binding context. */
export const DRIFT_OWNERS = 5;

/** The Service binding a drift series ran under: its exact owner and the cadence it declares; `runsOn` is null when the owner declares no such binding. */
export interface DriftBinding {
  readonly service: CardRef;
  readonly runsOn: string | null;
}

/** The map key of one drift series' binding context. */
export const driftBindingKey = (window: Pick<DriftWindow, 'workload_card_uid' | 'verifier_card_uid'>) => `${window.workload_card_uid}:${window.verifier_card_uid}`;

/** The observed sections of a Model or Data page. */
export interface SubjectSections {
  readonly drift: Sourced<readonly DriftWindow[]>;
  readonly driftWindow: AbsoluteRange;
  /**
   * Each Verifier a drift report names, by UID: from the Card's relationships,
   * then one Verifier listing for those bound elsewhere, such as through a Service.
   */
  readonly verifiers: Readonly<Record<string, CardRef>>;
  /**
   * A Model's drift binding context per {@link driftBindingKey}, read from
   * each owner Service the results name; a refused owner read is its own
   * state. Empty on Data.
   */
  readonly bindings: Readonly<Record<string, Loaded<DriftBinding>>>;
  /** Spans, log records and metric points whose `subject_card_uid` is this Model; absent on Data. */
  readonly telemetry: Sourced<SubjectTelemetry> | undefined;
  readonly telemetryWindow: AbsoluteRange;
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
  const verifiers: Record<string, CardRef> = Object.fromEntries(edges.flatMap((edge) => (edge.ref.kind === 'Verifier' && edge.ref.uid ? [[edge.ref.uid, edge.ref]] : [])));
  const baselines = card.kind === 'Data' ? (card.relationships?.inbound_refs ?? []).flatMap((edge) => (edge.ref.kind === 'Verifier' && edge.ref.uid ? [edge.ref.uid] : [])) : [];
  const telemetryWindow = resolveRange({ last: TELEMETRY_WINDOW });
  const [drift, telemetry] = await Promise.all([
    card.kind === 'Model' ? readDrift(context, driftWindow, { column: 'subject_card_uid', uids: [uid] }) : readDrift(context, driftWindow, { column: 'verifier_card_uid', uids: baselines }),
    card.kind === 'Model' ? readSubjectTelemetry(context, telemetryWindow, uid) : undefined
  ]);
  const windows = drift.state === 'populated' ? drift.data : [];
  const unnamed = [...new Set(windows.map((window) => window.verifier_card_uid))].filter((each) => !verifiers[each]);
  const [names, bindings] = await Promise.all([
    unnamed.length ? nameVerifiers(context, unnamed) : new Map<string, CardRef>(),
    card.kind === 'Model' ? driftBindings(context, uid, windows) : {}
  ]);
  for (const [each, ref] of names) verifiers[each] = ref;
  return { drift, driftWindow, verifiers, bindings, telemetry, telemetryWindow };
}

/**
 * The binding each Model drift series ran under: one read of each distinct
 * owner Service the results name (at most {@link DRIFT_OWNERS}), and in its
 * declaration the binding of that exact Verifier on the component occurrence
 * whose UID is the Model. The cadence is the binding's declared `runs_on`,
 * never inferred from the windows.
 */
async function driftBindings(context: ReadContext, model: string, windows: readonly DriftWindow[]): Promise<Record<string, Loaded<DriftBinding>>> {
  const owners = [...new Set(windows.flatMap((window) => (window.workload_card_uid ? [window.workload_card_uid] : [])))];
  const read = owners.slice(0, DRIFT_OWNERS);
  const reads = read.length ? await context.executor.run(read.map((card_uid) => ({ op: 'cards.get_by_uid', kind: 'Service', card_uid }) as const), context.signal) : [];
  const bindings: Record<string, Loaded<DriftBinding>> = {};
  for (const window of windows) {
    const key = driftBindingKey(window);
    if (!window.workload_card_uid || bindings[key]) continue;
    const owner = reads[read.indexOf(window.workload_card_uid)];
    if (owner === undefined) bindings[key] = { state: 'error', problem: wyrdProblem('validation', `Drift reads at most ${DRIFT_OWNERS} owner Services`) };
    else if (!owner.ok) bindings[key] = failed(owner.problem);
    else {
      const service = owner.value;
      const selection = serviceSelection(service, service.metadata.version ?? '');
      const binding = selection && serviceBindings(service, selection).find((each) => each.verifier?.uid === window.verifier_card_uid && each.subject === model);
      bindings[key] = {
        state: 'populated',
        data: { service: { kind: 'Service', name: service.metadata.name, version: service.metadata.version ?? '', uid: service.metadata.uid ?? undefined }, runsOn: binding?.runsOn ?? null }
      };
    }
  }
  return bindings;
}
