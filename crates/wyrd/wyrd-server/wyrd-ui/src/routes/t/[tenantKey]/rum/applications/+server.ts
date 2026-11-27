import { json } from '@sveltejs/kit';
import type { CardTypes } from 'wyrd-ai';
import { read } from '$lib/server/admin';
import { reject } from '$lib/server/auth/session';
import type { RequestHandler } from './$types';

/**
 * The application selector's next page as this tenant's browser session:
 * the names after `after`, one bounded keyset page, with its own
 * continuation. The selector asks only when the reader requests more.
 */
export const GET: RequestHandler = async ({ locals, url }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  const after = url.searchParams.get('after');
  const query = after ? `?${new URLSearchParams({ after })}` : '';
  return json(await read<CardTypes.RumApplicationList>(session, `/rum/applications${query}`));
};
