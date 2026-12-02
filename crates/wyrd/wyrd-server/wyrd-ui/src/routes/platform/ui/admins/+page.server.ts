import type { PageServerLoad } from './$types';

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
