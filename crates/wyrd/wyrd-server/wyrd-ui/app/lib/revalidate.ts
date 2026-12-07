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
      return params.toString();
    };
    return rest(currentUrl) === rest(nextUrl) ? false : defaultShouldRevalidate;
  };
}

/** Selecting a span changes only the `span` search param, and its record is read by a fetcher. */
export const exceptSpanSelection = exceptParams('span');
