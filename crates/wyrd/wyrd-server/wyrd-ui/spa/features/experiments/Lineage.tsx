/**
 * How one Run connects to exact Cards, and what Verifiers judged about its
 * Models since it started. A judgment is about a Model version: it is never
 * the Run's own verdict.
 */
import { useState } from 'react';
import { useInfiniteQuery } from '@tanstack/react-query';
import { Link } from '@tanstack/react-router';
import { FlaskConical, Play } from 'lucide-react';
import { CardLink, KIND_ICONS } from '@spa/components/CardLink';
import { CELL, NextPageButton, PagedRead, WIDE } from '@spa/components/library';
import { NO_OUTCOME, Outcome } from '@spa/components/Outcome';
import { KeyValueList, LINK, SelectMenu, TableHead, TableRow, cn } from '@spa/components/ui/core';
import type { RunRecord, VerifySearchRequest } from '@spa/generated/contracts';
import { Band, NOTE, PAD } from '@spa/features/cards/parts';
import { cardLabel, runLabel } from '@spa/lib/experiment';
import { fmtCode, fmtShortId } from '@spa/lib/format';
import { verifySearchPagesQueryOptions } from '@spa/lib/queries';
import { fmtTimestamp, readTimeZoneMode } from '@spa/lib/time';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';
import type { RunsProps } from './parts';

/** The most Models one read of judgments covers. */
const MODELS_PER_READ = 20;

export function Lineage({ experiment, run, readAt }: RunsProps & { readonly run: RunRecord; /** When the Run was read; judgments are read up to then. */ readonly readAt: number }) {
  const { source } = run;
  const models = run.cards.map(({ card }) => card).filter(({ kind, uid }) => kind === 'Model' && uid);
  return (
    <>
      <Band title="Recorded links">
        <div className={cn(PAD, 'grid items-center gap-3 pb-5 text-[13px] min-[900px]:grid-cols-[minmax(0,1fr)_24px_minmax(0,1fr)_24px_minmax(0,1.4fr)]')}>
          <div className="flex min-w-0 items-center gap-2 rounded-md border border-[var(--border)] px-3 py-2.5">
            <FlaskConical size={15} aria-hidden="true" className="shrink-0 text-[var(--declare)]" />
            <span className="shrink-0 text-[var(--muted)]">Experiment</span>
            <CardLink card={experiment} />
          </div>
          <span aria-hidden="true" className="h-px bg-[var(--border)] max-[899px]:hidden" />
          <div className="flex min-w-0 items-center gap-2 rounded-md border border-[var(--border)] px-3 py-2.5">
            <Play size={15} aria-hidden="true" className="shrink-0 text-[var(--observe)]" />
            <span className="shrink-0 text-[var(--muted)]">Run</span>
            <b className="truncate font-medium">{runLabel(run)}</b>
          </div>
          <span aria-hidden="true" className="h-px bg-[var(--border)] max-[899px]:hidden" />
          {run.cards.length === 0 ? (
            <p className={NOTE}>This Run linked no Card.</p>
          ) : (
            <ul aria-label="Linked Cards" className="m-0 grid max-h-[40vh] min-w-0 list-none gap-2 overflow-y-auto p-0">
              {run.cards.map(({ card }) => {
                const Icon = KIND_ICONS[card.kind];
                return (
                  <li
                    key={`${card.kind}/${cardLabel(card)}`}
                    className="flex min-w-0 items-center gap-2 rounded-md border border-[var(--border)] px-3 py-2.5"
                  >
                    <Icon size={15} aria-hidden="true" className="shrink-0 text-[var(--declare)]" />
                    <span className="shrink-0 text-[var(--muted)]">{card.kind}</span>
                    <CardLink card={card} />
                  </li>
                );
              })}
            </ul>
          )}
        </div>
      </Band>
      {models.length === 0 ? (
        <Band title="Model judgments">
          <p className={cn(NOTE, PAD, 'pb-4')}>This Run linked no Model, so there is no judgment to look for.</p>
        </Band>
      ) : (
        <Judgments models={models} from={run.started_at} readAt={readAt} />
      )}
      <Band title="Source" className="border-b-0">
        <div className={cn(PAD, 'max-w-[900px] pb-5')}>
          <KeyValueList
            className="text-[13px]"
            items={[
              { label: 'Repository', value: source?.repository ? <CardLink card={source.repository} /> : 'Not recorded' },
              { label: 'Commit', value: source?.commit ?? 'Not recorded', mono: Boolean(source?.commit) },
              {
                label: 'Working tree',
                value: source?.dirty === undefined ? 'Not recorded' : source.dirty ? 'Had uncommitted changes' : 'Clean',
              },
              { label: 'Location', value: source?.uri ?? 'Not recorded', mono: Boolean(source?.uri) },
            ]}
          />
        </div>
      </Band>
    </>
  );
}

function Judgments({
  models,
  from,
  readAt,
}: {
  readonly models: readonly RunRecord['cards'][number]['card'][];
  readonly from: string;
  readonly readAt: number;
}) {
  const { tenant, principal_id } = useTenantSession();
  const [first, setFirst] = useState(0);
  const covered = models.slice(first, first + MODELS_PER_READ);
  const timeZone = readTimeZoneMode();
  // A Run read in the instant it started still needs a range that is not empty.
  const to = new Date(Math.max(readAt, Date.parse(from) + 1)).toISOString();
  const request: VerifySearchRequest = {
    from,
    to,
    filters: { subject_card_uids: covered.flatMap(({ uid }) => (uid ? [uid] : [])) },
    include_labels: true,
    sort: 'recorded_at',
    direction: 'desc',
    limit: 50,
  };
  const judgments = useInfiniteQuery(verifySearchPagesQueryOptions(tenant, principal_id, request));
  const groups = Array.from({ length: Math.ceil(models.length / MODELS_PER_READ) }, (_, index) => index * MODELS_PER_READ);
  return (
    <Band
      title="Model judgments"
      actions={
        groups.length > 1 && (
          <SelectMenu
            ariaLabel="Models"
            value={String(first)}
            options={groups.map((at) => ({ value: String(at), label: `Models ${at + 1}–${Math.min(at + MODELS_PER_READ, models.length)}` }))}
            onChange={(next) => setFirst(Number(next))}
            triggerClassName="px-2.5 text-[13px]"
          />
        )
      }
    >
      <p className={cn(NOTE, PAD, 'pb-3')}>
        What Verifiers recorded about these Model versions from {fmtTimestamp(from, timeZone)} to {fmtTimestamp(to, timeZone)}. They judge the Model, not this Run.
      </p>
      <PagedRead query={judgments} loading="Loading judgments…">
        {(pages) => {
          const rows = pages.flatMap(({ items }) => items);
          if (rows.length === 0) return <p className={cn(NOTE, PAD, 'pb-4')}>No judgment was recorded in this range.</p>;
          return (
            <>
              <table aria-label="Model judgments" className="w-full table-fixed border-collapse text-left">
                <TableHead className="static">
                  <tr>
                    <th scope="col" className={cn(CELL, 'h-9 w-[150px]')}>Verdict</th>
                    <th scope="col" className={CELL}>Model</th>
                    <th scope="col" className={CELL}>Verifier</th>
                    <th scope="col" className={cn(CELL, WIDE)}>Execution</th>
                    <th scope="col" className={cn(CELL, WIDE, 'text-right')}>Recorded</th>
                  </tr>
                </TableHead>
                <tbody>
                  {rows.map((row) => {
                    const model = covered.find(({ uid }) => uid === row.subject_card_uid);
                    return (
                      <TableRow key={row.execution_id} className="h-10 border-[var(--border-soft)]">
                        <td className={CELL}>
                          {row.verdict ? (
                            <Outcome value={row.verdict} />
                          ) : (
                            <span className={cn('inline-flex items-center gap-1.5', NO_OUTCOME.ink)}>
                              <NO_OUTCOME.Icon size={16} aria-hidden="true" />
                              {fmtCode(row.status)}
                            </span>
                          )}
                        </td>
                        <td className={CELL}>{model ? cardLabel(model) : (row.subject_name ?? '—')}</td>
                        <td className={CELL} title={row.verifier_card_uid ?? undefined}>
                          {row.verifier_name
                            ? `${row.verifier_name}${row.verifier_version ? `@${row.verifier_version}` : ''}`
                            : fmtShortId(row.verifier_card_uid ?? '—')}
                        </td>
                        <td className={cn(CELL, WIDE)}>
                          <Link
                            to={`/t/${encodeURIComponent(tenant)}/verify/executions/${encodeURIComponent(row.execution_id)}` as never}
                            title={row.execution_id}
                            className={cn(LINK, 'font-mono text-[12px]')}
                          >
                            {fmtShortId(row.execution_id)}
                          </Link>
                        </td>
                        <td className={cn(CELL, WIDE, 'text-right text-[var(--muted)]')}>{fmtTimestamp(row.recorded_at, timeZone)}</td>
                      </TableRow>
                    );
                  })}
                </tbody>
              </table>
              <div className={cn(PAD, 'py-3')}>
                <NextPageButton query={judgments}>Older judgments</NextPageButton>
              </div>
            </>
          );
        }}
      </PagedRead>
    </Band>
  );
}
