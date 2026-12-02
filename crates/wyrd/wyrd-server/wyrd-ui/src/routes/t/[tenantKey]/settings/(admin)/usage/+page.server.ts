import { isHttpError } from '@sveltejs/kit';
import type { CardTypes } from 'wyrd-ai';
import { read } from '$lib/server/admin';
import { problem, safeProblem, type WyrdProblem } from '$lib/server/problem';
import type { PageServerLoad } from './$types';

/** The closed source vocabulary of `GET /v1/usage`. */
export type UsageSource = CardTypes.UsageSource;
/** One UTC calendar month a person can pick. */
export type Period = { key: string; start: number; end: number };

/** The current UTC calendar month of `now` and the two before it, newest first. */
function periods(now: number): Period[] {
  const today = new Date(now);
  return [0, 1, 2].map((back) => {
    const start = Date.UTC(today.getUTCFullYear(), today.getUTCMonth() - back, 1);
    const end = Date.UTC(today.getUTCFullYear(), today.getUTCMonth() - back + 1, 1);
    return { key: new Date(start).toISOString().slice(0, 7), start, end };
  });
}

/**
 * One read of the picked month's daily usage. The server sums every source
 * and day in one grouped query; this page only lays the answer out. A refusal
 * or unavailable accounting is its safe problem, never zero usage.
 */
export const load: PageServerLoad = async ({ locals, url }) => {
  const now = Date.now();
  const choices = periods(now);
  const period = choices.find(({ key }) => key === url.searchParams.get('period')) ?? choices[0];
  const session = locals.browserSession;
  if (!session) return { now, periods: choices, period, report: null, problem: problem('upstream') as WyrdProblem };
  const range = new URLSearchParams({ from: new Date(period.start).toISOString(), to: new Date(period.end).toISOString(), granularity: 'day' });
  try {
    return { now, periods: choices, period, report: await read<CardTypes.UsageReport>(session, `/usage?${range}`), problem: null };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { now, periods: choices, period, report: null, problem: safeProblem(cause) };
  }
};
