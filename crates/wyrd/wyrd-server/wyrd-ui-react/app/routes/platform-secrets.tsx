import type { ActionFunctionArgs } from 'react-router';
import { Crumbs } from '~/components/Crumbs';
import { Outcome, useConsoleChange, type Acted } from '~/components/platform/console';
import { BODY, DataTable, MONO, TD } from '~/components/repositories/parts';
import { STATS } from '~/components/settings/parts';
import { Button, EmptyState, MetricCard, Notice, PageHeader, Section, cn } from '~/components/ui/primitives';
import { consoleAction } from '~/server/platform';

/** What one routine maintenance pass observed and did (`StoredSecretMaintenanceReport`); never key or secret material. */
type MaintenanceReport = {
  current: number;
  changed: number;
  remaining: number;
  bounded: boolean;
  failures: { store: string; data_tenant_id: string | null; owner: string; reason: string }[];
};

type SecretsActed = Acted & { report?: MaintenanceReport };

/** Rewrap every stored secret not yet under the active wrapping key; repeat while the report says more remain. */
export function action(args: ActionFunctionArgs) {
  return consoleAction(args, async (_form, session): Promise<SecretsActed> => ({ report: await session.json<MaintenanceReport>('POST', '/stored-secrets/maintenance', { mode: 'routine' }) }));
}

/** Console → Stored secrets: move every workspace's secrets onto the active deployment key, and see what remains. */
export default function PlatformSecrets() {
  const { fetcher, guard, acted, busy } = useConsoleChange<SecretsActed>();
  const report = acted?.report;
  return (
    <>
      <title>Stored secrets · Platform admin · Wyrd</title>
      <Crumbs items={[{ label: 'Platform', href: '/platform/ui' }, { label: 'Stored secrets' }]} />
      <PageHeader
        title="Stored secrets"
        description="The deployment key that protects every workspace's secrets."
        actions={
          <fetcher.Form method="post" onSubmit={guard('Running stored-secret maintenance')}>
            <Button type="submit" variant="primary" size="md" disabled={busy} aria-busy={busy || undefined}>
              {busy ? 'Running…' : 'Run maintenance'}
            </Button>
          </fetcher.Form>
        }
      />
      <div className={BODY}>
        {acted?.problem && <Outcome acted={acted} />}
        <div role="status" aria-live="polite" data-testid="report">
          {report &&
            (report.remaining > 0 || report.bounded ? (
              <Notice
                tone="warn"
                title="More to move."
                detail={`${report.remaining} secrets still use a previous key${report.bounded ? ' and this pass stopped before checking every store' : ''}. Run maintenance again.`}
              />
            ) : (
              <Notice tone="ok" title="Every secret this pass saw uses the active key." />
            ))}
        </div>
        {report ? (
          <>
            <Section title="This run">
              <div className={STATS}>
                <MetricCard label="Moved to the active key" value={report.changed} />
                <MetricCard label="Already current" value={report.current} />
                <MetricCard label="Remaining" value={report.remaining} tone={report.remaining > 0 ? 'warn' : undefined} detail="Failed, changed during the run, or past the run's time budget." />
              </div>
            </Section>
            {report.failures.length > 0 && (
              <Section title="Rotation failures" padded={false}>
                <DataTable label="Rotation failures" columns={['Store', 'Owner', 'Reason']}>
                  {report.failures.map((failure, index) => (
                    <tr key={index}>
                      <td className={cn(TD, MONO)}>{failure.store}</td>
                      <td className={cn(TD, MONO)}>{failure.owner}</td>
                      <td className={TD}>{failure.reason}</td>
                    </tr>
                  ))}
                </DataTable>
              </Section>
            )}
          </>
        ) : (
          <Section>
            <EmptyState
              title="Routine rewrap"
              description="After a new wrapping key is active, run maintenance to move every stored secret onto it. Each run reports what it moved and what remains."
            />
          </Section>
        )}
      </div>
    </>
  );
}
