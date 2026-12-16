import type { ShouldRevalidateFunctionArgs } from 'react-router';

/**
 * A navigation that changes only the `overlays` search params (a drawer, a
 * dialog, a client-side filter) re-runs no route loader. Every other
 * navigation keeps the default.
 */
export function exceptParams(...overlays: string[]) {
  return ({ currentUrl, nextUrl, formMethod, defaultShouldRevalidate }: ShouldRevalidateFunctionArgs) => {
    if (formMethod || currentUrl.pathname !== nextUrl.pathname || currentUrl.search === nextUrl.search) return defaultShouldRevalidate;
    const rest = (url: URL) => {
      const params = new URLSearchParams(url.search);
      for (const name of overlays) params.delete(name);
      // Equal params in another order name the same read.
      params.sort();
      return params.toString();
    };
    return rest(currentUrl) === rest(nextUrl) ? false : defaultShouldRevalidate;
  };
}

/** The window a board last pinned: the entry's search params before, and the `at` it added. */
let pinned: { readonly search: string; readonly at: string } | undefined;

/** Record that the entry with search params `search` shows a list read over the window ending `at`, which the board is about to add to its URL. */
export function pinWindow(search: string, at: string): void {
  pinned = { search, at };
}

/**
 * A board's revalidation: `exceptParams(...overlays)`, and the navigation
 * that adds to an entry the window its shown list was read over
 * (`pinWindow`) re-runs no loader. Any other `at` reads its window.
 */
export function boardRevalidation(...overlays: string[]) {
  const except = exceptParams(...overlays);
  return (args: ShouldRevalidateFunctionArgs) => {
    const { currentUrl, nextUrl, formMethod } = args;
    const at = nextUrl.searchParams.get('at');
    if (!formMethod && at !== null && currentUrl.pathname === nextUrl.pathname && pinned?.search === currentUrl.searchParams.toString() && pinned.at === at) {
      const rest = new URLSearchParams(nextUrl.search);
      rest.delete('at');
      if (rest.toString() === currentUrl.searchParams.toString()) return false;
    }
    return except(args);
  };
}
