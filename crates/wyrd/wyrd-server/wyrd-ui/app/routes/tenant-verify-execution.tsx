/**
 * One exact verification execution: breadcrumb, refresh, copy link and
 * cancel, then the workbench. The loader reads the compact status and exact
 * definition, then only the parts the link selects. The link holds the tab,
 * the selected node, invocation attempt, output, finding and page cursors, so
 * reload, a copied link and Back restore the same view. A selection change
 * reads again only for a part the page has not read yet; Refresh rereads
 * recorded state and keeps the view where it is.
 */
import { useRef, useState, type ReactNode } from 'react';
import { useLoaderData, useNavigate, useRevalidator, useSearchParams } from 'react-router';
import type { LoaderFunctionArgs, ShouldRevalidateFunctionArgs } from 'react-router';
import type { ActionIntent, ActionState } from 'wyrd-ai-ui/contract';
import { loadExecution, settled } from 'wyrd-ai-ui/execution';
import { validateIntent, validatePanel, type CardRef, type ExecutionInput, type Problem, type PullRequestRef } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { writeDetail } from '$lib/cards-host';
import { pullHref } from '$lib/repositories-host';
import { executionFacts, executionLoad, executionReads, executionShown, executionTraceHref, readExecution, writeExecution, type ExecutionFacts } from '$lib/verify-host';
import { ActionButton, ActionNote, EmptyState } from '~/components/verify/parts';
import { VerificationExecution, type ExecutionSelection, type ExecutionTab, type InspectorView } from '~/components/verify/VerificationExecution';
import { requireTenantSession } from '~/server/session';
import { OWN_FRAME, ShellFrame } from '~/components/Shell';
import { fmtShortId } from 'wyrd-ai-ui/format';

/** This page supplies its own breadcrumb, actions and status line. */
export const handle = OWN_FRAME;

/**
 * Read the execution once through the shared loader: the compact status
 * first, then the exact definition and whatever the link's selection names.
 * With no node a judged execution opens on its first failed requirement, or
 * a pull request execution on its report unless the link chose another tab
 * or `details=0`. The open finding's feedback is the report's own read.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const tenantKey = params.tenantKey ?? 'dev';
  const executionId = params.executionId ?? '';
  const { session, url } = await requireTenantSession(tenantKey, request);
  const { input, report } = executionLoad(executionId, url.searchParams);
  const valid = validatePanel('VerificationExecution', input);
  if ('code' in valid) return { tenantKey, viewer: session.principalId, executionId, problem: valid, result: undefined, input: undefined, report };
  const executor = nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body));
  const loaded = await loadExecution(valid.input as ExecutionInput, { executor, signal: request.signal, report });
  return { tenantKey, viewer: session.principalId, executionId, problem: undefined, result: loaded.result, input: loaded.input, report };
}

/** The facts and parts of the execution the page draws, so a selection change can tell whether it needs a read. */
let shown: { readonly facts: ExecutionFacts; readonly reads: ReadonlySet<string> } | undefined;

/** Note what `data` read: the page calls this as it draws the loader's answer. */
export function rememberExecution(data: Awaited<ReturnType<typeof loader>>) {
  if (data.result?.state !== 'populated' || !data.input) return void (shown = undefined);
  const facts = executionFacts(data.result.data);
  shown = { facts, reads: new Set(executionReads(data.input, data.report, facts)) };
}

/**
 * Reread only for a part the next selection needs and the page has not read:
 * a node's first selection, a page cursor, details asked for. A tab, view,
 * finding or a part already read, including a refused or empty one, reads
 * nothing again. A write, Refresh and another execution keep the default.
 */
export function shouldRevalidate({ currentUrl, nextUrl, formMethod, defaultShouldRevalidate }: ShouldRevalidateFunctionArgs) {
  if (formMethod || currentUrl.pathname !== nextUrl.pathname || currentUrl.search === nextUrl.search) return defaultShouldRevalidate;
  const id = decodeURIComponent(nextUrl.pathname.split('/').at(-1) ?? '');
  if (!shown || shown.facts.executionId !== id) return defaultShouldRevalidate;
  const { input, report } = executionLoad(id, nextUrl.searchParams);
  const valid = validatePanel('VerificationExecution', input);
  if ('code' in valid) return defaultShouldRevalidate;
  const { reads } = shown;
  return executionReads(valid.input as ExecutionInput, report, shown.facts).some((read) => !reads.has(read));
}

const TABS: readonly ExecutionTab[] = ['review', 'pipeline', 'requirements', 'artifacts'];
const VIEWS: readonly InspectorView[] = ['output', 'inputs', 'artifacts', 'declaration'];
const among = <T extends string>(all: readonly T[], value: string | null) => all.find((each) => each === value);

export const meta = ({ params }: { params: { executionId?: string } }) => [{ title: `${params.executionId ?? ''} · Verify · Wyrd` }];

export default function TenantVerifyExecution() {
  const data = useLoaderData<typeof loader>();
  // Only the browser revalidates; a server render keeps no reader's facts.
  if (typeof document !== 'undefined') rememberExecution(data);
  const routerNavigate = useNavigate();
  const revalidator = useRevalidator();
  const [params] = useSearchParams();
  const base = `/t/${encodeURIComponent(data.tenantKey)}`;
  const here = `${base}/verify/executions/${encodeURIComponent(data.executionId)}`;
  /** What the link selects; the tab and view are the host's alone and never reach the loader. */
  const { executionId: _id, invocations, publications, ...chosen } = readExecution(data.executionId, params) as unknown as ExecutionInput;
  const selection: ExecutionSelection = { ...chosen, tab: among(TABS, params.get('tab')), view: among(VIEWS, params.get('view')) };
  /** The link for `next`, keeping the page cursors and the reader's details choice; an explicit report link drops `details=0`. */
  function linkTo({ tab, view, ...next }: ExecutionSelection, page: Pick<ExecutionInput, 'invocations' | 'publications'> = {}): string {
    const details = 'details' in next ? next.details : selection.details;
    const search = new URLSearchParams(writeExecution({ ...next, details: next.node === 'report' && details === false ? undefined : details, invocations, publications, ...page }));
    if (tab) search.set('tab', tab);
    if (view) search.set('view', view);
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
        return void navigate(valid.name, executionTraceHref(base, input.trace_id as string, Date.now(), input.span_id as string | undefined), true);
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
      result={data.result.state === 'populated' ? { ...data.result, data: executionShown(data.result.data, selection.details) } : data.result}
      selection={selection}
      detailsOff={selection.details === false}
      actions={actions}
      onaction={onaction}
      onselect={(next) => void routerNavigate(linkTo(next), { preventScrollReset: true })}
      renderFrame={frame}
    />
  );
}
