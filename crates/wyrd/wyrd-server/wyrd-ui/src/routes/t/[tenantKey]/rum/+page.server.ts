import { isHttpError } from '@sveltejs/kit';
import type { CardTypes } from 'wyrd-ai';
import { id, read } from '$lib/server/admin';
import { reject } from '$lib/server/auth/session';
import { problem, safeProblem, type WyrdProblem } from '$lib/server/problem';
import { readRum, rumWindow } from '$lib/rum-host';
import type { PageServerLoad } from './$types';

/** One read's answer, or the safe problem it was refused with. */
type Section<T> = { readonly value: T; readonly problem?: undefined } | { readonly value?: undefined; readonly problem: WyrdProblem };

/** Await `answer` as a section: a refusal is that section's content, not the page's. */
async function section<T>(answer: Promise<T>): Promise<Section<T>> {
  try {
    return { value: await answer };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { problem: cause.status === 404 ? problem('notFound') : safeProblem(cause) };
  }
}

/**
 * The Browser explorer as this session: the tenant's RUM applications, the
 * URL's view of one application over its trailing ingestion range, and the
 * open session timeline or error. A named application's reads run together
 * with the application list; only a URL without one waits for the list to
 * pick its first application. The server authorizes, bounds and aggregates
 * every read; one refused read becomes that section's problem.
 */
export const load: PageServerLoad = async ({ locals, url }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  const state = readRum(url.searchParams);
  const window = rumWindow(state.range, Date.now());
  const listing = section(read<CardTypes.RumApplicationList>(session, '/rum/applications'));
  const name = state.app ?? (await listing).value?.applications[0]?.name;
  const at = (path: string) => `/rum/applications/${id(name ?? '')}${path}?${new URLSearchParams(window)}`;
  const view = <T>(tab: typeof state.tab) => (name && state.tab === tab ? section(read<T>(session, at(`/${tab}`))) : null);
  const [applications, sessions, errors, performance, timeline, error] = await Promise.all([
    listing,
    view<CardTypes.RumSessionList>('sessions'),
    view<CardTypes.RumErrorGroupList>('errors'),
    view<CardTypes.RumPerformance>('performance'),
    name && state.session && !state.error ? section(read<CardTypes.RumSessionTimeline>(session, at(`/sessions/${id(state.session)}`))) : null,
    name && state.error ? section(read<CardTypes.RumErrorDetail>(session, at(`/errors/${id(state.error)}`))) : null
  ]);
  const application = applications.value?.applications.find((each) => each.name === name) ?? null;
  return { state, window, applications, application, sessions, errors, performance, timeline, error };
};
