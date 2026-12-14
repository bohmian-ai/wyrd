import { useEffect, useState } from 'react';
import { Link, useFetcher, useSearchParams } from 'react-router';
import type { CardTypes } from 'wyrd-ai';
import { PRICE_DIMENSIONS, adapterLabel, fmtClock, fmtMoney, fmtWhen, modelPath, perMillion, tiered, type PriceField } from '$lib/gateway';
import { guidance } from '~/components/observe/Console';
import { CONTROL, DataTable, MONO, NOTE, NUM, SUB, TD } from '~/components/repositories/parts';
import { FOOT, HINT, Pill, SELECTED, SMALL } from '~/components/settings/parts';
import { Refusal } from '~/components/settings/Refusal';
import { Button, Field, Input, KeyValueList, Notice, Section, Select, cn } from '~/components/ui/primitives';
import type { GatewayActed, GatewayData } from '~/routes/tenant-settings-gateway';

type Data = Extract<GatewayData, { tab: 'pricing' }>;
type View = NonNullable<Data['view']['value']>;
type Summary = View['models'][number];
type Fields = Record<PriceField, string> & { currency: string; from: string };

const MUTED = 'text-[var(--muted)]';
const at = (iso: string | null | undefined) => (iso ? fmtWhen(Date.parse(iso)) : 'never');
const day = (iso: string) => iso.slice(0, 10);
const refresh = (seconds: number) => (seconds === 3600 ? 'Hourly' : seconds % 3600 === 0 ? `Every ${seconds / 3600} hours` : seconds % 60 === 0 ? `Every ${seconds / 60} minutes` : `Every ${seconds} seconds`);
const rate = (v: string) => v.trim() === '' || /^\d+(\.\d{1,6})?$/.test(v.trim());

/**
 * Gateway → Pricing: the public catalog snapshot the server refreshes in the
 * background, and the price in force for each model, where a tenant's
 * negotiated price overrides the catalog. Every call records the price
 * version it was admitted under. A model without a usable price stays unknown
 * and is never shown as zero.
 */
export function Pricing({ data, here, to }: { data: Data; here: (change: Record<string, string | null>) => string; to: (path: string, params?: Record<string, string>) => string }) {
  const [search] = useSearchParams();
  const fetcher = useFetcher<GatewayActed>();
  const form = fetcher.data;
  /** The view a price save answered with, shown in place of a reload until the loader reads the page again. */
  const [applied, setApplied] = useState<{ on: unknown; view: View } | null>(null);
  const [fields, setFields] = useState<Fields>({ input: '', output: '', cached: '', currency: 'USD', from: '' });
  const [editing, setEditing] = useState(false);
  /** Messages show once a save was refused, and then follow the edits. */
  const [refused, setRefused] = useState(false);
  const [answered, setAnswered] = useState(false);
  useEffect(() => {
    if (!form) return;
    setAnswered(true);
    if (form.problem) return;
    setEditing(false);
    if (form.view) setApplied({ on: data.view, view: form.view as View });
    // Only a new answer is applied; the view it replaces is read when it arrives.
  }, [form]);

  const view = applied?.on === data.view ? applied.view : data.view.value;
  const catalog = view?.catalog;
  if (data.view.problem || !view || !catalog) return <Refusal problem={data.view.problem} action="Manage the LLM Gateway" />;
  const prices = view.models;
  const CURRENCY = view.currency ?? 'USD';
  /** The opened model, with one page of its retained versions; the server reads them only when a model is open. */
  const history = view.history ?? null;
  const open = history?.summary ?? null;
  const price = (v: number | null) => (v === null ? null : fmtMoney(v, CURRENCY, 2));
  const today = new Date(data.now).toISOString().slice(0, 10);
  const shown = (path: string) => !!open && modelPath(open.model) === path;
  const changed = form?.section === 'pricing' && !form.problem && form.model && open && form.model === modelPath(open.model) ? form.at : null;

  /** Version rows, newest first; the one analytics uses for new calls is marked. */
  function versions(p: Summary) {
    const inForce = p.analytics?.version;
    const rows = (history?.versions ?? []).map((entry) => ({
      version: entry.version,
      from: day(entry.effective_at),
      source: entry.active ? 'Tenant override' : 'Tenant override, removed',
      currency: entry.currency,
    }));
    for (const one of [p.analytics, p.enforcement])
      if (one?.source === 'catalog' && !rows.some((r) => r.version === one.version)) rows.push({ version: one.version, from: '—', source: 'Catalog', currency: one.currency });
    return rows.map((r) => ({ ...r, active: r.version === inForce }));
  }
  function start(p: Summary) {
    const rates = (p.analytics?.rates ?? []) as CardTypes.GatewayPriceRate[];
    const value = (dimension: string) => perMillion(rates, dimension)?.toString() ?? '';
    setFields({ input: value('input_tokens'), output: value('output_tokens'), cached: value('cache_read_input_tokens'), currency: CURRENCY, from: today });
    setRefused(false);
    setAnswered(false);
    setEditing(true);
  }
  function check() {
    const e: Partial<Record<PriceField | 'currency' | 'from', string>> = {};
    for (const f of ['input', 'output', 'cached'] as const) if (!rate(fields[f])) e[f] = 'A price of 0 or more per million tokens, or blank';
    if (!fields.input.trim() && !fields.output.trim()) e.input = 'Set an input or output price';
    if (fields.currency !== CURRENCY) e.currency = `Active prices and budgets share one currency. This workspace uses ${CURRENCY}.`;
    if (!/^\d{4}-\d{2}-\d{2}$/.test(fields.from) || Number.isNaN(Date.parse(fields.from))) e.from = 'A date, YYYY-MM-DD';
    return e;
  }
  const errors = refused ? check() : {};
  const set = (name: keyof Fields, value: string) => setFields((held) => ({ ...held, [name]: value }));
  const hidden = (path: string) => (
    <>
      <input type="hidden" name="model" value={path} />
      <input type="hidden" name="after" value={search.get('after') ?? ''} />
    </>
  );

  return (
    <>
      <Section
        padded={false}
        title="Price catalog"
        actions={
          catalog.state === 'stale' ? (
            <Pill tone="warn" label="Stale: using the last good snapshot" />
          ) : catalog.state === 'unavailable' ? (
            <Pill tone="danger" label="Unavailable: no snapshot yet" />
          ) : (
            <Pill tone="ok" label="Current" />
          )
        }
        data-testid="catalog"
      >
        <div className="grid gap-4 p-4">
          {catalog.state !== 'current' && (
            <Notice
              tone="warn"
              title={catalog.last_error ? `The last fetch failed: ${catalog.last_error}.` : 'The catalog has not been fetched yet.'}
              detail={catalog.state === 'stale' ? 'Prices from the last good snapshot stay in use until a fetch succeeds.' : 'Calls without a tenant price are unpriced until a fetch succeeds.'}
            />
          )}
          <KeyValueList
            items={[
              { label: 'Source', value: `${catalog.source}, public list prices. Indicative; your provider's invoice is final.` },
              {
                label: 'Snapshot in use',
                value: catalog.revision ? (
                  <>
                    <span className={MONO}>{catalog.revision}</span>, fetched {at(catalog.fetched_at)}
                  </>
                ) : (
                  <span className={MUTED}>None</span>
                ),
              },
              { label: 'Refresh', value: `${refresh(catalog.refresh_interval_seconds)}, in the background. Last attempt ${at(catalog.last_attempt_at)}.` },
              { label: 'Price changes', value: 'Each call keeps the price version it was admitted under, so earlier costs do not change.' },
            ]}
          />
        </div>
      </Section>

      <Section padded={false} title="Prices in force" description={`${CURRENCY} per million tokens`}>
        <DataTable label="Prices in force" columns={['Model', 'Source', 'Input', 'Output', 'Cached input', 'State', '']} right={['Input', 'Output', 'Cached input']}>
          {prices.map((p) => {
            const e = p.analytics;
            const path = modelPath(p.model);
            return (
              <tr key={path} className={shown(path) ? SELECTED : undefined} data-model={path}>
                <td className={TD}>
                  <span className={MONO}>{p.model.model}</span>
                  <span className={SUB}>
                    {p.adapter ? adapterLabel(p.adapter as CardTypes.ProviderAdapter) : 'Provider'} · {p.model.deployment}
                  </span>
                </td>
                <td className={cn(TD, 'whitespace-nowrap')}>
                  {!e ? (
                    <span className={MUTED}>None</span>
                  ) : e.source === 'tenant' ? (
                    <>
                      Tenant override
                      <span className={SUB}>from {p.since ? day(p.since) : e.version}</span>
                    </>
                  ) : (
                    <>
                      Catalog
                      <span className={cn(SUB, 'font-mono')}>{catalog.revision}</span>
                    </>
                  )}
                </td>
                {PRICE_DIMENSIONS.map(([f, dimension]) => {
                  const value = e ? price(perMillion(e.rates as CardTypes.GatewayPriceRate[], dimension)) : null;
                  return (
                    <td key={f} className={NUM} data-testid={`price-${f}`}>
                      {!e ? (
                        <span className="text-[var(--warn-text)]">Unknown</span>
                      ) : value === null ? (
                        <span className={MUTED} title="Not billed for this model">
                          —
                        </span>
                      ) : (
                        value
                      )}
                    </td>
                  );
                })}
                <td className={TD}>{!e ? <Pill tone="warn" label="No price: calls unpriced" /> : <Pill tone="ok" label="Priced" />}</td>
                <td className={cn(TD, 'text-right whitespace-nowrap')}>
                  <Link className={cn(CONTROL, SMALL)} to={here({ model: shown(path) ? null : path, before: null })} aria-expanded={shown(path)} onClick={() => setEditing(false)} preventScrollReset>
                    {shown(path) ? 'Close' : 'Details'}
                  </Link>
                </td>
              </tr>
            );
          })}
          {!prices.length && (
            <tr>
              <td colSpan={7} className={cn(TD, MUTED)}>
                No deployment names a model yet, so no price is in force.
              </td>
            </tr>
          )}
        </DataTable>
        {view.next && (
          <div className={cn(FOOT, 'justify-end')}>
            <Link className={CONTROL} to={here({ after: view.next, model: null, before: null })}>
              More models
            </Link>
          </div>
        )}

        {open &&
          (() => {
            const e = open.analytics;
            const path = modelPath(open.model);
            const rows = versions(open);
            const title = open.overridden ? 'Edit negotiated price' : 'Set negotiated price';
            return (
              <div className="grid gap-3 border-t border-[var(--border)] p-4" data-testid="price-detail">
                <h3 className={cn(MONO, 'm-0 font-semibold text-[var(--text)]')}>{path}</h3>
                {!prices.some((p) => modelPath(p.model) === path) && <p className={HINT}>This model is not on the page of prices above.</p>}
                {e && tiered(e.rates as CardTypes.GatewayPriceRate[]) && (
                  <p className={NOTE}>
                    <b>Condition.</b> Rates change once a call's input passes a token threshold; the table shows the lowest tier.
                  </p>
                )}
                {!e && (
                  <p className={NOTE}>
                    The catalog has no price for this model, so its calls are unpriced and their cost is unknown. A negotiated price applies to calls admitted from its start; earlier calls stay
                    unpriced.
                  </p>
                )}
                {open.enforcement && open.enforcement.version !== e?.version && (
                  <p className={NOTE}>
                    Budgets value calls at <span className="font-mono">{open.enforcement.version}</span> until the budget policy is saved again.
                  </p>
                )}
                {answered && form?.problem ? (
                  <Notice tone="danger" title={`Not saved: ${form.problem.title}`} detail={`${guidance(form.problem)} Nothing was changed.`} code={form.problem.code} />
                ) : (
                  changed && <Notice tone="ok" title={`Changed at ${fmtClock(changed)} UTC.`} />
                )}

                <div className="rounded-[2px] border border-[var(--border-soft)]">
                  <DataTable label={`Price versions for ${path}`} className="min-w-[520px]" columns={['Version', 'Applies from', 'Source', 'Currency', 'For new calls']}>
                    {rows.map((v) => (
                      <tr key={v.version}>
                        <td className={cn(TD, MONO)}>{v.version}</td>
                        <td className={TD}>{v.from}</td>
                        <td className={TD}>{v.source}</td>
                        <td className={cn(TD, MONO)}>{v.currency}</td>
                        <td className={TD}>{v.active ? '✓ Yes' : 'No'}</td>
                      </tr>
                    ))}
                    {!rows.length && (
                      <tr>
                        <td colSpan={5} className={cn(TD, MUTED)}>
                          No price versions. Every call so far is unpriced.
                        </td>
                      </tr>
                    )}
                  </DataTable>
                </div>
                {history?.next_before && (
                  <div>
                    <Link className={CONTROL} to={here({ before: history.next_before })} preventScrollReset>
                      Older versions
                    </Link>
                  </div>
                )}

                {editing ? (
                  <fetcher.Form
                    className="grid gap-3"
                    method="post"
                    noValidate
                    data-testid="override-form"
                    onSubmit={(event) => {
                      const invalid = Object.keys(check()).length > 0;
                      setRefused(invalid);
                      if (invalid) event.preventDefault();
                    }}
                  >
                    <input type="hidden" name="intent" value="price" />
                    {hidden(path)}
                    <h4 className="m-0 text-[13px] font-semibold text-[var(--text)]">{title}</h4>
                    <div className="grid grid-cols-[repeat(auto-fill,minmax(200px,1fr))] items-start gap-3">
                      {PRICE_DIMENSIONS.map(([f, , label]) => (
                        <Field key={f} id={`o-${f}`} label={`${label}, per million tokens`} error={errors[f]}>
                          <Input className="font-mono" name={f} inputMode="decimal" value={fields[f]} onChange={(event) => set(f, event.currentTarget.value)} placeholder="Not billed" />
                        </Field>
                      ))}
                      <Field id="o-currency" label="Currency" error={errors.currency}>
                        <Select name="currency" value={fields.currency} onChange={(event) => set('currency', event.currentTarget.value)}>
                          {[...new Set([CURRENCY, 'USD', 'EUR'])].map((c) => (
                            <option key={c}>{c}</option>
                          ))}
                        </Select>
                      </Field>
                      <Field id="o-from" label="Applies from (UTC)" error={errors.from} hint={errors.from ? undefined : 'Calls admitted earlier keep their price.'}>
                        <Input className="font-mono" name="from" value={fields.from} onChange={(event) => set('from', event.currentTarget.value)} />
                      </Field>
                    </div>
                    <div className="flex gap-2">
                      <Button type="submit" variant="primary" disabled={fetcher.state !== 'idle'}>
                        Save
                      </Button>
                      <Button type="button" onClick={() => setEditing(false)}>
                        Cancel
                      </Button>
                    </div>
                  </fetcher.Form>
                ) : (
                  <div className="flex flex-wrap gap-2">
                    <Button type="button" onClick={() => start(open)} data-testid="override-start">
                      {title}
                    </Button>
                    {open.overridden && (
                      <fetcher.Form method="post">
                        <input type="hidden" name="intent" value="unprice" />
                        {hidden(path)}
                        <Button type="submit" variant="danger" disabled={fetcher.state !== 'idle'}>
                          Remove override
                        </Button>
                      </fetcher.Form>
                    )}
                    <Link className={CONTROL} to={to('gateway', { deployment: open.model.deployment })}>
                      Usage for this model
                    </Link>
                  </div>
                )}
              </div>
            );
          })()}
      </Section>
    </>
  );
}
