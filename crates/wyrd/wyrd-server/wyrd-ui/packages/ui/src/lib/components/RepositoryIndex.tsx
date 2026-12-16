/**
 * The Repositories index: one row per Repository Card family or reachable
 * GitHub repository without a Card. Registration, GitHub access and automatic
 * verification are separate columns; the search and Show choice are intents.
 */
import type { ReactNode } from 'react';
import type { ActionProps } from '../contract.js';
import { ACCESS_WORDS, READINESS_WORDS, readinessWhy, type RepositoryIndexProps } from '../repositories.js';
import { REPOSITORY_SHOWS, type RepositoryIndexInput } from '../schemas.js';
import ActionNote from './ActionNote.js';
import EmptyState from './EmptyState.js';
import RepositorySheet from './RepositorySheet.js';

const SHOW = { all: 'All', ready: 'Ready', inactive: 'Not verifying', undeclared: 'No Card' } as const;

export default function RepositoryIndex({ input, result, actions = {}, onaction }: RepositoryIndexProps & ActionProps) {
  const show = input.show ?? 'all';
  const disabled = !onaction;
  const filter = (next: RepositoryIndexInput) =>
    onaction?.({
      name: 'repository.filter',
      input: { ...(next.query ? { query: next.query } : {}), ...(next.show && next.show !== 'all' ? { show: next.show } : {}), ...(next.cursor ? { cursor: next.cursor } : {}) }
    });
  const filtered = Boolean(input.query) || show !== 'all';

  let body: ReactNode = null;
  if (result.state === 'populated') {
    const data = result.data;
    body = (
      <>
        {data.connection.state !== 'populated' ? (
          <p className="note box">
            GitHub connection unavailable: {data.connection.problem.title} ({data.connection.problem.code}). Access reads as each Repository Card reports it.
          </p>
        ) : data.connection.data.state !== 'active' ? (
          <div className="banner warn" role="status">
            {data.connection.data.state === 'suspended' ? 'GitHub installation access is lost.' : 'GitHub is not connected.'} Registered Repository Cards stay readable; no new verification starts.{' '}
            <button type="button" className="link" disabled={disabled} onClick={() => onaction?.({ name: 'connection.open', input: {} })}>
              Connection settings
            </button>
          </div>
        ) : null}
        <div className="toolbar">
          <form
            className="toolbar"
            role="search"
            onSubmit={(event) => {
              event.preventDefault();
              filter({ query: String(new FormData(event.currentTarget).get('query') ?? '').trim(), show });
            }}
          >
            {/* The key resets the typed text whenever the applied query changes, as a one-way value does. */}
            <input
              key={input.query ?? ''}
              type="search"
              className="search"
              name="query"
              placeholder="Filter by Card or GitHub repository"
              aria-label="Filter repositories"
              defaultValue={input.query ?? ''}
              disabled={disabled}
            />
          </form>
          <div className="segs" role="group" aria-label="Show">
            {REPOSITORY_SHOWS.map((key) => (
              <button key={key} type="button" className="seg" aria-pressed={show === key} disabled={disabled} onClick={() => filter({ query: input.query, show: key })}>
                {SHOW[key]}
              </button>
            ))}
          </div>
          <span className="sub" aria-live="polite">
            {data.rows.length} of {data.total} shown
          </span>
          {data.next && (
            <button type="button" className="btn btn-sm" disabled={disabled} onClick={() => filter({ query: input.query, show, cursor: data.next })}>
              Next page
            </button>
          )}
          <ActionNote state={actions['repository.filter'] ?? actions['card.open'] ?? actions['repository.declare'] ?? actions['connection.open']} />
        </div>
        <div className="outs-wrap" role="region" aria-label="Repositories" tabIndex={-1}>
          <table className="outs">
            <thead>
              <tr>
                <th scope="col">Repository</th>
                <th scope="col">Card version</th>
                <th scope="col">GitHub access</th>
                <th scope="col">Automatic verification</th>
              </tr>
            </thead>
            <tbody>
              {data.rows.map((row) => {
                const card = row.card;
                return (
                  <tr key={card?.name ?? `github:${row.repositoryId}`}>
                    <td>
                      <div className="cellbox">
                        {card ? (
                          <>
                            <button
                              type="button"
                              className="link mono"
                              disabled={disabled}
                              onClick={() => onaction?.({ name: 'card.open', input: { card_ref: { kind: 'Repository', name: card.name, version: card.opens } } })}
                            >
                              {card.name}
                            </button>
                            <span className="sub">Repository Card{row.fullName ? ` · ${row.fullName}` : ''}</span>
                          </>
                        ) : (
                          <>
                            <button type="button" className="link mono" disabled={disabled} onClick={() => onaction?.({ name: 'repository.declare', input: { repository_id: row.repositoryId } })}>
                              {row.fullName}
                            </button>
                            <span className="sub">
                              <span className="tag">no Card</span> GitHub repository only
                            </span>
                          </>
                        )}
                      </div>
                    </td>
                    <td>
                      <div className="cellbox">
                        {card?.selected ? (
                          <>
                            <span className="mono">{card.selected}</span>
                            <span className="sub">selected of {card.versions}</span>
                          </>
                        ) : card ? (
                          <>
                            <span className="muted mono">none selected</span>
                            <span className="sub">
                              {card.versions} version{card.versions === 1 ? '' : 's'}
                            </span>
                          </>
                        ) : (
                          <span className="muted mono">—</span>
                        )}
                      </div>
                    </td>
                    <td>
                      <div className="cellbox">
                        <span className={`st c-${ACCESS_WORDS[row.access].tone}`}>
                          <span aria-hidden="true">{ACCESS_WORDS[row.access].glyph}</span>
                          {ACCESS_WORDS[row.access].word}
                        </span>
                      </div>
                    </td>
                    <td>
                      <div className="cellbox">
                        <span className={`st c-${READINESS_WORDS[row.readiness].tone}`}>
                          <span aria-hidden="true">{READINESS_WORDS[row.readiness].glyph}</span>
                          {READINESS_WORDS[row.readiness].word}
                        </span>
                        <span className="sub">{readinessWhy(row.readiness, row.bindings, card?.selected)}</span>
                      </div>
                    </td>
                  </tr>
                );
              })}
              {data.rows.length === 0 && (
                <tr>
                  <td colSpan={4}>
                    <div className="cellbox">
                      <span className="prose muted">
                        {!filtered ? 'No Repository Card is registered and the GitHub connection reaches no repository.' : 'No repositories match this filter.'}
                      </span>
                    </div>
                  </td>
                </tr>
              )}
            </tbody>
          </table>
        </div>
        <p className="note">Granting GitHub access never registers a Repository Card or binds Verifiers. Declare a wyrd.toml to register one.</p>
      </>
    );
  } else if (result.state === 'loading') {
    body = <EmptyState state="loading" title="Loading repositories" />;
  } else if (result.state !== 'empty') {
    body = <EmptyState state={result.state} problem={result.problem} />;
  }

  return (
    <RepositorySheet>
      <div className="page-head">
        <div className="grow">
          <h1>Repositories</h1>
          <p className="desc">Repository Cards and the GitHub repositories this tenant can reach. Registration, GitHub access and automatic verification are separate facts.</p>
        </div>
        <button type="button" className="btn btn-sm" disabled={disabled} onClick={() => onaction?.({ name: 'connection.open', input: {} })}>
          GitHub connection
        </button>
      </div>
      {body}
    </RepositorySheet>
  );
}
