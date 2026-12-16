/**
 * One exact verification execution: breadcrumb, refresh, copy link and
 * cancel, then the workbench. The loader reads the execution once, completed
 * details included. The link holds the tab, the selected node, invocation
 * attempt, output and finding, so reload, a copied link and Back restore the
 * same view; changing the selection only navigates and reads nothing again.
 * Refresh rereads recorded state and keeps the view where it is.
 */
import { useRef, useState, type ReactNode } from 'react';
import { useLoaderData, useNavigate, useRevalidator, useSearchParams } from 'react-router';
import type { LoaderFunctionArgs, ShouldRevalidateFunctionArgs } from 'react-router';
import { failed, type ActionIntent, type ActionState } from 'wyrd-ai-ui/contract';
import { EXECUTION_PAGE, settled } from 'wyrd-ai-ui/execution';
import { loadPanel, validateIntent, type CardRef, type ExecutionInput, type Problem, type PullRequestRef, type VerificationExecutionProps } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { writeDetail } from '$lib/cards-host';
import { pullHref } from '$lib/repositories-host';
import { readExecution, writeExecution } from '$lib/verify-host';
import { ActionButton, ActionNote, EmptyState } from '~/components/verify/parts';
import { VerificationExecution, type ExecutionSelection, type ExecutionTab, type InspectorView } from '~/components/verify/VerificationExecution';
import { requireTenantSession } from '~/server/session';
import { OWN_FRAME, ShellFrame } from '~/components/Shell';
import { fmtShortId } from 'wyrd-ai-ui/format';

/** This page supplies its own breadcrumb, actions and status line. */
export const handle = OWN_FRAME;

/** The server's answer for an execution that ran directly: it has a result and no queued record, so no recorded progress. */
const NOT_QUEUED = 'WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND';
/** The link parameters that change what the loader reads; every other one only selects what is drawn. */
const READS = ['invocations', 'publications', 'details'] as const;

/**
 * Read the execution once: status, definition, publications, completed
 * details (unless the link says `details=0`), and recorded progress. The
 * shared loader skips progress for a judged execution, so one further read
 * adds it: the pipeline marks every step and lists its attempts wherever the
 * reader lands. Nothing here depends on the selected node, tab or finding.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const tenantKey = params.tenantKey ?? 'dev';
  const executionId = params.executionId ?? '';
  const { session, url } = await requireTenantSession(tenantKey, request);
  const executor = nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body));
  const page = Object.fromEntries(['invocations', 'publications'].flatMap((name) => (url.searchParams.get(name) ? [[name, url.searchParams.get(name)]] : [])));
  const loaded = await loadPanel('VerificationExecution', { executionId, node: 'outputs', ...(url.searchParams.get('details') === '0' ? {} : { details: true }), ...page }, { executor, signal: request.signal });
  const viewer = session.principalId;
  if ('code' in loaded) return { tenantKey, viewer, executionId, problem: loaded as Problem, result: undefined };
  let result = (loaded as VerificationExecutionProps).result;
  if (result.state === 'populated' && !result.data.invocations) {
    const [read] = await executor.run([{ op: 'verification.list_invocations', execution_id: executionId, limit: EXECUTION_PAGE }], request.signal);
    if (read.ok) result = { ...result, data: { ...result.data, invocations: { state: 'populated', data: read.value } } };
    else if (read.problem.code !== NOT_QUEUED) result = { ...result, data: { ...result.data, invocations: failed(read.problem) } };
  }
  return { tenantKey, viewer, executionId, problem: undefined, result };
}

/** A selection change reads nothing again; a page cursor, an explicit refresh and a write do. */
export function shouldRevalidate({ currentUrl, nextUrl, formMethod, defaultShouldRevalidate }: ShouldRevalidateFunctionArgs) {
  if (formMethod || currentUrl.pathname !== nextUrl.pathname || currentUrl.search === nextUrl.search) return defaultShouldRevalidate;
  return READS.some((name) => currentUrl.searchParams.get(name) !== nextUrl.searchParams.get(name));
}

const TABS: readonly ExecutionTab[] = ['review', 'pipeline', 'requirements', 'artifacts'];
const VIEWS: readonly InspectorView[] = ['output', 'inputs', 'artifacts', 'declaration'];
const among = <T extends string>(all: readonly T[], value: string | null) => all.find((each) => each === value);

export const meta = ({ params }: { params: { executionId?: string } }) => [{ title: `${params.executionId ?? ''} · Verify · Wyrd` }];

export default function TenantVerifyExecution() {
  const data = useLoaderData<typeof loader>();
  const routerNavigate = useNavigate();
  const revalidator = useRevalidator();
  const [params] = useSearchParams();
  const base = `/t/${encodeURIComponent(data.tenantKey)}`;
  const here = `${base}/verify/executions/${encodeURIComponent(data.executionId)}`;
  /** What the link selects, read from the link alone: the loader never sees it. */
  const { executionId: _id, details: _details, invocations, publications, ...chosen } = readExecution(data.executionId, params) as unknown as ExecutionInput;
  const selection: ExecutionSelection = { ...chosen, tab: among(TABS, params.get('tab')), view: among(VIEWS, params.get('view')) };
  /** The link for `next`, keeping the page cursors and a `details=0` the reader asked for. */
  function linkTo({ tab, view, ...next }: ExecutionSelection, page: Pick<ExecutionInput, 'invocations' | 'publications'> = {}): string {
    const search = new URLSearchParams(writeExecution({ ...next, invocations, publications, ...page }));
    if (tab) search.set('tab', tab);
    if (view) search.set('view', view);
    if (params.get('details') === '0') search.set('details', '0');
    return search.size ? `${here}?${search}` : here;
  }
  const [actions, setActions] = useState<Record<string, ActionState>>({});
  const set = (name: string, state?: ActionState) =>
    setActions((all) => {
      const { [name]: _, ...rest } = all;
      return state ? { ...rest, [name]: state } : rest;
    });
  /** The newest loader data, read after a reread by handlers that began before it. */
  const latest = useRef(data);
  latest.current = data;
  const pending = useRef(new Set<string>());
  const navigations = useRef(0);

  /** Run one host action once: a second intent while it is pending is dropped. */
  async function once(name: string, run: () => Promise<ActionState>) {
    if (pending.current.has(name)) return;
    pending.current.add(name);
    set(name, { state: 'pending' });
    try {
      set(name, await run());
    } finally {
      pending.current.delete(name);
    }
  }

  /** Reread recorded state, then let React commit it so `latest` holds what was read. */
  async function reread() {
    await revalidator.revalidate();
    // ponytail: one macrotask for the commit; move the reported state into an effect if a decision ever reads stale data.
    await new Promise((resolve) => setTimeout(resolve));
  }

  /** Navigate as one pending action. Only the newest navigation clears the pending state. */
  async function navigate(name: string, href: string, scroll = false) {
    const mine = ++navigations.current;
    set(name, { state: 'pending' });
    await routerNavigate(href, { preventScrollReset: !scroll });
    if (mine === navigations.current) set(name);
  }

  /** Reread recorded state in place: same URL, same component, same viewport. */
  async function refresh() {
    set('refresh', { state: 'pending' });
    await revalidator.revalidate().catch(() => undefined);
    set('refresh');
  }

  async function copy() {
    try {
      await navigator.clipboard.writeText(window.location.href);
      set('copy', { state: 'success', message: 'Link copied' });
    } catch {
      set('copy', { state: 'error', problem: { code: 'WYRD_UI_CLIPBOARD_UNAVAILABLE', title: 'The browser refused clipboard access; copy the address instead.' } });
    }
  }

  const refusal = (response: Response | undefined, problem: Problem): ActionState => ({ state: response?.status === 401 || response?.status === 403 ? 'denied' : 'error', problem });
  const json = { 'content-type': 'application/json' };

  /** Cancel once: the control stays pending until the server answers, then recorded status is read back. */
  const cancel = () =>
    once('execution.cancel', async () => {
      const response = await fetch(`${here}/cancel`, { method: 'POST', headers: json }).catch(() => undefined);
      const body = (await response?.json().catch(() => null)) as { status?: unknown; code?: unknown } | null;
      await reread().catch(() => undefined);
      if (response?.ok && typeof body?.status === 'string') return { state: 'success', message: `Recorded status: ${body.status.replace('_', ' ')}` };
      if (body && typeof body.code === 'string') return refusal(response, body as unknown as Problem);
      return { state: 'error', problem: { code: 'WYRD_SPEC_500_INTERNAL', title: 'The cancel request did not reach the server.' } };
    });

  /**
   * Decide one exact occurrence once. The answer belongs to that occurrence
   * alone. After a lost or unavailable answer the status is read again and that
   * occurrence's recorded state decides what is reported; nothing is resent
   * until the reader asks.
   */
  function decide(input: { execution_id: string; approval_id: string; decision: string; reason?: string }) {
    const name = 'approval.decide';
    if (pending.current.has(name)) return;
    if (input.execution_id !== data.executionId) return set(name, { state: 'error', problem: { code: 'WYRD_SPEC_400_VALIDATION', title: 'The decision names another execution than this page shows.' } });
    return once(name, async () => {
      const response = await fetch(`${here}/approvals/${encodeURIComponent(input.approval_id)}`, {
        method: 'POST',
        headers: json,
        body: JSON.stringify({ decision: input.decision, ...(input.reason ? { reason: input.reason } : {}) }),
      }).catch(() => undefined);
      const body = (await response?.json().catch(() => null)) as { status?: unknown; actor_id?: unknown; decided_at?: unknown; code?: unknown } | null;
      // A failed reread leaves the last status shown; the occurrence below then reads as unknown, never as pending.
      const read = await reread().then(
        () => true,
        () => false,
      );
      const result = latest.current.result;
      const shown = read && result?.state === 'populated' ? result.data.status.approvals?.find((each) => each.approval_id === input.approval_id) : undefined;
      if (response?.ok && typeof body?.status === 'string')
        return { state: 'success', message: `Accepted by the server: ${body.status} ${input.approval_id} (decided by ${body.actor_id} at ${body.decided_at}). The same execution continues; no new work was started.` };
      if (response?.status === 409 && shown?.status === 'expired') return { state: 'error', problem: { code: body?.code as string, title: `Refreshed: ${input.approval_id} has expired. Nothing was applied.` } };
      if (response?.status === 409 && shown?.actor_id)
        return { state: 'error', problem: { code: body?.code as string, title: `Refreshed: ${shown.actor_id} already ${shown.status} ${input.approval_id}. Your ${input.decision === 'approved' ? 'approval' : 'rejection'} was not applied.` } };
      if (response && response.status < 500 && body && typeof body.code === 'string') return refusal(response, body as unknown as Problem);
      const code = typeof body?.code === 'string' ? body.code : 'WYRD_SPEC_500_INTERNAL';
      if (!shown) return { state: 'error', problem: { code, title: `Whether ${input.approval_id} was decided is unknown: its status could not be read. Refresh before deciding again.` } };
      if (shown.status === 'pending') return { state: 'error', problem: { code, title: `No decision is recorded for ${input.approval_id}; submit it again to retry.` } };
      return { state: 'success', message: `Refreshed: the answer was lost; the server records ${shown.status} ${input.approval_id}${shown.actor_id ? ` by ${shown.actor_id} at ${shown.decided_at}` : ''}.` };
    });
  }

  /**
   * Save the reader's own assessment of one finding once, then read the
   * feedback again: a stale revision's refusal is shown beside the form,
   * which keeps what the reader typed, over the newer assessment it read back.
   */
  function feedback(input: { execution_id: string }) {
    const name = 'finding.feedback';
    if (pending.current.has(name)) return;
    if (input.execution_id !== data.executionId) return set(name, { state: 'error', problem: { code: 'WYRD_SPEC_400_VALIDATION', title: 'The feedback names another execution than this page shows.' } });
    return once(name, async () => {
      const { execution_id: _, ...body } = input;
      const response = await fetch(`${here}/feedback`, { method: 'PUT', headers: json, body: JSON.stringify(body) }).catch(() => undefined);
      const answer = (await response?.json().catch(() => null)) as { revision?: unknown; code?: unknown; title?: unknown } | null;
      await reread().catch(() => undefined);
      if (response?.ok && typeof answer?.revision === 'number') return { state: 'success', message: `Feedback saved (revision ${answer.revision}). It is not sent to GitHub.` };
      if (response?.status === 409 && typeof answer?.code === 'string')
        return { state: 'error', problem: { ...(answer as unknown as Problem), title: 'Your feedback on this finding changed since you read it. The newer assessment is shown above; nothing was overwritten. Submit again to replace it.' } };
      if (answer && typeof answer.code === 'string') return refusal(response, answer as unknown as Problem);
      return { state: 'error', problem: { code: 'WYRD_SPEC_500_INTERNAL', title: 'The feedback did not reach the server. Nothing is recorded; submit it again.' } };
    });
  }

  function onaction(intent: ActionIntent) {
    const valid = validateIntent('VerificationExecution', intent);
    if ('code' in valid) return set(intent.name, { state: 'error', problem: valid });
    const input = valid.input as Record<string, unknown>;
    switch (valid.name) {
      case 'execution.page': {
        // A cursor of the execution's own pages rereads it; a member or reviewer page is the selection's own read.
        const { invocations: nextInvocations, publications: nextPublications, ...own } = input as Pick<ExecutionInput, 'invocations' | 'publications' | 'members' | 'feedback'>;
        return void navigate(valid.name, linkTo({ ...selection, ...own }, { ...(nextInvocations && { invocations: nextInvocations }), ...(nextPublications && { publications: nextPublications }) }));
      }
      case 'execution.open':
        return void navigate(valid.name, `${base}/verify/executions/${encodeURIComponent(input.execution_id as string)}`, true);
      case 'card.open':
        return void navigate(valid.name, `${base}/cards/detail${writeDetail(input.card_ref as CardRef)}`, true);
      case 'pull_request.open':
        return void navigate(valid.name, pullHref(base, input as unknown as PullRequestRef), true);
      case 'record.open':
        return void navigate(valid.name, `${base}/observe?${new URLSearchParams({ trace: input.trace_id as string, ...(input.span_id ? { span: input.span_id as string } : {}) })}`, true);
      case 'execution.cancel':
        return void cancel();
      case 'approval.decide':
        return void decide(input as Parameters<typeof decide>[0]);
      case 'finding.feedback':
        return void feedback(input as Parameters<typeof feedback>[0]);
    }
  }

  const status = data.result?.state === 'populated' ? data.result.data.status.status : undefined;

  const crumbs = [
    { label: 'Verify', to: `${base}/verify` },
    { label: 'Executions', to: `${base}/verify` },
    { label: fmtShortId(data.executionId), title: data.executionId },
  ];
  const tools = (
    <span className="wyrd-verify flex items-center gap-3">
      <ActionButton variant="link" label="Refresh" state={actions.refresh} onClick={refresh} />
      <ActionButton variant="link" lead="⧉" label="Copy link" state={actions.copy} onClick={copy} />
      {status && !settled(status) ? <ActionButton variant="link" label="Cancel" state={actions['execution.cancel']} onClick={() => void cancel()} /> : <ActionNote state={actions['execution.cancel']} />}
    </span>
  );
  const frame = (text: string, body: ReactNode) => (
    <ShellFrame crumbs={crumbs} tools={tools} status={text} scroll={false}>
      <div className="wyrd-verify flex h-full min-h-0 flex-col">{body}</div>
    </ShellFrame>
  );

  if (data.problem) return frame('', <EmptyState state="error" problem={data.problem} />);
  if (!data.result) return frame('', null);
  return (
    <VerificationExecution
      executionId={data.executionId}
      base={here}
      result={data.result}
      selection={selection}
      detailsOff={params.get('details') === '0'}
      actions={actions}
      onaction={onaction}
      onselect={(next) => void routerNavigate(linkTo(next), { preventScrollReset: true })}
      renderFrame={frame}
    />
  );
}
