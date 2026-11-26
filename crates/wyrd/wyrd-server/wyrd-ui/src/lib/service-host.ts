/**
 * The exact Service a Service page shows, and the population every Service
 * section binds: the selected Service UID and the exact UIDs of its directly
 * declared components. Read once from the Card the page already loaded, so
 * every section, and every page that receives it, scopes the same records.
 */
import { resolveRange, runsWhen, type AbsoluteRange, type CardRef, type Loaded, type RegisteredCard } from 'wyrd-ai-ui/loaders';
import type { CardTypes } from 'wyrd-ai';
import { nameVerifiers, occurrenceKey, readServiceTelemetry, readVerification, type Attention, type Occurrence, type Query, type ReadContext, type ServiceTelemetry, type Verdicts } from '$lib/overview';

/** One directly declared component: the alias its Service gave it and its exact reference. */
export interface ServiceComponentRef {
  readonly alias: string | null;
  readonly ref: CardRef;
  /** The exact version's server-minted UID; null when the server returned none. */
  readonly uid: string | null;
}

/** The exact Service selection and its component population. */
export interface ServiceSelection {
  readonly service: { readonly ref: CardRef; readonly uid: string };
  readonly components: readonly ServiceComponentRef[];
}

/**
 * The selection of the exact Service Card read at `version`: its own UID and, from the
 * server-derived outbound relationships, each exact component the Service
 * names by alias. Undefined for any other kind or a Card without a UID.
 */
export function serviceSelection(card: RegisteredCard, version: string): ServiceSelection | undefined {
  if (card.kind !== 'Service' || !card.metadata.uid) return undefined;
  const aliases = new Set((card.spec.components ?? []).map((component) => component.alias));
  const components = (card.relationships?.outbound_refs ?? [])
    .filter((edge) => edge.alias != null && aliases.has(edge.alias))
    .map((edge): ServiceComponentRef => ({ alias: edge.alias ?? null, ref: edge.ref, uid: edge.ref.uid ?? null }));
  return {
    service: { ref: { kind: 'Service', name: card.metadata.name, version, uid: card.metadata.uid }, uid: card.metadata.uid },
    components
  };
}

/** The UIDs a Service population binds: the Service, then each component with one. */
export function populationUids(selection: ServiceSelection): readonly string[] {
  return [selection.service.uid, ...selection.components.flatMap((component) => (component.uid ? [component.uid] : []))];
}

/** How far back every Service section reads. */
export const SERVICE_WINDOW = '6h';

/** One declared verification binding on the Service or one of its components. */
export interface ServiceBinding {
  /** The bound Verifier as authored, with its exact UID when a relationship names it. */
  readonly verifier: CardRef | undefined;
  /** The authored reference when it is not an exact Card reference. */
  readonly authored: string;
  /** The component alias the binding is attached to; null on the Service itself. */
  readonly alias: string | null;
  /** The exact UID of the subject the binding judges: the Service itself or its component; null when the server returned none. */
  readonly subject: string | null;
  readonly kind: string;
  readonly runsOn: string;
  readonly onFailure: readonly string[];
}

/** Every section of a Service Overview, from one verification read and the Service's telemetry reads. */
export interface ServiceSections {
  readonly window: AbsoluteRange;
  readonly attention: Loaded<readonly (Attention & { readonly verifier: CardRef | undefined })[]>;
  /** Recorded verdicts per judged subject UID among the population. */
  readonly subjects: Loaded<ReadonlyMap<string, Verdicts>>;
  /** Recorded verdicts per binding occurrence, keyed by {@link occurrenceKey}: one Verifier judging one subject under this Service. */
  readonly occurrences: Loaded<ReadonlyMap<string, Verdicts>>;
  /** The one query every verification section came from. */
  readonly verification: Query;
  /** The records whose `workload_card_uid` is this Service, one read per source. */
  readonly telemetry: ServiceTelemetry;
  readonly bindings: readonly ServiceBinding[];
}

/** An authored reference as a reader sees it: the exact `name@version`, a sibling, an inline spec or the reference string. */
function authored(ref: unknown): string {
  if (typeof ref === 'string') return ref;
  if (ref && typeof ref === 'object') {
    if ('version' in ref && 'name' in ref) return `${ref.name}@${ref.version}`;
    if ('sibling' in ref) return `sibling ${JSON.stringify(ref.sibling)}`;
  }
  return 'inline';
}

/**
 * The declared verification bindings of the Service and each component, each
 * Verifier resolved to the exact UID its server-derived relationship names and
 * each binding to the exact subject UID of its occurrence in `selection`.
 */
export function serviceBindings(card: RegisteredCard, selection: ServiceSelection): ServiceBinding[] {
  const spec = card.spec as CardTypes.ServiceSpec;
  const verifiers = (card.relationships?.outbound_refs ?? []).map((edge) => edge.ref).filter((ref) => ref.kind === 'Verifier');
  const binding = (alias: string | null, kind: string) => (each: CardTypes.VerificationBinding): ServiceBinding => {
    const ref = typeof each.verifier === 'object' && 'version' in each.verifier ? each.verifier : undefined;
    return {
      verifier: ref && verifiers.find((found) => found.name === ref.name && found.version === ref.version),
      authored: authored(each.verifier),
      alias,
      subject: alias === null ? selection.service.uid : (selection.components.find((component) => component.alias === alias)?.uid ?? null),
      kind,
      runsOn: runsWhen(each.runs_on),
      onFailure: (each.on_failure ?? []).map(authored)
    };
  };
  return [
    ...(spec.verified_by ?? []).map(binding(null, 'Service')),
    ...(spec.components ?? []).flatMap((component) => {
      const kind = typeof component.ref === 'object' && 'kind' in component.ref ? component.ref.kind : 'component';
      return (component.verified_by ?? []).map(binding(component.alias, kind));
    })
  ];
}

/**
 * Read every Service Overview section for `selection` over the last
 * {@link SERVICE_WINDOW}: one verification read of the results this Service
 * owns judging the population, giving the failed groups, the verdicts per
 * subject and per binding occurrence, and the telemetry reads of records whose
 * `workload_card_uid` is the Service, all concurrent. A Verifier a failed
 * group names is named from the bindings; only one no binding names is read.
 * Each read is independent, so one refusal is only its sections' state.
 */
export async function loadServiceSections(context: ReadContext, card: RegisteredCard, selection: ServiceSelection): Promise<ServiceSections> {
  const window = resolveRange({ last: SERVICE_WINDOW });
  const population = populationUids(selection);
  const bindings = serviceBindings(card, selection);
  const bound = new Map(bindings.flatMap((binding) => (binding.verifier?.uid ? [[binding.verifier.uid, binding.verifier] as const] : [])));
  const occurrences = new Map<string, Occurrence>();
  for (const binding of bindings)
    if (binding.verifier?.uid && binding.subject) {
      const occurrence = { verifier: binding.verifier.uid, subject: binding.subject };
      occurrences.set(occurrenceKey(occurrence), occurrence);
    }
  const [verification, telemetry] = await Promise.all([
    readVerification(context, window, { workload: selection.service.uid, subjects: population, by: { subject: population, binding: [...occurrences.values()] } }),
    readServiceTelemetry(context, window, selection.service.uid)
  ]);
  const { query, ...read } = verification;
  if (read.state !== 'populated') {
    const refused = read.state === 'empty' ? { ...read, data: [] } : read;
    return { window, attention: refused, subjects: read as Loaded<never>, occurrences: read as Loaded<never>, verification: query, telemetry, bindings };
  }
  const { attention, verdicts } = read.data;
  const unnamed = attention.map((item) => item.verifier_card_uid).filter((uid) => !bound.has(uid));
  const names = new Map([...bound, ...(await nameVerifiers(context, unnamed))]);
  return {
    window,
    attention: attention.length
      ? { state: 'populated', data: attention.map((item) => ({ ...item, verifier: names.get(item.verifier_card_uid) })) }
      : { state: 'empty', data: [], reason: 'No result judging this Service or a component failed in this range.' },
    subjects: { state: 'populated', data: verdicts.subject },
    occurrences: { state: 'populated', data: verdicts.binding },
    verification: query,
    telemetry,
    bindings
  };
}
