/**
 * What a signed-in member sees at every address of a workspace being deleted:
 * how long an administrator can undo it, then that it is over. Rendered by
 * `TenantLayout` in place of the shell, whose pages would all be refused.
 */
import { useState, type ReactNode } from 'react';
import { useMutation, useQuery } from '@tanstack/react-query';
import { Database, Mail, Wallet } from 'lucide-react';
import { Button, ProblemNotice, WyrdLogo } from '@spa/components/ui/core';
import type { BrowserSessionView } from '@spa/generated/contracts';
import { DAY_MS, fmtDeadline } from '@spa/lib/deletion';
import { postWorkspaceRestore } from '@spa/lib/http';
import { shownProblem } from '@spa/lib/problems';
import { deletionQueryOptions } from '@spa/lib/queries';
import type { SessionController } from '@spa/lib/session';
import { Point } from './DeletePage';

export function RecoveryPage({ session, controller }: { readonly session: BrowserSessionView; readonly controller: SessionController }) {
  const { tenant, tenant_name: name, principal_id: viewer, hosted_billing: hosted } = session;
  const query = useQuery(deletionQueryOptions(tenant, viewer));
  const [restoring, setRestoring] = useState(false);
  const restore = useMutation({
    mutationFn: () => postWorkspaceRestore(tenant),
    onSuccess: () => controller.broadcast(tenant, 'switch'),
    // The recovery may have ended, or another administrator restored it first.
    onError: () => query.refetch(),
  });
  const open = (
    <Button type="button" variant="primary" onClick={() => window.location.assign(`/t/${encodeURIComponent(tenant)}`)}>
      Open {name}
    </Button>
  );

  if (restore.isSuccess) {
    return (
      <Page title={`${name} was restored`} lead="Deletion was canceled. Items that expired during recovery cannot be restored.">
        {hosted && (
          <ul className="m-0 list-none p-0">
            <Point icon={Wallet} title="Paid billing remains off">
              Review your plan in Subscription. Restoring the workspace did not issue a new allowance.
            </Point>
          </ul>
        )}
        <Actions>{open}</Actions>
      </Page>
    );
  }
  if (!query.data) {
    if (!query.isError) return <Page title={`${name} is scheduled for deletion`} lead="Reading the recovery window…" />;
    const problem = shownProblem(query.error);
    if (problem.status === 403) {
      return <Page title="Administrator access required" lead={`${name} is scheduled for deletion. Only a workspace administrator can restore it.`} />;
    }
    return (
      <Page title={`${name} is scheduled for deletion`} lead="Normal access and workloads are stopped.">
        <ProblemNotice problem={problem} />
        <Actions>
          <Button type="button" disabled={query.isFetching} onClick={() => void query.refetch()}>
            Retry
          </Button>
        </Actions>
      </Page>
    );
  }

  const { deletion } = query.data;
  if (!deletion || deletion.state === 'restored') {
    return (
      <Page title={`${name} was restored`} lead="Deletion was canceled by an administrator.">
        <Actions>{open}</Actions>
      </Page>
    );
  }
  const until = deletion.recover_until ? Date.parse(deletion.recover_until) : null;
  const removing = deletion.state !== 'pending';
  if (removing || !deletion.recoverable || until === null) {
    const ended = until === null ? '' : `Self-service recovery ended on ${fmtDeadline(until)}. `;
    return (
      <Page
        title={removing ? `Removing ${name}` : `Recovery window ended for ${name}`}
        lead={
          ended +
          (removing
            ? 'Eligible workspace data is being permanently removed. Protected records and backups follow separate retention schedules.'
            : 'Final checks are underway.')
        }
      />
    );
  }

  const requested = Date.parse(deletion.requested_at);
  const days = Math.max(1, Math.ceil((until - query.dataUpdatedAt) / DAY_MS));
  const spent = Math.min(100, Math.max(0, (100 * (query.dataUpdatedAt - requested)) / (until - requested)));
  return (
    <Page
      title={restoring ? `Restore ${name}?` : `${name} is scheduled for deletion`}
      lead={
        restoring
          ? 'Cancel deletion and make the remaining workspace data available again.'
          : 'Normal access and workloads are stopped. Workspace admins can still cancel deletion.'
      }
    >
      <section aria-label="Recovery window" className="rounded-md border border-[var(--border)] bg-[var(--surface-2)] px-5 py-[18px] text-[12.5px]">
        <div className="flex flex-wrap justify-between gap-x-3 gap-y-1">
          <b className="font-semibold">{days === 1 ? '1 day remaining' : `${days} days remaining`}</b>
          <span className="text-[var(--muted)]">As of {fmtDeadline(query.dataUpdatedAt)}</span>
        </div>
        <div aria-hidden="true" className="mt-4 mb-3 h-1.5 overflow-hidden rounded-full bg-[var(--border)]">
          <div className="h-full rounded-full bg-[var(--declare)]" style={{ width: `${spent}%` }} />
        </div>
        <div className="flex flex-wrap justify-between gap-x-3 gap-y-1">
          <span className="text-[var(--muted)]">Scheduled {fmtDeadline(requested)}</span>
          <b className="font-semibold">Restore before {fmtDeadline(until)}</b>
        </div>
      </section>
      <ul className="m-0 list-none p-0">
        <Point icon={Database} title="Normal expiration continues">
          Records that expire during this window cannot be recovered.
        </Point>
        {hosted && (
          <Point icon={Wallet} title="Subscription renewals are off">
            Restoring {name} won’t restart charges or reset allowances. Previously incurred charges remain due.
          </Point>
        )}
        {!query.data.emails_administrators && (
          <Point icon={Mail} title="This deployment can’t send email">
            Tell the other workspace admins yourself. They see this page when they open {name}.
          </Point>
        )}
      </ul>
      {restore.isError && <ProblemNotice title="The restore was not confirmed" problem={shownProblem(restore.error)} />}
      <Actions>
        {restoring ? (
          <>
            <Button type="button" disabled={restore.isPending} onClick={() => setRestoring(false)}>
              Go back
            </Button>
            <Button type="button" variant="primary" disabled={restore.isPending} onClick={() => restore.mutate()}>
              {restore.isPending ? 'Restoring…' : 'Confirm restore'}
            </Button>
          </>
        ) : (
          <Button type="button" variant="primary" onClick={() => setRestoring(true)}>
            Restore workspace
          </Button>
        )}
      </Actions>
    </Page>
  );
}

const Actions = ({ children }: { readonly children: ReactNode }) => <div className="mt-5 flex flex-wrap justify-end gap-2.5">{children}</div>;

/** The page without the shell. */
function Page({ title, lead, children }: { readonly title: string; readonly lead: string; readonly children?: ReactNode }) {
  return (
    <main className="min-h-screen bg-[var(--bg)] px-5 text-[var(--text)]">
      <div className="mx-auto max-w-[556px] py-[clamp(30px,11vh,135px)]">
        <p className="m-0 mb-[30px] flex items-center gap-2.5">
          <WyrdLogo size={26} />
          <span className="font-[family-name:var(--font-wordmark)] text-[19px]" aria-hidden="true">
            Wyrd
          </span>
        </p>
        <h1 className="m-0 text-[23px] font-semibold tracking-[-0.03em] [overflow-wrap:anywhere]">{title}</h1>
        <p className="m-0 mt-2 mb-[19px] text-[14px] leading-[1.55] text-[var(--muted)] [overflow-wrap:anywhere]">{lead}</p>
        {children}
      </div>
    </main>
  );
}
