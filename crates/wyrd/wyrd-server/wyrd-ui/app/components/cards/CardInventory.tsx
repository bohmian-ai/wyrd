/**
 * Every registered Card version, one row each in registration order, with the
 * filters cards.list takes. Filters and paging are host actions, so the host
 * owns the applied state (its URL) and a reload or Back restores it. A row's
 * name, or a click anywhere else on the row, opens its exact version; where
 * the host routes them, names and the next page are real links.
 */
import { useEffect, useRef } from 'react';
import { inventoryFilter, type CardInventoryProps } from 'wyrd-ai-ui/cards';
import type { ActionIntent, ActionProps, ActionState, IntentLink } from 'wyrd-ai-ui/contract';
import { fmtAgo, fmtCardRef, fmtInstant, fmtShortId, parseInstant } from 'wyrd-ai-ui/format';
import { CARD_KINDS, CARD_STATUSES, type CardInventoryInput } from 'wyrd-ai-ui/schemas';
import { ActionNotice, BODY, CONTROL, DataTable, IntentNav, LINK, MONO, TD } from '~/components/repositories/parts';
import { Badge, Button, EmptyState, Input, Notice, PageHeader, Section, Select, Tabs, cn } from '~/components/ui/primitives';
import { Copy, MUTED, StatusBadge } from './CardPanels';

const capital = (word: string) => word[0].toUpperCase() + word.slice(1);
const ALL = 'all';
const KINDS = [{ id: ALL, label: 'All kinds' }, ...CARD_KINDS.map((kind) => ({ id: kind, label: kind }))];

/** `link` is the URL a routing host gives an intent: each navigation is then a real link. Without one, it is a button. */
export function CardInventory({ input, result, actions = {}, onaction, link }: CardInventoryProps & ActionProps & { link?: IntentLink }) {
  const filterState = actions['cards.filter'];
  const blocked = (state: ActionState | undefined) => !onaction || state?.state === 'pending' || state?.state === 'unavailable';
  const disabled = blocked(filterState);
  const filters = { query: input.query, kind: input.kind, status: input.status, include_prerelease: input.include_prerelease };
  const data = result.state === 'populated' || result.state === 'empty' ? result.data : undefined;
  /** What the applied filters asked for, as the empty state repeats it. */
  const asked = [input.kind, input.status && capital(input.status), input.include_prerelease ? 'Prerelease' : undefined].filter(Boolean).join(' · ');
  const expression = inventoryFilter(input.query);
  const problem = result.state === 'denied' || result.state === 'error' ? result.problem : undefined;
  /** The applied kind is the URL's, which the tenant rail also reads: the Experiment-filtered inventory is Experiments. */
  const experiments = input.kind === 'Experiment';

  /** Apply `change` over the current filters; unset values leave the request. */
  function filter(change: Partial<Omit<CardInventoryInput, 'cursor'>>) {
    const next = Object.fromEntries(Object.entries({ ...filters, ...change }).filter(([, value]) => value !== undefined && value !== '' && value !== false));
    onaction?.({ name: 'cards.filter', input: next });
  }

  const field = useRef<HTMLInputElement>(null);
  /** `/` focuses the filter from anywhere outside another field. */
  useEffect(() => {
    function slash(event: KeyboardEvent) {
      const target = event.target as HTMLElement | null;
      if (event.key !== '/' || event.metaKey || event.ctrlKey || event.altKey || target?.closest('input, textarea, select, [contenteditable]')) return;
      event.preventDefault();
      field.current?.focus();
    }
    window.addEventListener('keydown', slash);
    return () => window.removeEventListener('keydown', slash);
  }, []);

  return (
    <>
      <PageHeader title={experiments ? 'Experiments' : 'Cards'} description={`Every registered ${experiments ? 'Experiment' : 'Card'} version, one row per version in registration order.`} />
      <div className={BODY}>
        <ActionNotice state={filterState ?? actions['card.open'] ?? actions['cards.more']} />
        <Section padded={false} aria-label="Cards">
          <Tabs
            aria-label="Kind"
            tabs={KINDS.map((kind) => ({ ...kind, disabled }))}
            value={input.kind ?? ALL}
            onChange={(kind) => filter({ kind: kind === ALL ? undefined : (kind as CardInventoryInput['kind']) })}
          />
          <form
            role="search"
            aria-label="Find Cards"
            className="flex flex-wrap items-center gap-2 border-b border-[var(--border-soft)] px-4 py-2.5"
            onSubmit={(event) => {
              event.preventDefault();
              filter({ query: String(new FormData(event.currentTarget).get('query') ?? '').trim() || undefined });
            }}
          >
            {/* Keyed by the applied query, so Back and Clear filter reset what the field shows. */}
            <Input
              key={input.query ?? ''}
              ref={field}
              type="search"
              name="query"
              aria-label="Filter Cards: plain text matches name; or a metadata query"
              defaultValue={input.query ?? ''}
              placeholder={'Filter by name, or labels.team = "support"   ( / )'}
              autoComplete="off"
              spellCheck={false}
              disabled={disabled}
              className="min-w-[240px] flex-1 basis-[320px] font-mono text-[12.5px]"
            />
            <Select
              aria-label="Status"
              value={input.status ?? ''}
              disabled={disabled}
              onChange={(event) => filter({ status: (event.currentTarget.value || undefined) as CardInventoryInput['status'] })}
              className="w-auto"
            >
              <option value="">Any status but deleted</option>
              {CARD_STATUSES.map((status) => (
                <option key={status} value={status}>
                  {capital(status)}
                </option>
              ))}
            </Select>
            <Button
              type="button"
              aria-pressed={input.include_prerelease ? 'true' : 'false'}
              disabled={disabled}
              onClick={() => filter({ include_prerelease: !input.include_prerelease })}
              className={cn(input.include_prerelease && 'border-[var(--selected-border)] bg-[var(--selected)]')}
            >
              Prerelease
            </Button>
            {data && (
              <span className="ml-auto text-[12px] text-[var(--muted)]" aria-live="polite">
                {data.items.length} shown
              </span>
            )}
          </form>

          {result.state === 'populated' && data ? (
            <>
              <DataTable label="Card versions" columns={['Kind', 'Name', 'Version', 'Status', 'UID', 'Updated']} right={['Updated']}>
                {data.items.map((item) => {
                  const at = parseInstant(item.updated_at);
                  const open: ActionIntent = { name: 'card.open', input: { card_ref: { kind: item.kind, name: item.name, version: item.version, uid: item.card_uid } } };
                  return (
                    <tr
                      key={item.card_uid}
                      className={cn('hover:bg-[var(--surface-hover)]', onaction && 'cursor-pointer')}
                      onClick={(event) => {
                        // The name link is the keyboard and accessible way in; a click elsewhere on the row opens the same Card, but never steals a nested control's click or a text selection.
                        if ((event.target as HTMLElement).closest('a, button, input, select, textarea, label') || window.getSelection()?.toString()) return;
                        onaction?.(open);
                      }}
                    >
                      <td className={TD}>
                        <Badge>{item.kind}</Badge>
                      </td>
                      <td className={TD}>
                        <IntentNav intent={open} link={link} onaction={onaction} className={LINK} title={`Open ${fmtCardRef(item)}`}>
                          {item.name}
                          <span className="sr-only">
                            {' '}
                            {item.kind} version {item.version}
                          </span>
                        </IntentNav>
                      </td>
                      <td className={cn(TD, MONO)}>{item.version}</td>
                      <td className={TD}>
                        <StatusBadge status={item.status} />
                      </td>
                      <td className={cn(TD, MONO, MUTED, 'whitespace-nowrap')} title={item.card_uid}>
                        {fmtShortId(item.card_uid)} <Copy text={item.card_uid} label={`Copy uid ${item.card_uid}`} />
                      </td>
                      <td className={cn(TD, MUTED, 'text-right whitespace-nowrap')}>
                        {/* Age is against the clock of each render, so the browser may read a minute on from the server; it keeps the server's until it renders again. */}
                        <time dateTime={item.updated_at} title={fmtInstant(at)} suppressHydrationWarning>
                          {fmtAgo(at)}
                        </time>
                      </td>
                    </tr>
                  );
                })}
              </DataTable>
              {data.next && (
                <div className="flex justify-end border-t border-[var(--border-soft)] px-4 py-3">
                  <IntentNav intent={{ name: 'cards.more', input: { cursor: data.next } }} link={link} onaction={onaction} className={CONTROL}>
                    Next page
                  </IntentNav>
                </div>
              )}
            </>
          ) : result.state === 'empty' && data?.filtered ? (
            <EmptyState
              title="No Cards match"
              description={
                <>
                  {asked}
                  {asked && expression ? ' · ' : ''}
                  {expression && <code className="font-mono">{expression}</code>} returned nothing.
                </>
              }
              action={
                <Button disabled={disabled} onClick={() => onaction?.({ name: 'cards.filter', input: {} })}>
                  Clear filter
                </Button>
              }
            />
          ) : result.state === 'empty' ? (
            <EmptyState
              title="No Cards registered yet"
              description={
                <>
                  Declare one from a repository: <code className="font-mono text-[var(--text)]">wyrd declare</code>
                </>
              }
            />
          ) : result.state === 'loading' ? (
            <EmptyState title="Loading Cards…" />
          ) : (
            problem && (
              <div className="p-4">
                <Notice
                  tone={result.state === 'denied' ? 'warn' : 'danger'}
                  title={
                    result.state === 'denied'
                      ? "You can't list Cards here"
                      : problem.code === 'WYRD_SPEC_400_VALIDATION' || problem.code.includes('INVALID_SYNTAX')
                        ? 'Filter not understood'
                        : problem.title
                  }
                  code={problem.code}
                  detail={result.state === 'denied' ? 'Ask a tenant admin for access to Cards.' : problem.detail}
                />
              </div>
            )
          )}
        </Section>
      </div>
    </>
  );
}
