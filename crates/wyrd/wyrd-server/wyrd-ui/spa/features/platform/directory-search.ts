/** The URL state a platform directory restores on return. */

/** What a directory URL keeps. */
export type DirectorySearch = { readonly q?: string; readonly status?: string; readonly after?: string; readonly selected?: string };

/** Read a directory URL, dropping anything it does not know. */
export function parseDirectorySearch(search: Record<string, unknown>): DirectorySearch {
  const text = (value: unknown) => (typeof value === 'string' || typeof value === 'number' ? String(value) || undefined : undefined);
  return { q: text(search.q)?.slice(0, 128), status: text(search.status), after: text(search.after), selected: text(search.selected) };
}
