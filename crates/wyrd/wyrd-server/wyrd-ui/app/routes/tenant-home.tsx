import { Link, useLoaderData, useNavigate } from 'react-router';
import type { LoaderFunctionArgs } from 'react-router';
import {
  failed,
  loadPanel,
  resolveRange,
  verifierLabels,
  type Loaded,
  type RecordTableProps,
} from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { fmtAgo, fmtDuration, fmtNumber, parseInstant } from 'wyrd-ai-ui/format';
import type { CardTypes } from 'wyrd-ai';
import { HOME_FAILURES, HOME_RANGE, keyed, readServices } from '$lib/overview';
import { RANGES } from '$lib/dashboards-host';
import { requireTenantSession } from '~/server/session';
import { Badge, cn } from '~/components/ui/primitives';

const FAILURE_COLUMNS = [
  'recorded_at',
  'execution_id',
  'verifier_card_uid',
  'subject_kind',
  'subject_name',
  'subject_version',
  'service_name',
  'status',
  'verdict',
];

const KIND_TOKENS: Record<string, string> = {
  Verifier: 'var(--declare)',
  Service: 'var(--observe)',
  Agent: 'var(--series-3)',
  Prompt: 'var(--series-4)',
  Model: 'var(--series-5)',
  Data: 'var(--selected-border)',
};

export async function loader({ params, request }: LoaderFunctionArgs) {
  const tenantKey = params.tenantKey ?? 'dev';
  const { session, url } = await requireTenantSession(tenantKey, request);
  const signal = request.signal;
  const context = { executor: nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body)), signal };

  const now = Date.now();
  const picked = url.searchParams.get('last');
  const last = picked && (RANGES as readonly string[]).includes(picked) ? picked : HOME_RANGE;
  const range = resolveRange({ last }, now);

  const [failures, serviceSummary, inventory] = await Promise.all([
    (
      loadPanel(
        'RecordTable',
        { signal: 'executions', where: [{ column: 'verdict', value: 'failed' }], columns: FAILURE_COLUMNS, limit: HOME_FAILURES },
        { ...context, range }
      ) as Promise<RecordTableProps>
    ).then(async (table) => {
      if (table.result.state !== 'populated') return { table, labels: {} as Record<string, string> };
      const { columns, rows } = table.result.data.rows;
      const at = columns.findIndex((c) => c.name === 'verifier_card_uid');
      return { table, labels: await verifierLabels(rows.slice(0, HOME_FAILURES).map((r) => r[at]), context) };
    }),
    readServices(context, range),
    context.executor
      .run([{ op: 'cards.inventory' }], signal)
      .then(([read]): Loaded<CardTypes.CardInventoryResponse> => (read.ok ? { state: 'populated', data: read.value } : failed(read.problem))),
  ]);

  return {
    tenantKey,
    viewer: session.principalId,
    range,
    last,
    checked: new Date(now).toISOString(),
    failures,
    serviceSummary,
    inventory,
  };
}

export default function TenantHome() {
  const data = useLoaderData<typeof loader>();
  const navigate = useNavigate();
  const base = `/t/${encodeURIComponent(data.tenantKey)}`;

  const failureRows =
    data.failures.table.result.state === 'populated' ? keyed(data.failures.table.result.data.rows).slice(0, HOME_FAILURES) : [];
  const groupedFailures = failureRows.reduce<Array<{ row: Record<string, unknown>; verifier: string; count: number }>>((acc, row) => {
    const verifier = data.failures.labels[String(row.verifier_card_uid)] ?? String(row.verifier_card_uid);
    const key = `${row.service_name ?? ''}::${verifier}::${row.subject_kind ?? ''}::${row.subject_name ?? ''}::${row.subject_version ?? ''}`;
    const hit = acc.find(
      (each) =>
        `${each.row.service_name ?? ''}::${each.verifier}::${each.row.subject_kind ?? ''}::${each.row.subject_name ?? ''}::${each.row.subject_version ?? ''}` ===
        key
    );
    if (hit) hit.count += 1;
    else acc.push({ row, verifier, count: 1 });
    return acc;
  }, []);

  const services = data.serviceSummary.state === 'populated' ? data.serviceSummary.data : [];
  const erroringServices = services.filter((s) => s.errors > 0).length;
  const counts = data.inventory.state === 'populated' ? data.inventory.data.counts : [];
  const totalCards = data.inventory.state === 'populated' ? counts.reduce((sum, each) => sum + each.count, 0) : 0;

  return (
    <div>
      {/* 58px Top Bar */}
      <header className="flex min-h-[58px] items-center justify-between border-b border-[var(--border)] px-6">
        <p className="m-0 text-[13px] text-[var(--muted)]">
          <span>{data.tenantKey}</span> / <strong className="font-semibold text-[var(--text)]">Overview</strong>
        </p>
        <div className="flex items-center gap-3">
          <span className="font-mono text-[11.5px] text-[var(--muted)]">
            Checked {fmtAgo(parseInstant(data.checked))}
          </span>
          <select
            aria-label="Range"
            value={data.last}
            onChange={(e) => navigate(`?${new URLSearchParams({ last: e.target.value })}`)}
            className="h-8 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-2.5 text-[12.5px] text-[var(--text)] cursor-pointer"
          >
            {RANGES.map((r) => (
              <option key={r} value={r}>
                Last {r}
              </option>
            ))}
          </select>
        </div>
      </header>

      {/* Operational Status Header */}
      <section className="flex flex-wrap items-baseline justify-between gap-4 border-b border-[var(--border)] px-6 py-5">
        <div>
          <h1 className="m-0 text-[24px] font-semibold tracking-[-0.02em] text-[var(--text)]">
            {failureRows.length > 0 ? (
              <>
                <span className="text-[var(--danger-text)]">{failureRows.length}</span> failed verification
                {failureRows.length === 1 ? '' : 's'} in the last {data.last}
              </>
            ) : (
              <>No failed verifications in the last {data.last}</>
            )}
          </h1>
          <p className="mt-1 m-0 text-[13.5px] text-[var(--muted)]">
            {services.length} observed service{services.length === 1 ? '' : 's'}
            {erroringServices > 0 ? ` (${erroringServices} reporting errors)` : ''} · {totalCards} registered cards
          </p>
        </div>
        <div className="flex items-center gap-2">
          <Link
            to={`${base}/observe`}
            className="inline-flex h-8 items-center rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-3 text-[12.5px] font-medium text-[var(--text)] no-underline hover:bg-[var(--surface-hover)]"
          >
            Open Observe
          </Link>
          <Link
            to={`${base}/verify?${new URLSearchParams({ from: data.range.from, to: data.range.to, where: JSON.stringify([{ column: 'verdict', value: 'failed' }]) })}`}
            className="inline-flex h-8 items-center rounded-[2px] bg-[var(--declare-fill)] px-3 text-[12.5px] font-semibold text-[var(--declare-ink)] no-underline hover:opacity-90"
          >
            Investigate failures
          </Link>
        </div>
      </section>

      {/* Main 2-column grid */}
      <div className="grid grid-cols-1 gap-5 px-6 py-5 pb-8 lg:grid-cols-[minmax(0,1fr)_320px]">
        <div className="flex min-w-0 flex-col gap-5">
          {/* Dominant Panel: Failing Now */}
          <section className="overflow-hidden rounded-[2px] border border-[var(--border)] border-t-2 border-t-[var(--danger)] bg-[var(--surface)]">
            <header className="flex items-center justify-between gap-2 border-b border-[var(--border-soft)] px-4 py-3">
              <div className="flex items-center gap-2">
                <h2 className="m-0 text-[14px] font-semibold text-[var(--text)]">Failing verifications</h2>
                {failureRows.length > 0 && <Badge tone="danger">{failureRows.length}</Badge>}
              </div>
              <Link
                to={`${base}/verify?${new URLSearchParams({ from: data.range.from, to: data.range.to, where: JSON.stringify([{ column: 'verdict', value: 'failed' }]) })}`}
                className="text-[12.5px] font-medium text-[var(--declare)] no-underline hover:underline"
              >
                View all in Verify →
              </Link>
            </header>
            {groupedFailures.length > 0 ? (
              <ul className="m-0 list-none divide-y divide-[var(--border-soft)] p-0">
                {groupedFailures.map(({ row, verifier, count }) => (
                  <li key={String(row.execution_id)}>
                    <Link
                      to={`${base}/verify?${new URLSearchParams({ from: data.range.from, to: data.range.to, where: JSON.stringify([{ column: 'verdict', value: 'failed' }]) })}`}
                      className="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-4 px-4 py-3 text-[var(--text)] no-underline transition-colors hover:bg-[var(--surface-hover)]"
                    >
                      <div className="min-w-0 space-y-0.5">
                        <div className="flex flex-wrap items-center gap-2">
                          <Badge tone="danger">✕ failed</Badge>
                          <span className="text-[13.5px] font-medium text-[var(--text)]">{verifier}</span>
                          {count > 1 && <Badge tone="neutral">{count}×</Badge>}
                        </div>
                        <div className="flex flex-wrap items-center gap-2 font-mono text-[11.5px] text-[var(--muted)]">
                          <span>{String(row.service_name ?? 'unattributed')}</span>
                          <span>·</span>
                          <span>
                            {String(row.subject_kind ?? 'Subject')}/{String(row.subject_name ?? '—')}
                            {row.subject_version ? `@${String(row.subject_version)}` : ''}
                          </span>
                        </div>
                      </div>
                      <span className="font-mono text-[11.5px] tabular-nums text-[var(--muted)]">
                        {fmtAgo(parseInstant(String(row.recorded_at)))}
                      </span>
                    </Link>
                  </li>
                ))}
              </ul>
            ) : (
              <p className="px-4 py-6 text-center text-[13px] text-[var(--muted)]">
                No failed verifications recorded in this window.
              </p>
            )}
          </section>

          {/* Services Table */}
          <section className="overflow-hidden rounded-[2px] border border-[var(--border)] bg-[var(--surface)]">
            <header className="flex items-center justify-between gap-2 border-b border-[var(--border-soft)] px-4 py-3">
              <h2 className="m-0 text-[14px] font-semibold text-[var(--text)]">Observed services</h2>
              <Link to={`${base}/observe`} className="text-[12.5px] font-medium text-[var(--declare)] no-underline hover:underline">
                Open Traces →
              </Link>
            </header>
            {services.length > 0 ? (
              <div className="overflow-x-auto">
                <table className="w-full min-w-[520px] text-left">
                  <thead>
                    <tr className="border-b border-[var(--border-soft)] bg-[var(--surface-2)]/50 text-[11.5px] font-medium text-[var(--muted)]">
                      <th className="px-4 py-2 font-medium">Service</th>
                      <th className="px-3 py-2 font-medium text-right">Operations</th>
                      <th className="px-3 py-2 font-medium text-right">Errors</th>
                      <th className="px-3 py-2 font-medium text-right">p95 latency</th>
                      <th className="px-4 py-2 font-medium text-right" />
                    </tr>
                  </thead>
                  <tbody className="divide-y divide-[var(--border-soft)] text-[13px]">
                    {services.map((svc) => (
                      <tr key={svc.service_name} className="hover:bg-[var(--surface-hover)]">
                        <td className="px-4 py-2.5">
                          <Link
                            to={`${base}/observe?${new URLSearchParams({ from: data.range.from, to: data.range.to, where: JSON.stringify([{ column: 'service_name', value: svc.service_name }]) })}`}
                            className="font-mono text-[12.5px] font-medium text-[var(--declare)] no-underline hover:underline"
                          >
                            {svc.service_name}
                          </Link>
                        </td>
                        <td className="px-3 py-2.5 text-right font-mono text-[12px] tabular-nums text-[var(--text)]">
                          {fmtNumber(svc.operations)}
                        </td>
                        <td className="px-3 py-2.5 text-right font-mono text-[12px] tabular-nums">
                          <span className={cn(svc.errors > 0 ? 'font-medium text-[var(--danger-text)]' : 'text-[var(--muted)]')}>
                            {fmtNumber(svc.errors)} ({svc.error_percent.toFixed(1)}%)
                          </span>
                        </td>
                        <td className="px-3 py-2.5 text-right font-mono text-[12px] tabular-nums text-[var(--text)]">
                          {svc.p95_ms === null ? '—' : fmtDuration(Math.round(svc.p95_ms))}
                        </td>
                        <td className="px-4 py-2.5 text-right">
                          <Link
                            to={`${base}/verify?${new URLSearchParams({ from: data.range.from, to: data.range.to, where: JSON.stringify([{ column: 'service_name', value: svc.service_name }]) })}`}
                            className="text-[12px] font-medium text-[var(--declare)] no-underline hover:underline"
                          >
                            Verify →
                          </Link>
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            ) : (
              <p className="px-4 py-6 text-center text-[13px] text-[var(--muted)]">
                No services reported telemetry in this window.
              </p>
            )}
          </section>
        </div>

        {/* Right Aside: Registered Cards */}
        <aside className="flex min-w-0 flex-col gap-4">
          <section className="overflow-hidden rounded-[2px] border border-[var(--border)] bg-[var(--surface)]">
            <header className="flex items-center justify-between border-b border-[var(--border-soft)] px-4 py-3">
              <h2 className="m-0 text-[14px] font-semibold text-[var(--text)]">Cards</h2>
              <span className="font-mono text-[12px] tabular-nums text-[var(--muted)]">{totalCards} registered</span>
            </header>
            <div className="p-4">
              {counts.length > 0 ? (
                <>
                  <div className="mb-3 flex h-2 gap-0.5" aria-hidden="true">
                    {counts.map((k) => (
                      <span key={k.kind} style={{ flex: k.count, background: KIND_TOKENS[k.kind] ?? 'var(--border)' }} />
                    ))}
                  </div>
                  <ul className="m-0 list-none space-y-1.5 p-0 text-[12.5px]">
                    {counts.map((k) => (
                      <li key={k.kind} className="flex items-center justify-between">
                        <span className="inline-flex items-center gap-2 text-[var(--text)]">
                          <span className="h-2 w-2 rounded-[1px]" style={{ background: KIND_TOKENS[k.kind] ?? 'var(--border)' }} />
                          {k.kind}
                        </span>
                        <span className="font-mono text-[12px] tabular-nums text-[var(--muted)]">{k.count}</span>
                      </li>
                    ))}
                  </ul>
                </>
              ) : (
                <p className="m-0 text-[12.5px] text-[var(--muted)]">No cards registered.</p>
              )}
            </div>
          </section>
        </aside>
      </div>
    </div>
  );
}
