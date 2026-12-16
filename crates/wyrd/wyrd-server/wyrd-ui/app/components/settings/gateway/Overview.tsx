import { Suspense, useEffect, useState, type ReactNode } from 'react';
import { Await, Link, useFetcher, useLocation, useNavigate } from 'react-router';
import { DEFAULT_RANGE, RANGES, fmtClock, fmtCompact, fmtDay, fmtInt, fmtMoney, fmtPct, fmtSeconds, fmtWhen, type Counts, type ModelKey, type RangeKey, type Read } from '$lib/gateway';
import { Seg } from '~/components/observe/Console';
import { CONTROL, DataTable, LINK, MONO, NUM, TD } from '~/components/repositories/parts';
import { FOOT, STATS } from '~/components/settings/parts';
import { Refusal } from '~/components/settings/Refusal';
import { SeriesChart } from '~/components/settings/SeriesChart';
import { KeyValueList, MetricCard, Notice, Section, Select, cn } from '~/components/ui/primitives';
import type { GatewayData } from '~/routes/tenant-settings-gateway';
import type { loader as modelsLoader } from '~/routes/tenant-settings-gateway-models';
import { More } from './More';

type Data = Extract<GatewayData, { tab: 'overview' }>;

/** What one model-table page was read for: the frozen window, the deployment and the cursor, as the URL spells them. */
export const modelsKey = (search: URLSearchParams) => ['range', 'at', 'deployment', 'after', 'before'].map((name) => search.get(name) ?? '').join('\n');
/** Whether two model page keys read the same window and deployment, whatever their cursors. */
const sameWindow = (a: string, b: string) => a.split('\n').slice(0, 3).join('\n') === b.split('\n').slice(0, 3).join('\n');

const TOKENS = ['input_tokens', 'output_tokens', 'cache_read_input_tokens'] as const;
const seconds = (value: number) => fmtSeconds(value);
const compact = (value: number) => fmtCompact(value);
/** A cost that is not known, which is never shown as zero. */
const UNKNOWN = 'text-[var(--warn-text)]';

/** One Overview read that was refused or failed: no figure is shown rather than a wrong one. */
function Failed({ problem, what, testid, className }: { problem: { code: string; status?: number } | null; what: string; testid: string; className?: string }) {
  const denied = problem?.status === 403;
  return (
    <div className={cn('col-span-full', className)} data-testid={testid}>
      <Notice
        tone={denied ? 'warn' : 'danger'}
        title={denied ? "You can't read Gateway calls in this workspace" : `${what} unavailable`}
        detail={denied ? 'Reading calls needs a Bifrost read grant. Ask a workspace administrator.' : 'Please try again later. No figure is shown rather than a wrong one.'}
        code={problem?.code}
      />
    </div>
  );
}

/**
 * One Overview panel's read, streamed or already resolved: pending while it is
 * read, its refusal or failure on its own, else `children` with its value.
 * A promise that rejects outright is a failure too, never a blank panel.
 */
function Panel<T>({ read, what, testid, className, children }: { read: Promise<Read<T>> | Read<T>; what: string; testid: string; className?: string; children: (value: T) => ReactNode }) {
  const failed = (problem: Read<T>['problem']) => <Failed problem={problem} what={what} testid={`${testid}-problem`} className={className} />;
  return (
    <Suspense
      fallback={
        <div className={cn('col-span-full text-sm text-[var(--muted)]', className)} aria-busy="true" data-testid={`${testid}-pending`}>
          Reading…
        </div>
      }
    >
      <Await resolve={read} errorElement={failed(null)}>
        {(settled: Read<T>) => (settled.value === null ? failed(settled.problem) : children(settled.value))}
      </Await>
    </Suspense>
  );
}

/** Once both settle, the page's known cost in each currency and its unpriced calls; nothing while either is read or failed. */
function CostNote({ data, to }: { data: Data; to: (path: string, params?: Record<string, string>) => string }) {
  // Nested on the loader's own promises: one built here would be rebuilt by every render a navigation retries, and never settle.
  return (
    <Suspense fallback={null}>
      <Await resolve={data.tiles}>
        {(tiles) => (
          <Await resolve={data.costs}>
            {(costs) =>
              tiles.value &&
              costs.value && (
                <span>
                  Known cost: {costs.value.map((c) => `${fmtMoney(c.amount, c.currency)} ${c.currency}`).join(' · ') || 'none'}. Currencies are not combined.
                  {tiles.value.unpriced > 0 && (
                    <>
                      {' '}
                      {fmtInt(tiles.value.unpriced)} calls have no usable price; see{' '}
                      <Link className={LINK} to={to('gateway', { tab: 'pricing' })}>
                        Pricing
                      </Link>
                      .
                    </>
                  )}
                </span>
              )
            }
          </Await>
        )}
      </Await>
    </Suspense>
  );
}

/**
 * Gateway → Overview: traffic, failures and latency over a range, then usage
 * and known cost per deployment and model. Token kinds stay in their own
 * columns and costs in their own currency; unpriced calls are counted, and
 * their cost is unknown rather than zero. Each panel is its own streamed read
 * and is pending, refused or failed on its own. Previous and Next models change only the URL's cursor:
 * the page's loader stays, and the table reads that one page from the
 * `gateway/models` route, showing the last page dimmed until it settles.
 * Call recording health is the answering server's own,
 * from its Overview view.
 */
export function Overview({ data, here, to }: { data: Data; here: (change: Record<string, string | null>) => string; to: (path: string, params?: Record<string, string>) => string }) {
  const navigate = useNavigate();
  const location = useLocation();
  const paging = useFetcher<typeof modelsLoader>();
  const loadPage = paging.load;
  const urlKey = modelsKey(new URLSearchParams(location.search));
  useEffect(() => {
    // The key names every search param the model page reads, so the search is as current as the key.
    if (urlKey !== data.modelsKey) void loadPage(`${to('gateway/models')}${location.search}`);
  }, [urlKey, data.modelsKey]);
  /** The model page the URL names: the page loader's, or the one paging read; absent while that is read. */
  const settled = urlKey === data.modelsKey ? data.models : paging.data?.key === urlKey ? paging.data.models : undefined;
  /** While the URL's page is read, the last page of this window and deployment stays, dimmed; another one's page never stands in. */
  const table = settled ?? (paging.data && sameWindow(paging.data.key, urlKey) ? paging.data.models : undefined) ?? data.models;
  const listed = 'problem' in data.view ? null : data.view;
  /** The deployment names More appended to the view's first page, until the view is read again. */
  const [appended, setAppended] = useState<{ on: unknown; names: string[]; next: string | null } | null>(null);
  const paged = appended?.on === data.view ? appended : { names: listed ? [...listed.deployments] : [], next: listed?.next ?? null };
  const range = data.range as RangeKey;
  const xFormat = range === '24h' ? fmtClock : fmtDay;
  if (!listed) return <Refusal problem={'problem' in data.view ? data.view.problem : null} action="Manage the LLM Gateway" />;

  /** Gateway call spans in Observe over this range. */
  const calls = to('/observe', { signal: 'traces', last: range, where: JSON.stringify([{ column: 'service_name', value: 'wyrd.gateway' }]) });
  /** A status time, or that this server has none. */
  const at = (iso: string | null | undefined) => (iso ? fmtWhen(Date.parse(iso)) : 'never on this server');
  /**
   * A range or deployment change, or choosing the shown range again, reads a new population: it drops the frozen
   * window and the model cursor, so the server resolves one new window for every panel and the table.
   */
  const fresh = (change: Record<string, string | null>) => here({ ...change, at: null, after: null, before: null });
  /** The model-table page after or before `model`, over the window this page shows, which stays in the URL. */
  const page = (side: 'after' | 'before', model: ModelKey) => here({ after: null, before: null, [side]: JSON.stringify(model) });
  const r = listed.recording;
  const names = data.deployment && !paged.names.includes(data.deployment) ? [...paged.names, data.deployment] : paged.names;

  return (
    <>
      <div className="flex flex-wrap items-center gap-2">
        <Seg label="Range" items={Object.entries(RANGES).map(([key, one]) => ({ key, label: one.label, current: range === key, to: fresh({ range: key === DEFAULT_RANGE ? null : key }) }))} />
        {/* The view lists one page of names at a time; a chosen deployment beyond those shown stays selectable. */}
        <Select
          id="gw-deployment"
          aria-label="Deployment"
          className="w-auto"
          value={data.deployment ?? 'all'}
          onChange={(event) => void navigate(fresh({ deployment: event.currentTarget.value === 'all' ? null : event.currentTarget.value }), { preventScrollReset: true })}
        >
          <option value="all">All deployments</option>
          {names.map((name) => (
            <option key={name} value={name}>
              {name}
            </option>
          ))}
        </Select>
        {paged.next && (
          <More<string> list="overview" after={paged.next} label="More deployments" onpage={(items, next) => setAppended({ on: data.view, names: [...paged.names, ...items], next })} />
        )}
      </div>

      <div className={STATS} data-testid="gateway-stats">
        <Panel read={data.tiles} what="Call counts are" testid="overview">
          {(tiles) => (
            <>
              <MetricCard label="Requests" value={fmtCompact(tiles.requests)} />
              <MetricCard label={`Failed · ${fmtInt(tiles.failed)}`} value={fmtPct(tiles.failed / Math.max(1, tiles.requests))} tone={tiles.failed > 0 ? 'danger' : undefined} />
              <MetricCard label="Refused by policy" value={fmtCompact(tiles.refused)} />
            </>
          )}
        </Panel>
        <Panel read={data.costs} what="Known cost is" testid="costs">
          {(costs) => costs.map((c) => <MetricCard key={c.currency} label={`Known cost, ${c.currency}`} value={fmtMoney(c.amount, c.currency)} />)}
        </Panel>
        <Suspense fallback={null}>
          <Await resolve={data.tiles}>
            {(tiles: Read<Counts>) =>
              tiles.value && (
                <div data-testid="unpriced">
                  <MetricCard label="Unpriced calls · cost unknown" value={fmtCompact(tiles.value.unpriced)} tone={tiles.value.unpriced > 0 ? 'warn' : undefined} />
                </div>
              )
            }
          </Await>
        </Suspense>
      </div>

      <div className="grid gap-4 lg:grid-cols-2">
        <Section title="Requests by outcome" description={`per ${RANGES[range].per}`}>
          <div data-testid="outcomes">
            <Panel read={data.outcomes} what="Requests are" testid="outcomes">
              {(outcomes) => (
                <SeriesChart
                  label="Requests by outcome"
                  x={outcomes.x}
                  series={[
                    { label: 'Succeeded', values: outcomes.succeeded },
                    { label: 'Failed', values: outcomes.failed },
                    { label: 'Refused by policy', values: outcomes.refused },
                  ]}
                  xFormat={xFormat}
                  yFormat={compact}
                  unit="calls"
                />
              )}
            </Panel>
          </div>
        </Section>
        <Section title="Latency" description="call start to completion">
          <div data-testid="latency">
            <Panel read={data.latency} what="Latency is" testid="latency">
              {(latency) => (
                <SeriesChart
                  label="Call latency"
                  x={latency.x}
                  series={[
                    { label: 'p50', values: latency.p50 },
                    { label: 'p95', values: latency.p95 },
                  ]}
                  xFormat={xFormat}
                  yFormat={seconds}
                  unit="seconds"
                />
              )}
            </Panel>
          </div>
        </Section>
      </div>

      <Section padded={false} title="By deployment and model" description={RANGES[range].label}>
        <Panel read={table} what="Models are" testid="models" className="p-4">
          {(models) => (
            <div aria-busy={settled ? undefined : true} className={settled ? undefined : 'opacity-60'} data-testid="models">
              {(models.tokens || models.costs) && (
                <div className="p-4">
                  <Failed problem={models.tokens ?? models.costs} what={models.tokens ? 'Token totals are' : 'Model costs are'} testid="enrichment-problem" />
                </div>
              )}
              <DataTable
                label="Usage by deployment and model"
                className="min-w-[1100px]"
                columns={['Deployment', 'Model', 'Requests', 'Failed', 'Refused', 'p95', 'Input tokens', 'Output tokens', 'Cached input', 'Known cost', 'Unpriced', '']}
                right={['Requests', 'Failed', 'Refused', 'p95', 'Input tokens', 'Output tokens', 'Cached input', 'Known cost', 'Unpriced']}
              >
                {models.rows.map((u) => (
                  <tr key={`${u.deployment}\u0000${u.model}`} data-model={u.model}>
                    <td className={cn(TD, 'whitespace-nowrap')}>
                      <Link className={LINK} to={to('gateway', { tab: 'deployments', d: u.deployment })}>
                        {u.deployment}
                      </Link>
                    </td>
                    <td className={cn(TD, MONO, 'whitespace-nowrap')}>{u.model}</td>
                    <td className={NUM}>{fmtInt(u.requests)}</td>
                    <td className={NUM}>{fmtInt(u.failed)}</td>
                    <td className={NUM}>{fmtInt(u.refused)}</td>
                    <td className={NUM} data-testid="p95">
                      {fmtSeconds(u.p95)}
                    </td>
                    {TOKENS.map((dimension) => {
                      const tokens = u.tokens?.[dimension];
                      return (
                        <td key={dimension} className={NUM} title={tokens}>
                          {u.tokens === null ? 'Unavailable' : fmtCompact(tokens === undefined ? null : Number(tokens))}
                        </td>
                      );
                    })}
                    <td className={NUM} data-testid="cost">
                      {!u.costs ? (
                        <span className={UNKNOWN}>Unavailable</span>
                      ) : (
                        <>
                          {u.costs.map((c) => (
                            <span key={c.currency} className="block">
                              {fmtMoney(c.amount, c.currency)}
                            </span>
                          ))}
                          {!u.costs.length ? <span className={UNKNOWN}>Unknown</span> : u.unpriced > 0 && <span className="block text-[var(--muted)]">+ unknown</span>}
                        </>
                      )}
                    </td>
                    <td className={NUM}>{u.unpriced ? fmtInt(u.unpriced) : '—'}</td>
                    <td className={cn(TD, 'whitespace-nowrap')}>
                      <Link className={LINK} to={calls}>
                        Calls
                      </Link>
                    </td>
                  </tr>
                ))}
                {!models.rows.length && (
                  <tr>
                    <td colSpan={12} className={cn(TD, 'text-[var(--muted)]')}>
                      No calls in this range.
                    </td>
                  </tr>
                )}
              </DataTable>
              <div className={FOOT}>
                <CostNote data={data} to={to} />
                {(models.previous || models.next) && (
                  <span className="ml-auto flex gap-2">
                    {models.previous && (
                      <Link className={CONTROL} to={page('before', models.previous as ModelKey)} data-testid="models-previous" preventScrollReset>
                        Previous models
                      </Link>
                    )}
                    {models.next && (
                      <Link className={CONTROL} to={page('after', models.next as ModelKey)} data-testid="models-next" preventScrollReset>
                        Next models
                      </Link>
                    )}
                  </span>
                )}
              </div>
            </div>
          )}
        </Panel>
      </Section>

      <Section title="Call recording" description="This server only, counted in its memory; other servers keep their own" data-testid="recording">
        <KeyValueList
          items={[
            {
              label: 'Rows staged for Bifrost',
              value: (
                <span data-testid="recording-staged">
                  {fmtInt(r.staged)} · last {at(r.last_staged_at)}
                </span>
              ),
            },
            {
              label: 'Rows lost',
              value: (
                <span data-testid="recording-dropped" className={r.dropped > 0 ? 'text-[var(--danger-text)]' : undefined}>
                  {fmtInt(r.dropped)} · last {at(r.last_dropped_at)}
                  {r.last_drop_reason && (
                    <>
                      {' · reason '}
                      <code className={MONO}>{r.last_drop_reason}</code>
                    </>
                  )}
                </span>
              ),
            },
          ]}
        />
      </Section>
    </>
  );
}
