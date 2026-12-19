import { useEffect, useState } from 'react';
import { Link, useFetcher, useLoaderData, type ActionFunctionArgs, type LoaderFunctionArgs, type ShouldRevalidateFunctionArgs } from 'react-router';
import { isHttpError } from '$lib/server/http';
import { fmtInstant } from 'wyrd-ai-ui/format';
import { call, id, read } from '$lib/server/admin';
import type { BrowserSession } from '$lib/server/auth/browser-sessions';
import { reject } from '$lib/server/auth/session';
import { safeProblem, type WyrdProblem } from '$lib/server/problem';
import type { ShownProblem } from '~/components/observe/Console';
import { BODY, CONTROL, DataTable, MONO, SUB, TD } from '~/components/repositories/parts';
import { Outcome } from '~/components/settings/Outcome';
import { Pill } from '~/components/settings/parts';
import { Refusal } from '~/components/settings/Refusal';
import { Button, EmptyState, Input, PageHeader, Section, Select, cn } from '~/components/ui/primitives';
import { requireTenantSession, tenantAction } from '~/server/session';

/** A whole-partition horizon: UTC days or calendar months. */
type Horizon = { amount: number; unit: 'days' | 'months' };
/** `GET /v1/tenants/{tenantKey}/bifrost/expiration` item: one expirable table as the server projects it. */
type TableExpiration = {
  namespace: string;
  name: string;
  owner: 'tenant' | 'deployment';
  minimum: Horizon | null;
  default: Horizon | null;
  policy: { horizon: Horizon; updated_at: string } | null;
  effective: Horizon | null;
};
/** What a set or clear answers: the one table as the server now reads it, or the refusal that changed nothing. */
type ExpirationActed = { problem?: WyrdProblem; table?: TableExpiration; done?: string };

/** One server-bounded page of the tenant's expirable tables, from one read; a refusal is its safe problem. */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session, url } = await requireTenantSession(params.tenantKey ?? '', request);
  const tenant = { key: session.tenantKey, name: session.tenantName };
  const cursor = url.searchParams.get('cursor');
  try {
    const { tables, next_cursor } = await read<{ tables: TableExpiration[]; next_cursor?: string }>(session, cursor ? `/bifrost/expiration?cursor=${id(cursor)}` : '/bifrost/expiration');
    return { tenant, viewer: session.principalId, tables, next: next_cursor ?? null, cursor, problem: null };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { tenant, viewer: session.principalId, tables: [] as TableExpiration[], next: null, cursor, problem: safeProblem(cause) as ShownProblem };
  }
}

/** A set or clear answers its one row, which the page replaces in place: no listing reload follows. */
export const shouldRevalidate = ({ formMethod, defaultShouldRevalidate }: ShouldRevalidateFunctionArgs) => !formMethod && defaultShouldRevalidate;

/** One required, bounded form field. */
function field(form: FormData, name: string): string {
  const value = form.get(name);
  if (typeof value !== 'string' || !value.trim() || value.length > 512) reject('validation');
  return value.trim();
}

/** The policy route of the table a form names. */
const policyPath = (form: FormData) => `/bifrost/tables/${id(field(form, 'namespace'))}/${id(field(form, 'name'))}/expiration`;

/** Each intent answers with the server's view of the one table it changed. */
const INTENTS: Readonly<Record<string, (form: FormData, session: BrowserSession) => Promise<ExpirationActed>>> = {
  /** Store a horizon; the server checks it against the table's declaration and deletes nothing now. */
  async set(form, session) {
    const amount = Number(field(form, 'amount'));
    const unit = field(form, 'unit');
    if (!Number.isInteger(amount) || (unit !== 'days' && unit !== 'months')) reject('validation');
    const table = (await (await call(session, 'PUT', policyPath(form), { horizon: { amount, unit } })).json()) as TableExpiration;
    return { table, done: `${field(form, 'name')} now keeps ${amount} ${unit}. Older partitions leave on the next maintenance pass.` };
  },
  /** Remove the tenant's policy; a declared default, if any, applies again. */
  async clear(form, session) {
    const table = (await (await call(session, 'DELETE', policyPath(form))).json()) as TableExpiration;
    return { table, done: `${field(form, 'name')} has no policy now.` };
  },
};

/** Run the expiration change the form's `intent` names, as the tenant's session and from this origin only. */
export function action({ params, request }: ActionFunctionArgs) {
  return tenantAction(params.tenantKey, request, (form, session) => {
    const intent = form.get('intent');
    if (typeof intent !== 'string' || !Object.hasOwn(INTENTS, intent)) reject('validation');
    return INTENTS[intent](form, session);
  });
}

const span = (horizon: Horizon) => `${horizon.amount} ${horizon.amount === 1 ? horizon.unit.slice(0, -1) : horizon.unit}`;
const rowId = (table: TableExpiration) => `${table.namespace}.${table.name}`;
const bounds = (table: TableExpiration) => [table.minimum && `at least ${span(table.minimum)}`, table.default && `default ${span(table.default)}`].filter(Boolean).join(' · ');

/**
 * Settings → Data expiration: each table this workspace may expire, with its
 * policy and the horizon Forge enforces, set or cleared inline. Expiration
 * removes whole partitions in the background; changing a policy deletes
 * nothing at once.
 */
export default function TenantSettingsExpiration() {
  const data = useLoaderData<typeof loader>();
  const fetcher = useFetcher<ExpirationActed>();
  const base = `/t/${encodeURIComponent(data.tenant.key)}/settings/expiration`;
  /** Rows a set or clear replaced, for the listing they were read against; a new page of tables starts clean. */
  const [changed, setChanged] = useState<{ on: readonly TableExpiration[]; rows: Record<string, TableExpiration> }>({ on: data.tables, rows: {} });
  useEffect(() => {
    const table = fetcher.data?.table;
    if (table) setChanged((held) => ({ on: data.tables, rows: { ...(held.on === data.tables ? held.rows : {}), [rowId(table)]: table } }));
    // Only a new answer replaces a row; the listing it belongs to is read when it arrives.
  }, [fetcher.data]);
  const tables = changed.on === data.tables ? data.tables.map((table) => changed.rows[rowId(table)] ?? table) : data.tables;

  return (
    <>
      <title>{`Data expiration · ${data.tenant.name} · Wyrd`}</title>
      <PageHeader
        title="Data expiration"
        description={`How long ${data.tenant.name} keeps each table's data. Whole partitions older than the horizon leave in background maintenance; a table without a horizon keeps everything.`}
      />
      <div className={BODY}>
        <Outcome form={fetcher.data} />

        {data.problem ? (
          <Refusal problem={data.problem} action="Manage data expiration" />
        ) : (
          <>
            <Section padded={false}>
              {tables.length ? (
                <DataTable label="Data expiration" columns={['Table', 'Policy', 'In force', 'Updated', 'Set horizon']} right={['Set horizon']}>
                  {tables.map((table) => (
                    <tr key={rowId(table)}>
                      <td className={cn(TD, 'whitespace-nowrap')}>
                        <b className={cn(MONO, 'font-medium')}>{rowId(table)}</b>
                        {bounds(table) && <span className={SUB}>{bounds(table)}</span>}
                      </td>
                      <td className={cn(TD, 'whitespace-nowrap')}>{table.policy ? span(table.policy.horizon) : '—'}</td>
                      <td className={TD}>{table.effective ? <Pill tone="info" label={span(table.effective)} /> : <Pill tone="off" label="Kept" />}</td>
                      <td className={cn(TD, 'text-[var(--muted)]')}>{table.policy ? fmtInstant(Date.parse(table.policy.updated_at)) : '—'}</td>
                      <td className={TD}>
                        {table.owner === 'deployment' ? (
                          <span className="block text-right text-[var(--muted)]">Set by the deployment</span>
                        ) : (
                          <span className="flex items-center justify-end gap-1.5">
                            {/* Keyed by the stored policy, so the inputs show what the server answered. */}
                            <fetcher.Form className="flex items-center gap-1.5" method="post" action={base} key={table.policy?.updated_at ?? 'none'}>
                              <input type="hidden" name="intent" value="set" />
                              <input type="hidden" name="namespace" value={table.namespace} />
                              <input type="hidden" name="name" value={table.name} />
                              <Input className="w-20 font-mono" type="number" name="amount" min={1} required aria-label={`Horizon for ${rowId(table)}`} defaultValue={table.policy?.horizon.amount ?? ''} />
                              <Select className="w-auto" name="unit" aria-label={`Unit for ${rowId(table)}`} defaultValue={table.policy?.horizon.unit ?? 'days'}>
                                <option value="days">days</option>
                                <option value="months">months</option>
                              </Select>
                              <Button type="submit" disabled={fetcher.state !== 'idle'}>
                                Set
                              </Button>
                            </fetcher.Form>
                            {table.policy && (
                              <fetcher.Form method="post" action={base}>
                                <input type="hidden" name="intent" value="clear" />
                                <input type="hidden" name="namespace" value={table.namespace} />
                                <input type="hidden" name="name" value={table.name} />
                                <Button type="submit" variant="ghost" disabled={fetcher.state !== 'idle'} aria-label={`Clear the policy for ${rowId(table)}`}>
                                  Clear
                                </Button>
                              </fetcher.Form>
                            )}
                          </span>
                        )}
                      </td>
                    </tr>
                  ))}
                </DataTable>
              ) : (
                <EmptyState title="No table in this workspace can expire yet" description="Datasets you register appear here." />
              )}
            </Section>
            {(data.cursor || data.next) && (
              <nav className="flex gap-2" aria-label="Table pages">
                {data.cursor && (
                  <Link className={CONTROL} to={base}>
                    First tables
                  </Link>
                )}
                {data.next && (
                  <Link className={CONTROL} to={`${base}?cursor=${encodeURIComponent(data.next)}`}>
                    Next tables
                  </Link>
                )}
              </nav>
            )}
          </>
        )}
      </div>
    </>
  );
}
