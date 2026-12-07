import type { ActionFunctionArgs } from 'react-router';
import { platformConsole } from '$lib/server/auth/platform-sessions';
import { consoleApi } from '~/server/platform';

/**
 * Begin a forced-fresh platform SSO re-authentication of this session: Rust
 * binds it to this browser and names the provider URL the console opens.
 */
export function action({ request }: ActionFunctionArgs) {
  return consoleApi(request, async (session, url, jar) => Response.json({ authorization_url: await platformConsole.beginSso(url, jar.cookies, session) }));
}
