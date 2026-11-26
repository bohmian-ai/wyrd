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

/** Every expirable table the tenant has registered, from one read; a refusal is its safe problem. */
export const load: PageServerLoad = async ({ locals }) => {
  if (!locals.browserSession) return { tables: [], problem: problem('upstream') };
  try {
    const { tables } = await read<{ tables: TableExpiration[] }>(locals.browserSession, '/bifrost/expiration');
    return { tables, problem: null };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { tables: [], problem: safeProblem(cause) };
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

export const actions: Actions = {
  /** Store a horizon; the server checks it against the table's declaration and deletes nothing now. */
  set: (event) =>
    act(event, async (form, session) => {
      const amount = Number(field(form, 'amount'));
      const unit = field(form, 'unit');
      if (!Number.isInteger(amount) || (unit !== 'days' && unit !== 'months')) reject('validation');
      await call(session, 'PUT', policyPath(form), { horizon: { amount, unit } });
      return { done: `${field(form, 'name')} now keeps ${amount} ${unit}. Older partitions leave on the next maintenance pass.` };
    }),
  /** Remove the tenant's policy; a declared default, if any, applies again. */
  clear: (event) =>
    act(event, async (form, session) => {
      await call(session, 'DELETE', policyPath(form));
      return { done: `${field(form, 'name')} has no policy now.` };
    })
};
