/**
 * Every registered Card version, one row each in registration order, with the
 * filters cards.list takes. Filters and paging are host actions, so the host
 * owns the applied state (its URL) and a reload or Back restores it. A whole
 * row opens its exact version; where the host routes them, rows and the next
 * page are real links, so hovering one preloads it.
 */
import { useEffect, useRef, useState } from 'react';
import { navigation, type ActionIntent, type ActionProps, type ActionState, type CardSummary, type IntentLink } from '../contract.js';
import { inventoryFilter, type CardInventoryProps } from '../cards.js';
import { CARD_KINDS, CARD_STATUSES, type CardInventoryInput } from '../schemas.js';
import { fmtAgo, fmtCardRef, fmtInstant, fmtShortId, parseInstant } from '../format.js';
import ActionNote from './ActionNote.js';
import Nav from './Nav.js';
import './CardInventory.css';

const open = (item: CardSummary): ActionIntent => ({ name: 'card.open', input: { card_ref: { kind: item.kind, name: item.name, version: item.version, uid: item.card_uid } } });

/** `link` is the URL a routing host gives an intent: each navigation is then a real link. Without one, it is a button. */
export default function CardInventory({ input, result, actions = {}, onaction, link }: CardInventoryProps & ActionProps & { link?: IntentLink }) {
  const filterState = actions['cards.filter'];
  const moreState = actions['cards.more'];
  const openState = actions['card.open'];
  const blocked = (state: ActionState | undefined) => !onaction || state?.state === 'pending' || state?.state === 'unavailable';
  const filters = {
    query: input.query,
    kind: input.kind,
    status: input.status,
    include_prerelease: input.include_prerelease
  };
  const data = result.state === 'populated' || result.state === 'empty' ? result.data : undefined;
  /** What the applied filters asked for, as the empty state repeats it. */
  const asked = [input.kind, input.status && input.status[0].toUpperCase() + input.status.slice(1), input.include_prerelease ? 'Prerelease' : undefined].filter(Boolean).join(' · ');
  const expression = inventoryFilter(input.query);
  const problem = result.state === 'denied' || result.state === 'error' ? result.problem : undefined;

  /** Apply `change` over the current filters; unset values leave the request. */
  function filter(change: Partial<Omit<CardInventoryInput, 'cursor'>>) {
    const next = Object.fromEntries(Object.entries({ ...filters, ...change }).filter(([, value]) => value !== undefined && value !== '' && value !== false));
    onaction?.({ name: 'cards.filter', input: next });
  }

  /** A navigation's element: a link where the host routes it, else a button. */
  const go = (intent: ActionIntent, state: ActionState | undefined) => navigation(intent, link, onaction, state?.state === 'pending' || state?.state === 'unavailable');

  const [copied, setCopied] = useState<string | undefined>();
  async function copy(uid: string) {
    try {
      await navigator.clipboard.writeText(uid);
      setCopied(`Copied ${uid}`);
    } catch {
      setCopied('Copy failed');
    }
  }

  const field = useRef<HTMLInputElement>(null);
  // The field is the reader's to type in; it follows the host's applied query whenever that changes.
  useEffect(() => {
    if (field.current) field.current.value = input.query ?? '';
  }, [input.query]);
  useEffect(() => {
    /** `/` focuses the filter from anywhere outside another field. */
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
    <section className="wyrd-card-inventory" aria-label="Cards">
      <form
        className="wyrd-card-inventory-find"
        aria-label="Find Cards"
        onSubmit={(event) => {
          event.preventDefault();
          filter({ query: String(new FormData(event.currentTarget).get('query') ?? '').trim() || undefined });
        }}
      >
        <label className="wyrd-card-inventory-field">
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" aria-hidden="true">
            <circle cx="11" cy="11" r="7"></circle>
            <path d="M20 20l-3.5-3.5"></path>
          </svg>
          <span className="wyrd-card-inventory-word">Filter</span>
          <input
            ref={field}
            name="query"
            aria-label="Filter Cards: plain text matches name; or a metadata query"
            defaultValue={input.query ?? ''}
            placeholder={'name, or labels.team = "support"'}
            autoComplete="off"
            spellCheck={false}
            disabled={blocked(filterState)}
          />
          <kbd className="wyrd-card-inventory-kbd">/</kbd>
        </label>
        <label className="wyrd-card-inventory-btn wyrd-card-inventory-status">
          <span className="wyrd-card-inventory-word">Status</span>
          <select
            value={input.status ?? ''}
            disabled={blocked(filterState)}
            onChange={(event) => filter({ status: (event.currentTarget.value || undefined) as CardInventoryInput['status'] })}
          >
            <option value="">Any but deleted</option>
            {CARD_STATUSES.map((status) => (
              <option key={status} value={status}>
                {status[0].toUpperCase() + status.slice(1)}
              </option>
            ))}
          </select>
          <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" aria-hidden="true">
            <path d="M6 9l6 6 6-6"></path>
          </svg>
        </label>
        <button
          type="button"
          className="wyrd-card-inventory-btn"
          aria-pressed={input.include_prerelease ? 'true' : 'false'}
          disabled={blocked(filterState)}
          onClick={() => filter({ include_prerelease: !input.include_prerelease })}
        >
          Prerelease
        </button>
        <ActionNote state={filterState} />
      </form>

      <p className="wyrd-card-inventory-caption">One row per version · registration order</p>

      <div className="wyrd-card-inventory-body">
        <nav className="wyrd-card-inventory-kinds" aria-label="Kind">
          <div className="wyrd-card-inventory-h">Kind</div>
          <button
            type="button"
            className="wyrd-card-inventory-kf"
            aria-current={input.kind === undefined ? 'true' : undefined}
            disabled={blocked(filterState)}
            onClick={() => filter({ kind: undefined })}
          >
            All kinds
          </button>
          {CARD_KINDS.map((kind) => (
            <button
              key={kind}
              type="button"
              className="wyrd-card-inventory-kf"
              aria-current={input.kind === kind ? 'true' : undefined}
              disabled={blocked(filterState)}
              onClick={() => filter({ kind })}
            >
              {kind}
            </button>
          ))}
        </nav>

        <div className="wyrd-card-inventory-main">
          {result.state === 'populated' && data ? (
            <div className="wyrd-card-inventory-card">
              <div className="wyrd-card-inventory-scroll">
                <div role="table" aria-label="Card versions" aria-rowcount={data.items.length + 1}>
                  <div className="wyrd-card-inventory-cr wyrd-card-inventory-h" role="row">
                    <span role="columnheader">Kind</span>
                    <span role="columnheader">Name</span>
                    <span role="columnheader">Version</span>
                    <span role="columnheader">Status</span>
                    <span role="columnheader">UID</span>
                    <span role="columnheader" className="wyrd-card-inventory-right">
                      Updated
                    </span>
                  </div>
                  {data.items.map((item) => {
                    const at = parseInstant(item.updated_at);
                    return (
                      <div key={item.card_uid} className="wyrd-card-inventory-cr wyrd-card-inventory-row" role="row">
                        <Nav to={go(open(item), openState)} className="wyrd-card-inventory-hit" aria-label={`Open ${fmtCardRef(item)}`} />
                        <span role="cell">
                          <span className="wyrd-card-inventory-kind">{item.kind}</span>
                        </span>
                        <span role="cell" className="wyrd-card-inventory-name">
                          {item.name}
                        </span>
                        <span role="cell" className="wyrd-card-inventory-mono">{item.version}</span>
                        <span role="cell">
                          <span className={`wyrd-card-inventory-st wyrd-card-inventory-st-${item.status}`}>{item.status}</span>
                        </span>
                        <span role="cell" className="wyrd-card-inventory-sub wyrd-card-inventory-mono" title={item.card_uid}>
                          {fmtShortId(item.card_uid)}{' '}
                          <button type="button" className="wyrd-card-inventory-copy" aria-label={`Copy uid ${item.card_uid}`} onClick={() => copy(item.card_uid)}>
                            ⧉
                          </button>
                        </span>
                        <span role="cell" className="wyrd-card-inventory-sub wyrd-card-inventory-right">
                          <time dateTime={item.updated_at} title={fmtInstant(at)}>
                            {fmtAgo(at)}
                          </time>
                        </span>
                      </div>
                    );
                  })}
                </div>
              </div>
              <footer className="wyrd-card-inventory-foot">
                <span>{data.items.length} shown</span>
                {copied && <span role="status">{copied}</span>}
                <ActionNote state={openState} />
                {data.next && (
                  <>
                    <ActionNote state={moreState} />
                    <Nav
                      to={go({ name: 'cards.more', input: { cursor: data.next } }, moreState)}
                      className="wyrd-card-inventory-btn wyrd-card-inventory-more"
                      aria-busy={moreState?.state === 'pending' ? 'true' : undefined}
                    >
                      Next page
                    </Nav>
                  </>
                )}
              </footer>
            </div>
          ) : result.state === 'empty' && data?.filtered ? (
            <div className="wyrd-card-inventory-state" role="status">
              <b>No Cards match</b>
              <span>
                {asked}
                {asked && expression ? ' · ' : ''}
                {expression && <code>{expression}</code>} returned nothing.
              </span>
              <button type="button" className="wyrd-card-inventory-link" disabled={blocked(filterState)} onClick={() => onaction?.({ name: 'cards.filter', input: {} })}>
                Clear filter
              </button>
            </div>
          ) : result.state === 'empty' ? (
            <div className="wyrd-card-inventory-state" role="status">
              <b>No Cards registered yet</b>
              <span>Declare one from a repository:</span>
              <code>wyrd declare</code>
            </div>
          ) : result.state === 'loading' ? (
            <div className="wyrd-card-inventory-state" role="status" aria-busy="true">
              <b>Loading Cards…</b>
            </div>
          ) : problem ? (
            <div className="wyrd-card-inventory-state wyrd-card-inventory-bad" role="alert">
              <b>{result.state === 'denied' ? "You can't list Cards here" : problem.code === 'WYRD_SPEC_400_VALIDATION' || problem.code.includes('INVALID_SYNTAX') ? 'Filter not understood' : problem.title}</b>
              <code>{problem.code}</code>
              {result.state === 'denied' ? <span>Ask a tenant admin for access to Cards.</span> : problem.detail ? <span>{problem.detail}</span> : null}
            </div>
          ) : null}
        </div>
      </div>
    </section>
  );
}
