/** Minimal shim for SvelteKit's `getRequestEvent()` used by `upstream.ts` `stateSource()`. */
export function getRequestEvent(): { getClientAddress: () => string } {
  return { getClientAddress: () => '127.0.0.1' };
}
