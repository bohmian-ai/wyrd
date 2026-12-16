// Two kinds of preview state.
//
// `env` is the environment the reviewer is previewing: colour mode, self-hosted or SaaS, the reader's billing
// permission, the SaaS plan's policy, the price catalog's freshness, the platform telemetry backend
// and the tenant Observe Overview's data state. It lives in the
// page's query string (`?mode=light&deploy=saas`), so reloads and screenshots keep it, and it is never product state.
//
// `loc` is the page itself: the hash route and its parameters (`#/settings/gateway?tab=pricing`), which a product page
// would keep in its URL.

export const ENV = {
  mode: ['dark', 'light'],
  deploy: ['self-hosted', 'saas'],
  billing: ['authorized', 'admin-only'],
  plan: ['overage', 'hard-cap'],
  catalog: ['current', 'stale'],
  telemetry: ['live', 'stale', 'unconfigured', 'denied'],
  observe: ['populated', 'empty', 'partial', 'error', 'denied'],
};

const search = () => new URLSearchParams(location.search);
const pick = (key) => {
  const value = search().get(key);
  return ENV[key].includes(value) ? value : ENV[key][0];
};

export const env = $state(Object.fromEntries(Object.keys(ENV).map((key) => [key, pick(key)])));

export function setEnv(key, value) {
  env[key] = value;
  const params = search();
  if (value === ENV[key][0]) params.delete(key);
  else params.set(key, value);
  const query = params.toString();
  history.replaceState(null, '', `${location.pathname}${query ? `?${query}` : ''}${location.hash}`);
}

const readHash = () => {
  const [path, query] = location.hash.replace(/^#\/?/, '').split('?');
  return { route: path || 'home', params: Object.fromEntries(new URLSearchParams(query ?? '')) };
};

export const loc = $state(readHash());
window.addEventListener('hashchange', () => Object.assign(loc, readHash()));

/** A hash link to `route` with `params`; empty values are dropped. */
export function href(route, params = {}) {
  const query = new URLSearchParams(Object.entries(params).filter(([, v]) => v !== undefined && v !== null && v !== ''));
  return `#/${route}${query.size ? `?${query}` : ''}`;
}

/** The current page with some parameters changed (`null` removes one). */
export const here = (patch) => href(loc.route, { ...loc.params, ...patch });
