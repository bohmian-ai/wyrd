/**
 * The exact Service a Service page shows, and the population every Service
 * section binds: the selected Service UID and the exact UIDs of its directly
 * declared components. Read once from the Card the page already loaded, so
 * every section, and every page that receives it, scopes the same records.
 */
import type { CardRef, RegisteredCard } from 'wyrd-ai-ui/loaders';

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
