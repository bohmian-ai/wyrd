import { useRouteLoaderData } from 'react-router';
import { accessRequest } from '$lib/access';
import type { loader as layoutLoader } from '~/routes/tenant-layout';
import { CopyButton } from './verify/parts';

/**
 * Guidance for a person who cannot reach something: ask an administrator, with
 * a request to copy into their own channel. The text holds only what the person
 * already has: their account, the tenant, the action and the link they opened.
 * Nothing is looked up, sent or stored, so an unknown target and an inaccessible
 * one read the same.
 */
export function AccessRequest({ action }: { action: string }) {
  const layout = useRouteLoaderData<typeof layoutLoader>('routes/tenant-layout');
  if (!layout) return null;
  return (
    <div className="mt-3 grid max-w-[560px] justify-items-start gap-2">
      <p className="m-0 text-[12px] leading-[18px] text-[var(--muted)]">
        Ask your Wyrd administrator for access. Copy the request and send it in your own channel with your reason: Wyrd sends nothing and keeps no record of it.
      </p>
      <CopyButton
        className="inline-flex h-7 cursor-pointer items-center rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-2.5 text-[12px] text-[var(--text)] hover:bg-[var(--surface-hover)]"
        label="Copy access request"
        text={() => accessRequest({ identity: layout.me.name, tenant: layout.tenant.key, action, target: window.location.href })}
      />
    </div>
  );
}
