import type { ShouldRevalidateFunctionArgs } from 'react-router';

/**
 * Selecting a span changes only the `span` search param, and its record is read by a fetcher,
 * so that navigation re-runs no route loader. Every other navigation keeps the default.
 */
export function exceptSpanSelection({ currentUrl, nextUrl, formMethod, defaultShouldRevalidate }: ShouldRevalidateFunctionArgs) {
  if (formMethod || currentUrl.pathname !== nextUrl.pathname || currentUrl.search === nextUrl.search) return defaultShouldRevalidate;
  const rest = (url: URL) => {
    const params = new URLSearchParams(url.search);
    params.delete('span');
    return params.toString();
  };
  return rest(currentUrl) === rest(nextUrl) ? false : defaultShouldRevalidate;
}
