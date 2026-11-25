/**
 * The exact Service a Service page shows, and the population every Service
 * section binds: the selected Service UID and the exact UIDs of its directly
 * declared components. Read once from the Card the page already loaded, so
 * every section, and every page that receives it, scopes the same records.
 */
import { loadStatStrip, resolveRange, runsWhen, type AbsoluteRange, type CardRef, type Loaded, type RegisteredCard, type StatStripProps } from 'wyrd-ai-ui/loaders';
import type { CardTypes } from 'wyrd-ai';
import { nameVerifiers, readAttention, readComponentActivity, readVerdicts, type Attention, type ComponentActivity, type ReadContext, type Verdicts } from '$lib/overview';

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
  readonly kind: string;
  readonly runsOn: string;
  readonly onFailure: readonly string[];
}

/** Every section of a Service Overview, each read on its own as the viewer. */
export interface ServiceSections {
  readonly window: AbsoluteRange;
  readonly attention: Loaded<readonly (Attention & { readonly verifier: CardRef | undefined })[]>;
  readonly signals: StatStripProps;
  /** Recorded verdicts per judged subject UID among the population. */
  readonly subjects: Loaded<ReadonlyMap<string, Verdicts>>;
  readonly byComponent: Loaded<ReadonlyMap<string | null, ComponentActivity>>;
  readonly bindings: readonly ServiceBinding[];
  /** Recorded verdicts per Verifier UID among results judging the population. */
  readonly verifiers: Loaded<ReadonlyMap<string, Verdicts>>;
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
 * Verifier resolved to the exact UID its server-derived relationship names.
 */
export function serviceBindings(card: RegisteredCard): ServiceBinding[] {
  const spec = card.spec as CardTypes.ServiceSpec;
  const verifiers = (card.relationships?.outbound_refs ?? []).map((edge) => edge.ref).filter((ref) => ref.kind === 'Verifier');
  const binding = (alias: string | null, kind: string) => (each: CardTypes.VerificationBinding): ServiceBinding => {
    const ref = typeof each.verifier === 'object' && 'version' in each.verifier ? each.verifier : undefined;
    return {
      verifier: ref && verifiers.find((found) => found.name === ref.name && found.version === ref.version),
      authored: authored(each.verifier),
      alias,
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
 * {@link SERVICE_WINDOW}. Verification reads results judging the population;
 * telemetry reads records whose `workload_card_uid` is the Service. Each read
 * is independent, so one refusal is only its section's state.
 */
export async function loadServiceSections(context: ReadContext, card: RegisteredCard, selection: ServiceSelection): Promise<ServiceSections> {
  const window = resolveRange({ last: SERVICE_WINDOW });
  const population = populationUids(selection);
  const bindings = serviceBindings(card);
  const [attention, signals, subjects, byComponent, verifiers] = await Promise.all([
    readAttention(context, window, population),
    loadStatStrip(
      { stats: ['traces', 'errors', 'duration_p95', 'log_errors', 'tokens'], scope: { column: 'workload_card_uid', uid: selection.service.uid }, range: { last: SERVICE_WINDOW } },
      { ...context }
    ) as Promise<StatStripProps>,
    readVerdicts(context, window, 'subject_card_uid', { column: 'subject_card_uid', uids: population }),
    readComponentActivity(context, window, selection.service.uid),
    readVerdicts(context, window, 'verifier_card_uid', { column: 'subject_card_uid', uids: population })
  ]);
  const names = attention.state === 'populated' ? await nameVerifiers(context, attention.data.map((item) => item.verifier_card_uid)) : new Map<string, CardRef>();
  return {
    window,
    attention: attention.state === 'populated' ? { ...attention, data: attention.data.map((item) => ({ ...item, verifier: names.get(item.verifier_card_uid) })) } : attention.state === 'empty' ? { ...attention, data: [] } : attention,
    signals,
    subjects,
    byComponent,
    bindings,
    verifiers
  };
}
