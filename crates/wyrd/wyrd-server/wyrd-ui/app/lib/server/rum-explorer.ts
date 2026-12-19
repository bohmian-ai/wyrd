import { isHttpError } from '$lib/server/http';
import type { CardTypes } from 'wyrd-ai';
import { read } from '$lib/server/admin';
import type { BrowserSession } from '$lib/server/auth/browser-sessions';
import { problem, safeProblem } from '$lib/server/problem';
import { rumReadQuery, type RumExplored, type RumState, type RumSection } from '$lib/rum-host';

/** What one explorer read asks the server for: the sections its keys name, and the selector page when asked. */
export type RumAsk = Partial<Omit<RumState, 'range'>> & { readonly applications: boolean };

/** A refusal as the page shows it: a 404 is the generic not-found. */
const shown = (refusal: { status: number }) => (refusal.status === 404 ? problem('notFound') : safeProblem(refusal));

/**
 * One `/v1/tenants/{tenantKey}/rum/explorer` read as this session: the application, the asked
 * view, error group occurrences and open session or error, and the selector
 * page when asked, from one request the server answers with one application
 * lookup and only the asked sections' event reads. Each refused section
 * becomes that section's safe problem; a refused request becomes every asked
 * section's.
 */
export async function explore(session: BrowserSession, ask: RumAsk): Promise<RumExplored> {
  const query = rumReadQuery(ask);
  if (ask.applications) query.set('applications', 'true');
  const asked = {
    applications: ask.applications,
    sessions: ask.tab === 'sessions',
    errors: ask.tab === 'errors',
    performance: ask.tab === 'performance',
    occurrences: ask.error_type !== undefined || ask.message !== undefined,
    timeline: !ask.error && !!ask.session,
    error: !!ask.error
  };
  let answer: CardTypes.RumExplorer;
  try {
    answer = await read<CardTypes.RumExplorer>(session, `/rum/explorer?${query}`);
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    const refused = { problem: shown(cause) };
    const each = <K extends keyof typeof asked>(key: K) => (asked[key] ? refused : null);
    return {
      application: null,
      applications: each('applications'),
      sessions: each('sessions'),
      errors: each('errors'),
      performance: each('performance'),
      occurrences: each('occurrences'),
      timeline: each('timeline'),
      error: each('error')
    };
  }
  const problems = new Map(answer.problems.map((each) => [each.section, shown(each.problem)]));
  const section = <T>(key: CardTypes.RumExplorerSection, value: T | null | undefined): RumSection<T> | null => {
    const refusal = problems.get(key);
    return refusal ? { problem: refusal } : value == null ? null : { value };
  };
  return {
    application: answer.application ?? null,
    applications: answer.applications ? { value: answer.applications } : null,
    sessions: section('sessions', answer.sessions),
    errors: section('errors', answer.errors),
    performance: section('performance', answer.performance && { ...answer.performance, problems: answer.performance.problems.map((each) => ({ section: each.section, problem: safeProblem(each.problem) })) }),
    occurrences: section('occurrences', answer.occurrences),
    timeline: section('timeline', answer.timeline),
    error: section('error', answer.error)
  };
}
