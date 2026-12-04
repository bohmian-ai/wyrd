import { consoleChange } from '$lib/server/auth/platform-sessions';
import { field } from '$lib/server/form';
import type { Actions, PageServerLoad } from './$types';

/** One platform principal as `GET /platform/admins` lists it. */
type Admin = { principal_id: string; principal_kind: 'global_admin' | 'user'; name: string; status: string; match_claim: string | null; subject: string | null };

/** One bounded page of live administrators, newest first, resumed from `?after=`. */
export const load: PageServerLoad = async ({ locals, url }) => {
  const after = url.searchParams.get('after');
  const { principals, next } = await locals.platformSession!.json<{ principals: Admin[]; next?: string | null }>(
    'GET',
    `/admins?limit=100&include_deleted=false${after ? `&after=${encodeURIComponent(after)}` : ''}`
  );
  return { admins: principals, next: next ?? null };
};

export const actions: Actions = {
  /** Register a new human platform administrator with an initial platform-user password. */
  register: ({ request, locals }) =>
    consoleChange(async () => {
      const form = await request.formData();
      const [name, password] = [field(form, 'name', 128), field(form, 'password', 128)];
      const created = await locals.platformSession!.json<{ principal_id: string }>('POST', '/admins', { name });
      await locals.platformSession!.change('PUT', `/admins/${encodeURIComponent(created.principal_id)}/password`, { password });
      return { notice: `Added platform admin ${name}.` };
    }),
  /** Set or replace a human platform administrator's password; ends earlier sessions for that user. */
  password: ({ request, locals }) =>
    consoleChange(async () => {
      const form = await request.formData();
      const [id, name, password] = [field(form, 'id', 64), field(form, 'name', 128), field(form, 'password', 128)];
      await locals.platformSession!.change('PUT', `/admins/${encodeURIComponent(id)}/password`, { password });
      return { notice: `Updated password for ${name}.` };
    }),
  /** Suspend or restore a platform administrator. */
  status: ({ request, locals }) =>
    consoleChange(async () => {
      const form = await request.formData();
      const [id, name, status] = [field(form, 'id', 64), field(form, 'name', 128), field(form, 'status', 16)];
      await locals.platformSession!.change('PUT', `/admins/${encodeURIComponent(id)}/status`, { status });
      return { notice: `${name} is ${status}.` };
    })
};
