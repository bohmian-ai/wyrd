import { Outlet, useLoaderData, type LoaderFunctionArgs, type ShouldRevalidateFunctionArgs } from 'react-router';
import { isHttpError } from '$lib/server/http';
import type { CardTypes } from 'wyrd-ai';
import { read } from '$lib/server/admin';
import { SettingsLayout, type SectionCounts } from '~/components/settings/SettingsLayout';
import { requireTenantSession } from '~/server/session';

/** The submissions that change no access: one more page of Gateway's selects, and an expiration policy Set or Clear. */
const QUIET: Readonly<Record<string, readonly string[]>> = { gateway: ['more'], expiration: ['set', 'clear'] };

/**
 * The counts change with an access action or another section, never with a
 * drawer, filter or page of one section, nor with a submission QUIET names
 * posted to the section shown. Every other submission reads them again.
 */
export function shouldRevalidate({ currentUrl, nextUrl, formMethod, formAction, formData, defaultShouldRevalidate }: ShouldRevalidateFunctionArgs) {
  if (!formMethod) return currentUrl.pathname === nextUrl.pathname ? false : defaultShouldRevalidate;
  const posted = formAction ? new URL(formAction, currentUrl).pathname : currentUrl.pathname;
  const section = posted.split('/').pop() ?? '';
  return posted === currentUrl.pathname && QUIET[section]?.includes(String(formData?.get('intent'))) ? false : defaultShouldRevalidate;
}

/**
 * The section list's counts, from one compact server read of this tenant's
 * Users, Service accounts and Roles. A session the server refuses shows no
 * counts, and its pages explain the refusal; any other failure is marked
 * unavailable, never shown as zero. Each page reads its own Roles. Account
 * is the signed-in User's own and shows no counts, so it reads none.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session, url } = await requireTenantSession(params.tenantKey ?? '', request);
  const shown = (counts: SectionCounts) => ({ tenantKey: session.tenantKey, counts });
  if (url.pathname.endsWith('/settings/account')) return shown(null);
  try {
    const counts = await read<CardTypes.AccessCounts>(session, '/access/counts');
    const total = ({ active, suspended }: CardTypes.PrincipalStatusCounts) => active + suspended;
    return shown({ people: total(counts.people), services: total(counts.services), roles: counts.roles });
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return shown(cause.status === 403 ? null : 'unavailable');
  }
}

export default function TenantSettingsLayout() {
  const { tenantKey, counts } = useLoaderData<typeof loader>();
  return (
    <SettingsLayout tenantKey={tenantKey} counts={counts}>
      <Outlet />
    </SettingsLayout>
  );
}
