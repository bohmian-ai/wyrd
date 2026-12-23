/** Honest destination view for console routes not yet ported to the SPA. Never fabricates data. */
import { Link } from '@tanstack/react-router';
import { EmptyState, PageHeader } from '@spa/components/ui/core';
import { useTenantSession } from './TenantLayout';

export default function PlaceholderPage({ title }: { title: string }) {
  const session = useTenantSession();
  const base = `/t/${encodeURIComponent(session.tenant)}`;
  return (
    <>
      <PageHeader title={title} description={`Workspace · ${session.tenant}`} />
      <div className="p-6">
        <div className="rounded-[2px] border border-[var(--border)] bg-[var(--surface)]">
          <EmptyState title={`${title} is not yet migrated to this console shell`} description="Manage your profile, keys, and workspace sessions from Account." />
          <div className="flex justify-center pb-6">
            <Link
              to={`${base}/settings/account`}
              className="inline-flex h-8 items-center justify-center rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-3 text-[13px] font-medium text-[var(--text)] no-underline hover:bg-[var(--surface-hover)]"
            >
              Go to Account
            </Link>
          </div>
        </div>
      </div>
    </>
  );
}
