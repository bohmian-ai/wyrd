/**
 * Model prices: what new calls and budgets are valued at, and one model's
 * negotiated price history at a time. A page and its open history are one read.
 */
import { useId, useState, type FormEvent } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Link } from '@tanstack/react-router';
import { ChevronDown, ChevronRight, Plus, TriangleAlert } from 'lucide-react';
import { ReadState } from '@spa/components/FacetRail';
import { Refused } from '@spa/components/settings/controls';
import { Button, Dropdown, EmptyState, FOCUS, Field, Input, KeyValueList, LINK, MONO, Modal, StatusBadge, TableHead, TableRow, cn } from '@spa/components/ui/core';
import type { GatewayModelPricingSummary, GatewayPriceCatalogStatus, GatewayPriceHistory, ModelRef } from '@spa/generated/contracts';
import { postGatewayModelPrice, postGatewayPriceRetirement } from '@spa/lib/http';
import type { GatewaySearch } from '@spa/lib/investigation';
import { shownProblem } from '@spa/lib/problems';
import { gatewayPricingViewQueryOptions, queryKeys } from '@spa/lib/queries';
import { PRICE_DIMENSIONS, adapterLabel, hasOtherRates, modelAddress, perMillion } from './policy';
import { useGatewayNavigate, utcClock, utcDay, type GatewayPageProps } from './shared';

const CELL = 'px-3 py-1.5 text-[13.5px]';
/** Narrow pages show a model's rates with its history instead. */
const WIDE = 'max-[760px]:hidden';
const RATE = cn(CELL, MONO, WIDE, 'text-right');
const COLUMNS = 7;

export function PricingView({ tenant, viewer, base, search }: GatewayPageProps) {
  const go = useGatewayNavigate(base);
  const { after, model, before } = search;
  const query = useQuery({
    ...gatewayPricingViewQueryOptions(tenant, viewer, {
      ...(after !== undefined && { after }),
      ...(model !== undefined && { model }),
      ...(before !== undefined && { before }),
    }),
    // Opening a history keeps the page of models it belongs to; another page never stands in.
    placeholderData: (previous, last) => {
      const shown = last?.queryKey.at(-1);
      return typeof shown === 'object' && shown.after === after ? previous : undefined;
    },
  });
  return (
    <ReadState query={query} loading="Loading model prices…">
      {({ catalog, currency, history, models, next }) => {
        // A linked model may sit on another page; it is shown first here.
        const elsewhere = history && modelAddress(history.summary.model) === model && !models.some((each) => modelAddress(each.model) === model);
        const rows = elsewhere ? [history.summary, ...models] : models;
        return (
          <>
            <header className="flex min-h-[54px] flex-wrap items-center gap-x-2.5 px-5 max-[760px]:py-2">
              <h1 className="m-0 text-[15px] font-semibold">Model prices</h1>
              <span className="text-[12.5px] text-[var(--muted)]">{currency} per million tokens</span>
              <CatalogStatus catalog={catalog} />
            </header>
            {rows.length === 0 ? (
              <EmptyState title="No models" description="A model appears here once a deployment lists it or it has a negotiated price." />
            ) : (
              <div className="overflow-x-auto">
                <table className="w-full border-collapse">
                  <TableHead className="border-t">
                    <tr>
                      <th scope="col" className={cn(CELL, 'pl-5 text-left text-[12px]')}>
                        Model / deployment
                      </th>
                      <th scope="col" className={cn(CELL, 'text-left text-[12px]')}>
                        Source
                      </th>
                      {PRICE_DIMENSIONS.map(({ dimension, label }) => (
                        <th key={dimension} scope="col" className={cn(CELL, WIDE, 'text-right text-[12px]')}>
                          {label}
                        </th>
                      ))}
                      <th scope="col" className={cn(CELL, WIDE, 'pl-6 text-left text-[12px]')}>
                        Budget rate
                      </th>
                      <th scope="col">
                        <span className="sr-only">History</span>
                      </th>
                    </tr>
                  </TableHead>
                  {rows.map((summary) => {
                    const address = modelAddress(summary.model);
                    const open = address === model;
                    return (
                      <tbody key={address}>
                        <PriceRow
                          summary={summary}
                          open={open}
                          onToggle={() => go({ tab: 'pricing', after, ...(!open && { model: address }) }, true)}
                        />
                        {open && (
                          <tr>
                            <td colSpan={COLUMNS} className="border-b border-[var(--border)] bg-[var(--surface-2)] p-0">
                              {history && !query.isPlaceholderData ? (
                                <History tenant={tenant} viewer={viewer} base={base} search={search} currency={currency} history={history} />
                              ) : (
                                <p role="status" className="m-0 px-6 py-4 text-[12.5px] text-[var(--muted)]">
                                  Loading price history…
                                </p>
                              )}
                            </td>
                          </tr>
                        )}
                      </tbody>
                    );
                  })}
                </table>
              </div>
            )}
            {(after !== undefined || next) && (
              <nav aria-label="Price pages" className="flex justify-end gap-2 px-5 py-2.5">
                <Button type="button" size="xs" disabled={after === undefined} onClick={() => go({ tab: 'pricing' })}>
                  First models
                </Button>
                <Button type="button" size="xs" disabled={!next} onClick={() => next && go({ tab: 'pricing', after: next })}>
                  Next models
                </Button>
              </nav>
            )}
          </>
        );
      }}
    </ReadState>
  );
}

const CATALOG = {
  current: { tone: 'ok', label: 'Current' },
  stale: { tone: 'warn', label: 'Stale' },
  unavailable: { tone: 'danger', label: 'Unavailable' },
} as const;

function CatalogStatus({ catalog }: { readonly catalog: GatewayPriceCatalogStatus }) {
  const { tone, label } = CATALOG[catalog.state];
  const when = (at: string | null | undefined) => (at ? `${utcDay(at)}, ${utcClock(at)}` : 'Never');
  return (
    <div className="ml-auto">
      <Dropdown
        align="end"
        triggerVariant="ghost"
        panelLabel="Price catalog"
        className="w-[340px] p-3"
        trigger={
          <>
            <StatusBadge tone={tone}>Catalog · {label}</StatusBadge>
            <ChevronDown size={13} aria-hidden="true" />
          </>
        }
      >
        {() => (
          <KeyValueList
            className="text-[13px]"
            items={[
              { label: 'Source', value: catalog.source },
              { label: 'Revision', value: catalog.revision ?? 'None', mono: true },
              { label: 'Loaded', value: when(catalog.fetched_at) },
              { label: 'Last attempt', value: when(catalog.last_attempt_at) },
              { label: 'Refreshes', value: `Every ${Math.round(catalog.refresh_interval_seconds / 60)} min` },
              ...(catalog.last_error ? [{ label: 'Problem', value: catalog.last_error }] : []),
            ]}
          />
        )}
      </Dropdown>
    </div>
  );
}

function PriceRow({ summary, open, onToggle }: { readonly summary: GatewayModelPricingSummary; readonly open: boolean; readonly onToggle: () => void }) {
  const { model, adapter, analytics, enforcement } = summary;
  const Chevron = open ? ChevronDown : ChevronRight;
  return (
    <TableRow
      onClick={onToggle}
      className={cn('h-[55px] cursor-pointer', open && 'bg-[var(--declare-soft)] shadow-[inset_3px_0_0_var(--declare)] hover:bg-[var(--declare-soft)]')}
    >
      <td className={cn(CELL, 'pl-5')}>
        {/* The row's own handler opens it, however the button is pressed. */}
        <button
          type="button"
          aria-expanded={open}
          aria-label={`Price history of ${modelAddress(model)}`}
          className={cn('cursor-pointer border-0 bg-transparent p-0 text-left text-[13.5px] font-semibold text-[var(--text)]', FOCUS)}
        >
          {model.model}
        </button>
        <small className="block text-[12px] text-[var(--muted)]">
          {adapter ? adapterLabel(adapter) : 'Deployment removed'} · {model.deployment}
        </small>
      </td>
      <td className={CELL}>
        {!analytics ? (
          <span className="text-[var(--warn-text)]">Unpriced</span>
        ) : analytics.source === 'tenant' ? (
          <span className="font-medium text-[var(--declare)]">Negotiated</span>
        ) : (
          'Catalog'
        )}
      </td>
      {PRICE_DIMENSIONS.map(({ dimension }) => {
        const rate = analytics ? perMillion(analytics.rates, dimension) : null;
        const tiered = analytics?.rates.some((each) => each.dimension === dimension && (each.min_input_tokens ?? 0) > 0);
        return (
          <td key={dimension} className={RATE}>
            {!analytics ? (
              <span className="text-[var(--warn-text)]">Unknown</span>
            ) : rate === null ? (
              <span title="Not billed">–</span>
            ) : (
              <>
                {perMillionText(rate)}
                {tiered && <small className="block font-sans text-[11px] text-[var(--muted)]">lowest tier</small>}
              </>
            )}
          </td>
        );
      })}
      <td className={cn(CELL, WIDE, 'pl-6 whitespace-nowrap')}>
        {enforcement ? (
          enforcement.version === analytics?.version ? (
            'Same'
          ) : (
            <span className="text-[var(--warn-text)]">Earlier version</span>
          )
        ) : (
          // Budgets hold no price; without budgets there is none to hold.
          'None'
        )}
      </td>
      <td className="w-10 pr-5 text-[var(--muted)]">
        <Chevron size={15} aria-hidden="true" />
      </td>
    </TableRow>
  );
}

const RATE_FORMAT = new Intl.NumberFormat('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 6 });
const perMillionText = (rate: number): string => RATE_FORMAT.format(rate);

/* ── One model's history ───────────────────────────────────────────────── */

function History({
  tenant,
  viewer,
  base,
  search,
  currency,
  history: { summary, versions, next_before },
}: Omit<GatewayPageProps, 'search'> & {
  readonly search: GatewaySearch;
  readonly currency: string;
  readonly history: GatewayPriceHistory;
}) {
  const go = useGatewayNavigate(base);
  const [dialog, setDialog] = useState<'price' | 'remove' | null>(null);
  const { analytics, enforcement } = summary;
  const now = Date.now();
  return (
    <div className="grid gap-3 px-6 py-4 max-[760px]:px-5">
      {analytics && (
        <dl className="m-0 grid grid-cols-3 gap-3 min-[761px]:hidden">
          {PRICE_DIMENSIONS.map(({ dimension, label }) => {
            const rate = perMillion(analytics.rates, dimension);
            return (
              <div key={dimension}>
                <dt className="text-[12px] text-[var(--muted)]">{label}</dt>
                <dd className={cn(MONO, 'm-0 text-[13.5px]')}>{rate === null ? '–' : perMillionText(rate)}</dd>
              </div>
            );
          })}
        </dl>
      )}
      {analytics && enforcement?.version !== analytics.version && (
        <div className="flex flex-wrap items-center gap-3 rounded-md bg-[var(--warn-soft)] px-3.5 py-2.5 text-[13px] text-[var(--warn-text)]">
          <TriangleAlert size={16} aria-hidden="true" className="shrink-0" />
          <p className="m-0 min-w-0 flex-1">
            <b className="block font-semibold">{enforcement ? `Budgets still use ${enforcement.version}` : 'Budgets hold no price for this model'}</b>
            New calls use {analytics.version} for reporting. Update budgets to current prices to count it.
          </p>
          <Link to={`${base}/settings/gateway` as never} search={{ tab: 'controls', section: 'budgets' } as never} className={cn(LINK, 'text-[13px]')}>
            Review budgets →
          </Link>
        </div>
      )}
      <div className="flex items-baseline justify-between">
        <h2 className="m-0 text-[13.5px] font-semibold">Price history</h2>
        <span className="text-[12px] text-[var(--muted)]">Effective dates in UTC</span>
      </div>
      {versions.length === 0 ? (
        <p className="m-0 text-[13px] text-[var(--muted)]">
          No negotiated prices. {analytics ? 'New calls use the catalog price.' : 'New calls have no known cost.'}
        </p>
      ) : (
        <ul aria-label="Price versions" className="m-0 grid list-none p-0">
          {versions.map(({ version, effective_at, active, rates, currency: priced }) => {
            const uses = [
              !active && 'Removed',
              active && Date.parse(effective_at) > now && 'Scheduled',
              version === analytics?.version && 'New calls',
              version === enforcement?.version && 'Budgets',
            ].filter(Boolean);
            return (
              <li
                key={version}
                className="grid min-h-10 grid-cols-[1fr_1fr_2fr_1fr] items-center gap-3 border-b border-[var(--border)] py-1.5 text-[13px] max-[760px]:grid-cols-2"
              >
                <code className="truncate text-[12px] text-[var(--muted)]" title={version}>
                  {version}
                </code>
                <time dateTime={effective_at} className={cn(MONO, 'text-[12.5px]')}>
                  {new Date(effective_at).toISOString().slice(0, 10)}
                </time>
                <span className="text-[12.5px] text-[var(--muted)]">
                  {PRICE_DIMENSIONS.flatMap(({ dimension, label }) => {
                    const rate = perMillion(rates, dimension);
                    return rate === null ? [] : [`${label} ${perMillionText(rate)}`];
                  }).join(' · ')}{' '}
                  {priced}
                </span>
                <span className={cn('text-right font-medium text-[var(--declare)]', !active && 'text-[var(--muted)]')}>{uses.join(' · ')}</span>
              </li>
            );
          })}
        </ul>
      )}
      {(search.before !== undefined || next_before) && (
        <div className="flex gap-2">
          <Button type="button" size="xs" disabled={search.before === undefined} onClick={() => go({ ...search, before: undefined })}>
            Latest versions
          </Button>
          <Button type="button" size="xs" disabled={!next_before} onClick={() => next_before && go({ ...search, before: next_before })}>
            Earlier versions
          </Button>
        </div>
      )}
      <div className="flex flex-wrap items-center gap-2.5">
        <Button type="button" size="xs" variant="primary" onClick={() => setDialog('price')}>
          <Plus size={14} aria-hidden="true" /> Add price version
        </Button>
        {summary.overridden && (
          <Button type="button" size="xs" onClick={() => setDialog('remove')}>
            Remove override
          </Button>
        )}
        <Link
          to={`${base}/settings/gateway` as never}
          search={{ tab: 'overview', deployment: summary.model.deployment } as never}
          className={cn(LINK, 'text-[13px]')}
        >
          Deployment usage
        </Link>
        <span className="ml-auto text-[12px] text-[var(--muted)]">Earlier calls keep their original price.</span>
      </div>
      {dialog === 'price' && <PriceDialog tenant={tenant} viewer={viewer} currency={currency} summary={summary} onClose={() => setDialog(null)} />}
      {dialog === 'remove' && <RemoveDialog tenant={tenant} viewer={viewer} model={summary.model} onClose={() => setDialog(null)} />}
    </div>
  );
}

function usePriceWrite<T>(tenant: string, viewer: string, write: (body: T) => Promise<void>, onClose: () => void) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: write,
    onSuccess: async () => {
      // The dialog stays until the page shows what it stored.
      await queryClient.invalidateQueries({ queryKey: queryKeys.gatewayPricingPrefix(tenant, viewer) });
      onClose();
    },
  });
}

const isRate = (text: string): boolean => /^\d+(\.\d+)?$/.test(text);

function PriceDialog({
  tenant,
  viewer,
  currency,
  summary: { model, analytics },
  onClose,
}: {
  readonly tenant: string;
  readonly viewer: string;
  readonly currency: string;
  readonly summary: GatewayModelPricingSummary;
  readonly onClose: () => void;
}) {
  const form = useId();
  const [from, setFrom] = useState(() => new Date().toISOString().slice(0, 10));
  const [prices, setPrices] = useState(() =>
    PRICE_DIMENSIONS.map(({ dimension }) => String((analytics && perMillion(analytics.rates, dimension)) ?? '')),
  );
  const [attempted, setAttempted] = useState(false);
  const save = usePriceWrite(tenant, viewer, (body: Parameters<typeof postGatewayModelPrice>[1]) => postGatewayModelPrice(tenant, body), onClose);
  const entered = prices.map((price) => price.trim());
  const empty = entered.every((price) => price === '');

  function submit(event: FormEvent) {
    event.preventDefault();
    setAttempted(true);
    if (save.isPending || empty || from === '' || !entered.every((price) => price === '' || isRate(price))) return;
    save.mutate({
      model,
      currency,
      effective_at: `${from}T00:00:00Z`,
      rates: PRICE_DIMENSIONS.flatMap(({ dimension }, index) =>
        entered[index] === '' ? [] : [{ dimension, unit: '1m_tokens', price: entered[index] }],
      ),
    });
  }

  return (
    <Modal
      open
      onOpenChange={(open) => {
        if (!open) onClose();
      }}
      title="New negotiated price"
      subtitle={modelAddress(model)}
      className="w-[510px]"
      footer={
        <>
          <Button type="button" onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" form={form} variant="primary" disabled={save.isPending}>
            {save.isPending ? 'Saving…' : 'Save version'}
          </Button>
        </>
      }
    >
      <form id={form} noValidate onSubmit={submit} className="grid gap-4">
        <Field label="Applies from (UTC)" error={attempted && from === '' ? 'Choose a date.' : undefined}>
          <Input type="date" value={from} onChange={(event) => setFrom(event.target.value)} />
        </Field>
        <p className="m-0 text-[13px] text-[var(--muted)]">{currency} per million tokens · Leave unbilled fields blank.</p>
        <div className="grid grid-cols-3 items-start gap-3">
          {PRICE_DIMENSIONS.map(({ dimension, label }, index) => (
            <Field
              key={dimension}
              label={label}
              error={attempted && entered[index] !== '' && !isRate(entered[index]) ? 'Enter a price of zero or more.' : undefined}
            >
              <Input
                inputMode="decimal"
                className="font-mono"
                value={prices[index]}
                onChange={(event) => setPrices(prices.with(index, event.target.value))}
              />
            </Field>
          ))}
        </div>
        {attempted && empty && (
          <p role="alert" className="m-0 text-[13px] text-[var(--danger-text)]">
            Enter at least one price.
          </p>
        )}
        {analytics && hasOtherRates(analytics.rates) && (
          <p className="m-0 text-[13px] text-[var(--warn-text)]">
            The current price also has tiers or other billed units. This version replaces them with the prices above.
          </p>
        )}
        <p className="m-0 text-[13px] text-[var(--muted)]">Earlier calls keep their original price.</p>
        {save.error && <Refused problem={shownProblem(save.error)} />}
      </form>
    </Modal>
  );
}

function RemoveDialog({
  tenant,
  viewer,
  model,
  onClose,
}: {
  readonly tenant: string;
  readonly viewer: string;
  readonly model: ModelRef;
  readonly onClose: () => void;
}) {
  const remove = usePriceWrite(tenant, viewer, () => postGatewayPriceRetirement(tenant, { model }), onClose);
  return (
    <Modal
      open
      onOpenChange={(open) => {
        if (!open) onClose();
      }}
      title="Remove negotiated prices?"
      subtitle={modelAddress(model)}
      footer={
        <>
          <Button type="button" onClick={onClose}>
            Cancel
          </Button>
          <Button type="button" variant="danger" disabled={remove.isPending} onClick={() => remove.mutate(undefined)}>
            {remove.isPending ? 'Removing…' : 'Remove prices'}
          </Button>
        </>
      }
    >
      <div className="grid gap-3 text-[14px]">
        <p className="m-0">
          Every negotiated version stops applying, including scheduled ones. New calls use the catalog price, or have no known cost without one. The
          history and earlier calls keep their prices.
        </p>
        {remove.error && <Refused problem={shownProblem(remove.error)} />}
      </div>
    </Modal>
  );
}
