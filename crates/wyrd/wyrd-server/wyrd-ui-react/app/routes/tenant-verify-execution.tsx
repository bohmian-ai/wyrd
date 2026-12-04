import { Link, useLoaderData } from 'react-router';
import type { LoaderFunctionArgs } from 'react-router';
import { loadPanel, type Problem, type VerificationExecutionProps } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { readExecution } from '$lib/verify-host';
import { requireTenantSession } from '~/server/session';
import { Badge } from '~/components/ui/primitives';

export async function loader({ params, request }: LoaderFunctionArgs) {
  const tenantKey = params.tenantKey ?? 'dev';
  const executionId = params.executionId ?? '';
  const { session, url } = await requireTenantSession(tenantKey, request);
  const loaded = await loadPanel('VerificationExecution', readExecution(executionId, url.searchParams), {
    executor: nodeExecutor(session.client(), (path) => session.api('GET', path)),
    signal: request.signal,
  });
  return {
    tenantKey,
    executionId,
    problem: 'code' in loaded ? (loaded as Problem) : undefined,
    execution: 'code' in loaded ? undefined : (loaded as VerificationExecutionProps),
  };
}

export default function TenantVerifyExecution() {
  const { tenantKey, executionId, problem, execution } = useLoaderData<typeof loader>();
  const base = `/t/${encodeURIComponent(tenantKey)}`;
  const data = execution?.result.state === 'populated' ? execution.result.data : undefined;
  const status = data?.status;
  const verdict = status?.result?.outcome.verdict;
  const reqs = status?.result?.outcome.requirements ?? [];

  return (
    <div>
      <header className="flex min-h-[58px] items-center justify-between border-b border-[var(--border)] px-6">
        <p className="m-0 text-[13px] text-[var(--muted)]">
          <span>{tenantKey}</span> /{' '}
          <Link to={`${base}/verify`} className="text-[var(--declare)] no-underline hover:underline">
            Verify
          </Link>{' '}
          / <strong className="font-mono font-semibold text-[var(--text)]">{executionId.slice(0, 12)}</strong>
        </p>
        <Link
          to={`${base}/verify`}
          className="rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-2.5 py-1 text-[12px] text-[var(--text)] no-underline hover:bg-[var(--surface-hover)]"
        >
          ← Back to Verify
        </Link>
      </header>

      <div className="space-y-4 px-6 py-5">
        {problem ? (
          <div className="rounded-[2px] border border-[var(--danger)]/40 bg-[var(--danger-soft)] p-4 font-mono text-[12px] text-[var(--danger)]">
            {problem.title}: {problem.detail}
          </div>
        ) : !status ? (
          <p className="font-mono text-[12px] text-[var(--muted)]">Execution details unavailable.</p>
        ) : (
          <>
            <div className="flex flex-wrap items-center gap-2.5">
              <h1 className="m-0 font-mono text-[18px] font-semibold text-[var(--text)]">{executionId}</h1>
              <Badge tone={status.status === 'completed' ? 'ok' : status.status === 'errored' ? 'danger' : 'neutral'}>
                {status.status}
              </Badge>
              {verdict && (
                <Badge tone={verdict === 'passed' ? 'ok' : verdict === 'failed' ? 'danger' : 'neutral'}>
                  {verdict === 'passed' ? '✓ passed' : verdict === 'failed' ? '✕ failed' : verdict}
                </Badge>
              )}
            </div>

            {reqs.length > 0 && (
              <section className="overflow-hidden rounded-[2px] border border-[var(--border)] bg-[var(--surface)]">
                <header className="border-b border-[var(--border-soft)] px-4 py-2.5 font-mono text-[11px] uppercase tracking-[0.06em] text-[var(--muted)]">
                  Requirements ({reqs.length})
                </header>
                <ul className="m-0 list-none divide-y divide-[var(--border-soft)] p-0">
                  {reqs.map((r, i) => (
                    <li key={`${r.id}-${i}`} className="flex items-start justify-between gap-3 px-4 py-3">
                      <div className="min-w-0 space-y-1">
                        <div className="flex items-center gap-2">
                          <Badge tone={r.outcome === 'passed' ? 'ok' : r.outcome === 'failed' ? 'danger' : 'neutral'}>
                            {r.outcome}
                          </Badge>
                          <span className="font-mono text-[12.5px] font-medium text-[var(--text)]">{r.id}</span>
                        </div>
                        {r.reason && <p className="m-0 text-[13px] text-[var(--muted)]">{r.reason}</p>}
                      </div>
                    </li>
                  ))}
                </ul>
              </section>
            )}

            <section className="overflow-hidden rounded-[2px] border border-[var(--border)] bg-[var(--surface)]">
              <header className="border-b border-[var(--border-soft)] px-4 py-2.5 font-mono text-[11px] uppercase tracking-[0.06em] text-[var(--muted)]">
                Recorded Execution Status
              </header>
              <pre className="m-0 max-h-[420px] overflow-auto bg-[var(--bg)] p-4 font-mono text-[12px] text-[var(--text)]">
                {JSON.stringify(status, null, 2)}
              </pre>
            </section>
          </>
        )}
      </div>
    </div>
  );
}
