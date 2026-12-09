/**
 * The tenant's one GitHub App connection: its redacted state, the
 * repositories it reaches beside their Repository Cards, and three actions.
 * Connect and disconnect are host intents; managing access is GitHub's own
 * page. Disconnect asks first in a native dialog and sends one intent.
 */
import { useRef, type ReactNode } from 'react';
import type { ActionProps, ActionState } from '../contract.js';
import { READINESS_WORDS, type GithubIntegrationProps } from '../repositories.js';
import ActionNote from './ActionNote.js';
import EmptyState from './EmptyState.js';
import RepositorySheet from './RepositorySheet.js';

export default function GithubIntegration({ result, actions = {}, onaction }: GithubIntegrationProps & ActionProps) {
  /** A pending or unavailable action takes no second press. */
  const blocked = (state: ActionState | undefined) => !onaction || state?.state === 'pending' || state?.state === 'unavailable';
  const join = result.state === 'populated' && result.data.cards.state === 'populated' ? result.data.cards.data : undefined;
  /** The Repository Card of one reachable repository; undefined when it has none or the join cannot say. */
  const cardOf = (repositoryId: string) => join?.rows.find((row) => row.card && row.repositoryId === repositoryId);
  const affected = join?.rows.filter((row) => row.card && row.access === 'granted').map((row) => row.card!.name) ?? [];
  const dialog = useRef<HTMLDialogElement>(null);

  let body: ReactNode = null;
  if (result.state === 'populated') {
    const { connection, cards } = result.data;
    if (connection.state === 'not_connected') {
      body = (
        <>
          <dl className="facts">
            <div>
              <dt>State</dt>
              <dd>
                <span className="st c-muted">
                  <span aria-hidden="true">○</span>Not connected
                </span>
              </dd>
            </div>
            <div>
              <dt>Host</dt>
              <dd>
                <span className="mono">{connection.host}</span>
                <span className="why">Configured for this deployment</span>
              </dd>
            </div>
          </dl>
          <p className="prose">
            GitHub handles App installation, your authorization and which repositories Wyrd may read on {connection.host}. When you finish there, GitHub returns you to Wyrd and the connection is verified.
          </p>
          <div className="toolbar">
            <button
              type="button"
              className="btn btn-primary"
              disabled={blocked(actions['github.connect'])}
              aria-busy={actions['github.connect']?.state === 'pending' ? 'true' : undefined}
              onClick={() => onaction?.({ name: 'github.connect', input: {} })}
            >
              Connect GitHub
            </button>
            <ActionNote state={actions['github.connect']} />
          </div>
        </>
      );
    } else {
      const lost = connection.state === 'suspended';
      body = (
        <>
          <dl className="facts">
            <div>
              <dt>State</dt>
              <dd>
                {lost ? (
                  <>
                    <span className="st c-danger">
                      <span aria-hidden="true">✕</span>Access lost
                    </span>
                    <span className="why">GitHub reports the installation suspended or removed. New verification stopped; unfinished executions were cancelled.</span>
                  </>
                ) : (
                  <span className="st c-ok">
                    <span aria-hidden="true">✓</span>Connected
                  </span>
                )}
              </dd>
            </div>
            <div>
              <dt>Installation</dt>
              <dd>
                <span className="mono">{connection.installation_id ?? '—'}</span>
                <span className="why mono">App {connection.app.slug}</span>
              </dd>
            </div>
            <div>
              <dt>Host</dt>
              <dd>
                <span className="mono">{connection.host}</span>
                <span className="why">Configured for this deployment</span>
              </dd>
            </div>
          </dl>
          <div className="toolbar">
            <a className="btn btn-sm" href={`https://${connection.host}/apps/${connection.app.slug}/installations/new`} target="_blank" rel="noopener noreferrer">
              Manage access on GitHub ↗
            </a>
            <button
              type="button"
              className="btn btn-sm btn-danger"
              disabled={blocked(actions['github.disconnect'])}
              aria-busy={actions['github.disconnect']?.state === 'pending' ? 'true' : undefined}
              onClick={() => dialog.current?.showModal()}
            >
              Disconnect
            </button>
            <ActionNote state={actions['github.disconnect'] ?? actions['card.open'] ?? actions['repository.declare']} />
          </div>
          <section className="section" aria-labelledby="access-heading">
            <div className="section-head">
              <h2 className="h" id="access-heading">
                Repository access granted on GitHub
              </h2>
            </div>
            {cards.state !== 'populated' ? (
              <p className="note box">
                Repository Cards unavailable: {cards.problem.title} ({cards.problem.code}). Registration is not shown.
              </p>
            ) : join?.partial ? (
              <p className="note box">{join.partial}</p>
            ) : null}
            {lost ? (
              <p className="note box">No repository access while the installation is suspended or removed. Registered Repository Cards and their history stay readable.</p>
            ) : (
              <div className="outs-wrap" role="region" aria-label="Repository access" tabIndex={-1}>
                <table className="outs">
                  <thead>
                    <tr>
                      <th scope="col">GitHub repository</th>
                      <th scope="col">repository_id</th>
                      <th scope="col">Repository Card (registration is separate)</th>
                      <th scope="col">Automatic verification</th>
                    </tr>
                  </thead>
                  <tbody>
                    {connection.repositories.map((repository) => {
                      const row = cardOf(repository.repository_id);
                      const card = row?.card;
                      const readiness = row ? row.readiness : join && !join.partial ? 'undeclared' : undefined;
                      const fact = readiness && READINESS_WORDS[readiness];
                      return (
                        <tr key={repository.repository_id}>
                          <td>
                            <div className="cellbox">
                              <a className="mono" href={`https://${connection.host}/${repository.full_name}`} target="_blank" rel="noopener noreferrer">
                                {repository.full_name} ↗
                              </a>
                            </div>
                          </td>
                          <td>
                            <div className="cellbox">
                              <span className="mono">{repository.repository_id}</span>
                            </div>
                          </td>
                          <td>
                            <div className="cellbox">
                              {card ? (
                                <button
                                  type="button"
                                  className="link mono"
                                  disabled={!onaction}
                                  onClick={() => onaction?.({ name: 'card.open', input: { card_ref: { kind: 'Repository', name: card.name, version: card.opens } } })}
                                >
                                  Repository/{card.name}@{card.opens}
                                </button>
                              ) : readiness === 'undeclared' ? (
                                <span className="ident">
                                  <span className="tag">no Card</span>
                                  <button
                                    type="button"
                                    className="link small"
                                    disabled={!onaction}
                                    onClick={() => onaction?.({ name: 'repository.declare', input: { repository_id: repository.repository_id } })}
                                  >
                                    How to declare
                                  </button>
                                </span>
                              ) : (
                                <span className="muted mono">—</span>
                              )}
                            </div>
                          </td>
                          <td>
                            <div className="cellbox">
                              {fact ? (
                                <span className={`st c-${fact.tone}`}>
                                  <span aria-hidden="true">{fact.glyph}</span>
                                  {fact.word}
                                </span>
                              ) : (
                                <span className="muted mono">—</span>
                              )}
                            </div>
                          </td>
                        </tr>
                      );
                    })}
                    {connection.repositories.length === 0 && (
                      <tr>
                        <td colSpan={4}>
                          <div className="cellbox">
                            <span className="prose muted">The installation has no repository selected on GitHub.</span>
                          </div>
                        </td>
                      </tr>
                    )}
                  </tbody>
                </table>
              </div>
            )}
            <p className="note">
              Adding access on GitHub never creates a Repository Card or bindings. Removing access stops new verification for that repository and cancels its unfinished executions; recorded evidence stays.
            </p>
          </section>
          <dialog
            aria-labelledby="disconnect-title"
            ref={dialog}
            onClose={() => {
              if (dialog.current?.returnValue === 'confirm') onaction?.({ name: 'github.disconnect', input: {} });
              if (dialog.current) dialog.current.returnValue = '';
            }}
          >
            <form method="dialog" className="dlg">
              <h2 id="disconnect-title">Disconnect GitHub?</h2>
              <ul className="dlg-list">
                <li>
                  {join
                    ? `New verification stops for ${affected.length} Repository Card${affected.length === 1 ? '' : 's'} with access${affected.length ? ` (${affected.join(', ')})` : ''}.`
                    : 'New verification stops for every Repository Card.'}
                </li>
                <li>Unfinished executions for those repositories are cancelled.</li>
                <li>Recorded executions, verdicts and evidence stay. Repository Cards and versions are unchanged.</li>
              </ul>
              <p className="note">Uninstalling the App stays on GitHub.</p>
              <div className="dlg-actions">
                <button className="btn" value="cancel" autoFocus>
                  Cancel
                </button>
                <button className="btn btn-danger" value="confirm">
                  Disconnect GitHub
                </button>
              </div>
            </form>
          </dialog>
        </>
      );
    }
  } else if (result.state === 'loading') {
    body = <EmptyState state="loading" title="Loading the GitHub connection" />;
  } else if (result.state === 'denied' || result.state === 'error') {
    body = <EmptyState state={result.state} problem={result.problem} />;
  }

  return (
    <RepositorySheet>
      <div className="page-head">
        <div className="grow">
          <h1>GitHub</h1>
          <p className="desc">
            One GitHub App connection for this tenant. Connecting gives Wyrd access to the repositories you select on GitHub; it does not register Repository Cards or start verification.
          </p>
        </div>
      </div>
      {body}
    </RepositorySheet>
  );
}
