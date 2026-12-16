/**
 * One exact Repository Card version: its policy and access, then this
 * Repository's executions from the population Verify reads. The URL holds
 * the viewed version and declaration tab; viewing a version changes no
 * selection. A row opens its exact execution page, and its pull request
 * opens the review set that admitted it.
 */
import { useState } from 'react';
import { Link, useLoaderData, useNavigate } from 'react-router';
import type { LoaderFunctionArgs } from 'react-router';
import type { ActionIntent, ActionState, CardRef } from 'wyrd-ai-ui/contract';
import { loadPanel, resolveRange, validateIntent, verifierLabels, type Problem, type RecordTableProps, type RepositoryPolicyProps } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { requestable } from '$lib/access';
import { writeDetail } from '$lib/cards-host';
import { ACTIVITY_LAST, activityWhere, pullHref, readBack, repositoryHref, verifyHref } from '$lib/repositories-host';
import { AccessRequest } from '~/components/AccessRequest';
import { Crumbs } from '~/components/Crumbs';
import { LiveRecordTable } from '~/components/RecordTable';
import { BODY, CONTROL, NOTE, ProblemNotice } from '~/components/repositories/parts';
import { RepositoryPolicy } from '~/components/repositories/RepositoryPolicy';
import { requireTenantSession } from '~/server/session';

/** How many of the Repository's newest executions the page lists; Verify reads the rest. */
const ACTIVITY_ROWS = 25;

/**
 * One exact Repository Card version as this tenant's browser session. The
 * path names the Card and the URL its exact version; the catalog schema
 * refuses anything else before a read. The Card's read gates the page, so a
 * denied or missing Card issues no other read. Activity is one list read of
 * the shared executions population, on its own: its refusal leaves policy
 * and access readable, and no execution's detail is read here. The Verifiers
 * its rows ran are then named by one UID lookup.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const tenantKey = params.tenantKey ?? 'dev';
  const name = params.name ?? '';
  const { session, url } = await requireTenantSession(tenantKey, request);
  const back = readBack(url.searchParams);
  const executor = nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body));
  const input = {
    cardRef: { kind: 'Repository', name, version: url.searchParams.get('version') ?? '' },
    ...(url.searchParams.has('declaration') ? { declaration: url.searchParams.get('declaration') } : {}),
    // An open version chooser: empty for its first page, else the page cursor.
    ...(url.searchParams.has('chooser') ? { chooser: { ...(url.searchParams.get('chooser') ? { cursor: url.searchParams.get('chooser') } : {}) } } : {}),
  };
  const policy = (await loadPanel('RepositoryPolicy', input, { executor, signal: request.signal })) as RepositoryPolicyProps | Problem;
  const viewer = session.principalId;
  if ('code' in policy || policy.result.state !== 'populated') return { tenantKey, viewer, name, back, policy, activity: undefined, labels: undefined };
  const activity = (await loadPanel(
    'RecordTable',
    { signal: 'executions', where: activityWhere(name), columns: ['recorded_at', 'pull_request', 'head', 'verifier_card_uid', 'policy', 'status', 'verdict'], limit: ACTIVITY_ROWS },
    { executor, range: resolveRange({ last: ACTIVITY_LAST }), signal: request.signal },
  )) as RecordTableProps | Problem;
  // Only the Verifiers the listed rows ran are named, by one UID lookup.
  const listed = 'code' in activity || activity.result.state !== 'populated' ? undefined : activity.result.data.rows;
  const verifier = listed?.columns.findIndex((column) => column.name === 'verifier_card_uid') ?? -1;
  const labels = await verifierLabels(
    (listed?.rows ?? []).map((row) => row[verifier]),
    { executor, signal: request.signal },
  );
  return { tenantKey, viewer, name, back, policy, activity, labels };
}

export const meta = ({ params }: { params: { name?: string } }) => [{ title: `${params.name ?? 'Repository'} · Repositories · Wyrd` }];

export default function TenantRepositoryDetail() {
  const data = useLoaderData<typeof loader>();
  const navigate = useNavigate();
  const base = `/t/${encodeURIComponent(data.tenantKey)}`;
  const shown = 'code' in data.policy ? undefined : data.policy.input;
  const [actions, setActions] = useState<Record<string, ActionState>>({});

  /** The URL each navigation intent opens, so the policy's versions, Cards and connection are real links. */
  function link(intent: ActionIntent): string | undefined {
    if (!shown) return undefined;
    const input = intent.input as { card_ref?: CardRef; cursor?: string };
    const here = { declaration: shown.declaration, back: data.back || undefined };
    if (intent.name === 'card.version' && input.card_ref) return repositoryHref(base, input.card_ref, here);
    if (intent.name === 'card.versions') return repositoryHref(base, shown.cardRef, { ...here, chooser: input.cursor ?? '' });
    if (intent.name === 'card.open' && input.card_ref) return `${base}/cards/detail${writeDetail(input.card_ref)}`;
    if (intent.name === 'connection.open') return `${base}/settings/integrations/github`;
    return undefined;
  }

  function onaction(intent: ActionIntent) {
    const valid = validateIntent('RepositoryPolicy', intent);
    if ('code' in valid) return setActions({ [intent.name]: { state: 'error', problem: valid } });
    if (!shown) return;
    const href =
      link(valid) ??
      (valid.name === 'repository.declaration'
        ? repositoryHref(base, shown.cardRef, { declaration: (valid.input as { declaration?: string }).declaration, back: data.back || undefined })
        : undefined);
    if (!href) return;
    setActions({});
    void navigate(href, { preventScrollReset: true });
  }

  const label = shown?.cardRef.name ?? 'Repository';
  return (
    <>
      <Crumbs items={[{ label: data.tenantKey }, { label: 'Repositories', href: `${base}/repositories${data.back}` }, { label }]} />
      {'code' in data.policy ? (
        <div className={BODY}>
          <ProblemNotice problem={data.policy} />
        </div>
      ) : (
        <>
          <RepositoryPolicy {...data.policy} actions={actions} onaction={onaction} link={link} />
          {data.activity && shown && (
            <section aria-labelledby="activity-heading" className="flex min-w-0 flex-col gap-2 px-6 pb-8">
              <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-2">
                <h2 id="activity-heading" className="m-0 text-[14px] font-semibold text-[var(--text)]">
                  Verification activity
                </h2>
                <Link to={verifyHref(base, shown.cardRef.name)} className={CONTROL}>
                  View all in Verify
                </Link>
              </div>
              {'code' in data.activity ? (
                <ProblemNotice problem={data.activity} />
              ) : (
                <LiveRecordTable
                  table={data.activity}
                  labels={data.labels}
                  onOpen={({ execution_id }) => {
                    if (execution_id) void navigate(`${base}/verify/executions/${encodeURIComponent(execution_id)}`);
                  }}
                  onOpenPullRequest={(ref) => void navigate(pullHref(base, ref))}
                />
              )}
              <p className={NOTE}>Last 30 days of executions for this repository.</p>
            </section>
          )}
        </>
      )}
      {requestable(data.policy) && (
        <div className="px-6 pb-8">
          <AccessRequest action="Read this Repository" />
        </div>
      )}
    </>
  );
}
