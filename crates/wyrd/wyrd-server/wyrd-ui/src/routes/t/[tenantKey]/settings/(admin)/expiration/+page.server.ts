import { isHttpError } from '@sveltejs/kit';
import { act, call, id, read } from '$lib/server/admin';
import { reject } from '$lib/server/auth/session';
import { problem, safeProblem } from '$lib/server/problem';
import type { Actions, PageServerLoad } from './$types';

/** A whole-partition horizon: UTC days or calendar months. */
export type Horizon = { amount: number; unit: 'days' | 'months' };
/** `GET /v1/bifrost/expiration` item: one expirable table as the server projects it. */
export type TableExpiration = {
  namespace: string;
  name: string;
  owner: 'tenant' | 'deployment';
  minimum: Horizon | null;
  default: Horizon | null;
  policy: { horizon: Horizon; updated_at: string } | null;
  effective: Horizon | null;
};

/** One server-bounded page of the tenant's expirable tables, from one read; a refusal is its safe problem. */
export const load: PageServerLoad = async ({ locals, url }) => {
  const cursor = url.searchParams.get('cursor');
  if (!locals.browserSession) return { tables: [], next: null, cursor, problem: problem('upstream') };
  try {
    const path = cursor ? `/bifrost/expiration?cursor=${id(cursor)}` : '/bifrost/expiration';
    const { tables, next_cursor } = await read<{ tables: TableExpiration[]; next_cursor?: string }>(locals.browserSession, path);
    return { tables, next: next_cursor ?? null, cursor, problem: null };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { tables: [], next: null, cursor, problem: safeProblem(cause) };
  }
};

/** One required, bounded form field. */
function field(form: FormData, name: string): string {
  const value = form.get(name);
  if (typeof value !== 'string' || !value.trim() || value.length > 512) reject('validation');
  return value.trim();
}

/** The policy route of the table a form names. */
const policyPath = (form: FormData) => `/bifrost/tables/${id(field(form, 'namespace'))}/${id(field(form, 'name'))}/expiration`;

/** Each action answers with the server's view of the one table it changed, so the page replaces that row without reloading the listing. */
export const actions: Actions = {
  /** Store a horizon; the server checks it against the table's declaration and deletes nothing now. */
  set: (event) =>
    act(event, async (form, session) => {
      const amount = Number(field(form, 'amount'));
      const unit = field(form, 'unit');
      if (!Number.isInteger(amount) || (unit !== 'days' && unit !== 'months')) reject('validation');
      const table = (await (await call(session, 'PUT', policyPath(form), { horizon: { amount, unit } })).json()) as TableExpiration;
      return { table, done: `${field(form, 'name')} now keeps ${amount} ${unit}. Older partitions leave on the next maintenance pass.` };
    }),
  /** Remove the tenant's policy; a declared default, if any, applies again. */
  clear: (event) =>
    act(event, async (form, session) => {
      const table = (await (await call(session, 'DELETE', policyPath(form))).json()) as TableExpiration;
      return { table, done: `${field(form, 'name')} has no policy now.` };
    })
};
