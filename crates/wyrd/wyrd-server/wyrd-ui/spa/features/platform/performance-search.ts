/** The URL state of Performance and of the operational traces opened from it. */
import type { TraceViewKind } from '@spa/generated/contracts';

export const SECTIONS = [
  { id: 'overview', label: 'Overview' },
  { id: 'memory', label: 'Memory' },
  { id: 'verification', label: 'Verification' },
  { id: 'bifrost', label: 'Bifrost' },
  { id: 'gateway', label: 'Gateway' },
] as const;
export type Section = (typeof SECTIONS)[number]['id'];

/** The offered ranges and the resolution each asks for; the server raises a step to fit. */
export const RANGES = [
  { value: '1h', label: 'Last 1 hour', seconds: 3_600, step: 120 },
  { value: '6h', label: 'Last 6 hours', seconds: 21_600, step: 600 },
  { value: '24h', label: 'Last 24 hours', seconds: 86_400, step: 1_800 },
  { value: '7d', label: 'Last 7 days', seconds: 604_800, step: 14_400 },
] as const;
export type Range = (typeof RANGES)[number]['value'];

/** What a Performance URL keeps; an absent section is Overview and an absent range is six hours. */
export type PerformanceSearch = { readonly section?: Section; readonly range?: Range; readonly replica?: string };

/** What an operational trace's URL keeps: where it was opened from, the view and the selected span. */
export type ServerTraceSearch = PerformanceSearch & { readonly view?: TraceViewKind; readonly span?: string };

/** A replica whose name reads as a number is still a name. */
const text = (value: unknown) => (typeof value === 'string' || typeof value === 'number' ? String(value) || undefined : undefined);

/** Read a Performance URL, dropping anything it does not know and spelling defaults by their absence. */
export function parsePerformanceSearch(search: Record<string, unknown>): PerformanceSearch {
  return {
    section: SECTIONS.find(({ id }) => id !== 'overview' && id === search.section)?.id,
    range: RANGES.find(({ value }) => value !== '6h' && value === search.range)?.value,
    replica: text(search.replica),
  };
}

/** Read an operational trace's URL the same way. */
export function parseServerTraceSearch(search: Record<string, unknown>): ServerTraceSearch {
  return {
    ...parsePerformanceSearch(search),
    view: search.view === 'tree' || search.view === 'graph' ? search.view : undefined,
    span: text(search.span),
  };
}
