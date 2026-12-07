import { redirect, type LoaderFunctionArgs } from 'react-router';

/** Settings opens on its first section. */
export function loader({ params }: LoaderFunctionArgs) {
  return redirect(`/t/${encodeURIComponent(params.tenantKey ?? '')}/settings/people`, 307);
}

export default function TenantSettingsIndex() {
  return null;
}
