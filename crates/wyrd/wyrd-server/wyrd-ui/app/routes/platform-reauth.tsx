import type { ActionFunctionArgs } from 'react-router';
import { platformConsole } from '$lib/server/auth/platform-sessions';
import { consoleApi } from '~/server/platform';

/** Prove this session's own operator password again: 204, or the safe problem Rust refused it with. The password is never echoed. */
export function action({ request }: ActionFunctionArgs) {
  return consoleApi(request, async (session) => {
    const { password } = (await request.json().catch(() => ({}))) as { password?: unknown };
    await platformConsole.reauthenticate(session, typeof password === 'string' ? password : '');
    return new Response(null, { status: 204 });
  });
}
