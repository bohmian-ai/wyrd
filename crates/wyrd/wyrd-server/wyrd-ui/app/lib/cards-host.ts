/**
 * The Cards pages' URL state: inventory filters and page cursor, and one exact
 * Card's reference, tab, open version chooser, version page, comparison and
 * related-Card pages. Every field round-trips through the URL, so reload and
 * Back restore the same view.
 */
import type { CardInventoryInput, CardRef } from 'wyrd-ai-ui/loaders';

/** The inventory input a URL names; the catalog schema validates it before any read. */
export function readInventory(params: URLSearchParams): Record<string, unknown> {
  return Object.fromEntries(
    Object.entries({
      query: params.get('q') ?? undefined,
      kind: params.get('kind') ?? undefined,
      status: params.get('status') ?? undefined,
      include_prerelease: params.get('prerelease') === '1' ? true : undefined,
      cursor: params.get('cursor') ?? undefined
    }).filter(([, value]) => value !== undefined)
  );
}

/** The inventory URL search for `input`; filters without `cursor` start from the first page. */
export function writeInventory(input: CardInventoryInput): string {
  const params = new URLSearchParams();
  if (input.query) params.set('q', input.query);
  if (input.kind) params.set('kind', input.kind);
  if (input.status) params.set('status', input.status);
  if (input.include_prerelease) params.set('prerelease', '1');
  if (input.cursor) params.set('cursor', input.cursor);
  const search = params.toString();
  return search ? `?${search}` : '';
}

/** Detail tabs every Card has, the Prompt's added Versions tab, and the Verifier's Graph in place of Overview. */
export const CARD_TABS = [
  { id: 'overview', label: 'Overview' },
  { id: 'files', label: 'Files' },
  { id: 'yaml', label: 'YAML' }
] as const;
export const PROMPT_TABS = [CARD_TABS[0], { id: 'versions', label: 'Versions' }, CARD_TABS[1], CARD_TABS[2]] as const;
export const VERIFIER_TABS = [{ id: 'overview', label: 'Graph' }, CARD_TABS[1], CARD_TABS[2]] as const;
/** A Service page: its overview, its charts, every registered version and the YAML. */
export const SERVICE_TABS = [CARD_TABS[0], { id: 'charts', label: 'Charts' }, PROMPT_TABS[1], CARD_TABS[2]] as const;
/** A Model or Data page: its overview, every registered version and the YAML. */
export const SUBJECT_TABS = [CARD_TABS[0], PROMPT_TABS[1], CARD_TABS[2]] as const;

/** One exact Card page's state beyond its reference; each field is its own URL parameter. */
export interface DetailState {
  readonly tab?: string;
  /** The header's version chooser is open, on the page `cursor` continues to; absent `cursor` is the first. */
  readonly chooser?: { readonly cursor?: string };
  /** The Versions tab's page; absent is the first. */
  readonly versions?: string;
  /** The exact Prompt version compared with, and its UID when known. */
  readonly compare?: string;
  readonly compareUid?: string;
  /** The overview's related-Card page (UsedBy, RunsOn or an Agent's Prompts), and the Relationships page. */
  readonly related?: string;
  readonly inbound?: string;
}

/** The state a detail URL names; the panel schemas validate each value before any read. */
export function readDetail(params: URLSearchParams): DetailState {
  const get = (name: string) => params.get(name) || undefined;
  return {
    tab: get('tab'),
    ...(params.has('chooser') ? { chooser: { cursor: get('chooser') } } : {}),
    versions: get('versions'),
    compare: get('compare'),
    compareUid: get('compare') && get('compare_uid'),
    related: get('related'),
    inbound: get('inbound')
  };
}

/** The detail URL search for one exact Card, each value encoded on its own. */
export function writeDetail(ref: CardRef, extra: DetailState = {}): string {
  const params = new URLSearchParams({ kind: ref.kind, name: ref.name, version: ref.version });
  if (ref.uid) params.set('uid', ref.uid);
  if (extra.tab && extra.tab !== 'overview') params.set('tab', extra.tab);
  if (extra.chooser) params.set('chooser', extra.chooser.cursor ?? '');
  if (extra.versions) params.set('versions', extra.versions);
  if (extra.compare) params.set('compare', extra.compare);
  if (extra.compare && extra.compareUid) params.set('compare_uid', extra.compareUid);
  if (extra.related) params.set('related', extra.related);
  if (extra.inbound) params.set('inbound', extra.inbound);
  return `?${params}`;
}
