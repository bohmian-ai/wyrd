import { isHttpError } from '@sveltejs/kit';
import type { CardTypes } from 'wyrd-ai';
import { read } from '$lib/server/admin';
import type { LayoutServerLoad } from './$types';

/**
 * The section list's counts, from one compact server read of this tenant's
 * Users, Service accounts and Roles. A session the server refuses shows no
 * counts, and its pages explain the refusal; any other failure is marked
 * unavailable, never shown as zero. Each page reads its own Roles.
 */
export const load: LayoutServerLoad = async ({ locals }) => {
  const session = locals.browserSession;
  if (!session) return { counts: null };
  try {
    const counts = await read<CardTypes.AccessCounts>(session, '/access/counts');
    const total = ({ active, suspended }: CardTypes.PrincipalStatusCounts) => active + suspended;
    return { counts: { people: total(counts.people), services: total(counts.services), roles: counts.roles } };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { counts: cause.status === 403 ? null : ('unavailable' as const) };
  }
};
