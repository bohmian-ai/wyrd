import { Outlet, useLoaderData, type LoaderFunctionArgs, type ShouldRevalidateFunctionArgs } from 'react-router';
import { isHttpError } from '$lib/server/http';
import type { CardTypes } from 'wyrd-ai';
import { read } from '$lib/server/admin';
import { SettingsLayout, type SectionCounts } from '~/components/settings/SettingsLayout';
import { requireTenantSession } from '~/server/session';

/** The counts change with an access action or another section, never with a drawer, filter or page of one section. */
export function shouldRevalidate({ currentUrl, nextUrl, formMethod, defaultShouldRevalidate }: ShouldRevalidateFunctionArgs) {
  return !formMethod && currentUrl.pathname === nextUrl.pathname ? false : defaultShouldRevalidate;
}

/**
 * The section list's counts, from one compact server read of this tenant's
 * Users, Service accounts and Roles. A session the server refuses shows no
 * counts, and its pages explain the refusal; any other failure is marked
 * unavailable, never shown as zero. Each page reads its own Roles.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session } = await requireTenantSession(params.tenantKey ?? '', request);
  const shown = (counts: SectionCounts) => ({ tenantKey: session.tenantKey, viewer: session.principalId, counts });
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
