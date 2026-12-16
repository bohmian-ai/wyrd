/**
 * One pull request's reviews: one page of its retained review generations
 * newest first, the pinned or latest one selected, and one page of that
 * generation's frozen members. Each member keeps its own recorded admission,
 * status, verdict and failed requirements; a generation has no combined
 * verdict. A pinned generation that is not retained is reported, never
 * replaced by the latest. Nothing here requests a review or reruns one.
 */
import { useState } from 'react';
import type { ActionIntent, ActionProps, IntentLink, QueryParam } from 'wyrd-ai-ui/contract';
import { fmtInstant, fmtShortId, parseInstant } from 'wyrd-ai-ui/format';
import type { PullRequestReview, ReviewSetsProps } from 'wyrd-ai-ui/observe';
import { Badge, Button, EmptyState, Notice, PageHeader, Section, cn } from '~/components/ui/primitives';
import { ActionNotice, BODY, CONTROL, DataTable, ExecutionMark, IntentNav, LINK, MONO, ProblemNotice, SUB, TD } from './parts';
import { ReviewReportDrawer } from './ReviewReportDrawer';

const CAUSES: Readonly<Record<string, string>> = { fresh_review: 'review requested', ready_for_review: 'ready for review', converted_to_draft: 'converted to draft' };
const cause = (review: PullRequestReview) => CAUSES[review.admission_cause] ?? review.admission_cause;
const head = (review: PullRequestReview) => `head ${review.head_sha.slice(0, 7)}`;
const OPEN = ['pending', 'running', 'retrying', 'waiting'];
const MUTED = 'text-[var(--muted)]';
const PAGER = 'flex gap-4 border-t border-[var(--border-soft)] px-4 py-2.5';
/** Why a part that is not populated has nothing to show. */
const why = (part: { state: 'empty'; reason: string } | { state: 'denied' | 'error'; problem: { title: string; code: string } }) =>
  part.state === 'empty' ? part.reason : `${part.problem.title} (${part.problem.code})`;

/** `link` is the URL a routing host gives an intent: each navigation is then a real link. Without one, it is a button. */
export function ReviewSets({ input, result, actions = {}, onaction, link }: ReviewSetsProps & ActionProps & { link?: IntentLink }) {
  /** The member execution whose report is read beside the reviews. */
  const [preview, setPreview] = useState<{ id: string; verifier: string }>();
  const nav = { link, onaction };

  /** Open `generation` (none follows the latest), keeping the shown history page unless `history` says otherwise. */
  const openReview = (generation?: string, more: { history?: readonly QueryParam[] | null; members?: readonly QueryParam[] } = {}): ActionIntent => {
    const history = more.history === undefined ? input.history : (more.history ?? undefined);
    return { name: 'review_set.open', input: { ...(generation ? { generation } : {}), ...(history ? { history } : {}), ...(more.members ? { members: more.members } : {}) } };
  };

  if (result.state === 'loading') return <EmptyState title={`Loading reviews of #${input.number}`} />;
  if (result.state !== 'populated') {
    return <div className={BODY}>{result.state === 'empty' ? <EmptyState title={result.reason} /> : <ProblemNotice problem={result.problem} />}</div>;
  }

  const { history, selected } = result.data;
  const page = selected?.state === 'populated' ? selected.data : undefined;
  const latest = !input.history && history.state === 'populated' ? history.data.reviews[0] : undefined;
  const shown = page?.review ?? latest;
  const generation = page?.review.generation ?? input.generation;
  const followLatest = openReview(undefined, { history: null });
  const previewed = preview && {
    execution: link?.({ name: 'record.open', input: { execution_id: preview.id } }),
    report: link?.({ name: 'report.open', input: { execution_id: preview.id } }),
  };

  return (
    <>
      <PageHeader
        eyebrow="Pull request"
        title={shown ? shown.title : <span className="font-mono">#{input.number}</span>}
        description={
          <span className="font-mono text-[12px]">
            {shown?.full_name ?? input.repository_id} · #{input.number} · {input.host}
          </span>
        }
        actions={
          shown && (
            <a className={CONTROL} href={`https://${input.host}/${shown.full_name}/pull/${input.number}`} target="_blank" rel="noopener noreferrer">
              {shown.full_name}#{input.number} ↗
            </a>
          )
        }
      />
      <div className={BODY}>
        <ActionNotice state={actions['review_set.open'] ?? actions['record.open'] ?? actions['card.open']} />

        <Section title={`Reviews${history.state === 'populated' ? ` · ${history.data.reviews.length}${history.data.next ? '+' : ''}` : ''}`} padded={false}>
          {history.state === 'populated' ? (
            <nav aria-label={`Reviews of #${input.number}`} className="flex flex-col divide-y divide-[var(--border-soft)]">
              {history.data.reviews.map((each) => (
                <IntentNav
                  key={each.generation}
                  {...nav}
                  intent={each === latest ? openReview() : openReview(each.generation)}
                  current={each.generation === generation}
                  className="flex cursor-pointer flex-wrap items-baseline gap-x-3.5 gap-y-1 border-0 bg-transparent px-4 py-2 text-left text-[13px] text-[var(--text)] no-underline hover:bg-[var(--surface-hover)] aria-[current=true]:bg-[var(--declare-soft)] aria-[current=true]:shadow-[inset_2px_0_0_var(--declare)]"
                >
                  <span className={MONO} title={each.generation}>
                    {fmtShortId(each.generation)}
                  </span>
                  <span className="text-[12.5px]">{cause(each)}</span>
                  <span className="font-mono text-[12px]" title={each.head_sha}>
                    {head(each)}
                  </span>
                  <span className={cn('ml-auto font-mono text-[12px]', MUTED)}>
                    {fmtInstant(parseInstant(each.observed_at))}
                    {each === latest ? ' · latest' : ''}
                  </span>
                </IntentNav>
              ))}
            </nav>
          ) : history.state === 'empty' ? (
            <EmptyState title={history.reason} />
          ) : (
            <div className="p-4">
              <ProblemNotice problem={history.problem} />
            </div>
          )}
          {(input.history || (history.state === 'populated' && history.data.next)) && (
            <p className={cn('m-0', PAGER)}>
              {input.history && (
                <IntentNav {...nav} intent={openReview(generation, { history: null })}>
                  Newest reviews
                </IntentNav>
              )}
              {history.state === 'populated' && history.data.next && (
                <IntentNav {...nav} intent={openReview(generation, { history: history.data.next })}>
                  Older reviews
                </IntentNav>
              )}
            </p>
          )}
        </Section>

        {!selected ? (
          <Notice title="Choose a review to see its members." />
        ) : selected.state === 'empty' ? (
          <Notice tone="warn" title={input.members ? selected.reason : `Review ${fmtShortId(generation ?? '')} is not retained for this pull request.`}>
            <IntentNav {...nav} intent={input.members ? openReview(generation) : openReview()}>
              {input.members ? 'First members' : 'Latest review'}
            </IntentNav>
          </Notice>
        ) : selected.state !== 'populated' ? (
          <ProblemNotice problem={selected.problem} />
        ) : (
          page && (
            <>
              {input.generation && (
                <Notice
                  title={
                    !latest
                      ? `You are viewing review ${fmtShortId(page.review.generation)}. This link stays on it.`
                      : page.review.generation !== latest.generation
                        ? `You are viewing earlier review ${fmtShortId(page.review.generation)}. This link stays on it.`
                        : `Pinned to ${fmtShortId(page.review.generation)}, the latest review when this link was made.`
                  }
                >
                  <IntentNav {...nav} intent={followLatest}>
                    {latest && page.review.generation !== latest.generation ? `Latest review ${fmtShortId(latest.generation)}` : 'Follow the latest review'}
                  </IntentNav>
                </Notice>
              )}
              <Section
                title={
                  <span className="font-mono text-[13px]">
                    {fmtShortId(page.review.generation)} · {cause(page.review)} · {head(page.review)} · {fmtInstant(parseInstant(page.review.observed_at))}
                  </span>
                }
                description="Each Verifier records its own status and verdict. A review has no combined verdict."
                padded={false}
              >
                {(page.executions.state !== 'populated' || (page.failed && page.failed.state !== 'populated')) && (
                  <div className="flex flex-col gap-2 border-b border-[var(--border-soft)] p-4">
                    {page.executions.state !== 'populated' && <Notice tone="warn" title="Execution status is unavailable" detail={why(page.executions)} />}
                    {page.failed && page.failed.state !== 'populated' && <Notice tone="warn" title="Failed requirements are unavailable" detail={why(page.failed)} />}
                  </div>
                )}
                <DataTable
                  label={`Members of review ${fmtShortId(page.review.generation)}`}
                  columns={['Execution', 'Verifier', 'Admission', 'Status', 'Verdict', 'Failed requirements', 'Review report']}
                >
                  {page.members.map((member) => {
                    const execution = page.executions.state === 'populated' ? page.executions.data[member.execution_id] : undefined;
                    const failedIds = execution?.result_id && page.failed?.state === 'populated' ? (page.failed.data[execution.result_id] ?? []) : [];
                    const verifier = `${member.verifier.name}@${member.verifier.version}`;
                    const open = { name: 'report.open', input: { execution_id: member.execution_id } };
                    return (
                      <tr key={member.execution_id}>
                        <td className={TD}>
                          <IntentNav {...nav} intent={{ name: 'record.open', input: { execution_id: member.execution_id } }} title={member.execution_id} className={cn(LINK, MONO)}>
                            {fmtShortId(member.execution_id)}
                          </IntentNav>
                        </td>
                        <td className={TD}>
                          <IntentNav
                            {...nav}
                            document
                            intent={{ name: 'card.open', input: { card_ref: { kind: 'Verifier', name: member.verifier.name, version: member.verifier.version } } }}
                            title={member.verifier.uid ?? undefined}
                            className={cn(LINK, MONO)}
                          >
                            {verifier}
                          </IntentNav>
                        </td>
                        <td className={TD} data-admission={member.admission_disposition}>
                          {member.admission_disposition === 'refused' ? (
                            <>
                              <Badge tone="danger">✕ refused</Badge>
                              {member.refusal_code && (
                                <span className={cn(SUB, 'mt-0.5 font-mono')} title={member.refusal_message ?? undefined}>
                                  {member.refusal_code}
                                </span>
                              )}
                            </>
                          ) : (
                            <span className={MUTED}>{member.admission_disposition}</span>
                          )}
                        </td>
                        <td className={TD}>
                          {execution ? (
                            <ExecutionMark value={execution.status} />
                          ) : (
                            <span className={MUTED}>{page.executions.state === 'populated' ? 'no execution evidence' : 'unavailable'}</span>
                          )}
                        </td>
                        <td className={TD}>{execution?.verdict ? <ExecutionMark value={execution.verdict} /> : <span className={MUTED}>none</span>}</td>
                        <td className={TD}>
                          {failedIds.length ? <span className={cn(MONO, 'text-[var(--danger-text)]')}>{failedIds.join(', ')}</span> : <span className={cn(MONO, MUTED)}>—</span>}
                        </td>
                        <td className={TD}>
                          {!execution ? (
                            <span className={cn(MONO, MUTED)}>—</span>
                          ) : OPEN.includes(execution.status) ? (
                            <span className={cn('text-[12px]', MUTED)}>after it settles</span>
                          ) : (
                            <span className="flex flex-wrap items-center gap-2">
                              {link?.(open) && (
                                <Button size="xs" variant="primary" onClick={() => setPreview({ id: member.execution_id, verifier })}>
                                  Preview report
                                </Button>
                              )}
                              <IntentNav {...nav} intent={open} className={cn(CONTROL, 'h-7 px-2.5 text-[12px]')}>
                                Open review report
                              </IntentNav>
                            </span>
                          )}
                        </td>
                      </tr>
                    );
                  })}
                </DataTable>
                {(input.members || page.next) && (
                  <p className={cn('m-0', PAGER)}>
                    {input.members && (
                      <IntentNav {...nav} intent={openReview(input.generation)}>
                        First members
                      </IntentNav>
                    )}
                    {page.next && (
                      <IntentNav {...nav} intent={openReview(input.generation, { members: page.next })}>
                        More members
                      </IntentNav>
                    )}
                  </p>
                )}
              </Section>
            </>
          )
        )}
        {preview && previewed?.execution && previewed.report && (
          <ReviewReportDrawer
            key={preview.id}
            title={`${preview.verifier} · ${fmtShortId(preview.id)}`}
            executionId={preview.id}
            execution={previewed.execution}
            report={previewed.report}
            onClose={() => setPreview(undefined)}
          />
        )}
      </div>
    </>
  );
}
