/**
 * One pull request's reviews: one page of its retained review generations
 * newest first, the pinned or latest one selected, and one page of that
 * generation's frozen members. Each member keeps its own recorded admission,
 * status, verdict and failed requirements, each read on its own; a generation
 * has no combined verdict. A pinned generation that is not retained is
 * reported, never replaced by the latest. Nothing here requests a review or
 * reruns one.
 */
import type { ReactNode } from 'react';
import { navigation, type ActionIntent, type ActionProps, type IntentLink, type QueryParam } from '../contract.js';
import { fmtInstant, fmtShortId, parseInstant } from '../format.js';
import type { PullRequestReview, ReviewMember, ReviewSetsProps } from '../observe.js';
import ActionNote from './ActionNote.js';
import EmptyState from './EmptyState.js';
import StatusMark from './StatusMark.js';
import Nav from './Nav.js';
import RepositorySheet from './RepositorySheet.js';
import './ReviewSets.css';

const CAUSES: Readonly<Record<string, string>> = { fresh_review: 'review requested', ready_for_review: 'ready for review', converted_to_draft: 'converted to draft' };
const cause = (review: PullRequestReview) => CAUSES[review.admission_cause] ?? review.admission_cause;
const head = (review: PullRequestReview) => `head ${review.head_sha.slice(0, 7)}`;
const OPEN = ['pending', 'running', 'retrying', 'waiting'];
const verifierOf = (member: ReviewMember) => `${member.verifier.name}@${member.verifier.version}`;

/** `link` is the URL a routing host gives an intent: each navigation is then a real link. Without one, it is a button. */
export default function ReviewSets({ input, result, actions = {}, onaction, link }: ReviewSetsProps & ActionProps & { link?: IntentLink }) {
  /** Open `generation` (none follows the latest), keeping the shown history page unless `history` says otherwise. */
  const openReview = (generation?: string, more: { history?: readonly QueryParam[] | null; members?: readonly QueryParam[] } = {}): ActionIntent => {
    const history = more.history === undefined ? input.history : (more.history ?? undefined);
    return { name: 'review_set.open', input: { ...(generation ? { generation } : {}), ...(history ? { history } : {}), ...(more.members ? { members: more.members } : {}) } };
  };
  /** A link to `intent` where the host routes it, else a button that emits it: the element and its attributes. */
  const go = (intent: ActionIntent) => navigation(intent, link, onaction);
  const nav = (intent: ActionIntent, text: string, title?: string) => (
    <Nav to={go(intent)} className={title ? 'link mono' : 'link'} title={title}>
      {text}
    </Nav>
  );

  let body: ReactNode;
  if (result.state === 'populated') {
    const history = result.data.history;
    const selected = result.data.selected;
    const page = selected?.state === 'populated' ? selected.data : undefined;
    const latest = !input.history && history.state === 'populated' ? history.data.reviews[0] : undefined;
    const shown = page?.review ?? latest;
    const generation = page?.review.generation ?? input.generation;

    let members: ReactNode = null;
    if (!selected) {
      members = <p className="note box">Choose a review to see its members.</p>;
    } else if (selected.state === 'empty') {
      members = (
        <div className="banner warn" role="status">
          {input.members ? (
            <>
              {selected.reason} {nav(openReview(generation), 'First members')}
            </>
          ) : (
            <>
              Review {fmtShortId(generation ?? '')} is not retained for this pull request. {nav(openReview(), 'Latest review')}
            </>
          )}
        </div>
      );
    } else if (selected.state !== 'populated') {
      members = <EmptyState state={selected.state} problem={selected.problem} />;
    } else if (page) {
      const review = page.review;
      members = (
        <>
          {input.generation && latest && review.generation !== latest.generation ? (
            <div className="banner" role="status">
              You are viewing earlier review {fmtShortId(review.generation)}. This link stays on it. {nav(openReview(undefined, { history: null }), `Latest review ${fmtShortId(latest.generation)}`)}
            </div>
          ) : input.generation && latest ? (
            <div className="banner" role="status">
              Pinned to {fmtShortId(review.generation)}, the latest review when this link was made. {nav(openReview(undefined, { history: null }), 'Follow the latest review')}
            </div>
          ) : input.generation ? (
            <div className="banner" role="status">
              You are viewing review {fmtShortId(review.generation)}. This link stays on it. {nav(openReview(undefined, { history: null }), 'Follow the latest review')}
            </div>
          ) : null}
          <section className="section" aria-labelledby="review-members-heading">
            <div className="section-head">
              <h2 className="h" id="review-members-heading">
                {fmtShortId(review.generation)} · {cause(review)} · {head(review)} · {fmtInstant(parseInstant(review.observed_at))}
              </h2>
            </div>
            {page.executions.state !== 'populated' && (
              <p className="note box">
                Execution status is unavailable: {page.executions.state === 'empty' ? page.executions.reason : `${page.executions.problem.title} (${page.executions.problem.code})`}
              </p>
            )}
            {page.failed && page.failed.state !== 'populated' && (
              <p className="note box">
                Failed requirements are unavailable: {page.failed.state === 'empty' ? page.failed.reason : `${page.failed.problem.title} (${page.failed.problem.code})`}
              </p>
            )}
            <div className="outs-wrap" role="region" aria-label={`Members of review ${fmtShortId(review.generation)}`} tabIndex={0}>
              <table className="outs">
                <thead>
                  <tr>
                    <th scope="col">Execution</th>
                    <th scope="col">Verifier</th>
                    <th scope="col">Admission</th>
                    <th scope="col">Status</th>
                    <th scope="col">Verdict</th>
                    <th scope="col">Failed requirements</th>
                    <th scope="col">Review report</th>
                  </tr>
                </thead>
                <tbody>
                  {page.members.map((member) => {
                    const execution = page.executions.state === 'populated' ? page.executions.data[member.execution_id] : undefined;
                    const failedIds = execution?.result_id && page.failed?.state === 'populated' ? (page.failed.data[execution.result_id] ?? []) : [];
                    return (
                      <tr key={member.execution_id}>
                        <td>
                          <div className="cellbox">{nav({ name: 'record.open', input: { execution_id: member.execution_id } }, fmtShortId(member.execution_id), member.execution_id)}</div>
                        </td>
                        <td>
                          <div className="cellbox">
                            {nav(
                              { name: 'card.open', input: { card_ref: { kind: 'Verifier', name: member.verifier.name, version: member.verifier.version } } },
                              verifierOf(member),
                              member.verifier.uid ?? undefined
                            )}
                          </div>
                        </td>
                        <td>
                          <div className="cellbox" data-admission={member.admission_disposition}>
                            {member.admission_disposition === 'refused' ? (
                              <>
                                <span className="c-danger">✕ refused</span>
                                {member.refusal_code && (
                                  <span className="mono small muted" title={member.refusal_message ?? undefined}>
                                    {member.refusal_code}
                                  </span>
                                )}
                              </>
                            ) : (
                              <span className="muted">{member.admission_disposition}</span>
                            )}
                          </div>
                        </td>
                        <td>
                          <div className="cellbox">
                            {execution ? (
                              <StatusMark value={execution.status} />
                            ) : page.executions.state === 'populated' ? (
                              <span className="muted">no execution evidence</span>
                            ) : (
                              <span className="muted">unavailable</span>
                            )}
                          </div>
                        </td>
                        <td>
                          <div className="cellbox">{execution?.verdict ? <StatusMark value={execution.verdict} badge /> : <span className="muted">none</span>}</div>
                        </td>
                        <td>
                          <div className="cellbox">{failedIds.length ? <span className="mono c-danger">{failedIds.join(', ')}</span> : <span className="muted mono">—</span>}</div>
                        </td>
                        <td>
                          <div className="cellbox">
                            {!execution ? (
                              <span className="muted mono">—</span>
                            ) : OPEN.includes(execution.status) ? (
                              <span className="small muted">after it settles</span>
                            ) : (
                              <Nav to={go({ name: 'report.open', input: { execution_id: member.execution_id } })} className="btn btn-sm primary">
                                Open review report
                              </Nav>
                            )}
                          </div>
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
            {(input.members || page.next) && (
              <p className="note wyrd-review-sets-pager">
                {input.members && nav(openReview(review.generation), 'First members')}
                {page.next && nav(openReview(review.generation, { members: page.next }), 'More members')}
              </p>
            )}
            <p className="note">Each Verifier records its own status and verdict. A review has no combined verdict.</p>
          </section>
        </>
      );
    }

    body = (
      <>
        <div className="xhead">
          <div className="xtitle">
            <div className="xname">
              <span className="kt">Pull request</span>
              {shown ? <h1>{shown.title}</h1> : <h1 className="mono">#{input.number}</h1>}
            </div>
            <div className="xmeta">
              {shown?.full_name ?? input.repository_id}
              <span className="sep">·</span>#{input.number}
              <span className="sep">·</span>
              {input.host}
            </div>
          </div>
          <div className="xactions">
            {shown && (
              <a className="btn btn-sm" href={`https://${input.host}/${shown.full_name}/pull/${input.number}`} target="_blank" rel="noopener noreferrer">
                {shown.full_name}#{input.number} ↗
              </a>
            )}
            <ActionNote state={actions['review_set.open'] ?? actions['record.open'] ?? actions['card.open']} />
          </div>
        </div>

        <section className="section" aria-labelledby="review-sets-heading">
          <div className="section-head">
            <h2 className="h" id="review-sets-heading">
              Reviews{history.state === 'populated' && ` · ${history.data.reviews.length}${history.data.next ? '+' : ''}`}
            </h2>
          </div>
          {history.state === 'populated' ? (
            <nav className="wyrd-review-sets-sets" aria-label={`Reviews of #${input.number}`}>
              {history.data.reviews.map((each) => (
                <Nav
                  key={each.generation}
                  to={go(each === latest ? openReview() : openReview(each.generation))}
                  className="wyrd-review-sets-setrow"
                  aria-current={each.generation === generation ? 'true' : undefined}
                >
                  <span className="mono" title={each.generation}>
                    {fmtShortId(each.generation)}
                  </span>
                  <span className="small">{cause(each)}</span>
                  <span className="mono small" title={each.head_sha}>
                    {head(each)}
                  </span>
                  <span className="mono small muted wyrd-review-sets-push">
                    {fmtInstant(parseInstant(each.observed_at))}
                    {each === latest ? ' · latest' : ''}
                  </span>
                </Nav>
              ))}
            </nav>
          ) : history.state === 'empty' ? (
            <p className="note">{history.reason}</p>
          ) : (
            <EmptyState state={history.state} problem={history.problem} />
          )}
          {(input.history || (history.state === 'populated' && history.data.next)) && (
            <p className="note wyrd-review-sets-pager">
              {input.history && nav(openReview(generation, { history: null }), 'Newest reviews')}
              {history.state === 'populated' && history.data.next && nav(openReview(generation, { history: history.data.next }), 'Older reviews')}
            </p>
          )}
        </section>

        {members}
      </>
    );
  } else if (result.state === 'loading') {
    body = <EmptyState state="loading" title={`Loading reviews of #${input.number}`} />;
  } else if (result.state === 'empty') {
    body = <EmptyState state="empty" title={result.reason} />;
  } else {
    body = <EmptyState state={result.state} problem={result.problem} />;
  }
  return <RepositorySheet>{body}</RepositorySheet>;
}
