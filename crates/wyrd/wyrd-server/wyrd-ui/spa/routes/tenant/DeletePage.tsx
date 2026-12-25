/**
 * Settings › Overview › Delete workspace (`/t/$tenantKey/settings/delete`),
 * matching `design/new_style/deletion/review.md` layout C.
 *
 * Says what stops, what an administrator can still undo and what is gone
 * after that, then asks for the workspace's exact name. The server decides who
 * may ask and whether they signed in recently enough; a stale sign-in is
 * repeated before anything is shown to confirm.
 */
import { useState, type FormEvent, type ReactNode } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Link } from '@tanstack/react-router';
import { ArrowLeft, ArrowRight, Clock, Database, Download, Fingerprint, Lock, ShieldCheck, Wallet, type LucideIcon } from 'lucide-react';
import { PRIMARY } from '@spa/components/settings/controls';
import { Button, CONTROL, Field, Input, LINK, Notice, ProblemNotice, Section, cn } from '@spa/components/ui/core';
import type { WorkspaceDeletionStatus } from '@spa/generated/contracts';
import { DAY_MS, fmtDeadline } from '@spa/lib/deletion';
import { postWorkspaceDeletion } from '@spa/lib/http';
import { shownProblem } from '@spa/lib/problems';
import { currentData } from '@spa/lib/query';
import { deletionQueryOptions, queryKeys } from '@spa/lib/queries';
import type { SessionController } from '@spa/lib/session';
import { useTenantSession } from './TenantLayout';

const TEXT = 'm-0 text-[13px] leading-[1.55] text-[var(--muted)] [overflow-wrap:anywhere]';

export default function DeletePage({ controller }: { readonly controller: SessionController }) {
  const { tenant, principal_id: viewer } = useTenantSession();
  const query = useQuery(deletionQueryOptions(tenant, viewer));
  const status = currentData(query);
  const overview = `/t/${tenant}/settings`;
  const problem = query.isError ? shownProblem(query.error) : null;
  return (
    <div className="@container min-h-0 flex-1 overflow-y-auto">
      <div className="mx-auto max-w-[1320px] px-[22px] py-5 @max-[830px]:px-3.5">
        <div className="flex min-h-[38px] flex-wrap items-center gap-x-3.5 gap-y-1.5">
          <Link to={overview} className={cn(LINK, 'inline-flex items-center gap-1.5 text-[13px]')}>
            <ArrowLeft size={14} aria-hidden="true" />
            Overview
          </Link>
          <h1 className="m-0 border-l border-[var(--border)] pl-3.5 text-[20px] font-semibold tracking-[-0.03em]">Delete workspace</h1>
        </div>
        {problem?.status === 403 ? (
          <Notice
            tone="warn"
            className="mt-4"
            title="Administrator access required"
            detail="No deletion was scheduled. Contact a current workspace administrator."
          />
        ) : problem ? (
          <div className="mt-4 grid justify-items-start gap-2.5">
            <ProblemNotice problem={problem} />
            <Button type="button" disabled={query.isFetching} onClick={() => void query.refetch()}>
              Retry
            </Button>
          </div>
        ) : !status ? (
          <p role="status" className={cn(TEXT, 'mt-4')}>
            Reading…
          </p>
        ) : status.recent_login ? (
          <Review status={status} readAt={query.dataUpdatedAt} controller={controller} overview={overview} />
        ) : (
          <Verify name={status.workspace_name} tenant={tenant} overview={overview} />
        )}
      </div>
    </div>
  );
}

/** Asks for a fresh sign-in, which returns here. */
function Verify({ name, tenant, overview }: { readonly name: string; readonly tenant: string; readonly overview: string }) {
  return (
    <section
      aria-labelledby="verify"
      className="mx-auto my-[75px] max-w-[485px] rounded-md border border-[var(--border)] px-5 py-[18px] @max-[830px]:my-8"
    >
      <Fingerprint size={26} aria-hidden="true" className="text-[var(--declare)]" />
      <h2 id="verify" className="m-0 mt-3.5 mb-1.5 text-[18px] font-semibold tracking-[-0.015em]">
        Verify your identity
      </h2>
      <p className={TEXT}>
        Sign in again to review deletion of <b className="text-[var(--text)]">{name}</b>. Only a workspace administrator can continue.
      </p>
      <div className="mt-[22px] flex flex-wrap justify-end gap-2.5">
        <Link to={overview} className={CONTROL}>
          Cancel
        </Link>
        <a href={`/t/${encodeURIComponent(tenant)}/login?next=${encodeURIComponent(`${overview}/delete`)}`} className={PRIMARY}>
          Continue to sign-in
          <ArrowRight size={14} aria-hidden="true" />
        </a>
      </div>
    </section>
  );
}

/** One consequence: when, what, and what it means. */
export function Point({ icon: Icon, title, children }: { readonly icon: LucideIcon; readonly title: string; readonly children: ReactNode }) {
  return (
    <li className="flex items-start gap-3 border-b border-[var(--border-soft)] py-3.5 last:border-0 last:pb-0">
      <Icon size={17} aria-hidden="true" className="mt-0.5 shrink-0 text-[var(--declare)]" />
      <div className="min-w-0">
        <p className="m-0 text-[14px] font-semibold">{title}</p>
        <p className={cn(TEXT, 'mt-0.5')}>{children}</p>
      </div>
    </li>
  );
}

/** The consequences, what to save first, and the confirmation. */
function Review({
  status,
  readAt,
  controller,
  overview,
}: {
  readonly status: WorkspaceDeletionStatus;
  readonly readAt: number;
  readonly controller: SessionController;
  readonly overview: string;
}) {
  const { tenant, principal_id: viewer, hosted_billing: hosted } = useTenantSession();
  const { tenant_id, workspace_name: name, recovery_days: days } = status;
  const client = useQueryClient();
  const [typed, setTyped] = useState('');
  const schedule = useMutation({
    mutationFn: () => postWorkspaceDeletion(tenant, { tenant_id, workspace_name: typed }),
    // The session now says the workspace is being deleted, and the layout shows its recovery instead.
    onSuccess: async (accepted) => {
      client.setQueryData(queryKeys.deletion(tenant, viewer), accepted);
      controller.broadcast(tenant, 'switch');
      await client.invalidateQueries({ queryKey: queryKeys.session(tenant) });
    },
    // The sign-in may have grown stale, the workspace been renamed, or it stopped without that being confirmed yet.
    onError: () =>
      Promise.all([
        client.invalidateQueries({ queryKey: queryKeys.deletion(tenant, viewer) }),
        client.invalidateQueries({ queryKey: queryKeys.session(tenant) }),
      ]),
  });
  const deadline = fmtDeadline(readAt + days * DAY_MS);
  const link = cn(LINK, 'text-[13px]');
  function submit(event: FormEvent) {
    event.preventDefault();
    if (typed === name) schedule.mutate();
  }
  return (
    <>
      <Notice
        tone="danger"
        className="mt-4 mb-[21px]"
        title={`${name} will stop accepting work immediately.`}
        detail={
          hosted ? (
            <>
              Only want to stop renewals?{' '}
              <Link to={`${overview}/usage`} className={link}>
                Cancel the subscription
              </Link>{' '}
              instead.
            </>
          ) : (
            <>
              To reclaim space without closing {name},{' '}
              <Link to={`${overview}/usage`} className={link}>
                manage storage
              </Link>
              .
            </>
          )
        }
      />
      <div className="grid grid-cols-[minmax(0,1fr)_minmax(350px,35%)] items-start gap-[21px] @max-[830px]:grid-cols-1">
        <div className="grid min-w-0 gap-4">
          <Section title="What happens next">
            <ul className="m-0 -my-3.5 list-none p-0 pb-3.5">
              <Point icon={Lock} title="Immediately · Access stops">
                Members lose access. API calls, ingestion and executions stop.{' '}
                {status.emails_administrators
                  ? 'We’ll email the workspace admins who have a contact address.'
                  : 'This deployment can’t send email, so tell the other workspace admins yourself.'}
              </Point>
              {hosted && (
                <Point icon={Wallet} title="Plan renewals stop">
                  Charges already incurred remain due. Restoring {name} won’t restart paid billing.
                </Point>
              )}
              <Point icon={Clock} title={`For ${days} days · Admins can restore`}>
                Only workspace admins can recover {name}. Normal data expiration continues, so older records may be lost during recovery.
              </Point>
              <Point icon={Database} title={`After ${deadline}`}>
                Recovery ends. Eligible data enters permanent removal after final checks. Protected records and backups follow their own retention
                schedules.
              </Point>
            </ul>
          </Section>
          <Section
            title={
              <span className="flex items-center gap-2">
                <Download size={16} aria-hidden="true" className="text-[var(--declare)]" />
                Save what you need first
              </span>
            }
          >
            <p className={TEXT}>Download individual files or export usage before access stops.</p>
            <p className="m-0 mt-3 flex flex-wrap gap-x-5 gap-y-1.5">
              <Link to={`/t/${tenant}/cards`} search={{ kind: 'Artifact' } as never} className={link}>
                Artifact files
              </Link>
              <Link to={`${overview}/usage`} className={link}>
                Usage CSV
              </Link>
            </p>
          </Section>
        </div>
        <Section title="Confirm deletion">
          <form onSubmit={submit} className="grid gap-4">
            <div className="flex items-center gap-2.5">
              <span
                aria-hidden="true"
                className="grid size-9 shrink-0 place-items-center rounded-lg bg-[var(--declare-soft)] text-[16px] font-semibold text-[var(--declare)]"
              >
                {name.slice(0, 1).toUpperCase()}
              </span>
              <div className="min-w-0 [overflow-wrap:anywhere]">
                <p className="m-0 text-[14px] font-semibold">{name}</p>
                <p className="m-0 text-[12.5px] text-[var(--muted)]">
                  {tenant} · <span className="font-mono text-[12px]">{tenant_id}</span>
                </p>
              </div>
            </div>
            <div className="grid gap-0.5 rounded-md bg-[var(--surface-2)] px-3 py-2.5">
              <span className="text-[12px] text-[var(--muted)]">Restore before</span>
              <span className="text-[14px] font-semibold">{deadline}</span>
            </div>
            <Field label={`Type ${name} to confirm`}>
              <Input name="workspace_name" autoComplete="off" spellCheck={false} value={typed} onChange={(event) => setTyped(event.currentTarget.value)} />
            </Field>
            <p className="m-0 flex items-center gap-2 text-[12.5px] text-[var(--ok-text)]">
              <ShieldCheck size={15} aria-hidden="true" />
              Identity verified
            </p>
            {schedule.isError && <ProblemNotice title="The deletion was not confirmed" problem={shownProblem(schedule.error)} />}
            <div className="flex flex-wrap justify-end gap-2.5">
              <Link to={overview} className={CONTROL}>
                Cancel
              </Link>
              <Button type="submit" variant="danger" disabled={typed !== name || schedule.isPending}>
                {schedule.isPending ? 'Scheduling…' : 'Schedule deletion'}
              </Button>
            </div>
          </form>
        </Section>
      </div>
    </>
  );
}
